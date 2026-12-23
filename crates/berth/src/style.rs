//! Colors and the spinner. Output that no terminal reads stays plain text.

use std::io::{IsTerminal, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const RED: &str = "91";
const GREEN: &str = "92";
const YELLOW: &str = "93";
const CYAN: &str = "96";
const DIM: &str = "90";
const BOLD: &str = "1";
const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The bollard and the name from assets/wordmark.svg, two pixels per character.
const LOGO: [(&str, &str); 4] = [
    ("▄███▄", "  █                  █    █"),
    (" ███ ", "  █▀▀▀▄ ▄▀▀▀▄ █▄▀▀▄ ▀█▀▀  █▀▀▀▄"),
    ("▄███▄", "  █   █ █▀▀▀▀ █      █  ▄ █   █"),
    ("▀▀▀▀▀", "  ▀▀▀▀   ▀▀▀▀ ▀       ▀▀  ▀   ▀"),
];

/// println! with colors.
macro_rules! say {
    () => { ::std::println!() };
    ($($t:tt)*) => { ::std::println!("{}", $crate::style::text(&::std::format!($($t)*))) };
}

fn wanted() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && std::env::var("TERM").as_deref() != Ok("dumb")
        && ansi()
}

#[cfg(windows)]
fn ansi() -> bool {
    ratatui::crossterm::ansi_support::supports_ansi()
}

#[cfg(not(windows))]
fn ansi() -> bool {
    true
}

fn stdout() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::io::stdout().is_terminal() && wanted())
}

fn stderr() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::io::stderr().is_terminal() && wanted())
}

fn paint(code: &str, s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    format!("\x1b[{code}m{s}\x1b[0m")
}

fn state_color(cell: &str) -> Option<&'static str> {
    let word = cell.split([',', ' ']).next()?;
    Some(match word {
        "ok" | "running" | "newest" | "open" | "valid" | "automatic" | "on" | "live" => GREEN,
        "failed" | "exited" | "closed" | "restarting" => RED,
        "available" | "pending" | "starting" | "updating" | "stopping" | "checking" => YELLOW,
        "off" | "-" | "stopped" | "fixed" | "local" | "manual" | "unknown" | "not" => DIM,
        _ => return None,
    })
}

/// Commands in backticks and addresses.
fn inline(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    loop {
        let tick = rest.find('`').filter(|i| rest[i + 1..].contains('`'));
        let link = rest.find("http://").or_else(|| rest.find("https://"));
        let (at, end) = match (tick, link) {
            (Some(t), l) if l.is_none_or(|l| t < l) => {
                (t, t + 2 + rest[t + 1..].find('`').unwrap_or(0))
            }
            (_, Some(l)) => {
                let len = rest[l..].find([' ', ')', '`', ',']);
                (l, len.map_or(rest.len(), |n| l + n))
            }
            _ => return out + rest,
        };
        out.push_str(&rest[..at]);
        out.push_str(&paint(CYAN, &rest[at..end]));
        rest = &rest[end..];
    }
}

/// Splits after every run of two or more spaces, so the parts joined are the line again.
fn cells(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut spaces = 0;
    for (i, c) in line.char_indices() {
        if c == ' ' {
            spaces += 1;
            continue;
        }
        if spaces > 1 && i > start {
            out.push(&line[start..i]);
            start = i;
        }
        spaces = 0;
    }
    out.push(&line[start..]);
    out
}

fn is_head(line: &str) -> bool {
    let letters = line.chars().filter(|c| c.is_alphabetic());
    letters.clone().count() > 1 && letters.clone().all(char::is_uppercase) && !line.starts_with(' ')
}

fn color_line(line: &str) -> String {
    if is_head(line) {
        return paint(DIM, line);
    }
    if let Some(rest) = line.strip_prefix("  ! ") {
        return format!("  {} {}", paint(YELLOW, "!"), inline(rest));
    }
    for bar in ["  │ ", "  | "] {
        if let Some(rest) = line.strip_prefix(bar) {
            return paint(DIM, bar) + rest;
        }
    }
    if line.contains(" done in ") || line.ends_with(" is up") {
        return paint(GREEN, line);
    }
    let indented = line.starts_with("  ");
    let parts = cells(line);
    let many = parts.iter().filter(|p| !p.trim().is_empty()).count() > 1;
    if !many {
        return inline(line);
    }
    let mut first = true;
    let mut out = String::new();
    for part in parts {
        let cell = part.trim_end();
        let gap = &part[cell.len()..];
        if cell.is_empty() {
            out.push_str(part);
            continue;
        }
        if first {
            out.push_str(&paint(if indented { DIM } else { BOLD }, cell));
        } else if let Some(c) = state_color(cell) {
            out.push_str(&paint(c, cell));
        } else {
            out.push_str(&inline(cell));
        }
        out.push_str(gap);
        first = false;
    }
    out
}

