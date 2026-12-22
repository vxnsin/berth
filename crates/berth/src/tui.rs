//! `berth tui`: apps, their logs and what one does with them, in the terminal.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::client::{CallError, Client};
use crate::style::plain;
use crate::{AppView, Fail, Health, Job, Out, Release, account};

const EVERY: Duration = Duration::from_millis(1500);
const LINES: usize = 500;
const TABS: [&str; 4] = ["logs", "releases", "job", "info"];

const RED: Color = Color::LightRed;
const DIM: Color = Color::DarkGray;

#[derive(Deserialize, Default, Clone)]
struct Image {
    app: String,
    state: String,
    detail: Option<String>,
    auto: bool,
}

#[derive(Deserialize, Default)]
struct Images {
    apps: Vec<Image>,
}

/// What the background thread found out.
enum News {
    Apps(Vec<AppView>),
    Health(Health),
    Images(Vec<Image>),
    Jobs(Vec<Job>),
    Logs(String, Vec<String>),
    Releases(String, Vec<Release>),
    Trouble(String),
    Done(String),
    Failed(String),
}

enum Ask {
    Show(Option<String>),
    Do(Action, String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    Start,
    Stop,
    Restart,
    Update,
    Rollback,
    Auto(bool),
    Check,
}

impl Action {
    /// Asked before doing it, because the app is away or changes.
    fn question(self, app: &str) -> Option<String> {
        Some(match self {
            Action::Stop => format!("stop {app}?"),
            Action::Restart => format!("restart {app}?"),
            Action::Update => format!("install the newest image of {app}?"),
            Action::Rollback => format!("take {app} back to the version before?"),
            Action::Start | Action::Auto(_) | Action::Check => return None,
        })
    }

    fn run(self, client: &Client, app: &str) -> Result<String, CallError> {
        let post = |what: &str| {
            client
                .post::<Value>(&format!("/api/apps/{app}/{what}"), Some(&json!({})))
                .map(|_| format!("{what} of {app} is on its way"))
        };
        match self {
            Action::Start => post("start"),
            Action::Stop => post("stop"),
            Action::Restart => post("restart"),
            Action::Update => post("update"),
            Action::Rollback => post("rollback"),
            Action::Auto(on) => client
                .put_empty(
                    &format!("/api/apps/{app}/auto-update"),
                    &json!({ "on": on }),
                )
                .map(|()| {
                    format!(
                        "automatic updates of {app} are {}",
                        if on { "on" } else { "off" }
                    )
                }),
            Action::Check => client
                .post::<Value>("/api/images/check", None)
                .map(|_| "asked the registries for newer images".into()),
        }
    }
}

enum Mode {
    Normal,
    Filter,
    Confirm(Action, String),
    Help,
}

struct Ui {
    base: String,
    apps: Vec<AppView>,
    loaded: bool,
    health: Option<Health>,
    images: BTreeMap<String, Image>,
    jobs: Vec<Job>,
    logs: Vec<String>,
    releases: Vec<Release>,
    /// By name, so a changing list does not move the selection to another app.
    selected: Option<String>,
    filter: String,
    tab: usize,
    /// Lines above the end; 0 follows new ones.
    up: u16,
    mode: Mode,
    note: Option<(String, bool, Instant)>,
    trouble: Option<String>,
    quit: bool,
}

impl Ui {
    fn new(base: &str) -> Ui {
        Ui {
            base: base.to_owned(),
            apps: Vec::new(),
            loaded: false,
            health: None,
            images: BTreeMap::new(),
            jobs: Vec::new(),
            logs: Vec::new(),
            releases: Vec::new(),
            selected: None,
            filter: String::new(),
            tab: 0,
            up: 0,
            mode: Mode::Normal,
            note: None,
            trouble: None,
            quit: false,
        }
    }

    fn shown(&self) -> Vec<&AppView> {
        let hit = |a: &&AppView| a.name.contains(&self.filter);
        self.apps.iter().filter(hit).collect()
    }

    fn app(&self) -> Option<&AppView> {
        let name = self.selected.as_ref()?;
        self.apps.iter().find(|a| &a.name == name)
    }

    fn index(&self) -> Option<usize> {
        let name = self.selected.as_ref()?;
        self.shown().iter().position(|a| &a.name == name)
    }

