use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Map, Value, json};

#[macro_use]
mod style;

mod account;
mod client;
mod complete;
mod config;
mod dns;
mod git;
mod images;
mod import;
mod ports;
mod project;
mod tui;
mod update;

use client::{CallError, Client};

const VERSION: &str = env!("BERTH_VERSION");
const TARGET: &str = env!("BERTH_TARGET");
const DEFAULT_URL: &str = "http://127.0.0.1:7070";

#[derive(Deserialize)]
struct Health {
    version: String,
    data_dir: Option<String>,
    edge: Option<String>,
    lan: Option<String>,
    runtime: RuntimeHealth,
}

#[derive(Deserialize)]
struct RuntimeHealth {
    driver: String,
    ok: bool,
    version: Option<String>,
    os: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct AppView {
    name: String,
    image: String,
    status: String,
    #[serde(default)]
    desired: String,
    #[serde(default)]
    project: Option<String>,
    url: Option<String>,
    #[serde(default)]
    urls: Vec<String>,
    #[serde(default)]
    expose: String,
}

impl AppView {
    /// Names through the proxy, or the plain port while the proxy is off.
    fn addresses(&self) -> Vec<&str> {
        if self.urls.is_empty() {
            self.url.as_deref().into_iter().collect()
        } else {
            self.urls.iter().map(String::as_str).collect()
        }
    }
}

#[derive(Deserialize)]
struct Accepted {
    job: u64,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    detail: String,
    state: String,
}

#[derive(Deserialize)]
struct Job {
    #[serde(default)]
    id: u64,
    app: String,
    action: String,
    state: String,
    steps: Vec<Step>,
    #[serde(default)]
    output: Vec<String>,
    #[serde(default)]
    output_lines: usize,
    error: Option<String>,
}

struct Fail(String);

type Out = Result<(), Fail>;

fn main() -> ExitCode {
    // `berth ls | head -1` closes the pipe early, and println! would panic.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut url = std::env::var("BERTH_URL").unwrap_or_else(|_| DEFAULT_URL.into());
    if let Some(i) = args.iter().position(|a| a == "--url") {
        if i + 1 >= args.len() {
            eprintln!("berth: --url needs an address");
            return ExitCode::from(2);
        }
        url = args.remove(i + 1);
        args.remove(i);
    }
    let mut client = Client::new(&url, None);
    client.token = account::token_for(&client.base);
    let cmd = args.first().cloned();
    let rest = args.get(1..).unwrap_or_default().to_vec();
    let result = match cmd.as_deref() {
        Some("-V" | "--version") => {
            say!("berth {VERSION}");
            Ok(())
        }
        Some("version") => {
            say!("berth {VERSION} ({TARGET})");
            Ok(())
        }
        None | Some("-h" | "--help" | "help") => {
            print!("{}", style::help(&usage()));
            Ok(())
        }
        Some("__complete") => {
            complete::answer(client, &rest);
            Ok(())
        }
        Some("completions") => complete::completions(&rest),
        Some("tui") => tui::tui(&client),
        Some("init") => init(&mut client, &rest),
        Some("login") => account::login(&mut client, &rest),
        Some("logout") => account::logout(&client),
        Some("whoami") => account::whoami(&client),
        Some("tokens") => account::tokens(&client, &rest),
        Some("users") => account::users(&client, &rest),
        Some("invite") => account::invite(&client, &rest),
        Some("audit") => account::audit(&client, &rest),
        Some("status") => status(&client),
        Some("validate") => project::validate(&rest),
        Some("new") => project::new(&rest),
        Some("export") => project::export(&client, &rest),
        Some("up") => project::up(&client, &rest),
        Some("down") => project::down(&client, &rest),
        Some("secrets") => project::secrets(&client, &rest),
        Some("domains") => domains(&client, &rest),
        Some("ports") => ports::ports(&client, &rest),
        Some("images") => images::images(&client, &rest),
        Some("git") => git::git(&client, &rest),
        Some("dns") => dns::dns(&client, &rest),
        Some("update") => update::update(&client, &rest),
        Some("lan") => lan(&client, &rest),
        Some("deploy") => deploy(&client, &rest),
        Some("ls" | "apps") => list(&client),
        Some(a @ ("start" | "stop" | "restart")) => action(&client, a, &rest),
        Some("releases") => releases(&client, &rest),
        Some("rollback") => rollback(&client, &rest),
        Some("rm") => remove(&client, &rest),
        Some("logs") => logs(&client, &rest),
        Some(other) => {
            style::error(&format!("unknown command '{other}', see `berth help`"));
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Fail(msg)) => {
            style::error(&msg);
            ExitCode::FAILURE
        }
    }
}

fn usage() -> String {
    format!(
        "berth {VERSION}\n\n\
         usage: berth [--url <berthd>] <command>\n\n\
         commands:\n  \
           init --local [--email <e>]   start berthd here, check Docker, create the owner\n  \
           login [--email <e>]          sign in and keep a token for this berthd\n  \
           logout                       revoke that token\n  \
           whoami                       show who you are signed in as\n  \
           status                       show berthd and the container runtime\n  \
           tui                          watch and control apps in the terminal\n  \
           deploy <name> --image <img>  create or update an app and run it\n               \
           [--port <n>] [--host-port <n>] [--domain <d>]... [-e KEY=VALUE]...\n  \
           ls                           list apps\n  \
           start|stop|restart <name>    change whether an app runs\n  \
           releases <name>              list the versions an app ran\n  \
           rollback <name> [--to <n>]   go back to the version before, or to release n\n  \
           rm <name>                    delete an app and its container\n  \
           logs <name> [-f] [--tail n]  print container output\n  \
           validate [file|folder]       check a berth.yml and show line and reason\n  \
           new [folder] [--name n]      write a berth.yml from werft.yml, compose.yml or a Dockerfile\n  \
           up [folder] [-f file]        build and deploy berth.yml, or a compose.yml or werft.yml\n  \
           export <name> [-o file]      print the berth.yml of a project or app\n  \
           down <project> [--volumes]   remove a project's apps, and its volumes if asked\n  \
           secrets <project>            list secret names; set <project> <KEY>, rm <project> <KEY>\n  \
           lan [on|off] [--name <name>] open dashboard and apps to the local network as berth.local\n  \
           git [connect <owner/repo>]   deploy a project from GitHub on every push:\n               \
           deploy|disconnect <project>, login, logout\n  \
           images [check]               which apps have a newer image in their registry:\n               \
           update <app>|--all, auto <app> on|off\n  \
           ports [check]                whether the internet reaches the ports it should\n  \
           domains [retry <domain>]     domains with DNS and certificate, or try one again now\n  \
           dns [connect|disconnect]     let berth set DNS records in a Vercel account:\n               \
           address <ip>, auto <zone> on|off, replace <domain>\n  \
           tokens [ls|create|rm]        API tokens: create <name> --scope deploy --expires 30d\n  \
           users [ls|role|rm]           accounts on this harbor (admins)\n  \
           invite <role> [--days n]     print a one-time sign-up link (admins)\n  \
           audit [--action a] [--actor e]  who did what (admins)\n  \
           update [--check]             put the newest berth on this harbor (admins)\n  \
           completions [install] <shell>  completion for bash, zsh, fish or powershell\n  \
           version                      print version and target\n\n\
         berth talks to {DEFAULT_URL} unless --url or BERTH_URL says otherwise.\n\
         BERTH_TOKEN and BERTH_PASSWORD replace the saved token and the password prompt.\n"
    )
}

fn api<T>(client: &Client, r: Result<T, CallError>) -> Result<T, Fail> {
    r.map_err(|e| Fail(e.message(&client.base)))
}

fn row(name: &str, detail: &str, state: &str) {
    say!("  {name:<10} {detail:<34} {state}");
}

fn print_health(h: &Health, client: &Client) {
    row("berthd", &client.base, &h.version);
    if let Some(dir) = &h.data_dir {
        row("data", dir, "ok");
    }
    match &h.edge {
        Some(url) => row("proxy", url, "ok"),
        None => row("proxy", "off, apps answer on their ports", "-"),
    }
    if let Some(url) = &h.lan {
        row("lan", url, "ok");
    }
    if h.runtime.ok {
        let v = format!(
            "{} ({})",
            h.runtime.version.as_deref().unwrap_or("?"),
            h.runtime.os.as_deref().unwrap_or("?")
        );
        row(&h.runtime.driver, &v, "ok");
    } else {
        row(&h.runtime.driver, "not reachable", "failed");
        if let Some(e) = &h.runtime.error {
            say!("\n  {e}");
        }
    }
}

fn status(client: &Client) -> Out {
    let h: Health = api(client, client.get("/api/health"))?;
    print_health(&h, client);
    Ok(())
}

fn berthd_path() -> Result<PathBuf, Fail> {
    let exe = std::env::current_exe().map_err(|e| Fail(format!("cannot find myself: {e}")))?;
    let path = exe.with_file_name(format!("berthd{}", std::env::consts::EXE_SUFFIX));
    if path.exists() {
        Ok(path)
    } else {
        Err(Fail(format!(
            "berthd not found next to berth ({})",
            path.display()
        )))
    }
}

fn spawn_detached(path: &PathBuf, listen: &str) -> Result<(), Fail> {
    let mut cmd = Command::new(path);
    cmd.args(["--listen", listen])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| Fail(format!("cannot start berthd: {e}")))
}

