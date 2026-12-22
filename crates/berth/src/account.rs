use std::io::{self, BufRead, IsTerminal, Write};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::client::{CallError, Client};
use crate::config::{Config, Server};
use crate::{Fail, Out, api, row, value_of};

#[derive(Deserialize)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub totp: bool,
}

#[derive(Deserialize)]
struct Me {
    #[serde(flatten)]
    user: User,
    via: String,
    scopes: Vec<String>,
}

#[derive(Deserialize)]
struct AuthState {
    setup_required: bool,
    user: Option<Me>,
}

#[derive(Deserialize)]
struct Issued {
    token: String,
    user: User,
}

#[derive(Deserialize)]
struct Token {
    id: i64,
    user: String,
    name: String,
    scopes: Vec<String>,
    expires_at: Option<i64>,
    last_used: Option<i64>,
}

#[derive(Deserialize)]
struct AuditEntry {
    at: i64,
    actor: String,
    via: String,
    action: String,
    target: String,
    detail: String,
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn span(secs: i64) -> String {
    let s = secs.abs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86400)
    }
}

pub(crate) fn ago(ts: i64) -> String {
    format!("{} ago", span(now() - ts))
}

pub(crate) fn ask(label: &str) -> Result<String, Fail> {
    if !io::stdin().is_terminal() {
        return Err(Fail(format!("{label} is needed; pass it as an option")));
    }
    print!("  {label}: ");
    io::stdout().flush().ok();
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| Fail(e.to_string()))?;
    Ok(line.trim().to_owned())
}

/// Reads a password from BERTH_PASSWORD or the terminal, without echo.
fn password(confirm: bool) -> Result<String, Fail> {
    if let Ok(p) = std::env::var("BERTH_PASSWORD")
        && !p.is_empty()
    {
        return Ok(p);
    }
    if !io::stdin().is_terminal() {
        return Err(Fail(
            "no terminal to ask for a password; set BERTH_PASSWORD".into(),
        ));
    }
    let read = |label: &str| {
        rpassword::prompt_password(format!("  {label}: ")).map_err(|e| Fail(e.to_string()))
    };
    let first = read("password")?;
    if confirm && read("again")? != first {
        return Err(Fail("the passwords do not match".into()));
    }
    Ok(first)
}

fn host_name() -> String {
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "this machine".into());
    format!("cli on {name}").chars().take(60).collect()
}

fn remember(client: &mut Client, user: &User, token: String) -> Out {
    let mut cfg = Config::load();
    cfg.servers.insert(
        client.base.clone(),
        Server {
            token: token.clone(),
            email: user.email.clone(),
        },
    );
    let path = cfg.save().map_err(Fail)?;
    client.token = Some(token);
    row("token", &path.display().to_string(), "saved");
    Ok(())
}

pub(crate) fn flag(args: &[String], name: &str) -> Result<Option<String>, Fail> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            return value_of(args, &mut i, name).map(Some);
        }
        i += 1;
    }
    Ok(None)
}

pub fn token_for(base: &str) -> Option<String> {
    std::env::var("BERTH_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .or_else(|| {
            Config::load()
                .servers
                .get(base.trim_end_matches('/'))
                .map(|s| s.token.clone())
        })
}

/// Run by `berth init --local`: creates the owner on a fresh harbor, otherwise reports who is signed in.
pub fn ensure(client: &mut Client, args: &[String]) -> Out {
    let st: AuthState = api(client, client.get("/api/auth/state"))?;
    if let Some(me) = st.user {
        row("account", &me.user.email, &me.user.role);
        return Ok(());
    }
    if !st.setup_required {
        row("account", "not signed in", "-");
        say!("\n  sign in with `berth login`");
        return Ok(());
    }
    say!("\n  create the owner account for this harbor");
    let email = match flag(args, "--email")? {
        Some(e) => e,
        None => ask("email")?,
    };
    let pw = password(true)?;
    let issued: Issued = api(
        client,
        client.post(
            "/api/auth/setup",
            Some(&json!({ "email": email, "password": pw, "token_name": host_name() })),
        ),
    )?;
    say!();
    row("account", &issued.user.email, "owner");
    remember(client, &issued.user, issued.token)
}