    /// Keeps a visible app selected. True: it is another one now.
    fn settle(&mut self, at: usize) -> bool {
        if self.index() == Some(at) {
            return false;
        }
        let shown = self.shown();
        let name = shown.get(at.min(shown.len().saturating_sub(1)));
        let name = name.map(|a| a.name.clone());
        if name == self.selected {
            return false;
        }
        self.selected = name;
        self.logs.clear();
        self.releases.clear();
        self.up = 0;
        true
    }

    fn news(&mut self, n: News) -> bool {
        match n {
            News::Apps(apps) => {
                self.trouble = None;
                self.loaded = true;
                self.apps = apps;
                return self.settle(self.index().unwrap_or(0));
            }
            News::Health(h) => self.health = Some(h),
            News::Images(list) => {
                self.images = list.into_iter().map(|i| (i.app.clone(), i)).collect();
            }
            News::Jobs(jobs) => self.jobs = jobs,
            News::Logs(app, lines) if Some(&app) == self.selected.as_ref() => self.logs = lines,
            News::Releases(app, list) if Some(&app) == self.selected.as_ref() => {
                self.releases = list;
            }
            News::Logs(..) | News::Releases(..) => {}
            News::Trouble(e) => self.trouble = Some(e),
            News::Done(m) => self.note = Some((m, true, Instant::now())),
            News::Failed(m) => self.note = Some((m, false, Instant::now())),
        }
        false
    }

    fn act(&mut self, action: Action) -> Option<Ask> {
        let app = self.app()?.name.clone();
        if action.question(&app).is_some() {
            self.mode = Mode::Confirm(action, app);
            return None;
        }
        Some(Ask::Do(action, app))
    }

