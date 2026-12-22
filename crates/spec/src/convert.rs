//! Turns compose.yml, werft.yml and plain Dockerfiles into a berth.yml.
//! Everything that has no counterpart ends up in `notes` instead of being dropped quietly.

use std::collections::{BTreeMap, BTreeSet};

use serde_yaml_ng::{Mapping, Value};

use crate::{
    BerthFile, Build, BuildSpec, Command, Expose, Health, MAX_APP_NAME, Port, Resources,
    SCHEMA_VERSION, Scalar, Service, valid_env_key, valid_name,
};

pub const SCHEMA_COMMENT: &str = "# yaml-language-server: $schema=https://raw.githubusercontent.com/vxnsin/berth/main/schema/berth.schema.json";

#[derive(Debug, Clone, PartialEq)]
pub struct Converted {
    pub file: BerthFile,
    /// Where the file came from, for its first comment line.
    pub source: String,
    pub notes: Vec<String>,
    /// Files berth writes next to berth.yml, like a Dockerfile made from werft install steps.
    pub extra_files: Vec<(String, String)>,
}

/// A value compose or werft would fill in from outside the file.
#[derive(Debug, Clone, PartialEq)]
pub enum Var {
    Secret,
    Value(String),
}

/// The YAML text of a berth.yml, with a header comment and the notes as comments.
pub fn to_yaml(c: &Converted) -> String {
    let mut out = format!("{SCHEMA_COMMENT}\n#\n# {}\n", c.source);
    if !c.notes.is_empty() {
        out.push_str("# Check these before deploying:\n");
        for n in &c.notes {
            out.push_str(&format!("#   - {n}\n"));
        }
    }
    out.push_str(&serde_yaml_ng::to_string(&c.file).unwrap_or_default());
    out
}

/// A berth name from anything: lower case, a-z0-9 and -, starting with a letter.
pub fn clean_name(raw: &str) -> String {
    let mut s = String::new();
    for ch in raw.trim().chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            s.push(ch);
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    let mut s = s.trim_end_matches('-').to_owned();
    if !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_lowercase()) {
        s.insert_str(0, "app-");
    }
    s.truncate(MAX_APP_NAME / 2);
    let s = s.trim_end_matches('-').to_owned();
    if valid_name(&s) { s } else { "app".into() }
}

fn env_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if valid_env_key(&s) {
        s
    } else {
        format!("_{s}")
    }
}

fn yaml(text: &str, what: &str) -> Result<Mapping, String> {
    match serde_yaml_ng::from_str::<Value>(text) {
        Ok(Value::Mapping(m)) => Ok(m),
        Ok(_) => Err(format!("{what} is not a YAML map")),
        Err(e) => Err(format!("{what}: {e}")),
    }
}

fn get<'a>(m: &'a Mapping, key: &str) -> Option<&'a Value> {
    m.get(key)
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn text_of(v: &Value) -> Option<String> {
    text(v).filter(|s| !s.trim().is_empty())
}

fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Sequence(items)) => items.iter().filter_map(text).collect(),
        Some(v) => text(v).into_iter().collect(),
        None => Vec::new(),
    }
}

fn scalar(v: &Value) -> Option<Scalar> {
    match v {
        Value::Bool(b) => Some(Scalar::Bool(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(Scalar::Int)
            .or_else(|| n.as_f64().map(Scalar::Float)),
        Value::String(s) => Some(Scalar::Text(s.clone())),
        _ => None,
    }
}

/// Seconds from compose and werft durations: 30s, 2m, 1m30s, 1h, or a bare number.
pub fn seconds(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    if let Ok(n) = raw.parse::<u32>() {
        return Some(n);
    }
    let mut total = 0f64;
    let mut num = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let mut unit = c.to_string();
        if c == 'm' && chars.peek() == Some(&'s') {
            unit.push(chars.next()?);
        }
        let n: f64 = num.parse().ok()?;
        num.clear();
        total += match unit.as_str() {
            "h" => n * 3600.0,
            "m" => n * 60.0,
            "s" => n,
            "ms" => n / 1000.0,
            _ => return None,
        };
    }
    if !num.is_empty() {
        return None;
    }
    Some(total.ceil() as u32)
}

fn timeout(secs: u32) -> u32 {
    secs.clamp(1, 600)
}

/// The path of an http URL on this machine, like /health from http://localhost:3000/health.
fn local_path(url: &str) -> Option<String> {
    let url = url.trim_matches(['"', '\'']);
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let host = host.split(':').next().unwrap_or_default();
    matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0").then(|| path.to_owned())
}

/// `${NAME}`, `$NAME` or `${NAME:-default}` when that is the whole value.
fn whole_reference(value: &str) -> Option<(String, Option<String>)> {
    let v = value.trim();
    if let Some(inner) = v.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        let (name, default) = match inner.split_once(":-").or_else(|| inner.split_once('-')) {
            Some((n, d)) => (n, Some(d.to_owned())),
            None => (inner, None),
        };
        return valid_env_key(name).then(|| (name.to_owned(), default));
    }
    let name = v.strip_prefix('$')?;
    valid_env_key(name).then(|| (name.to_owned(), None))
}

/// KEY=value lines of a .env file; comments and blank lines are skipped.
pub fn env_file_keys(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            let k = k.trim();
            let v = v.trim().trim_matches(['"', '\'']);
            valid_env_key(k).then(|| (k.to_owned(), v.to_owned()))
        })
        .collect()
}

const COMPOSE_TOP: &[&str] = &["services", "volumes", "name", "version"];
const COMPOSE_SERVICE: &[&str] = &[
    "image",
    "build",
    "command",
    "ports",
    "expose",
    "environment",
    "env_file",
    "volumes",
    "depends_on",
    "healthcheck",
    "deploy",
    "mem_limit",
    "cpus",
    "restart",
    "container_name",
];