pub fn login(client: &mut Client, args: &[String]) -> Out {
    let email = match flag(args, "--email")? {
        Some(e) => e,
        None => ask("email")?,
    };
    let pw = password(false)?;
    let mut body = json!({ "email": email, "password": pw, "token_name": host_name() });
    client.token = None;
    let issued: Issued = loop {
        match client.post::<Issued>("/api/auth/login", Some(&body)) {
            Ok(i) => break i,
            Err(CallError::Auth {
                message,
                totp: true,
            }) => {
                if body.get("code").is_some() {
                    return Err(Fail(message));
                }
                let code = match flag(args, "--code")? {
                    Some(c) => c,
                    None => ask("code from your authenticator app (or a recovery code)")?,
                };
                body["code"] = json!(code);
            }
            Err(CallError::Auth { message, .. }) => return Err(Fail(message)),
            Err(e) => return Err(Fail(e.message(&client.base))),
        }
    };
    row("signed in", &issued.user.email, &issued.user.role);
    remember(client, &issued.user, issued.token)
}

pub fn logout(client: &Client) -> Out {
    if client.token.is_some() {
        match client.post::<Value>("/api/auth/logout", None) {
            Ok(_) | Err(CallError::Auth { .. }) => {}
            Err(e) => return Err(Fail(e.message(&client.base))),
        }
    }
    let mut cfg = Config::load();
    if cfg.servers.remove(&client.base).is_some() {
        cfg.save().map_err(Fail)?;
    }
    say!("  signed out of {}", client.base);
    Ok(())
}

pub fn whoami(client: &Client) -> Out {
    let st: AuthState = api(client, client.get("/api/auth/state"))?;
    let Some(me) = st.user else {
        return Err(Fail(if st.setup_required {
            "this harbor has no accounts yet; run `berth init --local`".into()
        } else {
            "not signed in; run `berth login`".into()
        }));
    };
    row("email", &me.user.email, "");
    row("name", &me.user.name, "");
    row("role", &me.user.role, "");
    row("via", &me.via, &me.scopes.join(","));
    row("2fa", if me.user.totp { "on" } else { "off" }, "");
    Ok(())
}

fn create_token(client: &Client, rest: &[String]) -> Out {
    let mut name = None;
    let mut scopes = Vec::new();
    let mut days: Option<u32> = None;
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        match a {
            "--scope" => scopes.push(value_of(rest, &mut i, a)?),
            "--expires" => {
                let v = value_of(rest, &mut i, a)?;
                days = Some(
                    v.trim_end_matches('d')
                        .parse()
                        .map_err(|_| Fail(format!("--expires wants days like 30d, got '{v}'")))?,
                );
            }
            _ if a.starts_with('-') => return Err(Fail(format!("unknown option '{a}'"))),
            _ if name.is_none() => name = Some(a.to_owned()),
            _ => return Err(Fail(format!("unexpected argument '{a}'"))),
        }
        i += 1;
    }
    let name = name.ok_or_else(|| {
        Fail("usage: berth tokens create <name> [--scope s]... [--expires 30d]".into())
    })?;
    let mut body = json!({ "name": name });
    if !scopes.is_empty() {
        body["scopes"] = json!(scopes);
    }
    if let Some(d) = days {
        body["expires_days"] = json!(d);
    }
    let made: Value = api(client, client.post("/api/tokens", Some(&body)))?;
    say!("  {}", made["token"].as_str().unwrap_or_default());
    say!("\n  copy it now, berth shows it only once");
    Ok(())
}

pub fn tokens(client: &Client, args: &[String]) -> Out {
    match args.first().map(String::as_str) {
        None | Some("ls") | Some("--all") => {
            let all = args.iter().any(|a| a == "--all");
            let path = if all {
                "/api/tokens?all=true"
            } else {
                "/api/tokens"
            };
            let list: Vec<Token> = api(client, client.get(path))?;
            say!(
                "{:<5} {:<24} {:<26} {:<10} {:<12} USED",
                "ID",
                "NAME",
                "SCOPES",
                "EXPIRES",
                "OWNER"
            );
            for t in list {
                let expires = t
                    .expires_at
                    .map(|e| format!("in {}", span(e - now())))
                    .unwrap_or_else(|| "never".into());
                let owner = t.user.split('@').next().unwrap_or("").to_owned();
                say!(
                    "{:<5} {:<24} {:<26} {:<10} {:<12} {}",
                    t.id,
                    t.name,
                    t.scopes.join(","),
                    expires,
                    owner,
                    t.last_used.map(ago).unwrap_or_else(|| "never".into())
                );
            }
            Ok(())
        }
        Some("create") => create_token(client, &args[1..]),
        Some("rm") => {
            let id = args
                .get(1)
                .ok_or_else(|| Fail("usage: berth tokens rm <id>".into()))?;
            let _: Value = api(client, client.delete(&format!("/api/tokens/{id}")))?;
            say!("  revoked token {id}");
            Ok(())
        }
        Some(other) => Err(Fail(format!(
            "unknown tokens command '{other}' (ls, create, rm)"
        ))),
    }
}