    fn key(&mut self, k: KeyEvent) -> Option<Ask> {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Help => return None,
            Mode::Confirm(action, app) => {
                let yes = matches!(k.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter);
                return yes.then_some(Ask::Do(action, app));
            }
            Mode::Filter => {
                match k.code {
                    KeyCode::Esc => self.filter.clear(),
                    KeyCode::Enter => return None,
                    KeyCode::Backspace => {
                        self.filter.pop();
                    }
                    KeyCode::Char(c) => self.filter.extend(c.to_lowercase()),
                    _ => {}
                }
                if k.code != KeyCode::Esc {
                    self.mode = Mode::Filter;
                }
                let moved = self.settle(self.index().unwrap_or(0));
                return moved.then(|| Ask::Show(self.selected.clone()));
            }
            Mode::Normal => {}
        }
        let at = self.index().unwrap_or(0);
        let to = match k.code {
            KeyCode::Down | KeyCode::Char('j') => at + 1,
            KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
            KeyCode::Char('g') => 0,
            KeyCode::Char('G') => usize::MAX,
            _ => at,
        };
        if to != at {
            let last = self.shown().len().saturating_sub(1);
            let moved = self.settle(to.min(last));
            return moved.then(|| Ask::Show(self.selected.clone()));
        }
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc if !self.filter.is_empty() => self.filter.clear(),
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('/') => self.mode = Mode::Filter,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                self.tab = (self.tab + 1) % TABS.len();
                self.up = 0;
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                self.tab = (self.tab + TABS.len() - 1) % TABS.len();
                self.up = 0;
            }
            KeyCode::Char(c @ '1'..='4') => {
                self.tab = c as usize - '1' as usize;
                self.up = 0;
            }
            KeyCode::PageUp => self.up = self.up.saturating_add(10),
            KeyCode::PageDown => self.up = self.up.saturating_sub(10),
            KeyCode::End => self.up = 0,
            KeyCode::Char('s') => {
                let stopped = self.app()?.desired == "stopped";
                return self.act(if stopped { Action::Start } else { Action::Stop });
            }
            KeyCode::Char('r') => return self.act(Action::Restart),
            KeyCode::Char('u') => return self.act(Action::Update),
            KeyCode::Char('b') => return self.act(Action::Rollback),
            KeyCode::Char('c') => return self.act(Action::Check),
            KeyCode::Char('a') => {
                let on = self.images.get(self.selected.as_ref()?)?.auto;
                return self.act(Action::Auto(!on));
            }
            KeyCode::Char('o') => {
                let app = self.app()?;
                let url = app.addresses().first().map(|u| (*u).to_owned());
                let (text, ok) = match url {
                    Some(url) if open(&url) => (format!("opened {url}"), true),
                    Some(url) => (format!("cannot open {url} here"), false),
                    None => (format!("{} has no address", app.name), false),
                };
                self.note = Some((text, ok, Instant::now()));
            }
            _ => {}
        }
        None
    }

    fn draw(&self, f: &mut Frame) {
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(f.area());
        self.draw_head(f, head);
        let left = self.apps.iter().map(|a| a.name.chars().count()).max();
        let left = left.unwrap_or(0).clamp(14, 34) as u16 + 16;
        let [list, detail] = Layout::horizontal([
            Constraint::Length(left.min(body.width / 2)),
            Constraint::Min(10),
        ])
        .areas(body);
        self.draw_apps(f, list);
        self.draw_detail(f, detail);
        self.draw_foot(f, foot);
        if matches!(self.mode, Mode::Help) {
            draw_help(f);
        }
    }

    fn draw_head(&self, f: &mut Frame, area: Rect) {
        let mut line = vec![
            Span::styled(
                " ▓▒░ berth ",
                Style::new().fg(RED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(self.base.clone(), Style::new().fg(DIM)),
        ];
        if let Some(h) = &self.health {
            line.push(Span::raw(format!("  {}", h.version)));
            let docker = h.runtime.version.as_deref().unwrap_or("not reachable");
            let color = if h.runtime.ok { Color::LightGreen } else { RED };
            line.push(Span::styled(
                format!("  {} {docker}", h.runtime.driver),
                Style::new().fg(color),
            ));
        }
        if self.loaded {
            let running = self.apps.iter().filter(|a| a.status == "running").count();
            line.push(Span::raw(format!(
                "  {running}/{} running",
                self.apps.len()
            )));
        }
        f.render_widget(Line::from(line), area);
    }

    fn draw_apps(&self, f: &mut Frame, area: Rect) {
        let title = match (&self.mode, self.filter.is_empty()) {
            (Mode::Filter, _) => format!(" /{}▏", self.filter),
            (_, false) => format!(" /{} ", self.filter),
            _ => " apps ".into(),
        };
        let block = frame(title);
        let shown = self.shown();
        if shown.is_empty() {
            let text = match (self.loaded, self.apps.is_empty()) {
                (false, _) => "loading…",
                (_, true) => "no apps yet",
                _ => "nothing matches",
            };
            let text = Paragraph::new(text)
                .style(Style::new().fg(DIM))
                .block(block);
            f.render_widget(text, area);
            return;
        }
        let wide = usize::from(area.width).saturating_sub(18);
        let items = shown.iter().map(|a| {
            let new = self
                .images
                .get(&a.name)
                .is_some_and(|i| i.state == "available");
            let name: String = a.name.chars().take(wide).collect();
            ListItem::new(Line::from(vec![
                Span::styled("● ", Style::new().fg(color_of(&a.status))),
                Span::raw(format!("{name:<wide$}")),
                Span::styled(
                    if new { "↑ " } else { "  " },
                    Style::new().fg(Color::LightYellow),
                ),
                Span::styled(a.status.clone(), Style::new().fg(color_of(&a.status))),
            ]))
        });
        let list = List::new(items).block(block).highlight_style(
            Style::new()
                .bg(Color::Indexed(236))
                .add_modifier(Modifier::BOLD),
        );
        let mut state = ListState::default().with_selected(self.index());
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_detail(&self, f: &mut Frame, area: Rect) {
        let mut tabs = vec![Span::raw(" ")];
        for (i, t) in TABS.iter().enumerate() {
            let style = if i == self.tab {
                Style::new()
                    .fg(RED)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::new().fg(DIM)
            };
            tabs.push(Span::styled(*t, style));
            tabs.push(Span::raw(" "));
        }
        let block = frame(Line::from(tabs));
        let Some(app) = self.app() else {
            f.render_widget(block, area);
            return;
        };
        let lines = match self.tab {
            0 => self.logs.iter().map(|l| Line::raw(l.clone())).collect(),
            1 => self.release_lines(),
            2 => self.job_lines(app),
            _ => self.info_lines(app),
        };
        let inner = block.inner(area);
        // Logs and jobs end with what is new, the others start at the top.
        let follows = self.tab == 0 || self.tab == 2;
        let text = Paragraph::new(lines).wrap(Wrap { trim: false });
        let over = text
            .line_count(inner.width)
            .saturating_sub(usize::from(inner.height));
        let over = u16::try_from(over).unwrap_or(u16::MAX);
        let top = if follows {
            over.saturating_sub(self.up)
        } else {
            self.up.min(over)
        };
        f.render_widget(text.scroll((top, 0)).block(block), area);
    }

    fn release_lines(&self) -> Vec<Line<'static>> {
        if self.releases.is_empty() {
            return vec![dim("no deploy has succeeded yet")];
        }
        let line = |r: &Release| {
            let color = if r.live {
                Color::LightGreen
            } else {
                Color::Reset
            };
            Line::from(vec![
                Span::styled(format!("{:<4}", r.n), Style::new().fg(color)),
                Span::raw(format!("{:<32} ", plain(&r.image))),
                Span::styled(
                    format!("{:<10} {}", account::ago(r.live_at), r.changes.join(", ")),
                    Style::new().fg(DIM),
                ),
            ])
        };
        self.releases.iter().map(line).collect()
    }

    fn job_lines(&self, app: &AppView) -> Vec<Line<'static>> {
        let Some(job) = self
            .jobs
            .iter()
            .filter(|j| j.app == app.name)
            .max_by_key(|j| j.id)
        else {
            return vec![dim("no jobs since berthd started")];
        };
        let mut out = vec![Line::from(vec![
            Span::raw(format!("{} ", job.action)),
            Span::styled(job.state.clone(), Style::new().fg(color_of(&job.state))),
        ])];
        out.extend(job.output.iter().map(|l| dim(&format!("│ {}", plain(l)))));
        out.extend(job.steps.iter().map(|s| {
            Line::from(vec![
                Span::styled(format!("  {:<10} ", s.name), Style::new().fg(DIM)),
                Span::raw(format!("{:<34} ", plain(&s.detail))),
                Span::styled(s.state.clone(), Style::new().fg(color_of(&s.state))),
            ])
        }));
        for l in job.error.iter().flat_map(|e| e.lines()) {
            out.push(Line::styled(plain(l), Style::new().fg(RED)));
        }
        out
    }

    fn info_lines(&self, app: &AppView) -> Vec<Line<'static>> {
        let fact = |k: &str, v: String| {
            Line::from(vec![
                Span::styled(format!("{k:<10} "), Style::new().fg(DIM)),
                Span::raw(plain(&v)),
            ])
        };
        let mut out = vec![fact("status", app.status.clone())];
        out.extend(app.project.iter().map(|p| fact("project", p.clone())));
        out.push(fact("image", app.image.clone()));
        if let Some(i) = self.images.get(&app.name) {
            let text = match i.state.as_str() {
                "current" => "newest image",
                "available" => "new image available, u installs it",
                "fixed" => "fixed image",
                _ => "not checked, c asks the registries",
            };
            out.push(fact(
                "update",
                i.detail.clone().unwrap_or_else(|| text.into()),
            ));
            let auto = if i.auto { "on" } else { "off" };
            out.push(fact("automatic", auto.into()));
        }
        for (i, u) in app.addresses().iter().enumerate() {
            out.push(fact(if i == 0 { "address" } else { "" }, (*u).to_owned()));
        }
        out
    }

    fn draw_foot(&self, f: &mut Frame, area: Rect) {
        let fresh = self
            .note
            .as_ref()
            .filter(|n| n.2.elapsed() < Duration::from_secs(6));
        let line = if let Mode::Confirm(action, app) = &self.mode {
            Line::from(vec![
                Span::styled(
                    format!(" {} ", action.question(app).unwrap_or_default()),
                    Style::new()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("y yes, any other key no"),
            ])
        } else if let Some(e) = &self.trouble {
            Line::styled(
                format!(" {}", plain(&e.replace('\n', " "))),
                Style::new().fg(RED),
            )
        } else if let Some((text, ok, _)) = fresh {
            let color = if *ok { Color::LightGreen } else { RED };
            Line::styled(
                format!(" {}", plain(&text.replace('\n', " "))),
                Style::new().fg(color),
            )
        } else {
            let mut spans = vec![Span::raw(" ")];
            for (key, what) in [
                ("↑↓", "app"),
                ("tab", "view"),
                ("s", "start/stop"),
                ("r", "restart"),
                ("u", "update"),
                ("b", "rollback"),
                ("o", "open"),
                ("/", "find"),
                ("?", "help"),
                ("q", "quit"),
            ] {
                spans.push(Span::styled(key, Style::new().fg(RED)));
                spans.push(Span::styled(format!(" {what}  "), Style::new().fg(DIM)));
            }
            Line::from(spans)
        };
        f.render_widget(line, area);
    }
}