struct ComposeCtx<'a> {
    vars: &'a BTreeMap<String, Var>,
    read: &'a dyn Fn(&str) -> Option<String>,
    notes: Vec<String>,
    secret_hint: BTreeSet<String>,
}

/// Translates a compose file. `vars` are values compose would read from `.env` or werft answers.
pub fn from_compose(
    source: &str,
    project: &str,
    vars: &BTreeMap<String, Var>,
    read: &dyn Fn(&str) -> Option<String>,
) -> Result<Converted, String> {
    let top = yaml(source, "compose file")?;
    let name = get(&top, "name")
        .and_then(text_of)
        .map(|n| clean_name(&n))
        .unwrap_or_else(|| clean_name(project));
    let Some(Value::Mapping(services)) = get(&top, "services") else {
        return Err("the compose file has no services".into());
    };
    let mut cx = ComposeCtx {
        vars,
        read,
        notes: Vec::new(),
        secret_hint: BTreeSet::new(),
    };
    for (k, _) in &top {
        let k = text(k).unwrap_or_default();
        if !COMPOSE_TOP.contains(&k.as_str()) && !k.starts_with("x-") {
            cx.notes.push(format!(
                "left out the top-level '{k}' section, berth has no equivalent"
            ));
        }
    }

    let mut renamed = BTreeMap::new();
    for (k, _) in services {
        let raw = text(k).unwrap_or_default();
        let clean = clean_name(&raw);
        if clean != raw {
            cx.notes.push(format!(
                "service '{raw}' is called '{clean}' here, and other services reach it by that name"
            ));
        }
        renamed.insert(raw, clean);
    }

    let mut out = BTreeMap::new();
    for (k, v) in services {
        let raw = text(k).unwrap_or_default();
        let Value::Mapping(svc) = v else {
            return Err(format!("service '{raw}' is not a map"));
        };
        let s = compose_service(&mut cx, &renamed[&raw], svc, &renamed);
        out.insert(renamed[&raw].clone(), s);
    }
    let mut used_host_ports = BTreeSet::new();
    for (svc, s) in out.iter_mut() {
        if let Some(h) = s.host_port
            && !used_host_ports.insert(h)
        {
            cx.notes.push(format!(
                "'{svc}' wanted host port {h} as well; berth picks another one for it"
            ));
            s.host_port = None;
        }
        s.ports.retain(|p| {
            let free = p.udp || used_host_ports.insert(p.host);
            if !free {
                cx.notes
                    .push(format!("{svc}: left out port {p}, its host port is taken"));
            }
            free
        });
    }
    if !cx.secret_hint.is_empty() {
        let cmds: Vec<String> = cx
            .secret_hint
            .iter()
            .map(|k| format!("berth secrets set {name} {k}"))
            .collect();
        cx.notes.push(format!(
            "set the secrets before berth up: {}",
            cmds.join(", ")
        ));
    }
    Ok(Converted {
        file: BerthFile {
            schema: SCHEMA_VERSION,
            name,
            services: out,
        },
        source: "Made from compose.yml by berth.".into(),
        notes: cx.notes,
        extra_files: Vec::new(),
    })
}

fn compose_service(
    cx: &mut ComposeCtx,
    svc: &str,
    m: &Mapping,
    renamed: &BTreeMap<String, String>,
) -> Service {
    let mut s = Service::default();
    for (k, _) in m {
        let k = text(k).unwrap_or_default();
        if !COMPOSE_SERVICE.contains(&k.as_str()) && !k.starts_with("x-") {
            cx.notes.push(format!("{svc}: left out '{k}'"));
        }
    }
    if let Some(Value::String(r)) = get(m, "restart")
        && matches!(r.as_str(), "no" | "on-failure")
    {
        cx.notes.push(format!(
            "{svc}: restart: {r} is not kept; berth restarts the container unless you stop it"
        ));
    }

    match (get(m, "build"), get(m, "image")) {
        (Some(b), image) => {
            s.build = compose_build(cx, svc, b);
            if image.is_some() {
                cx.notes.push(format!(
                    "{svc}: built from source, so its image name is not used"
                ));
            }
        }
        (None, Some(img)) => s.image = text(img),
        (None, None) => cx
            .notes
            .push(format!("{svc}: has neither image nor build; add one")),
    }

    s.command = match get(m, "command") {
        Some(Value::String(c)) => Some(Command::Shell(c.clone())),
        Some(Value::Sequence(_)) => Some(Command::Exec(strings(get(m, "command")))),
        _ => None,
    };

    compose_ports(cx, svc, m, &mut s);
    compose_env(cx, svc, m, &mut s);
    compose_volumes(cx, svc, m, &mut s);

    s.depends_on = match get(m, "depends_on") {
        Some(Value::Mapping(d)) => d.keys().filter_map(text).collect(),
        other => strings(other),
    }
    .into_iter()
    .map(|d| renamed.get(&d).cloned().unwrap_or_else(|| clean_name(&d)))
    .collect();

    if let Some(Value::Mapping(h)) = get(m, "healthcheck") {
        compose_health(cx, svc, h, &mut s);
    }
    compose_resources(cx, svc, m, &mut s);
    s
}