fn init(client: &mut Client, args: &[String]) -> Out {
    if !args.iter().any(|a| a == "--local") {
        return Err(Fail("berth init needs --local".into()));
    }
    let started = match client.get::<Health>("/api/health") {
        Ok(_) => false,
        Err(CallError::Unreachable(_)) => {
            let listen = client
                .base
                .strip_prefix("http://")
                .ok_or_else(|| Fail(format!("{} is not an http:// address", client.base)))?
                .to_owned();
            // A second berthd under this user would have its own, empty data.
            if std::path::Path::new("/etc/systemd/system/berthd.service").exists() {
                return Err(Fail(
                    "berthd is installed as a service but does not run; start it with: sudo systemctl start berthd".into(),
                ));
            }
            spawn_detached(&berthd_path()?, &listen)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match client.get::<Health>("/api/health") {
                    Ok(_) => break,
                    Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(200)),
                    Err(e) => {
                        return Err(Fail(format!(
                            "berthd did not come up: {}",
                            e.message(&client.base)
                        )));
                    }
                }
            }
            true
        }
        Err(e) => return Err(Fail(e.message(&client.base))),
    };
    let h: Health = api(client, client.get("/api/health"))?;
    say!();
    print_health(&h, client);
    say!();
    say!(
        "  {} {}",
        if started { "started  " } else { "running  " },
        client.base
    );
    account::ensure(client, args)?;
    if !h.runtime.ok {
        return Err(Fail("berth needs a running Docker engine".into()));
    }
    Ok(())
}