fn frame<'a>(title: impl Into<Line<'a>>) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(DIM))
        .title(title)
}

fn dim(s: &str) -> Line<'static> {
    Line::styled(s.to_owned(), Style::new().fg(DIM))
}

fn color_of(state: &str) -> Color {
    match state {
        "running" | "ok" => Color::LightGreen,
        "exited" | "failed" | "restarting" => RED,
        "stopped" | "unknown" => DIM,
        _ => Color::LightYellow,
    }
}

fn draw_help(f: &mut Frame) {
    let keys = [
        ("↑ ↓ j k", "choose an app, g and G jump to the ends"),
        ("tab 1-4", "logs, releases, job, info"),
        ("pgup pgdn", "scroll, end follows again"),
        ("s", "start or stop"),
        ("r", "restart"),
        ("u", "install the newest image"),
        ("a", "automatic updates on or off"),
        ("c", "ask the registries for newer images"),
        ("b", "back to the version before"),
        ("o", "open in the browser"),
        ("/", "find by name, esc clears"),
        ("q", "quit"),
    ];
    let line = |(k, what): &(&str, &str)| {
        Line::from(vec![
            Span::styled(format!(" {k:<11}"), Style::new().fg(RED)),
            Span::raw((*what).to_owned()),
        ])
    };
    let area = f.area();
    let (w, h) = (area.width.min(58), area.height.min(keys.len() as u16 + 2));
    let at = Rect::new((area.width - w) / 2, (area.height - h) / 2, w, h);
    f.render_widget(Clear, at);
    let text: Vec<Line> = keys.iter().map(line).collect();
    f.render_widget(Paragraph::new(text).block(frame(" keys ")), at);
}