fn compose_build(cx: &mut ComposeCtx, svc: &str, b: &Value) -> Option<Build> {
    match b {
        Value::String(c) => Some(Build::Context(c.clone())),
        Value::Mapping(b) => {
            for (k, _) in b {
                let k = text(k).unwrap_or_default();
                if !matches!(k.as_str(), "context" | "dockerfile" | "args") {
                    cx.notes.push(format!("{svc}: left out build.{k}"));
                }
            }
            let mut args = BTreeMap::new();
            match get(b, "args") {
                Some(Value::Mapping(a)) => {
                    for (k, v) in a {
                        if let (Some(k), Some(v)) = (text(k), scalar(v)) {
                            args.insert(k, v);
                        }
                    }
                }
                other => {
                    for kv in strings(other) {
                        if let Some((k, v)) = kv.split_once('=') {
                            args.insert(k.to_owned(), Scalar::Text(v.to_owned()));
                        }
                    }
                }
            }
            Some(Build::Full(BuildSpec {
                context: get(b, "context")
                    .and_then(text)
                    .unwrap_or_else(|| ".".into()),
                dockerfile: get(b, "dockerfile").and_then(text),
                args,
            }))
        }
        _ => None,
    }
}

/// (host port, container port) from "80", "8080:80", "127.0.0.1:8080:80" or the long form.
fn compose_port(v: &Value) -> Result<(Option<u16>, u16), String> {
    match v {
        Value::Number(n) => n
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .map(|p| (None, p))
            .ok_or_else(|| n.to_string()),
        Value::String(s) => {
            let (spec, proto) = s.split_once('/').unwrap_or((s, "tcp"));
            if proto != "tcp" {
                return Err(s.clone());
            }
            let parts: Vec<&str> = spec.rsplitn(3, ':').collect();
            let num = |x: &str| x.parse::<u16>().ok();
            match parts.as_slice() {
                [c] => num(c).map(|c| (None, c)),
                [c, h] | [c, h, _] => num(c).map(|c| (num(h), c)),
                _ => None,
            }
            .ok_or_else(|| s.clone())
        }
        Value::Mapping(m) => {
            if get(m, "protocol")
                .and_then(text)
                .is_some_and(|p| p != "tcp")
            {
                return Err("a udp port".into());
            }
            let target = get(m, "target")
                .and_then(text)
                .and_then(|t| t.parse().ok())
                .ok_or("a port without target")?;
            let published = get(m, "published")
                .and_then(text)
                .and_then(|p| p.parse().ok());
            Ok((published, target))
        }
        _ => Err("?".into()),
    }
}

/// The same port as an entry of `ports`, if compose names the host port.
fn compose_extra(v: &Value) -> Option<Port> {
    match v {
        Value::String(s) if s.contains(':') => s.parse().ok(),
        Value::Mapping(m) => {
            let field = |k| get(m, k).and_then(text);
            let ip = field("host_ip").map_or(String::new(), |ip| format!("{ip}:"));
            let proto = field("protocol").unwrap_or_else(|| "tcp".into());
            format!("{ip}{}:{}/{proto}", field("published")?, field("target")?)
                .parse()
                .ok()
        }
        _ => None,
    }
}

fn compose_ports(cx: &mut ComposeCtx, svc: &str, m: &Mapping, s: &mut Service) {
    let mut ports = Vec::new();
    if let Some(Value::Sequence(items)) = get(m, "ports") {
        for p in items {
            match (compose_port(p), compose_extra(p)) {
                (Ok(p), _) if ports.is_empty() => ports.push(p),
                (_, Some(extra)) => s.ports.push(extra),
                (Ok((_, c)), None) => cx.notes.push(format!(
                    "{svc}: port {c} has no fixed host port, so it stays reachable only inside the project"
                )),
                (Err(raw), None) => cx.notes.push(format!("{svc}: left out port {raw}")),
            }
        }
    }
    if let Some((host, port)) = ports.first() {
        s.port = Some(*port);
        s.host_port = host.filter(|h| *h != 80);
        if *host == Some(80) {
            cx.notes.push(format!(
                "{svc}: host port 80 belongs to berth's proxy, which serves the app by name; berth picks another port for direct access"
            ));
        }
        s.expose = Expose::Local;
        return;
    }
    if s.ports.is_empty() {
        s.expose = Expose::Internal;
    }
    if let Some(p) = strings(get(m, "expose"))
        .first()
        .and_then(|p| p.split('/').next()?.parse().ok())
    {
        s.port = Some(p);
    }
}

fn compose_env(cx: &mut ComposeCtx, svc: &str, m: &Mapping, s: &mut Service) {
    let mut pairs: Vec<(String, Option<Value>)> = Vec::new();
    match get(m, "environment") {
        Some(Value::Mapping(e)) => {
            for (k, v) in e {
                if let Some(k) = text(k) {
                    pairs.push((k, (!v.is_null()).then(|| v.clone())));
                }
            }
        }
        other => {
            for kv in strings(other) {
                match kv.split_once('=') {
                    Some((k, v)) => pairs.push((k.into(), Some(Value::String(v.into())))),
                    None => pairs.push((kv, None)),
                }
            }
        }
    }
    let mut substituted = false;
    for (key, value) in pairs {
        if !valid_env_key(&key) {
            cx.notes.push(format!(
                "{svc}: left out variable '{key}', berth cannot name it"
            ));
            continue;
        }
        let Some(value) = value else {
            match cx.vars.get(&key) {
                Some(Var::Secret) => add_secret(cx, s, &key),
                Some(Var::Value(v)) => {
                    s.env.insert(key, Scalar::Text(v.clone()));
                }
                None => cx.notes.push(format!(
                    "{svc}: {key} takes its value from the shell in compose; set it in berth.yml"
                )),
            }
            continue;
        };
        let raw = text(&value).unwrap_or_default();
        if let Some((var, default)) = whole_reference(&raw) {
            match (cx.vars.get(&var), default) {
                (Some(Var::Secret), _) if var == key => add_secret(cx, s, &key),
                (Some(Var::Secret), _) => {
                    add_secret(cx, s, &key);
                    cx.notes.push(format!(
                        "{svc}: {key} had the value of {var} in compose; set the secret {key} to the same value"
                    ));
                }
                (Some(Var::Value(v)), _) => {
                    s.env.insert(key, Scalar::Text(v.clone()));
                }
                (None, Some(v)) => {
                    s.env.insert(key, Scalar::Text(v));
                }
                (None, None) => cx.notes.push(format!(
                    "{svc}: {key} is \"{raw}\", which compose fills in from outside; set the value in berth.yml"
                )),
            }
            continue;
        }
        if raw.contains("${") {
            substituted = true;
        }
        if let Some(v) = scalar(&value) {
            s.env.insert(key, v);
        }
    }
    if substituted {
        cx.notes.push(format!(
            "{svc}: some values contain ${{...}}; berth passes them on as written"
        ));
    }
    let files: Vec<String> = match get(m, "env_file") {
        Some(Value::Sequence(items)) => items
            .iter()
            .filter_map(|i| match i {
                Value::Mapping(p) => get(p, "path").and_then(text),
                v => text(v),
            })
            .collect(),
        other => strings(other),
    };
    for path in files {
        match (cx.read)(&path) {
            Some(content) => {
                for (k, _) in env_file_keys(&content) {
                    if !s.env.contains_key(&k) {
                        add_secret(cx, s, &k);
                    }
                }
            }
            None => cx.notes.push(format!(
                "{svc}: could not read {path}; add its variables to env or secrets"
            )),
        }
    }
}

