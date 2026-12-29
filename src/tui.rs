//! The interactive interface.

use std::{
    io::{self, Read},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use drillcore::{
    archive::{Image, Kind},
    model::{Change, Model, Version, Why},
};
use ratatui::{
    Frame,
    crossterm::{
        cursor,
        event::{
            self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
            KeyModifiers,
        },
        execute,
    },
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};

use crate::{
    browser::{Browser, Row, View},
    cleanup::{self, unfinished},
    extract,
    text::{command, count, mode, printable, printable_line, size},
};

/// Larger files are cut. Nobody reads more than this in a terminal.
const MAX_PREVIEW: u64 = 1 << 20;

const HELP: &str = "\
Tab          switch between layers and files
Up/Down j/k  move, also PgUp, PgDn, Home, End
Enter        open a directory or read a file
Right/Left   open or close a directory
1            the image up to the selected layer
2            changes of the selected layer:
             + added  ~ modified  - deleted
3            buried files of all layers
s            sort by size or name
/            filter by name, or by path: etc/ssl
x            extract the selected file or directory
Esc          cancel work, clear the filter
q            quit

Buried files were deleted or replaced by a later
layer. No container sees them, but everyone who
has the image can read them. Their size counts
as wasted.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Layers,
    Files,
}

enum Mode {
    Normal,
    Filter,
    /// The directory to extract to
    Extract(String),
    Reader(Reader),
}

struct Reader {
    title: String,
    lines: Vec<String>,
    /// Characters in the longest line
    width: usize,
    top: usize,
    left: usize,
}

impl Reader {
    fn new(title: String, lines: Vec<String>) -> Self {
        let width = lines.iter().map(|line| line.chars().count()).max().unwrap_or(0);
        Self { title, lines, width, top: 0, left: 0 }
    }
}

/// Work that takes too long for the thread that draws.
enum Job<'m> {
    Read { title: String, version: &'m Version },
    Extract { selected: Vec<(usize, &'m Version)>, base: usize, dest: PathBuf, replace: bool },
}

enum Done<'m> {
    Read(Reader),
    Message(String),
    Report(Report<'m>),
}

/// What went wrong while extracting. It stays on the screen until a key is pressed.
struct Report<'m> {
    text: String,
    /// Extracts the same again and replaces existing files.
    replace: Option<Job<'m>>,
}

struct Running<'m> {
    /// The version that is being read, if the job is not an extraction
    reads: Option<&'m Version>,
    result: Receiver<Done<'m>>,
    cancel: Arc<AtomicBool>,
}

enum Action<'m> {
    None,
    Quit,
    Start(Job<'m>),
}

struct App<'m> {
    browser: Browser<'m>,
    /// Wasted bytes of each layer
    wasted: Vec<u64>,
    /// Total size, wasted bytes, efficiency
    totals: (u64, u64, f64),
    focus: Focus,
    mode: Mode,
    /// Shown in normal mode until the next key
    message: String,
    /// Shown in normal mode, on top of everything else
    report: Option<Report<'m>>,
    running: Option<Running<'m>>,
    colors: bool,
    /// Height of the list or text that has the focus, known after drawing
    page: usize,
}

/// Shows the interface and ends the program afterwards.
pub fn run(image: &Image, model: &Model) -> ! {
    let colors = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut app = App::new(image, model, colors);
    thread::scope(|scope| {
        unfinished().screen = true;
        let result = ratatui::run(|terminal| -> Result<()> {
            // Not every terminal can do this.
            let _ = execute!(io::stdout(), EnableBracketedPaste);
            let mut next = None;
            loop {
                terminal.draw(|frame| app.draw(frame))?;
                if next.is_none()
                    && app.running.is_some()
                    && (app.poll()? || !event::poll(Duration::from_millis(50))?)
                {
                    continue;
                }
                match next.take().map_or_else(event::read, Ok)? {
                    event if is_release(&event) => {}
                    Event::Key(key) => {
                        // On Windows pasted text arrives as keys. If more text follows at once, this is a
                        // line break in it and not somebody who wants to start.
                        let typing = matches!(app.mode, Mode::Extract(_) | Mode::Filter);
                        if cfg!(windows) && key.code == KeyCode::Enter && typing {
                            while next.is_none() && event::poll(Duration::ZERO)? {
                                next = Some(event::read()?).filter(|event| !is_release(event));
                            }
                            if let Some(Event::Key(KeyEvent {
                                code: KeyCode::Char(_) | KeyCode::Enter,
                                ..
                            })) = next
                            {
                                continue;
                            }
                        }
                        match app.key(key) {
                            Action::None => {}
                            Action::Quit => return Ok(()),
                            Action::Start(job) => {
                                let (sender, cancel) = app.attach(&job);
                                scope.spawn(move || sender.send(job.run(image, model, &cancel)));
                            }
                        }
                    }
                    Event::Paste(text) => app.paste(&text),
                    _ => {}
                }
            }
        });
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        unfinished().screen = false;
        // Threads can still be busy, even with work that was cancelled. This does not wait for them.
        cleanup::exit(match (result, app.running) {
            (Err(error), _) => {
                crate::complain(&format!("error: {error:#}"));
                2
            }
            (_, Some(Running { reads: None, .. })) => {
                crate::complain("the extraction was cancelled");
                1
            }
            _ => 0,
        })
    })
}

/// Windows also reports when a key is released.
fn is_release(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release)
}