fn value_of(args: &[String], i: &mut usize, flag: &str) -> Result<String, Fail> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| Fail(format!("{flag} needs a value")))
}

fn port(v: &str, flag: &str) -> Result<u16, Fail> {
    v.parse()
        .map_err(|_| Fail(format!("{flag} must be a port number, got '{v}'")))
}

fn deploy(client: &Client, args: &[String]) -> Out {
    let mut name = None;
    let mut body = Map::new();
    let mut env = Map::new();
    let mut domains = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--image" => {
                body.insert("image".into(), json!(value_of(args, &mut i, a)?));
            }
            "--port" => {
                body.insert("port".into(), json!(port(&value_of(args, &mut i, a)?, a)?));
            }
            "--host-port" => {
                body.insert(
                    "host_port".into(),
                    json!(port(&value_of(args, &mut i, a)?, a)?),
                );
            }
            "--domain" => domains.push(value_of(args, &mut i, a)?),
            "-e" | "--env" => {
                let kv = value_of(args, &mut i, a)?;
                let (k, v) = kv
                    .split_once('=')
                    .ok_or_else(|| Fail(format!("{a} wants KEY=VALUE, got '{kv}'")))?;
                env.insert(k.into(), json!(v));
            }
            _ if a.starts_with('-') => return Err(Fail(format!("unknown option '{a}'"))),
            _ if name.is_none() => name = Some(a.to_owned()),
            _ => return Err(Fail(format!("unexpected argument '{a}'"))),
        }
        i += 1;
    }
    let name = name.ok_or_else(|| Fail("usage: berth deploy <name> --image <image>".into()))?;
    if !body.contains_key("image") {
        return Err(Fail("berth deploy needs --image".into()));
    }
    body.insert("name".into(), json!(name));
    body.insert("env".into(), Value::Object(env));
    if domains.as_slice() == ["none"] {
        domains.clear();
        body.insert("domains".into(), json!([]));
    }
    if !domains.is_empty() {
        body.insert("domains".into(), json!(domains));
    }
    let acc: Accepted = api(client, client.post("/api/apps", Some(&Value::Object(body))))?;
    follow(client, acc.job)
}