fn add_secret(cx: &mut ComposeCtx, s: &mut Service, key: &str) {
    if !s.secrets.iter().any(|k| k == key) {
        s.secrets.push(key.to_owned());
    }
    cx.secret_hint.insert(key.to_owned());
}

fn compose_volumes(cx: &mut ComposeCtx, svc: &str, m: &Mapping, s: &mut Service) {
    let Some(Value::Sequence(items)) = get(m, "volumes") else {
        return;
    };
    for item in items {
        let (source, target, kind) = match item {
            Value::String(v) => {
                let mut parts = v.splitn(3, ':');
                let a = parts.next().unwrap_or_default().to_owned();
                match parts.next() {
                    Some(t) => (Some(a), t.to_owned(), None),
                    None => (None, a, None),
                }
            }
            Value::Mapping(v) => (
                get(v, "source").and_then(text),
                get(v, "target").and_then(text).unwrap_or_default(),
                get(v, "type").and_then(text),
            ),
            _ => continue,
        };
        if !target.starts_with('/') {
            cx.notes.push(format!(
                "{svc}: left out a volume without an absolute target path"
            ));
            continue;
        }
        if let Some(k) = kind.as_deref().filter(|k| *k != "volume" && *k != "bind") {
            cx.notes
                .push(format!("{svc}: left out the {k} mount at {target}"));
            continue;
        }
        let name = match &source {
            Some(src) if src.starts_with(['.', '/', '~']) => {
                let base = src
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("data");
                let name = clean_name(base);
                cx.notes.push(format!(
                    "{svc}: the folder {src} became the volume '{name}'; berth does not mount host folders, so copy its files in yourself"
                ));
                name
            }
            Some(src) => clean_name(src),
            None => {
                let base = target
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("data");
                let name = clean_name(base);
                cx.notes.push(format!(
                    "{svc}: the anonymous volume at {target} became the named volume '{name}'"
                ));
                name
            }
        };
        if s.volumes.values().any(|t| t == &target) {
            continue;
        }
        let mut unique = name.clone();
        let mut n = 2;
        while s.volumes.contains_key(&unique) {
            unique = format!("{name}-{n}");
            n += 1;
        }
        s.volumes.insert(unique, target);
    }
}

fn compose_health(cx: &mut ComposeCtx, svc: &str, h: &Mapping, s: &mut Service) {
    if get(h, "disable").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let test = strings(get(h, "test")).join(" ");
    let Some(path) = test.split_whitespace().find_map(local_path) else {
        if !test.is_empty() {
            cx.notes.push(format!(
                "{svc}: left out the health check '{test}'; berth checks with an HTTP GET"
            ));
        }
        return;
    };
    if s.port.is_none() || s.expose == Expose::Internal {
        cx.notes.push(format!(
            "{svc}: left out the health check, berth checks only services with a published port"
        ));
        return;
    }
    let dur = |k: &str| get(h, k).and_then(text).and_then(|d| seconds(&d));
    let retries = get(h, "retries").and_then(Value::as_u64).unwrap_or(3) as u32;
    let total = dur("start_period").unwrap_or(0) + dur("interval").unwrap_or(10) * retries;
    s.health = Some(Health {
        http: path,
        timeout: timeout(total.max(30)),
    });
}

fn compose_resources(cx: &mut ComposeCtx, svc: &str, m: &Mapping, s: &mut Service) {
    let deploy = get(m, "deploy").and_then(Value::as_mapping);
    let limits = deploy
        .and_then(|d| get(d, "resources"))
        .and_then(Value::as_mapping)
        .and_then(|r| get(r, "limits"))
        .and_then(Value::as_mapping);
    if let Some(r) = deploy
        .and_then(|d| get(d, "replicas"))
        .and_then(Value::as_u64)
        .filter(|r| *r != 1)
    {
        cx.notes.push(format!(
            "{svc}: runs one container; replicas: {r} is left out"
        ));
    }
    let memory = limits
        .and_then(|l| get(l, "memory"))
        .or_else(|| get(m, "mem_limit"))
        .and_then(text)
        .map(|v| v.to_lowercase());
    let cpus = limits
        .and_then(|l| get(l, "cpus"))
        .or_else(|| get(m, "cpus"))
        .and_then(text)
        .and_then(|c| c.parse::<f64>().ok());
    if memory.is_some() || cpus.is_some() {
        s.resources = Some(Resources { memory, cpus });
    }
}