fn find_user(client: &Client, who: &str) -> Result<User, Fail> {
    let users: Vec<User> = api(client, client.get("/api/users"))?;
    users
        .into_iter()
        .find(|u| u.email.eq_ignore_ascii_case(who) || u.id.to_string() == who)
        .ok_or_else(|| Fail(format!("no user '{who}'")))
}

pub fn users(client: &Client, args: &[String]) -> Out {
    match args.first().map(String::as_str) {
        None | Some("ls") => {
            let list: Vec<User> = api(client, client.get("/api/users"))?;
            say!(
                "{:<5} {:<32} {:<20} {:<10} 2FA",
                "ID",
                "EMAIL",
                "NAME",
                "ROLE"
            );
            for u in list {
                say!(
                    "{:<5} {:<32} {:<20} {:<10} {}",
                    u.id,
                    u.email,
                    u.name,
                    u.role,
                    if u.totp { "on" } else { "off" }
                );
            }
            Ok(())
        }
        Some("role") => {
            let (Some(who), Some(role)) = (args.get(1), args.get(2)) else {
                return Err(Fail(
                    "usage: berth users role <email> <owner|admin|developer|viewer>".into(),
                ));
            };
            let u = find_user(client, who)?;
            let updated: User = api(
                client,
                client.patch(&format!("/api/users/{}", u.id), &json!({ "role": role })),
            )?;
            say!("  {} is now {}", updated.email, updated.role);
            Ok(())
        }
        Some("rm") => {
            let who = args
                .get(1)
                .ok_or_else(|| Fail("usage: berth users rm <email>".into()))?;
            let u = find_user(client, who)?;
            let _: Value = api(client, client.delete(&format!("/api/users/{}", u.id)))?;
            say!("  removed {}", u.email);
            Ok(())
        }
        Some(other) => Err(Fail(format!(
            "unknown users command '{other}' (ls, role, rm)"
        ))),
    }
}

pub fn invite(client: &Client, args: &[String]) -> Out {
    let role = args
        .first()
        .filter(|a| !a.starts_with('-'))
        .ok_or_else(|| {
            Fail("usage: berth invite <admin|developer|viewer> [--days n] [--note text]".into())
        })?;
    let mut body = json!({ "role": role });
    if let Some(d) = flag(args, "--days")? {
        let days: u32 = d
            .parse()
            .map_err(|_| Fail(format!("--days must be a number, got '{d}'")))?;
        body["expires_days"] = json!(days);
    }
    if let Some(n) = flag(args, "--note")? {
        body["note"] = json!(n);
    }
    let made: Value = api(client, client.post("/api/invites", Some(&body)))?;
    let expires = made["expires_at"].as_i64().unwrap_or(0);
    say!(
        "  {}{}",
        client.base,
        made["path"].as_str().unwrap_or_default()
    );
    say!(
        "\n  works once, for a {role}, for the next {}",
        span(expires - now())
    );
    Ok(())
}

pub fn audit(client: &Client, args: &[String]) -> Out {
    let mut q = vec![];
    for (name, key) in [
        ("--action", "action"),
        ("--actor", "actor"),
        ("--limit", "limit"),
    ] {
        if let Some(v) = flag(args, name)? {
            let v: String = v
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || "@._-".contains(*c))
                .collect();
            q.push(format!("{key}={v}"));
        }
    }
    if !q.iter().any(|p| p.starts_with("limit=")) {
        q.push("limit=50".into());
    }
    let list: Vec<AuditEntry> = api(client, client.get(&format!("/api/audit?{}", q.join("&"))))?;
    if list.is_empty() {
        say!("nothing logged yet");
    }
    for e in list.iter().rev() {
        let detail = if e.detail.is_empty() {
            String::new()
        } else {
            format!(" · {}", e.detail)
        };
        say!(
            "{:<9} {:<26} {:<20} {:<18} {}{detail}",
            ago(e.at),
            e.actor,
            e.action,
            e.target,
            e.via
        );
    }
    Ok(())
}