fn follow(client: &Client, id: u64) -> Out {
    follow_titled(client, id, false)
}

/// Prints a job's steps and build output as they happen, until it ends.
fn follow_titled(client: &Client, id: u64, title: bool) -> Out {
    let mut started = None;
    let mut printed = 0;
    let mut printed_output = 0;
    let mut busy: Option<(String, style::Busy)> = None;
    loop {
        let job: Job = api(client, client.get(&format!("/api/jobs/{id}")))?;
        let now = match job.steps.iter().find(|s| s.state == "running") {
            Some(s) => format!("{:<10} {}", s.name, s.detail),
            None => format!("{} {}", job.action, job.app),
        };
        let news = job.output_lines > printed_output
            || job.steps.get(printed).is_some_and(|s| s.state != "running");
        let ended = !matches!(job.state.as_str(), "queued" | "running");
        if news || ended || busy.as_ref().is_some_and(|b| b.0 != now) {
            busy = None;
        }
        if job.state != "queued" && started.is_none() {
            started = Some(Instant::now());
            if title {
                busy = None;
                say!("\n{} {}", job.action, job.app);
            }
        }
        let fresh = job.output_lines.saturating_sub(printed_output);
        for line in &job.output[job.output.len().saturating_sub(fresh)..] {
            say!("  │ {line}");
        }
        printed_output = job.output_lines;
        while printed < job.steps.len() && job.steps[printed].state != "running" {
            let s = &job.steps[printed];
            row(&s.name, &s.detail, &s.state);
            printed += 1;
        }
        let started = started.unwrap_or_else(Instant::now);
        match job.state.as_str() {
            "queued" | "running" => {
                if busy.is_none() {
                    busy = Some((now.clone(), style::busy(&now, Duration::from_millis(50))));
                }
                sleep(Duration::from_millis(250));
            }
            "ok" => {
                if job.steps.is_empty() && job.action == "delete" {
                    say!("  deleted {}", job.app);
                } else if job.steps.is_empty() {
                    say!("  nothing to change");
                } else {
                    say!(
                        "\n  {} done in {:.1}s",
                        job.action,
                        started.elapsed().as_secs_f32()
                    );
                }
                return Ok(());
            }
            _ => {
                let err = job.error.unwrap_or_else(|| "failed".into());
                let mut lines = err.lines();
                let first = lines.next().unwrap_or_default().to_owned();
                for l in lines {
                    say!("  | {l}");
                }
                return Err(Fail(first));
            }
        }
    }
}

fn one_name<'a>(args: &'a [String], cmd: &str) -> Result<&'a str, Fail> {
    match args {
        [name] => Ok(name),
        _ => Err(Fail(format!("usage: berth {cmd} <name>"))),
    }
}

fn action(client: &Client, cmd: &str, args: &[String]) -> Out {
    let name = one_name(args, cmd)?;
    let acc: Accepted = api(
        client,
        client.post(&format!("/api/apps/{name}/{cmd}"), None),
    )?;
    follow(client, acc.job)
}

