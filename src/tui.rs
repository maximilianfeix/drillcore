//! The interactive interface.

use std::{
    io::{self, Read},
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use drillcore::{
    archive::{Image, Kind},
    model::{Change, Model, Version, Why},
};
use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};

use crate::{
    browser::{Browser, Row, View},
    extract,
    text::{command, mode, printable, printable_line, size},
};

/// Larger files are cut. Nobody reads more than this in a terminal.
const MAX_PREVIEW: u64 = 1 << 20;

const HELP: &str = "\
Tab          switch between layers and files
Up/Down j/k  move, also PgUp, PgDn, Home, End
Right Enter  open a directory or read a file
Left         close a directory or go up
1            image up to the selected layer
2            changes of the selected layer:
             + added  ~ modified  - deleted
3            buried files: they ship with the
             image, but no container sees them
s            sort by size or name
/            filter by name, Esc clears it
x            extract the selected file or directory
q            quit";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Layers,
    Files,
}

enum Mode {
    Normal,
    Help,
    Filter,
    /// The directory to extract to
    Extract(String),
    Reader {
        title: String,
        lines: Vec<String>,
        top: usize,
        left: usize,
    },
}

/// Work that takes too long for the thread that draws.
enum Job<'m> {
    Read { title: String, version: &'m Version },
    Extract { selected: Vec<(usize, &'m Version)>, base: usize, dest: PathBuf },
}

enum Done {
    Read { title: String, lines: Vec<String> },
    Message(String),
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
    message: String,
    working: bool,
    colors: bool,
    /// Height of the list or text that has the focus, known after drawing
    page: usize,
}

pub fn run(image: &Image, model: &Model) -> Result<()> {
    let colors = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut app = App::new(image, model, colors);
    thread::scope(|scope| {
        let mut pending: Option<Receiver<Done>> = None;
        Ok(ratatui::run(|terminal| -> io::Result<()> {
            loop {
                terminal.draw(|frame| app.draw(frame))?;
                if let Some(result) = &pending {
                    match result.try_recv() {
                        Ok(done) => {
                            app.finish(done);
                            pending = None;
                            continue;
                        }
                        Err(TryRecvError::Disconnected) => {
                            app.finish(Done::Message("the operation failed unexpectedly".into()));
                            pending = None;
                            continue;
                        }
                        Err(TryRecvError::Empty) if !event::poll(Duration::from_millis(50))? => continue,
                        Err(TryRecvError::Empty) => {}
                    }
                }
                // Windows also reports when a key is released.
                let Event::Key(key) = event::read()? else { continue };
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match app.key(key) {
                    Action::None => {}
                    Action::Quit => return Ok(()),
                    Action::Start(job) => {
                        let (sender, receiver) = mpsc::channel();
                        scope.spawn(move || sender.send(job.run(image, model)));
                        pending = Some(receiver);
                    }
                }
            }
        })?)
    })
}

impl Job<'_> {
    fn run(self, image: &Image, model: &Model) -> Done {
        match self {
            Self::Read { title, version } => match preview(image, model, version) {
                Ok(lines) => Done::Read { title, lines },
                Err(e) => Done::Message(format!("{e:#}")),
            },
            Self::Extract { selected, base, dest } => {
                Done::Message(match extract::extract(image, model, &selected, base, &dest, false) {
                    Err(e) => format!("{e:#}"),
                    Ok(outcome) => {
                        let mut text = format!("{} files written to {}", outcome.files, dest.display());
                        if outcome.skipped > 0 {
                            text += &format!(", {} links or special files skipped", outcome.skipped);
                        }
                        if let Some((path, error)) = outcome.failed.first() {
                            text += &format!(", {} failed, first /{path}: {error:#}", outcome.failed.len());
                        }
                        text
                    }
                })
            }
        }
    }
}

fn preview(image: &Image, model: &Model, version: &Version) -> Result<Vec<String>> {
    let entry = model.entry(version);
    if let (Kind::Symlink, Some(target)) = (entry.kind, &entry.link) {
        return Ok(vec![format!("symbolic link to {}", printable(target))]);
    }
    let (layer, index) = model.content(version).context("this has no content")?;
    let mut data = Vec::new();
    image.read_entries(layer, &[index].into(), |_, content| {
        content.take(MAX_PREVIEW).read_to_end(&mut data)?;
        Ok(())
    })?;
    let mut lines: Vec<String> = if data.contains(&0) {
        data.chunks(16).enumerate().map(|(i, bytes)| hex_line(i * 16, bytes)).collect()
    } else {
        let text = String::from_utf8_lossy(&data);
        text.lines().map(|line| printable_line(line).replace('\t', "    ")).collect()
    };
    if data.len() as u64 == MAX_PREVIEW {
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
            working: false,
            colors,
            page: 1,
        }
    }

    fn finish(&mut self, done: Done) {
        self.working = false;
        self.message.clear();
        match done {
            Done::Read { title, lines } => self.mode = Mode::Reader { title, lines, top: 0, left: 0 },
            Done::Message(text) => self.message = printable(&text).into_owned(),
        }
    }

    fn start(&mut self, message: &str, job: Job<'m>) -> Action<'m> {
        if self.working {
            return Action::None;
        }
        self.working = true;
        self.message = message.into();
        Action::Start(job)
    }

    fn key(&mut self, key: KeyEvent) -> Action<'m> {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return if key.code == KeyCode::Char('c') { Action::Quit } else { Action::None };
        }
        if !self.working {
            self.message.clear();
        }
        let page = self.page.max(1);
        match &mut self.mode {
            Mode::Normal => return self.normal_key(key.code),
            Mode::Help => self.mode = Mode::Normal,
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
                    let dest = PathBuf::from(if dest.is_empty() { "." } else { dest.as_str() });
                    self.mode = Mode::Normal;
                    if let Some(base) = self.browser.selected() {
                        let selected = self.browser.collect(base);
                        return self.start("Extracting…", Job::Extract { selected, base, dest });
                    }
                }
                _ => {}
            },
            Mode::Reader { lines, top, left, .. } => {
                let last = lines.len().saturating_sub(page);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Normal,
                    KeyCode::Left | KeyCode::Char('h') => *left = left.saturating_sub(8),
                    KeyCode::Right | KeyCode::Char('l') => *left += 8,
                    code => *top = moved(*top, last, page, code).unwrap_or(*top),
                }
            }
        }
        Action::None
    }

    fn normal_key(&mut self, code: KeyCode) -> Action<'m> {
        let browser = &mut self.browser;
        match code {
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('/') => {
                self.focus = Focus::Files;
                self.mode = Mode::Filter;
            }
            KeyCode::Esc => browser.set_filter(""),
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = if self.focus == Focus::Files { Focus::Layers } else { Focus::Files };
            }
            KeyCode::Char('1') => browser.set_view(View::Image),
            KeyCode::Char('2') => browser.set_view(View::Changes),
            KeyCode::Char('3') => browser.set_view(View::Buried),
            KeyCode::Char('s') => browser.toggle_sort(),
            KeyCode::Char('x') if browser.selected().is_some() => self.mode = Mode::Extract(".".into()),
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
                if browser.is_dir(node) {
                    if code == KeyCode::Enter && browser.is_open(node) {
                        browser.collapse();
                    } else {
                        browser.expand();
                    }
                } else if let Some(version) = browser.version(node) {
                    let title = format!("/{} from layer {}", browser.model.path(node), version.layer + 1);
                    return self.start("Reading…", Job::Read { title, version });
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
        if let Mode::Reader { .. } = self.mode {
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
        if let Mode::Help = self.mode {
            self.draw_help(frame, body);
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
        let layer = browser.layer() + 1;
        let tab = |view, text: String| {
            let active = browser.view() == view;
            let style = if active { Style::new().bold().underlined() } else { Style::new() };
            [Span::styled(text, style), Span::raw("  ")]
        };
        let title = [
            tab(View::Image, format!("1 Image up to layer {layer}")),
            tab(View::Changes, format!("2 Changes in layer {layer}")),
            tab(View::Buried, "3 Buried".into()),
        ]
        .concat();
        let block = self.panel(title, focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [list, details] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(inner);
        if focused {
            self.page = list.height.into();
        }
        if browser.rows.is_empty() {
            let text = match browser.view() {
                _ if !browser.filter().is_empty() => "No name matches the filter.",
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
            n => format!(", {} older copies", n - 1),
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
        let Mode::Reader { title, lines, top, left } = &self.mode else { return };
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
            Mode::Extract(dest) => {
                Line::raw(format!("Extract to directory: {}█  Enter start  Esc cancel", printable(dest)))
            }
            _ if !self.message.is_empty() => Line::styled(self.message.clone(), self.color(Color::Yellow)),
            Mode::Reader { .. } => Line::raw("Arrows PgUp PgDn scroll  Esc back"),
            _ if !self.browser.filter().is_empty() => {
                Line::raw(format!("Filter: {}  Esc clear  ? help", printable(self.browser.filter())))
            }
            _ => Line::raw(format!(
                "Tab panel  Enter open  1-3 view  / filter  s {sort}  x extract  ? help  q quit"
            )),
        };
        frame.render_widget(line, area);
    }

    fn draw_help(&self, frame: &mut Frame, area: Rect) {
        let height = HELP.lines().count() as u16 + 2;
        let popup = area.centered(Constraint::Length(56), Constraint::Length(height));
        frame.render_widget(Clear, popup);
        frame.render_widget(Paragraph::new(HELP).block(self.panel(vec![Span::raw("Help ")], true)), popup);
    }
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
        let model = Model::new(image.layers.iter().map(|l| l.entries.as_slice()));
        let mut tester = Tester { app: App::new(&image, &model, false), width: 80, height: 24 };
        tester.screen();
        test(&mut tester);
    }

    struct Tester<'m> {
        app: App<'m>,
        width: u16,
        height: u16,
    }

    impl Tester<'_> {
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
                        let done = job.run(self.app.browser.image, self.app.browser.model);
                        self.app.finish(done);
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
            t.press(&[KeyCode::Enter, KeyCode::Down, KeyCode::Enter]);
            t.shows(&["/etc/motd from layer 1", "hello", "\\u{1b}[2Jworld"]);
            t.press(&[KeyCode::Esc, KeyCode::Esc]);
            t.type_text("1/tool");
            t.press(&[KeyCode::Enter, KeyCode::End, KeyCode::Enter]);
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
            t.shows(&["No name matches the filter."]);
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
            assert!(t.app.message.starts_with("1 files written"), "{}", t.app.message);
            assert!(t.app.message.ends_with("1 links or special files skipped"), "{}", t.app.message);
            assert_eq!(std::fs::read(dest.path().join("app/bin/tool")).unwrap(), [0, 1, 2]);
            t.type_text("?");
            t.shows(&["buried files"]);
        });
    }
}