const WERFT_IGNORED: &[&str] = &["source", "update", "hooks", "requires"];
const WERFT_KNOWN: &[&str] = &[
    "schema",
    "name",
    "description",
    "questions",
    "config",
    "shared",
    "install",
    "runtime",
    "health",
];

struct Question {
    id: String,
    env: String,
    kind: String,
    default: Option<String>,
    secret: bool,
    generate: Option<String>,
    optional: bool,
    conditional: bool,
}

fn questions(m: &Mapping) -> Vec<Question> {
    let Some(Value::Sequence(items)) = get(m, "questions") else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_mapping)
        .filter_map(|q| {
            let id = get(q, "id").and_then(text)?;
            let kind = get(q, "type")
                .and_then(text)
                .unwrap_or_else(|| "string".into());
            Some(Question {
                env: get(q, "env")
                    .and_then(text)
                    .unwrap_or_else(|| env_name(&id)),
                secret: kind == "password"
                    || get(q, "secret").and_then(Value::as_bool) == Some(true),
                default: get(q, "default").and_then(text),
                generate: get(q, "generate").and_then(text),
                optional: get(q, "optional").and_then(Value::as_bool) == Some(true),
                conditional: get(q, "when").is_some(),
                id,
                kind,
            })
        })
        .collect()
}

/// Replaces werft placeholders: `{{ .werft_shared }}` and friends become paths in the container,
/// answers become `${ENV}` for the shell. Returns the text and whether a placeholder was left.
fn placeholders(raw: &str, name: &str, qs: &[Question], root: &str) -> (String, bool) {
    let mut out = String::new();
    let mut rest = raw;
    let mut left = false;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("}}") else {
            out.push_str(&rest[start..]);
            return (out, true);
        };
        let inner = rest[start + 2..start + end].trim();
        let key = inner.strip_prefix('.').unwrap_or(inner);
        match key {
            "werft_shared" | "werft_current" => out.push_str(root),
            "werft_app" => out.push_str(name),
            k => match qs.iter().find(|q| q.id == k) {
                Some(q) => out.push_str(&format!("${{{}}}", q.env)),
                None => {
                    out.push_str(&rest[start..start + end + 2]);
                    left = true;
                }
            },
        }
        rest = &rest[start + end + 2..];
    }
    out.push_str(rest);
    (out, left)
}

/// Fills answers in with their defaults, for values that are read without a shell.
fn with_defaults(raw: &str, qs: &[Question]) -> String {
    let mut out = raw.to_owned();
    for q in qs {
        if let Some(d) = &q.default {
            out = out.replace(&format!("${{{}}}", q.env), d);
        }
    }
    out
}

const APP_DIR: &str = "/app";

