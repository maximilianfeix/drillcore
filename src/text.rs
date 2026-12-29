//! Formatting. Everything that comes from an image passes through here on its way to the terminal.

use std::borrow::Cow;

use anyhow::{Context, Result, ensure};

/// Escapes characters that could control the terminal or disguise a name.
pub fn printable(text: &str) -> Cow<'_, str> {
    escape(text, |c| c.escape_unicode().to_string())
}

/// Like `printable`, but the result is still the same JSON.
pub fn printable_json(json: &str) -> Cow<'_, str> {
    // All of these characters are below U+10000, so one escape per character is enough.
    escape(json, |c| if c == '\n' { "\n".into() } else { format!("\\u{:04x}", u32::from(c)) })
}

/// For file contents, where tabs belong to the text.
pub fn printable_line(line: &str) -> Cow<'_, str> {
    escape(line, |c| if c == '\t' { "\t".into() } else { c.escape_unicode().to_string() })
}

fn escape(text: &str, replace: impl Fn(char) -> String) -> Cow<'_, str> {
    if !text.contains(is_unsafe) {
        return text.into();
    }
    text.chars().map(|c| if is_unsafe(c) { replace(c) } else { c.into() }).collect::<String>().into()
}

fn is_unsafe(c: char) -> bool {
    // Invisible characters, line separators, and marks that change the direction of text, so that
    // `exe.txt` could be shown for `txt.exe`.
    c.is_control()
        || matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// A build instruction on one line.
pub fn command(command: &str, width: usize) -> String {
    let line = printable(&command.split_whitespace().collect::<Vec<_>>().join(" ")).into_owned();
    match line.char_indices().nth(width) {
        None => line,
        Some(_) => line.chars().take(width.saturating_sub(1)).chain(['…']).collect(),
    }
}

pub fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "kB", "MB", "GB"] {
        // 999.95 would be printed as 1000.0.
        if value < 999.95 {
            return if unit == "B" { format!("{bytes} B") } else { format!("{value:.1} {unit}") };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

/// Such as `1 file` or `2 files`.
pub fn count(number: usize, name: &str) -> String {
    format!("{number} {name}{}", if number == 1 { "" } else { "s" })
}

/// Reads sizes such as `500`, `20MB` or `1.5 GiB`.
pub fn parse_size(text: &str) -> Result<u64> {
    let split = text.find(|c: char| c != '.' && !c.is_ascii_digit()).unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let factor: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1000,
        "m" | "mb" => 1000 * 1000,
        "g" | "gb" => 1000 * 1000 * 1000,
        "t" | "tb" => 1000 * 1000 * 1000 * 1000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "tib" => 1 << 40,
        _ if number.is_empty() => anyhow::bail!("expected a number such as 20MB"),
        _ => anyhow::bail!("unknown unit, use B, kB, MB, GB, TB, KiB, MiB, GiB or TiB"),
    };
    let number: f64 = number.parse().context("expected a number such as 20MB")?;
    Ok((number * factor as f64) as u64)
}

/// Reads `95` or `95%`.
pub fn parse_percent(text: &str) -> Result<f64> {
    let number: f64 = text.trim_end_matches('%').trim().parse().context("expected a number such as 95")?;
    ensure!((0.0..=100.0).contains(&number), "expected a value from 0 to 100");
    ensure!(number == 0.0 || number >= 1.0, "expected a percentage such as 95, not a fraction");
    Ok(number)
}

pub fn mode(kind: drillcore::archive::Kind, mode: u32) -> String {
    use drillcore::archive::Kind;
    let kind = match kind {
        Kind::File => '-',
        Kind::Dir => 'd',
        Kind::Symlink => 'l',
        Kind::Hardlink => 'h',
        Kind::Other => '?',
    };
    let bits = (0..9).map(|i| if mode & (0o400 >> i) == 0 { '-' } else { ['r', 'w', 'x'][i % 3] });
    [kind].into_iter().chain(bits).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_control_the_terminal() {
        assert_eq!(printable("a\x1b[2Jb\n\u{9b}\u{202e}ä"), "a\\u{1b}[2Jb\\u{a}\\u{9b}\\u{202e}ä");
        assert!("\u{61c}\u{200b}\u{200f}\u{2028}\u{2029}\u{2060}\u{feff}".chars().all(is_unsafe));
        assert_eq!(printable_line("a\tb\r"), "a\tb\\u{d}");
        let json = printable_json("{\n\"a\u{9b}\u{202e}\": 1}").into_owned();
        assert_eq!(json, "{\n\"a\\u009b\\u202e\": 1}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&json).unwrap()["a\u{9b}\u{202e}"], 1);
    }

    #[test]
    fn long_commands_are_cut_between_characters() {
        assert_eq!(command("RUN  a\n\tb", 7), "RUN a b");
        assert_eq!(command("RUN äöü", 6), "RUN ä…");
    }

    #[test]
    fn sizes_are_rounded_to_the_right_unit() {
        let sizes = [0, 999, 1000, 999_949, 999_951, 4_646_500_000].map(size);
        assert_eq!(sizes, ["0 B", "999 B", "1.0 kB", "999.9 kB", "1.0 MB", "4.6 GB"]);
    }

    #[test]
    fn limits_are_parsed() {
        for (text, bytes) in
            [("500", 500), ("20MB", 20_000_000), ("1.5 KiB", 1536), ("0", 0), ("1TB", 10u64.pow(12))]
        {
            assert_eq!(parse_size(text).unwrap(), bytes);
        }
        for bad in ["", "MB", "-1", "5 parsecs", "1.2.3"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_percent("95%").unwrap(), 95.0);
        assert!(["101", "NaN", "0.99", "-1"].iter().all(|bad| parse_percent(bad).is_err()));
    }

    #[test]
    fn modes_look_like_ls() {
        use drillcore::archive::Kind;
        assert_eq!(mode(Kind::Dir, 0o4750), "drwxr-x---");
    }
}