/// Gives the terminal back when the program is asked to end.
pub fn leave() {
    let _ = execute!(io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    let _ = execute!(io::stdout(), cursor::Show);
}

impl<'m> Job<'m> {
    fn run(self, image: &Image, model: &Model, cancel: &AtomicBool) -> Done<'m> {
        match self {
            Self::Read { title, version } => match preview(image, model, version, cancel) {
                Ok(lines) => Done::Read(Reader::new(title, lines)),
                Err(e) => Done::Message(format!("{e:#}")),
            },
            Self::Extract { selected, base, dest, replace } => {
                let outcome = extract::extract(image, model, &selected, base, &dest, replace, cancel);
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(e) => return Done::Report(Report { text: format!("{e:#}"), replace: None }),
                };
                let mut text = format!("{} written to {}", count(outcome.files, "file"), dest.display());
                if cancel.load(Ordering::Relaxed) {
                    return Done::Message(format!("Cancelled, {text}"));
                }
                if outcome.skipped > 0 {
                    text += &format!(", {} without content skipped, such as links", outcome.skipped);
                }
                if outcome.failed.is_empty() {
                    return Done::Message(text);
                }
                text +=
                    &format!("\n\nNot everything was written ({}):", count(outcome.failed.len(), "problem"));
                for error in outcome.failed.iter().take(5) {
                    // A name must not add lines of its own.
                    text += &format!("\n{}", printable(&format!("{error:#}")));
                }
                if outcome.failed.len() > 5 {
                    text += "\n…";
                }
                let again = Self::Extract { selected, base, dest, replace: true };
                let replace = (outcome.existing > 0).then_some(again);
                Done::Report(Report { text, replace })
            }
        }
    }
}

fn preview(image: &Image, model: &Model, version: &Version, cancel: &AtomicBool) -> Result<Vec<String>> {
    let entry = model.entry(version);
    if let (Kind::Symlink, Some(target)) = (entry.kind, &entry.link) {
        return Ok(vec![format!("symbolic link to {}", printable(target))]);
    }
    let (layer, index) = model.content(version).context("this has no content")?;
    let mut data = Vec::new();
    image.read_entries(layer, &[index].into(), cancel, |_, content| {
        content.take(MAX_PREVIEW + 1).read_to_end(&mut data)?;
        Ok(())
    })?;
    let cut = data.len() as u64 > MAX_PREVIEW;
    data.truncate(MAX_PREVIEW as usize);
    let mut lines: Vec<String> = if data.contains(&0) {
        data.chunks(16).enumerate().map(|(i, bytes)| hex_line(i * 16, bytes)).collect()
    } else {
        let text = String::from_utf8_lossy(&data);
        text.lines().map(|line| printable_line(line).replace('\t', "    ")).collect()
    };
    if cut {
        lines.push(format!("(only the first {} are shown)", size(MAX_PREVIEW)));
    }
    if lines.is_empty() {
        lines.push("(empty file)".into());
    }
    Ok(lines)
}

fn hex_line(offset: usize, bytes: &[u8]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x} ")).collect();
    let text = bytes.iter().map(|&b| if (0x20..0x7f).contains(&b) { b.into() } else { '.' });
    format!("{offset:08x}  {hex:<48} {}", text.collect::<String>())
}

impl<'m> App<'m> {
    fn new(image: &'m Image, model: &'m Model<'m>, colors: bool) -> Self {
        let mut wasted = vec![0u64; image.layers.len()];
        for (_, version) in model.wasted() {
            wasted[version.layer] = wasted[version.layer].saturating_add(model.entry(version).size);
        }
        Self {
            browser: Browser::new(image, model),
            wasted,
            totals: (model.total_bytes(), model.wasted_bytes(), model.efficiency()),
            focus: Focus::Files,
            mode: Mode::Normal,
            message: String::new(),
            report: None,
            running: None,
            colors,
            page: 1,
        }
    }