/// Translates a werft.yml. `read` loads files from the project, for a compose runtime.
pub fn from_werft(
    source: &str,
    read: &dyn Fn(&str) -> Option<String>,
) -> Result<Converted, String> {
    let m = yaml(source, "werft.yml")?;
    let name = clean_name(
        &get(&m, "name")
            .and_then(text_of)
            .ok_or("werft.yml has no name")?,
    );
    let qs = questions(&m);
    let runtime = get(&m, "runtime").and_then(Value::as_mapping);
    let kind = runtime
        .and_then(|r| get(r, "type"))
        .and_then(text)
        .unwrap_or_else(|| "systemd".into());
    let mut notes = Vec::new();

    let mut werft_only = Vec::new();
    for (k, _) in &m {
        let k = text(k).unwrap_or_default();
        if WERFT_IGNORED.contains(&k.as_str()) {
            werft_only.push(k);
        } else if !WERFT_KNOWN.contains(&k.as_str()) {
            notes.push(format!("left out '{k}'"));
        }
    }
    if !werft_only.is_empty() {
        notes.push(format!(
            "werft's {} sections are not used by berth",
            werft_only.join(", ")
        ));
    }

    let mut vars = BTreeMap::new();
    let mut secrets = Vec::new();
    let mut env = BTreeMap::new();
    for q in &qs {
        if let Some(g) = &q.generate {
            let n = g
                .strip_prefix("random(")
                .and_then(|r| r.strip_suffix(')'))
                .unwrap_or("32");
            notes.push(format!(
                "{} was generated by werft; make one with: openssl rand -hex {n} | berth secrets set {name} {}",
                q.env, q.env
            ));
        }
        if q.secret || q.generate.is_some() {
            vars.insert(q.env.clone(), Var::Secret);
            secrets.push(q.env.clone());
            if q.conditional {
                notes.push(format!(
                    "werft asks for {} only under a condition; berth up needs it set, or remove it from secrets",
                    q.env
                ));
            }
            continue;
        }
        match &q.default {
            Some(d) => {
                vars.insert(q.env.clone(), Var::Value(d.clone()));
                env.insert(q.env.clone(), Scalar::Text(d.clone()));
                if q.conditional {
                    notes.push(format!(
                        "{} is only asked under a condition in werft; here it is always {d}",
                        q.env
                    ));
                }
            }
            None if q.optional => {}
            None => notes.push(format!(
                "question '{}' has no default; add {} to env in berth.yml",
                q.id, q.env
            )),
        }
    }

    let config = get(&m, "config").and_then(Value::as_mapping);
    if let Some(Value::Mapping(ce)) = config.and_then(|c| get(c, "env")) {
        for (k, v) in ce {
            let (Some(k), Some(v)) = (text(k), text(v)) else {
                continue;
            };
            let (value, left) = placeholders(&v, &name, &qs, APP_DIR);
            let value = with_defaults(&value, &qs);
            if left || value.contains("${") {
                notes.push(format!(
                    "config.env {k} uses an answer ({v}); berth passes it on as written, so set the final value"
                ));
            }
            env.insert(k, Scalar::Text(value));
        }
    }
    if config.and_then(|c| get(c, "templates")).is_some() {
        notes.push(
            "config.templates are not rendered by berth; bake the files into the image or use env"
                .into(),
        );
    }

    let shared: BTreeMap<String, String> = strings(get(&m, "shared"))
        .iter()
        .map(|d| (clean_name(d), format!("{APP_DIR}/{}", d.trim_matches('/'))))
        .collect();

    let health = get(&m, "health").and_then(Value::as_mapping);
    let health_path = health
        .and_then(|h| get(h, "http"))
        .and_then(text)
        .and_then(|u| {
            local_path(&with_defaults(
                &placeholders(&u, &name, &qs, APP_DIR).0,
                &qs,
            ))
        });
    if health.and_then(|h| get(h, "cmd")).is_some() {
        notes.push("health.cmd is left out; berth checks with an HTTP GET".into());
    }
    let health_timeout = health
        .and_then(|h| get(h, "timeout"))
        .and_then(text)
        .and_then(|t| seconds(&t))
        .map_or(30, timeout);

    match kind.as_str() {
        "compose" => {
            let file = runtime
                .and_then(|r| get(r, "compose"))
                .and_then(Value::as_mapping)
                .and_then(|c| get(c, "file"))
                .and_then(text)
                .unwrap_or_else(|| "docker-compose.yml".into());
            let compose = read(&file).ok_or(format!(
                "werft.yml runs {file}, which is not in the project"
            ))?;
            let mut c = from_compose(&compose, &name, &vars, read)?;
            c.file.name = name;
            if !shared.is_empty() {
                notes.push(
                    "shared folders are not mounted into compose services; use named volumes there"
                        .into(),
                );
            }
            if let Some(path) = health_path {
                notes.push(format!(
                    "werft checked {path}; add health: {{ http: {path} }} to the service that answers it"
                ));
            }
            for k in env.keys() {
                if !c.file.services.values().any(|s| s.env.contains_key(k)) {
                    notes.push(format!(
                        "{k} was in werft's .env file; add it to the services that need it"
                    ));
                }
            }
            notes.append(&mut c.notes);
            c.notes = notes;
            c.source = "Made from werft.yml and its compose file by berth.".into();
            Ok(c)
        }
        "systemd" | "screen" => {
            let r = runtime
                .and_then(|r| get(r, kind.as_str()))
                .and_then(Value::as_mapping);
            let exec = match (kind.as_str(), r.and_then(|r| get(r, "exec")).and_then(text)) {
                ("screen", Some(e)) => format!("sh {e}"),
                ("screen", None) => "sh ./start.sh".into(),
                (_, Some(e)) => e,
                _ => return Err("runtime.systemd.exec is missing in werft.yml".into()),
            };
            let (exec, left) = placeholders(&exec, &name, &qs, APP_DIR);
            if left {
                notes.push(
                    "the start command uses werft placeholders berth cannot fill; check CMD in Dockerfile.berth"
                        .into(),
                );
            }
            if r.and_then(|r| get(r, "user")).is_some() {
                notes.push(
                    "werft ran the app as its own user; Dockerfile.berth runs it as root unless you add USER"
                        .into(),
                );
            }

            let port = qs
                .iter()
                .find(|q| q.kind == "port")
                .and_then(|q| q.default.as_deref()?.parse().ok())
                .or_else(|| {
                    get(&m, "requires")
                        .and_then(Value::as_mapping)
                        .map(|r| strings(get(r, "ports")))
                        .unwrap_or_default()
                        .iter()
                        .find(|p| !p.ends_with("/udp"))
                        .and_then(|p| p.trim_end_matches("/tcp").parse().ok())
                });
            if port.is_none() {
                notes.push("no port found; add port: to the service if it serves HTTP".into());
            }
            let dockerfile = werft_dockerfile(&m, &qs, &env, &name, &exec, port);
            let service = Service {
                build: Some(Build::Full(BuildSpec {
                    context: ".".into(),
                    dockerfile: Some("Dockerfile.berth".into()),
                    args: BTreeMap::new(),
                })),
                port,
                env,
                secrets,
                volumes: shared,
                health: health_path.filter(|_| port.is_some()).map(|http| Health {
                    http,
                    timeout: health_timeout,
                }),
                ..Service::default()
            };
            Ok(Converted {
                file: BerthFile {
                    schema: SCHEMA_VERSION,
                    name,
                    services: BTreeMap::from([("app".into(), service)]),
                },
                source: "Made from werft.yml by berth; the install steps are in Dockerfile.berth."
                    .into(),
                notes,
                extra_files: vec![("Dockerfile.berth".into(), dockerfile)],
            })
        }
        "none" => Err("werft.yml has runtime: none, so there is nothing for berth to run".into()),
        other => Err(format!(
            "werft.yml has runtime: {other}, which berth does not know"
        )),
    }
}

fn base_image(m: &Mapping, steps: &[String]) -> &'static str {
    let commands = get(m, "requires")
        .and_then(Value::as_mapping)
        .map(|r| strings(get(r, "commands")))
        .unwrap_or_default();
    let has = |p: &str| {
        commands.iter().any(|c| c.starts_with(p)) || steps.iter().any(|s| s.starts_with(p))
    };
    if has("python") {
        "python:3.13-slim"
    } else if has("node") || has("npm") || has("npx") {
        "node:22-slim"
    } else if has("go ") || commands.iter().any(|c| c.starts_with("go")) {
        "golang:1.24"
    } else if has("java") {
        "eclipse-temurin:21"
    } else {
        "debian:12-slim"
    }
}

