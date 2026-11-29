//! The theme, and the one small config file that can change it: `$XDG_CONFIG_HOME/feet/config`, lines of
//! `key = value` and `#` comments. It is meant to go away again, so it is kept as small as it can be.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::store::{MAX_BYTES, MAX_ROWS};

/// The most a config may raise the history limits to.
pub const MOST_ROWS: usize = 1_000_000;
pub const MOST_BYTES: u64 = 1 << 30;
const LEAST_ROWS: usize = 100;
const LEAST_BYTES: u64 = 1 << 20;
const MAX_FILE: u64 = 64 << 10;

/// Colours are `0x00RRGGBB`.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub background: u32,
    pub foreground: u32,
    /// The cursor and prompts.
    pub accent: u32,
    pub dim: u32,
    pub border: u32,
    pub border_focused: u32,
    pub selection_fg: u32,
    pub selection_bg: u32,
    pub error: u32,
    /// The 16 terminal colours.
    pub palette: [u32; 16],
    /// A BDF file.
    pub font: PathBuf,
    /// In place of `$SHELL`.
    pub shell: Option<OsString>,
    pub history_rows: usize,
    pub history_bytes: u64,
    /// The key that comes before a multiplexer command inside a terminal, as the byte the terminal sends.
    pub prefix: u8,
}

impl Default for Config {
    fn default() -> Config {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        Config {
            background: 0x000000,
            foreground: 0x00ff88,
            accent: 0x00ff88,
            dim: 0x00a35a,
            border: 0x00552d,
            border_focused: 0x00ff88,
            selection_fg: 0x000000,
            selection_bg: 0x00ff88,
            error: 0xff3355,
            palette: [
                0x1a1a1a, 0xcc0000, 0x23fd00, 0xe6c445, 0x3584e4, 0xa347ba, 0x33c7de, 0xd0d0d0, //
                0x5e5c64, 0xf66151, 0x5afe40, 0xf9f06b, 0x62a0ea, 0xc061cb, 0x5bc8fb, 0xffffff,
            ],
            font: home.join(".local/share/fonts/Fixed6x13.bdf"),
            shell: None,
            history_rows: MAX_ROWS,
            history_bytes: MAX_BYTES,
            prefix: 0x02,
        }
    }
}

pub fn path() -> Option<PathBuf> {
    let absolute = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let dir = absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|home| home.join(".config")));
    Some(dir?.join("feet/config"))
}

/// The theme with the config file applied, and a line about each thing in the file that could not be used.
pub fn load() -> (Config, Vec<String>) {
    use std::io::Read;
    let mut config = Config::default();
    let Some(path) = path() else { return (config, Vec::new()) };
    let mut text = Vec::new();
    let read = std::fs::File::open(&path).and_then(|f| f.take(MAX_FILE).read_to_end(&mut text));
    let complaints = match read {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => vec![format!("{}: {e}", path.display())],
        Ok(_) => config.apply(&String::from_utf8_lossy(&text)),
    };
    (config, complaints)
}

fn color(value: &str) -> Option<u32> {
    let hex = value.strip_prefix('#').unwrap_or(value);
    let all_hex = hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    all_hex.then(|| u32::from_str_radix(hex, 16).ok())?
}

/// `C-a` to `C-z`, `C-Space`, `C-\`, `C-]`, `C-^` or `C-_`. Tab, Enter and Escape cannot be told from keys of
/// their own, so they are not taken.
fn control_key(value: &str) -> Option<u8> {
    let key = value.strip_prefix("C-")?;
    if key == "Space" {
        return Some(0);
    }
    let &[key] = key.as_bytes() else { return None };
    match key.to_ascii_lowercase() {
        b'i' | b'm' => None,
        key @ b'a'..=b'z' => Some(key - b'a' + 1),
        key @ (b'\\' | b']' | b'^' | b'_') => Some(key & 0x1f),
        _ => None,
    }
}

fn within<T: std::str::FromStr + PartialOrd>(value: &str, least: T, most: T) -> Option<T> {
    value.parse().ok().filter(|n| *n >= least && *n <= most)
}