#[derive(Deserialize)]
struct Release {
    n: i64,
    image: String,
    live: bool,
    live_at: i64,
    changes: Vec<String>,
}

fn releases(client: &Client, args: &[String]) -> Out {
    let name = one_name(args, "releases")?;
    let list: Vec<Release> = api(client, client.get(&format!("/api/apps/{name}/releases")))?;
    if list.is_empty() {
        say!("no deploy of {name} has succeeded yet");
        return Ok(());
    }
    say!(
        "{:<9} {:<34} {:<16} CHANGES",
        "RELEASE",
        "IMAGE",
        "WENT LIVE"
    );
    for r in list {
        say!(
            "{:<9} {:<34} {:<16} {}",
            format!("{}{}", r.n, if r.live { " live" } else { "" }),
            r.image.chars().take(33).collect::<String>(),
            account::ago(r.live_at),
            r.changes.join(", ")
        );
    }
    Ok(())
}

fn rollback(client: &Client, args: &[String]) -> Out {
    let usage = || Fail("usage: berth rollback <name> [--to <release>]".into());
    let (name, to) = match args {
        [name] if !name.starts_with('-') => (name, None),
        [name, flag, n] if flag == "--to" => (name, Some(n.parse::<i64>().map_err(|_| usage())?)),
        _ => return Err(usage()),
    };
    #[derive(Deserialize)]
    struct Started {
        job: u64,
        release: i64,
    }
    let s: Started = api(
        client,
        client.post(
            &format!("/api/apps/{name}/rollback"),
            Some(&json!({ "to": to })),
        ),
    )?;
    say!("  {name} goes back to release {}", s.release);
    follow(client, s.job)
}

fn remove(client: &Client, args: &[String]) -> Out {
    let name = one_name(args, "rm")?;
    let acc: Accepted = api(client, client.delete(&format!("/api/apps/{name}")))?;
    follow(client, acc.job)
}