fn open(url: &str) -> bool {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return false;
    }
    let (cmd, args): (&str, &[&str]) = if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else if cfg!(target_os = "macos") {
        ("open", &[])
    } else {
        ("xdg-open", &[])
    };
    let mut cmd = Command::new(cmd);
    cmd.args(args).arg(url).stdin(Stdio::null());
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().is_ok()
}

fn read_logs(client: &Client, app: &str) -> Vec<String> {
    let mut bytes = Vec::new();
    let path = format!("/api/apps/{app}/logs?tail={LINES}");
    match client.stream(&path) {
        Ok(mut r) => {
            r.read_to_end(&mut bytes).ok();
            let text = String::from_utf8_lossy(&bytes);
            text.lines().map(plain).collect()
        }
        Err(e) => vec![e.message(&client.base)],
    }
}

/// Asks berthd again and again. Ends when the screen is gone.
fn watch(client: &Client, asks: &Receiver<Option<String>>, news: &Sender<News>) {
    let mut app: Option<String> = None;
    let mut round = 0u32;
    loop {
        let apps = match client.get::<Vec<AppView>>("/api/apps") {
            Ok(apps) => News::Apps(apps),
            Err(e) => News::Trouble(e.message(&client.base)),
        };
        if news.send(apps).is_err() {
            return;
        }
        if let Some(app) = &app {
            let _ = news.send(News::Logs(app.clone(), read_logs(client, app)));
            if let Ok(list) = client.get(&format!("/api/apps/{app}/releases")) {
                let _ = news.send(News::Releases(app.clone(), list));
            }
        }
        if let Ok(jobs) = client.get("/api/jobs") {
            let _ = news.send(News::Jobs(jobs));
        }
        if round.is_multiple_of(5) {
            if let Ok(h) = client.get("/api/health") {
                let _ = news.send(News::Health(h));
            }
            if let Ok(i) = client.get::<Images>("/api/images") {
                let _ = news.send(News::Images(i.apps));
            }
        }
        round = round.wrapping_add(1);
        match asks.recv_timeout(EVERY) {
            Ok(next) => {
                app = next;
                // Holding an arrow key asks for many apps, and only the last one counts.
                while let Ok(next) = asks.try_recv() {
                    app = next;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

pub fn tui(client: &Client) -> Out {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        return Err(Fail(
            "berth tui needs a terminal; berth ls prints the apps".into(),
        ));
    }
    // Says what is wrong, like a missing login, before the screen changes.
    crate::api(client, client.get::<Vec<AppView>>("/api/apps"))?;
    let (tell, news) = channel();
    let (show, shows) = channel();
    let (act, acts) = channel::<(Action, String)>();
    let watcher = client.hurried(Duration::from_secs(10));
    let told = tell.clone();
    std::thread::spawn(move || watch(&watcher, &shows, &told));
    let doer = client.hurried(Duration::from_secs(60));
    std::thread::spawn(move || {
        for (action, app) in acts {
            let result = match action.run(&doer, &app) {
                Ok(m) => News::Done(m),
                Err(e) => News::Failed(e.message(&doer.base)),
            };
            if tell.send(result).is_err() {
                return;
            }
        }
    });

    let mut ui = Ui::new(&client.base);
    let mut screen = ratatui::init();
    let result = (|| -> std::io::Result<()> {
        while !ui.quit {
            screen.draw(|f| ui.draw(f))?;
            let mut ask = None;
            if event::poll(Duration::from_millis(100))?
                && let Event::Key(k) = event::read()?
                && k.kind != KeyEventKind::Release
            {
                ask = ui.key(k);
            }
            while let Ok(n) = news.try_recv() {
                let done = matches!(n, News::Done(_));
                if ui.news(n) || done {
                    show.send(ui.selected.clone()).ok();
                }
            }
            match ask {
                Some(Ask::Show(app)) => {
                    show.send(app).ok();
                }
                Some(Ask::Do(action, app)) => {
                    act.send((action, app)).ok();
                }
                None => {}
            }
        }
        Ok(())
    })();
    ratatui::restore();
    result.map_err(|e| Fail(format!("the terminal gave up: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn ui() -> Ui {
        let app = |name: &str, status: &str| {
            json!({ "name": name, "image": "nginx:1.29", "status": status, "desired": if status == "stopped" { "stopped" } else { "running" },
                "url": "http://127.0.0.1:20000", "urls": [format!("http://{name}.localhost")] })
        };
        let list = json!([
            app("api", "stopped"),
            app("shop-db", "running"),
            app("web", "running")
        ]);
        let mut ui = Ui::new("http://127.0.0.1:7070");
        assert!(ui.news(News::Apps(serde_json::from_value(list).unwrap())));
        ui
    }

    fn screen(ui: &Ui, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| ui.draw(f)).unwrap();
        t.backend().to_string()
    }

    fn press(ui: &mut Ui, c: char) -> Option<Ask> {
        ui.key(KeyCode::Char(c).into())
    }

    #[test]
    fn shows_apps_logs_and_facts() {
        let mut ui = ui();
        ui.images.insert(
            "web".into(),
            Image {
                app: "web".into(),
                state: "available".into(),
                detail: None,
                auto: false,
            },
        );
        assert!(matches!(press(&mut ui, 'G'), Some(Ask::Show(Some(a))) if a == "web"));
        let lines = (0..100).map(|i| format!("line {i}")).collect();
        ui.news(News::Logs("web".into(), lines));
        ui.news(News::Logs("api".into(), vec!["of another app".into()]));
        let s = screen(&ui, 100, 20);
        println!("{s}");
        assert!(s.contains("2/3 running") && s.contains("↑ running"), "{s}");
        assert!(s.contains("line 99") && !s.contains("line 9 "), "{s}");
        ui.key(KeyCode::PageUp.into());
        assert!(!screen(&ui, 100, 20).contains("line 99"));
        press(&mut ui, '4');
        assert!(screen(&ui, 100, 20).contains("http://web.localhost"));
        press(&mut ui, '?');
        assert!(screen(&ui, 100, 20).contains("open in the browser"));
        for (w, h) in [(1, 1), (10, 3), (30, 6)] {
            screen(&ui, w, h);
        }
    }

    #[test]
    fn asks_before_it_stops_an_app() {
        let mut ui = ui();
        press(&mut ui, 'j');
        assert!(press(&mut ui, 's').is_none());
        assert!(screen(&ui, 100, 20).contains("stop shop-db?"));
        assert!(press(&mut ui, 'n').is_none());
        press(&mut ui, 's');
        assert!(matches!(press(&mut ui, 'y'), Some(Ask::Do(Action::Stop, a)) if a == "shop-db"));
        press(&mut ui, 'k');
        assert!(matches!(press(&mut ui, 's'), Some(Ask::Do(Action::Start, a)) if a == "api"));
    }

    #[test]
    fn finds_apps_and_keeps_the_selection() {
        let mut ui = ui();
        press(&mut ui, '/');
        for c in "we".chars() {
            press(&mut ui, c);
        }
        assert_eq!(ui.selected.as_deref(), Some("web"));
        ui.key(KeyCode::Enter.into());
        assert!(!ui.quit && matches!(ui.mode, Mode::Normal));
        ui.key(KeyCode::Esc.into());
        assert_eq!(ui.shown().len(), 3);
        assert_eq!(ui.selected.as_deref(), Some("web"));
        press(&mut ui, 'q');
        assert!(ui.quit);
    }
}