impl Config {
    /// Applies the lines of a config file. A bad line is skipped and reported with its number.
    pub fn apply(&mut self, text: &str) -> Vec<String> {
        let mut complaints = Vec::new();
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let done = match line.split_once('=') {
                Some((key, value)) => self.set(key.trim(), value.trim()),
                None => Err("no '=' in it"),
            };
            if let Err(why) = done {
                let shown = line.replace(char::is_control, "?");
                complaints.push(format!("config line {} skipped, {why}: {shown}", number + 1));
            }
        }
        complaints
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), &'static str> {
        let slot = match key {
            "background" => &mut self.background,
            "foreground" => &mut self.foreground,
            "accent" => &mut self.accent,
            "dim" => &mut self.dim,
            "border" => &mut self.border,
            "border_focused" => &mut self.border_focused,
            "selection_fg" => &mut self.selection_fg,
            "selection_bg" => &mut self.selection_bg,
            "error" => &mut self.error,
            "font" if !value.is_empty() => {
                self.font = match (value.strip_prefix("~/"), std::env::var_os("HOME")) {
                    (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
                    _ => PathBuf::from(value),
                };
                return Ok(());
            }
            "shell" if !value.is_empty() => {
                self.shell = Some(value.into());
                return Ok(());
            }
            "history_rows" => {
                self.history_rows =
                    within(value, LEAST_ROWS, MOST_ROWS).ok_or("not a number from 100 to 1000000")?;
                return Ok(());
            }
            "history_bytes" => {
                self.history_bytes =
                    within(value, LEAST_BYTES, MOST_BYTES).ok_or("not a number from 1048576 to 1073741824")?;
                return Ok(());
            }
            "prefix" => {
                self.prefix = control_key(value).ok_or("not a key like C-b")?;
                return Ok(());
            }
            _ => match key.strip_prefix("color").and_then(|n| n.parse::<usize>().ok()) {
                Some(n) if n < 16 => &mut self.palette[n],
                _ => return Err("unknown key or no value"),
            },
        };
        *slot = color(value).ok_or("not a colour like #00ff88")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_sets_its_value_and_bad_lines_are_numbered() {
        let mut config = Config::default();
        let text = "# comment\n\nbackground = #010203\nforeground=040506\naccent = #070809\ndim = #0a0b0c\n\
                    border = #0d0e0f\nborder_focused = #101112\nselection_fg = #131415\nselection_bg = #161718\n\
                    error = #191a1b\ncolor0 = #1c1d1e\ncolor15 = #1f2021\nfont = /f.bdf\nshell = /bin/zsh\n\
                    history_rows = 200\nhistory_bytes = 2000000\nprefix = C-a\n";
        assert_eq!(config.apply(text), Vec::<String>::new());
        let colors = [
            config.background,
            config.foreground,
            config.accent,
            config.dim,
            config.border,
            config.border_focused,
            config.selection_fg,
            config.selection_bg,
            config.error,
            config.palette[0],
            config.palette[15],
        ];
        assert_eq!(colors[..4], [0x010203, 0x040506, 0x070809, 0x0a0b0c]);
        assert_eq!(colors[4..8], [0x0d0e0f, 0x101112, 0x131415, 0x161718]);
        assert_eq!(colors[8..], [0x191a1b, 0x1c1d1e, 0x1f2021]);
        assert_eq!(config.font, PathBuf::from("/f.bdf"));
        assert_eq!(config.shell, Some("/bin/zsh".into()));
        assert_eq!((config.history_rows, config.history_bytes, config.prefix), (200, 2_000_000, 1));

        let before = config.clone();
        let bad = "color16 = #000000\ncolor1 = red\nfont =\nhistory_rows = 5\nprefix = C-m\nwhat\nx = 1\n\
                   error = #+12345\nbackground = #1234567\n";
        let complaints = config.apply(bad);
        assert_eq!(complaints.len(), 9, "{complaints:?}");
        assert!(complaints[5].starts_with("config line 6 skipped"), "{}", complaints[5]);
        assert_eq!(config, before);
    }

    #[test]
    fn prefix_keys() {
        for (value, byte) in [("C-b", 2), ("C-A", 1), ("C-Space", 0), ("C-\\", 28), ("C-]", 29)] {
            assert_eq!(control_key(value), Some(byte), "{value}");
        }
        for value in ["b", "C-", "C-[", "C-i", "C-1", "C-ab", "M-a"] {
            assert_eq!(control_key(value), None, "{value}");
        }
    }
}