fn color(s: &str) -> String {
    s.split('\n').map(color_line).collect::<Vec<_>>().join("\n")
}

pub fn text(s: &str) -> String {
    if stdout() { color(s) } else { s.to_owned() }
}

/// The overview of commands: names stand out, options and explanations step back.
pub fn help(s: &str) -> String {
    if !stdout() {
        return s.to_owned();
    }
    let mut lines = s.lines();
    let title = lines.next().unwrap_or_default();
    let version = title.strip_prefix("berth ").unwrap_or(title);
    let mut out = String::from("\n");
    for (i, (mark, name)) in LOGO.iter().enumerate() {
        out.push_str(&format!("  {}{name}", paint(RED, mark)));
        if i + 1 == LOGO.len() {
            out.push_str(&format!("  {}", paint(DIM, version)));
        }
        out.push('\n');
    }
    for line in lines {
        let shown = match line.strip_prefix("  ") {
            Some(rest) if !rest.starts_with(' ') => {
                let (usage, about) = match rest.find("  ") {
                    Some(i) => rest.split_at(i),
                    None => (rest, ""),
                };
                let (name, args) = usage.split_at(usage.find(' ').unwrap_or(usage.len()));
                format!("  {}{}{about}", paint(RED, name), paint(DIM, args))
            }
            Some(rest) => paint(DIM, &format!("  {rest}")),
            None => inline(line),
        };
        out.push_str(&shown);
        out.push('\n');
    }
    out
}

pub fn error(msg: &str) {
    if stderr() {
        eprintln!("{} {}", paint("1;91", "berth:"), inline(msg));
    } else {
        eprintln!("berth: {msg}");
    }
}

static BUSY: AtomicBool = AtomicBool::new(false);

/// A spinner on stderr that lives as long as this value. Drop it before printing.
pub struct Busy(Option<(Sender<()>, JoinHandle<()>)>);

/// `after`: quick things need no spinner.
pub fn busy(what: &str, after: Duration) -> Busy {
    if !stderr() || BUSY.swap(true, Ordering::SeqCst) {
        return Busy(None);
    }
    let (stop, stopped) = channel::<()>();
    let what = what.to_owned();
    let start = Instant::now();
    let thread = std::thread::spawn(move || {
        let mut wait = after;
        let mut drawn = false;
        for frame in FRAMES.iter().cycle() {
            if stopped.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                break;
            }
            wait = Duration::from_millis(80);
            let width = ratatui::crossterm::terminal::size().map_or(80, |(w, _)| usize::from(w));
            let short: String = what.chars().take(width.saturating_sub(14)).collect();
            let secs = start.elapsed().as_secs();
            let time = if secs > 0 {
                format!(" {secs}s")
            } else {
                String::new()
            };
            eprint!(
                "\r\x1b[2K  {} {short}{}",
                paint(RED, frame),
                paint(DIM, &time)
            );
            std::io::stderr().flush().ok();
            drawn = true;
        }
        if drawn {
            eprint!("\r\x1b[2K");
            std::io::stderr().flush().ok();
        }
    });
    Busy(Some((stop, thread)))
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.0.take() {
            stop.send(()).ok();
            thread.join().ok();
            BUSY.store(false, Ordering::SeqCst);
        }
    }
}

/// Without escape sequences and control characters, which could change the terminal.
pub fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_change_no_text() {
        for line in [
            "",
            "NAME                 STATUS      IMAGE                          URL",
            "web                  running     traefik/whoami                 http://web.localhost",
            "  pull       traefik/whoami                     ok",
            "  ! port 80 is closed, see `berth ports`",
            "  deploy done in 2.3s",
            "a `single tick, and http://x.test/a, then `berth ls` ä ö",
            "`berth dns replace a.b` or https://x.test",
            "\nshop is up",
            "  │ Step 1/4 : FROM  python",
        ] {
            assert_eq!(
                plain(&color(line).replace('\n', "¶")),
                line.replace('\n', "¶")
            );
        }
    }

    #[test]
    fn states_and_links_stand_out() {
        let line = color("web                  running     nginx     http://web.localhost");
        assert!(line.contains("\x1b[92mrunning\x1b[0m"), "{line:?}");
        assert!(
            line.contains("\x1b[96mhttp://web.localhost\x1b[0m"),
            "{line:?}"
        );
        assert!(color("  pull       nginx      failed").contains("\x1b[91mfailed"));
        assert!(color("run `berth up` now").contains("\x1b[96m`berth up`\x1b[0m now"));
    }

    #[test]
    fn plain_removes_escapes() {
        assert_eq!(plain("\x1b[31mred\x1b[0m\r a\tb"), "red a    b");
        assert_eq!(plain("\x1b]0;title\x07x\x1b]8;;u\x1b\\y"), "xy");
    }
}