    /// Prepares for the result of `job`.
    fn attach(&mut self, job: &Job<'m>) -> (Sender<Done<'m>>, Arc<AtomicBool>) {
        let (sender, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let reads = if let Job::Read { version, .. } = job { Some(*version) } else { None };
        self.running = Some(Running { reads, result, cancel: cancel.clone() });
        (sender, cancel)
    }

    /// Takes the result of the running job if there is one.
    fn poll(&mut self) -> Result<bool> {
        let Some(running) = &self.running else { return Ok(false) };
        let done = match running.result.try_recv() {
            Ok(done) => done,
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => bail!("the operation failed unexpectedly"),
        };
        self.running = None;
        match done {
            // Whoever starts to type does not want to read any more, see `cancel_read`.
            Done::Read(reader) => self.mode = Mode::Reader(reader),
            Done::Message(text) => self.message = printable(&text).into_owned(),
            Done::Report(report) => self.report = Some(report),
        }
        Ok(true)
    }

    fn cancel(&mut self) {
        if let Some(running) = &self.running {
            running.cancel.store(true, Ordering::Relaxed);
        }
        self.cancel_read();
    }

    /// A file must not appear while the user does something else.
    fn cancel_read(&mut self) {
        if let Some(running) = self.running.take_if(|running| running.reads.is_some()) {
            running.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn start(&mut self, job: Job<'m>) -> Action<'m> {
        // A key that is held down must not start the same read again and again.
        if let (Job::Read { version, .. }, Some(running)) = (&job, &self.running)
            && running.reads.is_some_and(|reads| std::ptr::eq(reads, *version))
        {
            return Action::None;
        }
        self.cancel_read();
        if self.is_extracting() {
            return Action::None;
        }
        Action::Start(job)
    }

    /// Says so if an extraction is running.
    fn is_extracting(&mut self) -> bool {
        let extracting = self.running.as_ref().is_some_and(|running| running.reads.is_none());
        if extracting {
            self.message = "Wait for the extraction, or cancel it with Esc".into();
        }
        extracting
    }

    /// Text that was pasted in one piece. Line breaks in it do not start anything.
    fn paste(&mut self, text: &str) {
        let text = text.chars().filter(|c| !c.is_control());
        match &mut self.mode {
            Mode::Filter => {
                let filter = self.browser.filter().chars().chain(text).collect::<String>();
                self.browser.set_filter(&filter);
            }
            Mode::Extract(dest) => dest.extend(text),
            Mode::Normal | Mode::Reader(_) => {}
        }
    }

    fn key(&mut self, key: KeyEvent) -> Action<'m> {
        // Windows reports AltGr as Ctrl and Alt, and many keyboards need it for `\\` or `~`.
        if key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT) {
            return if key.code == KeyCode::Char('c') { Action::Quit } else { Action::None };
        }
        let page = self.page.max(1);
        match &mut self.mode {
            Mode::Normal => {
                if self.report.is_some() {
                    // Other keys were probably meant for the list, before the report appeared.
                    return match key.code {
                        KeyCode::Char('r') => match self.report.take_if(|report| report.replace.is_some()) {
                            Some(Report { replace: Some(job), .. }) => self.start(job),
                            _ => Action::None,
                        },
                        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                            self.report = None;
                            Action::None
                        }
                        _ => Action::None,
                    };
                }
                self.message.clear();
                return self.normal_key(key.code);
            }
            Mode::Filter => {
                let mut filter = self.browser.filter().to_owned();
                match key.code {
                    KeyCode::Enter => self.mode = Mode::Normal,
                    KeyCode::Esc => {
                        self.mode = Mode::Normal;
                        self.browser.set_filter("");
                    }
                    KeyCode::Backspace => {
                        filter.pop();
                        self.browser.set_filter(&filter);
                    }
                    KeyCode::Char(c) => {
                        filter.push(c);
                        self.browser.set_filter(&filter);
                    }
                    _ => {}
                }
            }
            Mode::Extract(dest) => match key.code {
                KeyCode::Esc => self.mode = Mode::Normal,
                KeyCode::Backspace => drop(dest.pop()),
                KeyCode::Char(c) => dest.push(c),
                KeyCode::Enter => {
                    let dest = directory(dest);
                    self.mode = Mode::Normal;
                    if let Some(base) = self.browser.selected() {
                        let selected = self.browser.collect(base);
                        return self.start(Job::Extract { selected, base, dest, replace: false });
                    }
                }
                _ => {}
            },
            Mode::Reader(reader) => {
                let last = reader.lines.len().saturating_sub(page);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q' | '?') => self.mode = Mode::Normal,
                    KeyCode::Left | KeyCode::Char('h') => reader.left = reader.left.saturating_sub(8),
                    KeyCode::Right | KeyCode::Char('l') if reader.left + 8 < reader.width => reader.left += 8,
                    code => reader.top = moved(reader.top, last, page, code).unwrap_or(reader.top),
                }
            }
        }
        Action::None
    }