fn list(client: &Client) -> Out {
    let apps: Vec<AppView> = api(client, client.get("/api/apps"))?;
    if apps.is_empty() {
        say!("no apps yet, deploy one with `berth deploy <name> --image <image>`");
        return Ok(());
    }
    say!("{:<20} {:<11} {:<30} URL", "NAME", "STATUS", "IMAGE");
    for a in apps {
        let image = match a.image.strip_prefix("sha256:") {
            Some(id) => format!("built {}", id.chars().take(12).collect::<String>()),
            None => a.image.clone(),
        };
        say!(
            "{:<20} {:<11} {:<30} {}",
            a.name,
            a.status,
            image,
            a.addresses().first().copied().unwrap_or_default()
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct Lan {
    on: bool,
    name: String,
    url: Option<String>,
    addresses: Vec<String>,
    renamed: bool,
    error: Option<String>,
}

fn lan(client: &Client, args: &[String]) -> Out {
    let usage = || Fail("usage: berth lan [on [--name <name>] | off]".into());
    let get = || api(client, client.get::<Lan>("/api/lan"));
    let l = match args {
        [] => get()?,
        [cmd] if cmd == "off" => api(client, client.put("/api/lan", &json!({ "on": false })))?,
        [cmd, rest @ ..] if cmd == "on" => {
            let name = match rest {
                [] => None,
                [flag, name] if flag == "--name" => Some(name),
                _ => return Err(usage()),
            };
            let _: Lan = api(
                client,
                client.put("/api/lan", &json!({ "on": true, "name": name })),
            )?;
            // Another machine with the same name answers within a second.
            sleep(Duration::from_secs(2));
            get()?
        }
        _ => return Err(usage()),
    };
    let apps: Vec<AppView> = api(client, client.get("/api/apps"))?;
    if !l.on {
        say!("  closed to the local network; open it with `berth lan on`");
        return Ok(());
    }
    if let Some(url) = &l.url {
        say!("  dashboard  {url}");
        say!("  address    {}", l.addresses.join(", "));
        let host = url.split_once("://").map_or("", |(_, h)| h);
        let mut none = true;
        for a in apps.iter().filter(|a| a.expose == "lan") {
            for u in a.urls.iter().filter(|u| u.ends_with(host)) {
                say!("  {:<10} {u}", if none { "apps" } else { "" });
                none = false;
            }
        }
        if none {
            say!("  apps       none; a service joins with expose: lan in berth.yml");
        }
    }
    if l.renamed {
        say!(
            "\n  another machine here is already {0}.local; choose a name with `berth lan on --name <name>`",
            l.name
        );
    }
    match l.error {
        Some(e) => Err(Fail(e)),
        None => Ok(()),
    }
}

#[derive(Deserialize)]
struct Domain {
    domain: String,
    app: String,
    redirects_to: Option<String>,
    addresses: Vec<String>,
    https: String,
    expires_at: Option<i64>,
    error: Option<String>,
    dns: Option<DnsState>,
}

#[derive(Deserialize)]
struct DnsState {
    state: String,
    detail: Option<String>,
}

fn domains(client: &Client, args: &[String]) -> Out {
    match args {
        [] => {}
        [cmd, domain] if cmd == "retry" => {
            api(
                client,
                client.post_empty(&format!("/api/domains/{domain}/retry")),
            )?;
            say!("  trying {domain} again, see `berth domains`");
            return Ok(());
        }
        _ => return Err(Fail("usage: berth domains [retry <domain>]".into())),
    }
    let list: Vec<Domain> = api(client, client.get("/api/domains"))?;
    if list.is_empty() {
        say!("no domains yet, add them to a service in berth.yml: domains: [notes.example.com]");
        return Ok(());
    }
    say!("{:<32} {:<20} {:<16} RESOLVES TO", "DOMAIN", "APP", "HTTPS");
    for d in list {
        let https = match d.expires_at {
            Some(t) => format!("{}, {}d left", d.https, (t - account::now()) / 86400),
            None => d.https,
        };
        let app = match &d.redirects_to {
            Some(to) => format!("→ {to}"),
            None => d.app,
        };
        let addresses = if d.addresses.is_empty() {
            "nothing".to_owned()
        } else {
            d.addresses.join(", ")
        };
        say!("{:<32} {:<20} {:<16} {addresses}", d.domain, app, https);
        if let Some(e) = d.error {
            say!("  {e}");
        }
        let Some(DnsState { state, detail }) = d.dns else {
            continue;
        };
        let detail = detail.unwrap_or_default();
        match state.as_str() {
            "ok" => say!("  vercel: {detail}"),
            "pending" => say!("  vercel: setting the record"),
            "conflict" => say!(
                "  vercel: {detail}\n  `berth dns replace {}` points it at berth",
                d.domain
            ),
            "failed" => say!("  vercel: {detail}"),
            _ => {}
        }
    }
    Ok(())
}

fn logs(client: &Client, args: &[String]) -> Out {
    let mut name = None;
    let mut follow = false;
    let mut tail = 200usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-f" | "--follow" => follow = true,
            "--tail" => {
                let v = value_of(args, &mut i, "--tail")?;
                tail = v
                    .parse()
                    .map_err(|_| Fail(format!("--tail must be a number, got '{v}'")))?;
            }
            a if a.starts_with('-') => return Err(Fail(format!("unknown option '{a}'"))),
            a if name.is_none() => name = Some(a.to_owned()),
            a => return Err(Fail(format!("unexpected argument '{a}'"))),
        }
        i += 1;
    }
    let name = name.ok_or_else(|| Fail("usage: berth logs <name> [-f]".into()))?;
    let mut reader = api(
        client,
        client.stream(&format!(
            "/api/apps/{name}/logs?follow={follow}&tail={tail}"
        )),
    )?;
    let mut out = io::stdout().lock();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if out.write_all(&buf[..n]).and_then(|_| out.flush()).is_err() {
                    return Ok(());
                }
            }
            Err(e) => return Err(Fail(format!("log stream ended: {e}"))),
        }
    }
}