fn werft_dockerfile(
    m: &Mapping,
    qs: &[Question],
    env: &BTreeMap<String, Scalar>,
    name: &str,
    exec: &str,
    port: Option<u16>,
) -> String {
    let mut steps = Vec::new();
    if let Some(Value::Sequence(items)) = get(m, "install") {
        for i in items {
            let (run, dir) = match i {
                Value::String(s) => (s.clone(), None),
                Value::Mapping(s) => (
                    get(s, "run").and_then(text).unwrap_or_default(),
                    get(s, "dir").and_then(text),
                ),
                _ => continue,
            };
            let (run, _) = placeholders(&run, name, qs, APP_DIR);
            steps.push(match dir {
                Some(d) => format!("cd {d} && {run}"),
                None => run,
            });
        }
    }
    let apt = get(m, "requires")
        .and_then(Value::as_mapping)
        .map(|r| strings(get(r, "apt")))
        .unwrap_or_default();

    let mut d = format!(
        "# Made by berth from the install steps in werft.yml.\nFROM {}\n",
        base_image(m, &steps)
    );
    if !apt.is_empty() {
        d.push_str(&format!(
            "RUN apt-get update && apt-get install -y --no-install-recommends {} && rm -rf /var/lib/apt/lists/*\n",
            apt.join(" ")
        ));
    }
    d.push_str(&format!("WORKDIR {APP_DIR}\n"));
    for (k, v) in env {
        d.push_str(&format!("ENV {k}={}\n", quote(&v.to_string())));
    }
    d.push_str("COPY . .\n");
    for s in steps {
        d.push_str(&format!("RUN {s}\n"));
    }
    if let Some(p) = port {
        d.push_str(&format!("EXPOSE {p}\n"));
    }
    d.push_str(&format!(
        "CMD [\"/bin/sh\", \"-c\", {}]\n",
        json_string(&format!("exec {exec}"))
    ));
    d
}