    fn normal_key(&mut self, code: KeyCode) -> Action<'m> {
        let browser = &mut self.browser;
        match code {
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('?') => {
                self.cancel_read();
                self.mode =
                    Mode::Reader(Reader::new("Help".into(), HELP.lines().map(str::to_owned).collect()));
            }
            KeyCode::Char('/') => {
                self.cancel_read();
                self.focus = Focus::Files;
                self.mode = Mode::Filter;
            }
            KeyCode::Esc if self.running.is_some() => self.cancel(),
            KeyCode::Esc if !browser.filter().is_empty() => browser.set_filter(""),
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = if self.focus == Focus::Files { Focus::Layers } else { Focus::Files };
            }
            KeyCode::Char('1') => browser.set_view(View::Image),
            KeyCode::Char('2') => browser.set_view(View::Changes),
            KeyCode::Char('3') => browser.set_view(View::Buried),
            KeyCode::Char('s') => browser.toggle_sort(),
            KeyCode::Char('x') if browser.selected().is_some() => {
                self.cancel_read();
                if !self.is_extracting() {
                    self.mode = Mode::Extract(".".into());
                }
            }
            _ if self.focus == Focus::Layers => {
                let last = browser.image.layers.len().saturating_sub(1);
                if let Some(layer) = moved(browser.layer(), last, self.page, code) {
                    browser.set_layer(layer);
                } else if matches!(code, KeyCode::Enter | KeyCode::Right | KeyCode::Char('l')) {
                    self.focus = Focus::Files;
                }
            }
            KeyCode::Left | KeyCode::Char('h') => browser.collapse(),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let Some(node) = browser.selected() else { return Action::None };
                if code != KeyCode::Enter && browser.has_children(node) {
                    browser.expand();
                } else if browser.is_dir(node) {
                    if !browser.filter().is_empty() {
                        self.message = "Esc clears the filter and shows everything in here".into();
                    } else if browser.is_open(node) {
                        browser.collapse();
                    } else {
                        browser.expand();
                    }
                } else if let Some(version) = browser.version(node) {
                    let title = format!("/{} from layer {}", browser.model.path(node), version.layer + 1);
                    return self.start(Job::Read { title, version });
                }
            }
            _ => {
                let last = browser.rows.len().saturating_sub(1);
                browser.cursor = moved(browser.cursor, last, self.page, code).unwrap_or(browser.cursor);
            }
        }
        Action::None
    }

    fn color(&self, color: Color) -> Style {
        if self.colors { Style::new().fg(color) } else { Style::new() }
    }

    fn panel(&self, title: Vec<Span<'static>>, focused: bool) -> Block<'static> {
        // The marker shows the focus without colours.
        let marker = Span::styled(if focused { "● " } else { "  " }, self.color(Color::Cyan));
        let border = if focused { self.color(Color::Cyan) } else { self.color(Color::DarkGray) };
        Block::bordered().border_style(border).title(Line::from([vec![marker], title].concat()))
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [top, body, bottom] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1), Constraint::Length(1)])
                .areas(frame.area());
        self.draw_header(frame, top);
        if let Mode::Reader(_) = self.mode {
            self.draw_reader(frame, body);
        } else {
            let layers = self.browser.image.layers.len() as u16;
            let [left, right] = if body.width >= 120 {
                Layout::horizontal([Constraint::Percentage(42), Constraint::Fill(1)]).areas(body)
            } else {
                let height = (layers + 3).min(body.height / 3).max(4);
                Layout::vertical([Constraint::Length(height), Constraint::Fill(1)]).areas(body)
            };
            self.draw_layers(frame, left);
            self.draw_files(frame, right);
        }
        self.draw_footer(frame, bottom);
        if let (Mode::Normal, Some(report)) = (&self.mode, &self.report) {
            self.draw_report(frame, body, report);
        }
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let image = self.browser.image;
        let (total, wasted, efficiency) = self.totals;
        let name = printable(image.name.as_deref().unwrap_or("unnamed image")).into_owned();
        let facts = if area.width < 100 {
            format!("  {} of {} wasted ", size(wasted), size(total))
        } else {
            let efficiency = efficiency * 100.0;
            format!("  {}  {} wasted  {efficiency:.1} % efficient ", size(total), size(wasted))
        };
        let [left, right] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(facts.chars().count() as u16)])
                .areas(area);
        let title = Line::from(vec![
            Span::styled(
                " drillcore ",
                self.color(Color::Cyan).add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::styled(format!(" {name}"), Modifier::BOLD),
            Span::raw(format!("  {}", printable(&image.platform))),
        ]);
        frame.render_widget(title, left);
        frame.render_widget(facts, right);
    }

    fn draw_layers(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Layers;
        let block = self.panel(vec![Span::raw("Layers ")], focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [head, list] = Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(inner);
        frame.render_widget(Line::styled("  #       size     wasted  command", Modifier::BOLD), head);
        if focused {
            self.page = list.height.into();
        }
        let selected = self.browser.layer();
        let layers = self.browser.image.layers.iter().enumerate();
        let lines = layers.skip(top(selected, list.height, self.wasted.len())).take(list.height.into()).map(
            |(i, layer)| {
                let bytes = layer.entries.iter().fold(0, |sum: u64, e| sum.saturating_add(e.size));
                let wasted = self.wasted[i];
                let warning = if wasted > 0 { self.color(Color::Yellow) } else { Style::new() };
                let line = Line::from(vec![
                    Span::raw(format!("{:>3} {:>10} ", i + 1, size(bytes))),
                    Span::styled(format!("{:>10}", size(wasted)), warning),
                    Span::raw(format!("  {}", command(&layer.command, 300))),
                ]);
                if i == selected { cursor_line(line, focused) } else { line }
            },
        );
        frame.render_widget(Paragraph::new(lines.collect::<Vec<_>>()), list);
    }

    fn draw_files(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Files;
        let browser = &self.browser;
        let layers = self.browser.image.layers.len();
        let layer = if layers == 0 { 0 } else { browser.layer() + 1 };
        let tab = |view, text: String| {
            let active = browser.view() == view;
            let style = if active { Style::new().bold().underlined() } else { Style::new() };
            [Span::styled(text, style), Span::raw("  ")]
        };
        let title = [
            tab(View::Image, format!("1 Image up to layer {layer}")),
            tab(View::Changes, format!("2 Changes in layer {layer}")),
            tab(View::Buried, "3 Buried in all layers".into()),
        ]
        .concat();
        let block = self.panel(title, focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let explained = browser.view() == View::Buried && inner.height > 4 && !browser.rows.is_empty();
        let [head, list, details] = Layout::vertical([
            Constraint::Length(explained.into()),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        if explained {
            let text = "Deleted or replaced later, but still in the image for everyone to read:";
            frame.render_widget(Line::styled(text, self.color(Color::DarkGray)), head);
        }
        if focused {
            self.page = list.height.into();
        }
        if browser.rows.is_empty() {
            let text = match browser.view() {
                _ if !browser.filter().is_empty() => "Nothing matches the filter.",
                View::Image => "The image has no files.",
                View::Changes => "This layer changes no files.",
                View::Buried => "Nothing is buried. Every file that ships is visible.",
            };
            frame.render_widget(text, list);
            return;
        }
        let first = top(browser.cursor, list.height, browser.rows.len());
        let rows = browser.rows.iter().enumerate().skip(first).take(list.height.into());
        let lines = rows.map(|(i, row)| {
            let line = self.file_line(row);
            if i == browser.cursor { cursor_line(line, focused) } else { line }
        });
        frame.render_widget(Paragraph::new(lines.collect::<Vec<_>>()), list);
        if let Some(node) = browser.selected() {
            frame.render_widget(Line::styled(self.details(node), self.color(Color::Cyan)), details);
        }
    }

    fn file_line(&self, row: &Row) -> Line<'static> {
        let browser = &self.browser;
        let node = row.node;
        let bytes = browser.size(node);
        let percent = (bytes as f64 / browser.size(drillcore::model::ROOT).max(1) as f64 * 100.0).round();
        let (marker, style) = match browser.change(node) {
            Some(Change::Added) => ("+ ", self.color(Color::Green)),
            Some(Change::Modified) => ("~ ", self.color(Color::Yellow)),
            Some(Change::Deleted) => ("- ", self.color(Color::Red)),
            None if browser.view() == View::Changes => ("  ", Style::new()),
            None => ("", Style::new()),
        };
        let is_dir = browser.is_dir(node);
        let arrow = match (browser.has_children(node), browser.is_open(node)) {
            (false, _) => "  ",
            (true, false) => "▸ ",
            (true, true) => "▾ ",
        };
        let mut name = printable(browser.model.nodes[node].name).into_owned();
        if is_dir {
            name.push('/');
        }
        if let Some(target) = browser.version(node).and_then(|v| browser.model.entry(v).link.as_deref()) {
            name += &format!(" -> {}", printable(target));
        }
        // Deep directories would otherwise push the names off the screen.
        let indent = "  ".repeat(row.depth.min(20));
        let name_style = if is_dir { style.add_modifier(Modifier::BOLD) } else { style };
        Line::from(vec![
            Span::raw(format!("{:>10} {percent:>3}% ", size(bytes))),
            Span::styled(marker, style),
            Span::raw(format!("{indent}{arrow}")),
            Span::styled(name, name_style),
        ])
    }

    fn details(&self, node: usize) -> String {
        let browser = &self.browser;
        let path = browser.model.path(node);
        let path = printable(&path);
        let Some(version) = browser.version(node) else { return format!("/{path}") };
        let entry = browser.model.entry(version);
        let fate = version.hidden.map_or(String::new(), |hidden| {
            let why = if hidden.why == Why::Deleted { "deleted" } else { "replaced" };
            format!(", {why} by layer {}", hidden.layer + 1)
        });
        let copies = match browser.copies(node) {
            0 | 1 => String::new(),
            n => format!(", newest of {n} versions with {}", size(entry.size)),
        };
        format!(
            "{} {}:{}  layer {}{fate}{copies}  /{path}",
            mode(entry.kind, entry.mode),
            entry.uid,
            entry.gid,
            version.layer + 1
        )
    }

    fn draw_reader(&mut self, frame: &mut Frame, area: Rect) {
        let Mode::Reader(Reader { title, lines, top, left, .. }) = &self.mode else { return };
        let block = self.panel(vec![Span::raw(format!("{} ", printable(title)))], true);
        let inner = block.inner(area);
        self.page = inner.height.into();
        let visible = lines.iter().skip(*top).take(inner.height.into());
        // Long lines are cut here, because only this part is needed.
        let visible =
            visible.map(|l| Line::raw(l.chars().skip(*left).take(inner.width.into()).collect::<String>()));
        frame.render_widget(Paragraph::new(visible.collect::<Vec<_>>()).block(block), area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let sort = if self.browser.by_size() { "by name" } else { "by size" };
        let line = match &self.mode {
            Mode::Filter => {
                Line::raw(format!("Filter: {}█  Enter keep  Esc clear", printable(self.browser.filter())))
            }
            Mode::Extract(dest) if area.width < 80 => {
                let room = usize::from(area.width).saturating_sub(5);
                Line::raw(format!("To: {}█", tail(&printable(dest), room)))
            }
            Mode::Extract(dest) => {
                let path = self.browser.selected().map(|n| self.browser.model.path(n)).unwrap_or_default();
                // The end of what is typed has to stay visible.
                let room = usize::from(area.width).saturating_sub(52);
                let (path, dest) =
                    (tail(&printable(&path), room / 3), tail(&printable(dest), room - room / 3));
                let what = if self.browser.filter().is_empty() { "Extract" } else { "Extract matches in" };
                Line::raw(format!("{what} /{path} to directory: {dest}█  Enter  Esc cancel"))
            }
            _ if self.running.as_ref().is_some_and(|r| r.cancel.load(Ordering::Relaxed)) => {
                Line::styled("Cancelling…", self.color(Color::Yellow))
            }
            _ if !self.message.is_empty() => Line::styled(self.message.clone(), self.color(Color::Yellow)),
            Mode::Reader(_) => Line::raw("Arrows PgUp PgDn scroll  Esc back"),
            _ if self.running.is_some() => {
                let reads = self.running.as_ref().is_some_and(|running| running.reads.is_some());
                let what = if reads { "Reading…" } else { "Extracting…" };
                Line::styled(format!("{what}  Esc cancel"), self.color(Color::Yellow))
            }
            _ if !self.browser.filter().is_empty() => {
                Line::raw(format!("Filter: {}  Esc clear  ? help", printable(self.browser.filter())))
            }
            _ => Line::raw(format!(
                "Tab panel  Enter open  1-3 view  / filter  s {sort}  x extract  ? help  q quit"
            )),
        };
        frame.render_widget(line, area);
    }

    fn draw_report(&self, frame: &mut Frame, area: Rect, report: &Report) {
        let width = area.width.saturating_sub(4).min(76);
        let lines = wrap(&report.text, width.saturating_sub(2).into());
        let height = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX).min(area.height);
        let popup = area.centered(Constraint::Length(width), Constraint::Length(height));
        // In the border it is visible even if the text does not fit.
        let keys =
            if report.replace.is_some() { " r replace existing files  Esc close " } else { " Esc close " };
        let block = self.panel(vec![Span::raw("Extraction ")], true).title_bottom(keys);
        frame.render_widget(Clear, popup);
        frame.render_widget(Paragraph::new(lines).block(block), popup);
    }
}

/// Breaks lines at spaces, and words that are longer than a line anywhere.
fn wrap(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut rest: Vec<char> = line.chars().collect();
        while rest.len() > width.max(1) {
            let space = rest[..=width].iter().rposition(|&c| c == ' ').filter(|&at| at > 0);
            let end = space.unwrap_or(width.max(1));
            lines.push(Line::raw(rest.drain(..end).collect::<String>()));
            if space.is_some() {
                rest.remove(0);
            }
        }
        lines.push(Line::raw(rest.into_iter().collect::<String>()));
    }
    lines
}

/// The directory that somebody typed. A shell would replace `~`, and here no shell is involved.
fn directory(typed: &str) -> PathBuf {
    match (typed.strip_prefix('~'), std::env::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ if typed.is_empty() => ".".into(),
        _ => typed.into(),
    }
}

/// The last characters of `text`.
fn tail(text: &str, width: usize) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.into();
    }
    ['…'].into_iter().chain(text.chars().skip(count + 1 - width.max(1))).collect()
}