fn quote(v: &str) -> String {
    if !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
    {
        v.to_owned()
    } else {
        json_string(v)
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One service built from the Dockerfile, with the port from its first EXPOSE.
pub fn from_dockerfile(text: &str, project: &str, dockerfile: &str) -> Converted {
    let port = text.lines().find_map(|l| {
        let l = l.trim();
        let rest = l
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("expose "))
            .map(|_| &l[7..])?;
        rest.split_whitespace()
            .find_map(|p| p.trim_end_matches("/tcp").parse::<u16>().ok())
    });
    let mut notes = Vec::new();
    if port.is_none() {
        notes.push("the Dockerfile has no EXPOSE; add port: if the service serves HTTP".into());
    }
    let build = if dockerfile == "Dockerfile" {
        Build::Context(".".into())
    } else {
        Build::Full(BuildSpec {
            context: ".".into(),
            dockerfile: Some(dockerfile.into()),
            args: BTreeMap::new(),
        })
    };
    Converted {
        file: BerthFile {
            schema: SCHEMA_VERSION,
            name: clean_name(project),
            services: BTreeMap::from([(
                "web".into(),
                Service {
                    build: Some(build),
                    port,
                    ..Service::default()
                },
            )]),
        },
        source: format!("Made from {dockerfile} by berth."),
        notes,
        extra_files: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<String> {
        None
    }

    fn roundtrip(c: &Converted) -> BerthFile {
        let text = to_yaml(c);
        crate::parse(&text).unwrap_or_else(|p| panic!("{text}\n{p:?}"))
    }

    #[test]
    fn names_and_durations() {
        assert_eq!(clean_name("My_App"), "my-app");
        assert_eq!(clean_name("2fa"), "app-2fa");
        assert_eq!(clean_name("--"), "app");
        assert_eq!(seconds("1m30s"), Some(90));
        assert_eq!(seconds("2m"), Some(120));
        assert_eq!(seconds("500ms"), Some(1));
        assert_eq!(seconds("soon"), None);
        assert_eq!(
            local_path("http://localhost:3000/healthz"),
            Some("/healthz".into())
        );
        assert_eq!(local_path("http://example.com/x"), None);
    }

    #[test]
    fn compose_maps_what_berth_has_and_names_the_rest() {
        let compose = r#"
name: Wiki
services:
  wiki_app:
    build:
      context: .
      args: { MODE: prod }
    ports: ["127.0.0.1:3000:3000", "9229:9229", "5060:5060/udp", "7000", "8000-8010:8000-8010"]
    environment:
      DB_HOST: db
      DB_PASSWORD: ${DB_PASSWORD}
      LOG: ${LOG_LEVEL:-info}
    env_file: .env
    volumes: ["./uploads:/srv/uploads", "cache:/cache"]
    depends_on:
      db: { condition: service_healthy }
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost:3000/healthz"]
      interval: 10s
      retries: 5
    deploy:
      replicas: 2
      resources: { limits: { memory: 512M, cpus: "0.5" } }
    privileged: true
  db:
    image: postgres:17
    environment: [POSTGRES_PASSWORD]
    volumes: [pg:/var/lib/postgresql/data]
networks:
  default: {}
"#;
        let read =
            |p: &str| (p == ".env").then(|| "# comment\nAPI_TOKEN=abc\nDB_HOST=x\n".to_owned());
        let vars = BTreeMap::from([("DB_PASSWORD".to_owned(), Var::Secret)]);
        let c = from_compose(compose, "folder", &vars, &read).unwrap();
        let f = roundtrip(&c);
        assert_eq!(f.name, "wiki");
        let app = &f.services["wiki-app"];
        assert_eq!(app.port, Some(3000));
        assert_eq!(app.host_port, Some(3000));
        let ports: Vec<_> = app.ports.iter().map(Port::to_string).collect();
        assert_eq!(ports, ["9229:9229", "5060:5060/udp"]);
        assert_eq!(app.expose, Expose::Local);
        assert_eq!(app.env["DB_HOST"], Scalar::Text("db".into()));
        assert_eq!(app.env["LOG"], Scalar::Text("info".into()));
        assert_eq!(app.secrets, ["DB_PASSWORD", "API_TOKEN"]);
        assert_eq!(app.volumes["uploads"], "/srv/uploads");
        assert_eq!(app.volumes["cache"], "/cache");
        assert_eq!(app.depends_on, ["db"]);
        assert_eq!(app.health.as_ref().unwrap().http, "/healthz");
        assert_eq!(app.memory_bytes(), Some(512 * 1024 * 1024));
        assert_eq!(f.services["db"].expose, Expose::Internal);
        let notes = c.notes.join("\n");
        for expected in [
            "networks",
            "privileged",
            "replicas: 2",
            "port 7000 has no fixed host port",
            "left out port 8000-8010:8000-8010",
            "folder ./uploads",
            "POSTGRES_PASSWORD takes its value from the shell",
            "berth secrets set wiki API_TOKEN",
            "'wiki_app' is called 'wiki-app'",
        ] {
            assert!(
                notes.contains(expected),
                "missing '{expected}' in:\n{notes}"
            );
        }
    }

    #[test]
    fn werft_systemd_becomes_a_dockerfile() {
        let werft = r#"
schema: 1
name: notepad
requires:
  commands: [python3>=3.11]
  apt: [libpq5]
questions:
  - id: port
    type: port
    default: 8080
  - id: title
    default: Notepad
  - id: password
    type: password
  - id: secret_key
    type: password
    generate: random(48)
    env: FLASK_SECRET_KEY
config:
  env:
    DATA_DIR: "{{ .werft_shared }}/data"
shared: [data]
install:
  - python3 -m venv .venv
  - name: Packages
    run: .venv/bin/pip install -r requirements.txt
runtime:
  type: systemd
  systemd:
    exec: .venv/bin/gunicorn --bind 0.0.0.0:{{ .port }} notepad:app
    user: notepad
health:
  http: http://localhost:{{ .port }}/health
  timeout: 1m
source:
  channel: tags
"#;
        let c = from_werft(werft, &none).unwrap();
        let f = roundtrip(&c);
        let app = &f.services["app"];
        assert_eq!(f.name, "notepad");
        assert_eq!(app.port, Some(8080));
        assert_eq!(app.env["PORT"], Scalar::Text("8080".into()));
        assert_eq!(app.env["DATA_DIR"], Scalar::Text("/app/data".into()));
        assert_eq!(app.secrets, ["PASSWORD", "FLASK_SECRET_KEY"]);
        assert_eq!(app.volumes["data"], "/app/data");
        let h = app.health.as_ref().unwrap();
        assert_eq!((h.http.as_str(), h.timeout), ("/health", 60));
        let (name, docker) = &c.extra_files[0];
        assert_eq!(name, "Dockerfile.berth");
        assert!(docker.contains("FROM python:3.13-slim"), "{docker}");
        assert!(docker.contains("apt-get install -y --no-install-recommends libpq5"));
        assert!(docker.contains("RUN .venv/bin/pip install -r requirements.txt"));
        assert!(
            docker.contains(
                r#"CMD ["/bin/sh", "-c", "exec .venv/bin/gunicorn --bind 0.0.0.0:${PORT} notepad:app"]"#
            ),
            "{docker}"
        );
        let notes = c.notes.join("\n");
        assert!(
            notes.contains("openssl rand -hex 48 | berth secrets set notepad FLASK_SECRET_KEY"),
            "{notes}"
        );
        assert!(
            notes.contains("werft's requires, source sections"),
            "{notes}"
        );
        assert!(notes.contains("own user"));
    }

    #[test]
    fn werft_compose_reads_its_compose_file() {
        let werft = "schema: 1\nname: wiki\nquestions:\n  - id: db_password\n    type: password\n    generate: random(32)\n    env: POSTGRES_PASSWORD\nruntime:\n  type: compose\n  compose:\n    file: docker-compose.yml\nhealth:\n  http: http://localhost:3000/healthz\n";
        let compose = "services:\n  web:\n    image: wiki:2\n    ports: ['3000:3000']\n  db:\n    image: postgres:17\n    environment:\n      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD}\n";
        let read = |p: &str| (p == "docker-compose.yml").then(|| compose.to_owned());
        let c = from_werft(werft, &read).unwrap();
        let f = roundtrip(&c);
        assert_eq!(f.name, "wiki");
        assert_eq!(f.services["db"].secrets, ["POSTGRES_PASSWORD"]);
        assert!(c.notes.join("\n").contains("werft checked /healthz"));
        assert!(from_werft("schema: 1\nname: x\nruntime:\n  type: none\n", &none).is_err());
    }

    #[test]
    fn compose_leaves_port_80_to_the_proxy() {
        let text = "services:\n  web:\n    image: nginx\n    ports: ['80:80']\n";
        let c = from_compose(text, "site", &BTreeMap::new(), &none).unwrap();
        let web = &roundtrip(&c).services["web"];
        assert_eq!((web.port, web.host_port), (Some(80), None));
        assert!(c.notes[0].contains("host port 80"), "{:?}", c.notes);
    }

    #[test]
    fn dockerfile_port_comes_from_expose() {
        let c = from_dockerfile("FROM nginx\nEXPOSE 8080/tcp 9000\n", "Site", "Dockerfile");
        let f = roundtrip(&c);
        assert_eq!(f.name, "site");
        assert_eq!(f.services["web"].port, Some(8080));
        assert!(from_dockerfile("FROM x\n", "a", "Dockerfile").notes[0].contains("EXPOSE"));
    }
}