fn cursor_line(line: Line<'static>, focused: bool) -> Line<'static> {
    line.style(if focused { Modifier::REVERSED } else { Modifier::UNDERLINED })
}

/// The first visible line. The cursor is in the middle except near both ends of the list.
fn top(cursor: usize, height: u16, count: usize) -> usize {
    let height = usize::from(height);
    cursor.saturating_sub(height / 2).min(count.saturating_sub(height))
}

fn moved(at: usize, last: usize, page: usize, code: KeyCode) -> Option<usize> {
    let to = match code {
        KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => at + 1,
        KeyCode::PageUp => at.saturating_sub(page),
        KeyCode::PageDown => at + page,
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => last,
        _ => return None,
    };
    Some(to.min(last))
}

#[cfg(test)]
mod tests {
    use super::*;
    use drillcore::archive::{Selection, open};
    use ratatui::{Terminal, backend::TestBackend};

    use crate::common::*;

    /// Runs `test` with an image of three layers. The last one deletes a large file.
    fn with_app(test: impl FnOnce(&mut Tester)) {
        let base = tar(&[Dir("etc"), File("etc/motd", b"hello\n\x1b[2Jworld"), File("big", &[b'x'; 5000])]);
        let middle =
            tar(&[File("etc/motd", b"new"), File("app/bin/tool", &[0, 1, 2]), Symlink("app/l", "/x")]);
        let file = write(&docker_archive(&[base, middle, tar(&[File(".wh.big", b"")])]));
        let image = open(file.path(), &Selection::default()).unwrap();
        let model = Model::new(image.layers.iter().map(|l| l.entries.as_slice())).unwrap();
        let mut tester =
            Tester { app: App::new(&image, &model, false), width: 80, height: 24, hold: false, held: None };
        tester.screen();
        test(&mut tester);
    }

    struct Tester<'m> {
        app: App<'m>,
        width: u16,
        height: u16,
        /// Whether work waits until `release` is called.
        hold: bool,
        held: Option<(Job<'m>, Sender<Done<'m>>, Arc<AtomicBool>)>,
    }

    impl Tester<'_> {
        fn release(&mut self) {
            if let Some((job, sender, cancel)) = self.held.take() {
                // Nobody waits for work that was cancelled.
                let _ = sender.send(job.run(self.app.browser.image, self.app.browser.model, &cancel));
            }
            self.app.poll().unwrap();
        }

        fn screen(&mut self) -> String {
            let mut terminal = Terminal::new(TestBackend::new(self.width, self.height)).unwrap();
            terminal.draw(|frame| self.app.draw(frame)).unwrap();
            terminal.backend().to_string()
        }

        /// Presses the keys, runs the work they start, and returns whether the program goes on.
        fn press(&mut self, keys: &[KeyCode]) -> bool {
            for &key in keys {
                match self.app.key(key.into()) {
                    Action::None => {}
                    Action::Quit => return false,
                    Action::Start(job) => {
                        let (sender, cancel) = self.app.attach(&job);
                        self.held = Some((job, sender, cancel));
                        if !self.hold {
                            self.release();
                        }
                    }
                }
                self.screen();
            }
            true
        }

        fn type_text(&mut self, text: &str) {
            self.press(&text.chars().map(KeyCode::Char).collect::<Vec<_>>());
        }

        fn names(&self) -> Vec<&str> {
            let browser = &self.app.browser;
            browser.rows.iter().map(|row| browser.model.nodes[row.node].name).collect()
        }

        fn shows(&mut self, texts: &[&str]) {
            let screen = self.screen();
            for text in texts {
                assert!(screen.contains(text), "{text:?} is missing in\n{screen}");
            }
        }
    }

    #[test]
    fn the_first_screen_shows_the_whole_picture() {
        with_app(|t| {
            t.shows(&[
                "app:1  linux/amd64",
                "5.0 kB of 5.0 kB wasted",
                "RUN step 1",
                "RUN step 3",
                "1 Image up to layer 3",
            ]);
            t.shows(&["▸ app/", "▸ etc/", "? help  q quit"]);
            assert_eq!(t.names(), ["app", "etc"]);
            t.width = 140;
            t.shows(&["RUN step 1", "5.0 kB wasted", "▸ app/"]);
            for (width, height) in [(1, 1), (10, 3), (30, 8), (200, 3)] {
                (t.width, t.height) = (width, height);
                t.screen();
            }
        });
    }

    #[test]
    fn a_narrow_prompt_shows_what_is_typed() {
        with_app(|t| {
            t.width = 40;
            t.type_text("x/tmp/abc");
            t.shows(&["To: ./tmp/abc█"]);
        });
    }

    #[test]
    fn views_follow_the_layer() {
        with_app(|t| {
            t.type_text("3");
            assert_eq!(t.names(), ["big", "etc"]);
            t.shows(&["layer 1, deleted by layer 3  /big"]);
            t.type_text("2");
            assert_eq!(t.names(), ["big"]);
            t.shows(&["- "]);
            t.press(&[KeyCode::Tab, KeyCode::Up]);
            assert_eq!(t.names(), ["app", "etc"]);
            t.shows(&["Changes in layer 2"]);
            t.type_text("1g");
            assert_eq!(t.names(), ["big", "etc"]);
        });
    }

    #[test]
    fn directories_open_and_close() {
        with_app(|t| {
            t.press(&[KeyCode::Enter, KeyCode::Down]);
            assert_eq!(t.names(), ["app", "bin", "l", "etc"]);
            t.press(&[KeyCode::Right, KeyCode::Down]);
            assert_eq!(t.app.browser.cursor, 2);
            // Left goes to the parent first, then closes it.
            t.press(&[KeyCode::Left, KeyCode::Left, KeyCode::Left, KeyCode::Left]);
            assert_eq!((t.names(), t.app.browser.cursor), (vec!["app", "etc"], 0));
            t.type_text("s");
            t.shows(&["s by size"]);
        });
    }

    #[test]
    fn files_can_be_read_in_any_version() {
        with_app(|t| {
            t.type_text("3/motd");
            t.press(&[KeyCode::Enter, KeyCode::Enter]);
            t.shows(&["/etc/motd from layer 1", "hello", "\\u{1b}[2Jworld"]);
            t.press(&[KeyCode::Esc, KeyCode::Esc]);
            t.type_text("1/tool");
            t.press(&[KeyCode::Enter, KeyCode::Enter]);
            t.shows(&["00000000  00 01 02"]);
            t.press(&[KeyCode::End, KeyCode::PageDown, KeyCode::Right, KeyCode::Left, KeyCode::Esc]);
            t.press(&[KeyCode::Esc]);
            assert_eq!(t.app.browser.filter(), "");
        });
    }

    #[test]
    fn typing_a_filter_does_not_trigger_commands() {
        with_app(|t| {
            t.type_text("/q");
            assert_eq!(t.app.browser.filter(), "q");
            t.shows(&["Nothing matches the filter."]);
            t.press(&[KeyCode::Enter, KeyCode::Right, KeyCode::Down, KeyCode::Left, KeyCode::Char('x')]);
            t.press(&[KeyCode::Esc]);
            assert_eq!(t.names(), ["app", "etc"]);
            assert!(!t.press(&[KeyCode::Char('q')]));
        });
    }

    #[test]
    fn extraction_reports_what_it_did() {
        with_app(|t| {
            let dest = tempfile::tempdir().unwrap();
            t.type_text("x");
            t.press(&[KeyCode::Backspace]);
            t.type_text(dest.path().to_str().unwrap());
            t.press(&[KeyCode::Enter]);
            assert!(t.app.message.starts_with("1 file written"), "{}", t.app.message);
            assert!(t.app.message.ends_with("1 without content skipped, such as links"), "{}", t.app.message);
            assert_eq!(std::fs::read(dest.path().join("app/bin/tool")).unwrap(), [0, 1, 2]);
            t.type_text("?");
            t.shows(&["buried files"]);
            t.type_text("?x");
            t.press(&[KeyCode::Backspace]);
            t.type_text(dest.path().to_str().unwrap());
            t.press(&[KeyCode::Enter]);
            t.shows(&["0 files written", "exists", "r replace existing files"]);
            // A key that was meant for the list does not close the report.
            t.press(&[KeyCode::Down]);
            t.shows(&["r replace existing files"]);
            std::fs::write(dest.path().join("app/bin/tool"), "old").unwrap();
            t.type_text("r");
            assert!(t.app.message.starts_with("1 file written"), "{}", t.app.message);
            assert_eq!(std::fs::read(dest.path().join("app/bin/tool")).unwrap(), [0, 1, 2]);
        });
    }

    #[test]
    fn work_does_not_disturb_typing() {
        with_app(|t| {
            let dest = tempfile::tempdir().unwrap();
            t.hold = true;
            t.type_text("/motd");
            t.press(&[KeyCode::Enter, KeyCode::Enter]);
            t.shows(&["Reading…  Esc cancel"]);
            // The same key again does not start another read.
            let held = t.held.take();
            t.press(&[KeyCode::Enter]);
            assert!(t.held.is_none());
            t.held = held;
            // Typing cancels the read.
            t.type_text("/");
            t.release();
            t.type_text("x");
            assert!(matches!(t.app.mode, Mode::Filter));
            t.press(&[KeyCode::Esc]);

            t.type_text("x");
            t.press(&[KeyCode::Backspace]);
            t.type_text(dest.path().to_str().unwrap());
            t.press(&[KeyCode::Enter]);
            t.type_text("/app");
            t.shows(&["Filter: app"]);
            t.release();
            t.type_text("/");
            t.press(&[KeyCode::Enter]);
            t.shows(&["1 file written"]);
            t.press(&[KeyCode::Down]);
            assert_eq!(t.app.message, "");
        });
    }

    #[test]
    fn work_can_be_cancelled() {
        with_app(|t| {
            let dest = tempfile::tempdir().unwrap();
            t.hold = true;
            t.type_text("x");
            t.press(&[KeyCode::Backspace]);
            t.type_text(dest.path().to_str().unwrap());
            t.press(&[KeyCode::Enter]);
            let held = t.held.take();
            t.type_text("x");
            assert!(matches!(t.app.mode, Mode::Normal));
            t.press(&[KeyCode::Down, KeyCode::Enter, KeyCode::Down, KeyCode::Enter]);
            assert!(t.app.message.contains("Wait for the extraction"), "{}", t.app.message);
            t.held = held;
            t.press(&[KeyCode::Esc]);
            t.shows(&["Cancelling…"]);
            t.release();
            t.shows(&["Cancelled, 0 files written"]);
            assert!(!dest.path().join("app/bin/tool").exists());
        });
    }

    #[test]
    fn a_crash_in_the_background_ends_the_interface() {
        with_app(|t| {
            t.hold = true;
            t.type_text("3");
            t.press(&[KeyCode::Enter]);
            t.held = None;
            assert!(t.app.poll().is_err());
        });
    }

    #[test]
    fn keys_with_modifiers() {
        with_app(|t| {
            let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
            let alt_gr = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL | KeyModifiers::ALT);
            t.type_text("x");
            t.app.key(alt_gr('\\'));
            t.app.key(ctrl('a'));
            t.app.paste("a\nb\x1b");
            assert!(matches!(&t.app.mode, Mode::Extract(dest) if dest == ".\\ab"));
            assert!(matches!(t.app.key(ctrl('c')), Action::Quit));
            t.press(&[KeyCode::Esc]);
            t.type_text("/");
            t.app.paste("mo\ntd");
            assert_eq!(t.app.browser.filter(), "motd");
        });
    }

    #[test]
    fn filters_can_be_paths() {
        with_app(|t| {
            for (filter, found) in [
                ("bin/to", &["app", "bin", "tool"][..]),
                ("P/bin", &["app", "bin", "tool"]),
                ("/etc", &["etc", "motd"]),
                ("/bin", &[]),
                ("etc/", &["etc", "motd"]),
            ] {
                t.app.browser.set_filter(filter);
                assert_eq!(t.names(), found, "{filter}");
            }
            // The file that was found is still selected without the filter.
            t.app.browser.set_filter("tool");
            t.app.browser.set_filter("");
            assert_eq!(t.names(), ["app", "bin", "tool", "l", "etc"]);
            assert_eq!(t.app.browser.cursor, 2);
        });
    }

    #[test]
    fn colours_can_be_turned_off() {
        with_app(|t| {
            for colors in [false, true] {
                t.app.colors = colors;
                let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
                terminal.draw(|frame| t.app.draw(frame)).unwrap();
                let colored =
                    terminal.backend().buffer().content().iter().any(|cell| cell.fg != Color::Reset);
                assert_eq!(colored, colors);
            }
        });
    }

    #[test]
    fn a_link_that_replaced_a_directory_is_no_directory() {
        let base = tar(&[File("d/x", b"1")]);
        let file = write(&docker_archive(&[base, tar(&[Symlink("d", "e")])]));
        let image = open(file.path(), &Selection::default()).unwrap();
        let model = Model::new(image.layers.iter().map(|l| l.entries.as_slice())).unwrap();
        let mut t =
            Tester { app: App::new(&image, &model, false), width: 80, height: 24, hold: false, held: None };
        t.type_text("2");
        t.shows(&["▸ d -> e"]);
        t.press(&[KeyCode::Right]);
        assert_eq!(t.names(), ["d", "x"]);
        t.press(&[KeyCode::Enter]);
        t.shows(&["symbolic link to e"]);
    }

    #[test]
    fn large_files_are_cut_and_long_lists_scroll() {
        let limit = MAX_PREVIEW as usize;
        let (exact, larger) = (vec![b'\n'; limit], vec![b'\n'; limit + 1]);
        let names: Vec<_> = (0..50).map(|n| format!("n{n:02}")).collect();
        let mut files = vec![File("exact", &exact), File("larger", &larger)];
        files.extend(names.iter().map(|name| File(name, b"")));
        let file = write(&docker_archive(&[tar(&files)]));
        let image = open(file.path(), &Selection::default()).unwrap();
        let model = Model::new(image.layers.iter().map(|l| l.entries.as_slice())).unwrap();
        let mut t =
            Tester { app: App::new(&image, &model, false), width: 80, height: 24, hold: false, held: None };
        t.press(&[KeyCode::Enter, KeyCode::End]);
        t.shows(&["only the first 1.0 MB are shown"]);
        t.press(&[KeyCode::Esc, KeyCode::Down, KeyCode::Enter, KeyCode::End]);
        assert!(!t.screen().contains("only the first"));
        t.press(&[KeyCode::Esc, KeyCode::End]);
        t.shows(&["n49"]);
        assert!(!t.screen().contains("exact"));
    }

    #[test]
    fn long_messages_are_wrapped() {
        let wrapped = |text, width| wrap(text, width).iter().map(Line::to_string).collect::<Vec<_>>();
        assert_eq!(wrapped("ab cd\n\nabcdefg h", 4), ["ab", "cd", "", "abcd", "efg", "h"]);
        assert_eq!(wrapped("abcd ef", 4), ["abcd", "ef"]);
        assert_eq!(wrapped("äö", 0), ["ä", "ö"]);
    }

    #[test]
    fn a_tilde_means_the_home_directory() {
        let home = std::env::home_dir().unwrap();
        assert_eq!((directory("~"), directory("~/a")), (home.clone(), home.join("a")));
        assert_eq!((directory("~a"), directory("")), ("~a".into(), ".".into()));
        assert_eq!((tail("abcdef", 4), tail("äö", 2)), ("…def".into(), "äö".into()));
    }
}
