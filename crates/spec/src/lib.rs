use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

pub mod convert;
mod port;

pub use port::Port;

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_APP_NAME: usize = 40;
const MIN_MEMORY: i64 = 6 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BerthFile {
    pub schema: u32,
    pub name: String,
    pub services: BTreeMap<String, Service>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<Build>,
    /// Installs a newer image as soon as the registry has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Command>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
    /// Published as they are, without the proxy, and open to other devices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    /// `ports` should be reachable from the internet, so berth checks that they are.
    #[serde(default, skip_serializing_if = "is_false")]
    pub public: bool,
    #[serde(default, skip_serializing_if = "Expose::is_local")]
    pub expose: Expose,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// Host names that send visitors to the first of `domains`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirects: Vec<String>,
    /// Serves this path under the names of the project's main service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strip_path: bool,
    /// User name → secret that holds the password.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub login: BTreeMap<String, String>,
    /// Response headers the proxy sets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Scalar>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volumes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Health>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Build {
    Context(String),
    Full(BuildSpec),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSpec {
    #[serde(default = "dot")]
    pub context: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, Scalar>,
}

fn is_false(b: &bool) -> bool {
    !b
}

fn dot() -> String {
    ".".into()
}

impl Build {
    pub fn context(&self) -> &str {
        match self {
            Build::Context(c) => c,
            Build::Full(b) => &b.context,
        }
    }

    pub fn dockerfile(&self) -> &str {
        match self {
            Build::Full(BuildSpec {
                dockerfile: Some(d),
                ..
            }) => d,
            _ => "Dockerfile",
        }
    }

    pub fn args(&self) -> BTreeMap<String, String> {
        match self {
            Build::Context(_) => BTreeMap::new(),
            Build::Full(b) => b
                .args
                .iter()
                .map(|(k, v)| (k.clone(), v.to_string()))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Command {
    Shell(String),
    Exec(Vec<String>),
}

impl Command {
    pub fn argv(&self) -> Vec<String> {
        match self {
            Command::Shell(s) => vec!["/bin/sh".into(), "-c".into(), s.clone()],
            Command::Exec(v) => v.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Expose {
    #[default]
    Local,
    /// Like local, and reachable from the local network by name.
    Lan,
    Internal,
}

impl Expose {
    pub fn is_local(&self) -> bool {
        *self == Expose::Local
    }

    /// Has a host port and a name on the proxy.
    pub fn published(self) -> bool {
        self != Expose::Internal
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Expose::Local => "local",
            Expose::Lan => "lan",
            Expose::Internal => "internal",
        }
    }

    pub fn parse(s: &str) -> Expose {
        match s {
            "internal" => Expose::Internal,
            "lan" => Expose::Lan,
            _ => Expose::Local,
        }
    }
}

/// YAML writes `PORT: 8080` and `DEBUG: true` without quotes; environment values are text anyway.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Scalar {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl fmt::Display for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scalar::Bool(b) => write!(f, "{b}"),
            Scalar::Int(i) => write!(f, "{i}"),
            Scalar::Float(x) => write!(f, "{x}"),
            Scalar::Text(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    pub http: String,
    #[serde(default = "default_timeout")]
    pub timeout: u32,
}

fn default_timeout() -> u32 {
    30
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
}

impl Service {
    pub fn env_text(&self) -> BTreeMap<String, String> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect()
    }

    pub fn memory_bytes(&self) -> Option<i64> {
        self.resources
            .as_ref()
            .and_then(|r| r.memory.as_deref())
            .and_then(parse_memory)
    }

    pub fn cpus(&self) -> Option<f64> {
        self.resources.as_ref().and_then(|r| r.cpus)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// 1-based; 0 when the place is unknown.
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            f.write_str(&self.message)
        } else {
            write!(f, "line {}: {}", self.line, self.message)
        }
    }
}

pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && name.len() <= MAX_APP_NAME
        && !name.ends_with('-')
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
}

pub const MAX_SERVICES: usize = 50;

/// A host name like notes.example.com, in lower case and without port or path.
pub fn valid_domain(host: &str) -> bool {
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
    };
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(label)
        && !host
            .rsplit('.')
            .next()
            .is_some_and(|t| t.chars().all(|c| c.is_ascii_digit()))
}

/// A host name a service can answer, also a wildcard like *.example.com.
pub fn valid_served_domain(host: &str) -> bool {
    valid_domain(host.strip_prefix("*.").unwrap_or(host))
}

/// A path like /api: no slash at the end, nothing that needs escaping.
pub fn valid_path(path: &str) -> bool {
    path.len() <= 200
        && path.strip_prefix('/').is_some_and(|p| {
            p.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c))
            })
        })
}

/// Response headers a service may not set: they belong to the connection or the body.
const FIXED_HEADERS: [&str; 9] = [
    "connection",
    "content-encoding",
    "content-length",
    "keep-alive",
    "proxy-authenticate",
    "set-cookie",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !FIXED_HEADERS.contains(&name.to_ascii_lowercase().as_str())
        && value.chars().all(|c| c == ' ' || c.is_ascii_graphic())
}

/// The service that gets the project's own name, out of the published ones without a `path`:
/// the only one, or the one called web or app.
pub fn main_service<'a>(services: &[&'a str]) -> Option<&'a str> {
    match services {
        [only] => Some(only),
        _ => ["web", "app"]
            .iter()
            .find_map(|n| services.iter().find(|s| *s == n).copied()),
    }
}

pub fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some('A'..='Z' | 'a'..='z' | '_'))
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn app_name(project: &str, service: &str) -> String {
    format!("{project}-{service}")
}

/// `512m`, `1g`, `256mb` or plain bytes, in powers of 1024.
pub fn parse_memory(text: &str) -> Option<i64> {
    let t = text.trim().to_ascii_lowercase();
    let t = t.strip_suffix('b').unwrap_or(&t);
    let (digits, factor) = match t.chars().last()? {
        'k' => (&t[..t.len() - 1], 1024),
        'm' => (&t[..t.len() - 1], 1024 * 1024),
        'g' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    let n: f64 = digits.trim().parse().ok()?;
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    Some((n * factor as f64) as i64)
}

pub fn parse(text: &str) -> Result<BerthFile, Vec<Problem>> {
    let file: BerthFile = serde_yaml_ng::from_str(text).map_err(|e| {
        let (line, column) = e.location().map_or((0, 0), |l| (l.line(), l.column()));
        vec![Problem {
            line,
            column,
            message: clean_serde_message(&e.to_string()),
        }]
    })?;
    let problems = check(&file, text);
    if problems.is_empty() {
        Ok(file)
    } else {
        Err(problems)
    }
}

fn clean_serde_message(msg: &str) -> String {
    let msg = match msg.rfind(" at line ") {
        Some(i) => &msg[..i],
        None => msg,
    };
    msg.replace(
        "data did not match any variant of untagged enum Build",
        "build must be a folder like . or a map with context, dockerfile and args",
    )
    .replace(
        "data did not match any variant of untagged enum Command",
        "command must be a string or a list of strings",
    )
    .replace(
        "data did not match any variant of untagged enum Scalar",
        "values must be text, numbers or true/false",
    )
}

struct Checker<'a> {
    text: &'a str,
    problems: Vec<Problem>,
}

impl Checker<'_> {
    fn at(&mut self, path: &[&str], message: impl Into<String>) {
        let (line, column) = locate(self.text, path);
        self.problems.push(Problem {
            line,
            column,
            message: message.into(),
        });
    }
}

pub fn check(file: &BerthFile, text: &str) -> Vec<Problem> {
    let mut c = Checker {
        text,
        problems: Vec::new(),
    };
    if file.schema != SCHEMA_VERSION {
        c.at(&["schema"], format!("schema must be {SCHEMA_VERSION}"));
    }
    if !valid_name(&file.name) {
        c.at(
            &["name"],
            "name must start with a-z, use only a-z, 0-9 and -, and not end with -",
        );
    }
    if file.services.is_empty() {
        c.at(&["services"], "add at least one service");
    }
    if file.services.len() > MAX_SERVICES {
        c.at(
            &["services"],
            format!("a project can have at most {MAX_SERVICES} services"),
        );
    }
    let mut host_ports: BTreeMap<u16, &str> = BTreeMap::new();
    let mut published: BTreeMap<(u16, bool), &str> = file
        .services
        .iter()
        .filter_map(|(k, s)| Some(((s.host_port?, false), k.as_str())))
        .collect();
    let mut domains: BTreeMap<&str, &str> = BTreeMap::new();
    let mut routed: BTreeMap<&str, &str> = BTreeMap::new();
    let candidates: Vec<&str> = file
        .services
        .iter()
        .filter(|(_, s)| s.port.is_some() && s.expose.published() && s.path.is_none())
        .map(|(k, _)| k.as_str())
        .collect();
    for (key, s) in &file.services {
        let k = key.as_str();
        if !valid_name(k) {
            c.at(
                &["services", k],
                format!("service name '{k}' must start with a-z and use only a-z, 0-9 and -"),
            );
        } else if app_name(&file.name, k).len() > MAX_APP_NAME {
            c.at(
                &["services", k],
                format!(
                    "'{}' is longer than {MAX_APP_NAME} characters; shorten name or service",
                    app_name(&file.name, k)
                ),
            );
        }
        match (&s.image, &s.build) {
            (Some(_), Some(_)) => c.at(
                &["services", k, "build"],
                "set either image or build, not both",
            ),
            (None, None) => c.at(
                &["services", k],
                format!("service '{k}' needs an image or a build"),
            ),
            (Some(img), None)
                if img.trim().is_empty() || img.trim().chars().any(char::is_whitespace) =>
            {
                c.at(
                    &["services", k, "image"],
                    "image must be a name like nginx:alpine",
                )
            }
            _ => {}
        }
        if let Some(b) = &s.build
            && (b.context().trim().is_empty() || b.dockerfile().trim().is_empty())
        {
            c.at(
                &["services", k, "build"],
                "build context and dockerfile cannot be empty",
            );
        }
        if let Some(Build::Full(b)) = &s.build {
            for key in b.args.keys().filter(|a| !valid_env_key(a)) {
                c.at(
                    &["services", k, "build", "args", key],
                    format!("'{key}' is not a valid build argument name"),
                );
            }
        }
        if s.port == Some(0) {
            c.at(&["services", k, "port"], "port must be between 1 and 65535");
        }
        if let Some(h) = s.host_port {
            if h == 0 {
                c.at(
                    &["services", k, "host_port"],
                    "host_port must be between 1 and 65535",
                );
            } else if s.port.is_none() {
                c.at(&["services", k, "host_port"], "host_port needs a port");
            } else if s.expose == Expose::Internal {
                c.at(
                    &["services", k, "host_port"],
                    "an internal service has no host_port",
                );
            } else if let Some(other) = host_ports.insert(h, k) {
                c.at(
                    &["services", k, "host_port"],
                    format!("host_port {h} is also used by '{other}'"),
                );
            }
        }
        if !s.ports.is_empty() && s.expose == Expose::Internal {
            c.at(
                &["services", k, "ports"],
                "an internal service publishes no ports",
            );
        }
        if s.public
            && s.ports
                .iter()
                .all(|p| p.ip.is_some_and(|ip| ip.is_loopback()))
        {
            c.at(
                &["services", k, "public"],
                "public needs ports that other devices reach",
            );
        }
        for p in &s.ports {
            if let Some(other) = published.insert((p.host, p.udp), k) {
                c.at(
                    &["services", k, "ports"],
                    format!("port {}/{} is already used by '{other}'", p.host, p.proto()),
                );
            }
        }
        if !s.domains.is_empty() && (s.port.is_none() || !s.expose.published()) {
            c.at(
                &["services", k, "domains"],
                "domains need a port and expose: local or lan",
            );
        }
        if s.expose == Expose::Lan && s.port.is_none() {
            c.at(&["services", k, "expose"], "expose: lan needs a port");
        }
        if !s.redirects.is_empty() && s.domains.iter().all(|d| d.starts_with("*.")) {
            c.at(
                &["services", k, "redirects"],
                "redirects go to the first of domains, so add one",
            );
        }
        let served = s.port.is_some() && s.expose.published();
        match &s.path {
            Some(_) if !served => c.at(
                &["services", k, "path"],
                "path needs a port and expose: local or lan",
            ),
            Some(p) if !valid_path(p) => c.at(
                &["services", k, "path"],
                format!("'{p}' is not a path like /api"),
            ),
            Some(p) => {
                if let Some(other) = routed.insert(p, k) {
                    c.at(
                        &["services", k, "path"],
                        format!("path {p} is already used by '{other}'"),
                    );
                } else if main_service(&candidates).is_none() {
                    c.at(
                        &["services", k, "path"],
                        "path needs a main service to sit under: one published service without a path, or one called web or app",
                    );
                }
            }
            None if s.strip_path => c.at(&["services", k, "strip_path"], "strip_path needs a path"),
            None => {}
        }
        if s.auto_update == Some(true) && s.build.is_some() {
            c.at(
                &["services", k, "auto_update"],
                "auto_update needs an image from a registry, not a build",
            );
        }
        if !s.login.is_empty() && !served {
            c.at(
                &["services", k, "login"],
                "login needs a port and expose: local or lan",
            );
        }
        for (user, secret) in &s.login {
            if user.is_empty()
                || user.len() > 100
                || !user.chars().all(|c| c.is_ascii_graphic() && c != ':')
            {
                c.at(
                    &["services", k, "login", user],
                    format!("'{user}' is not a user name: no spaces and no colon"),
                );
            }
            if !valid_env_key(secret) {
                c.at(
                    &["services", k, "login", user],
                    "login takes the name of a secret, like WEB_PASSWORD; set its value with berth secrets",
                );
            }
        }
        if !s.headers.is_empty() && !served {
            c.at(
                &["services", k, "headers"],
                "headers need a port and expose: local or lan",
            );
        }
        for (name, value) in &s.headers {
            if !valid_header(name, value) {
                c.at(
                    &["services", k, "headers", name],
                    format!("berth cannot set the header '{name}' to this value"),
                );
            }
        }
        for (d, field) in s
            .domains
            .iter()
            .map(|d| (d, "domains"))
            .chain(s.redirects.iter().map(|d| (d, "redirects")))
        {
            if !(valid_domain(d) || field == "domains" && valid_served_domain(d)) {
                c.at(
                    &["services", k, field],
                    format!("'{d}' is not a host name like notes.example.com"),
                );
            } else if d.ends_with(".localhost") {
                c.at(
                    &["services", k, field],
                    format!("'{d}': berth gives out the .localhost names itself"),
                );
            } else if let Some(other) = domains.insert(d, k) {
                c.at(
                    &["services", k, field],
                    format!("domain {d} is already used by '{other}'"),
                );
            }
        }
        if let Some(h) = &s.health {
            if s.port.is_none() || !s.expose.published() {
                c.at(
                    &["services", k, "health"],
                    "health needs a port and expose: local or lan",
                );
            }
            if !h.http.starts_with('/') {
                c.at(
                    &["services", k, "health", "http"],
                    "health.http must be a path like /health",
                );
            }
            if !(1..=600).contains(&h.timeout) {
                c.at(
                    &["services", k, "health", "timeout"],
                    "health.timeout must be 1 to 600 seconds",
                );
            }
        }
        for key in s.env.keys().filter(|e| !valid_env_key(e)) {
            c.at(
                &["services", k, "env", key],
                format!("'{key}' is not a valid variable name"),
            );
        }
        let mut seen = BTreeSet::new();
        for name in &s.secrets {
            if !valid_env_key(name) {
                c.at(
                    &["services", k, "secrets"],
                    format!("'{name}' is not a valid variable name"),
                );
            } else if !seen.insert(name) {
                c.at(
                    &["services", k, "secrets"],
                    format!("secret '{name}' is listed twice"),
                );
            } else if s.env.contains_key(name) {
                c.at(
                    &["services", k, "secrets"],
                    format!("'{name}' is both in env and in secrets"),
                );
            }
        }
        let mut paths = BTreeSet::new();
        for (vol, path) in &s.volumes {
            if !valid_name(vol) {
                c.at(
                    &["services", k, "volumes", vol],
                    format!("volume name '{vol}' must start with a-z and use only a-z, 0-9 and -"),
                );
            }
            if !path.starts_with('/') {
                c.at(
                    &["services", k, "volumes", vol],
                    format!("'{path}' must be an absolute path in the container"),
                );
            } else if !paths.insert(path.trim_end_matches('/')) {
                c.at(
                    &["services", k, "volumes", vol],
                    format!("{path} is mounted twice"),
                );
            }
        }
        for dep in &s.depends_on {
            if dep == key {
                c.at(
                    &["services", k, "depends_on"],
                    "a service cannot depend on itself",
                );
            } else if !file.services.contains_key(dep) {
                c.at(
                    &["services", k, "depends_on"],
                    format!("there is no service '{dep}'"),
                );
            }
        }
        if let Some(r) = &s.resources {
            if let Some(m) = &r.memory {
                match parse_memory(m) {
                    None => c.at(
                        &["services", k, "resources", "memory"],
                        "memory must look like 512m or 1g",
                    ),
                    Some(b) if b < MIN_MEMORY => c.at(
                        &["services", k, "resources", "memory"],
                        "memory must be at least 6m",
                    ),
                    _ => {}
                }
            }
            if let Some(cpus) = r.cpus
                && !(cpus > 0.0 && cpus <= 1024.0)
            {
                c.at(
                    &["services", k, "resources", "cpus"],
                    "cpus must be more than 0, like 0.5 or 2",
                );
            }
        }
        if let Some(Command::Exec(v)) = &s.command
            && v.is_empty()
        {
            c.at(
                &["services", k, "command"],
                "command cannot be an empty list",
            );
        }
    }
    if c.problems.is_empty()
        && let Err(cycle) = order(file)
    {
        c.at(
            &["services", &cycle[0], "depends_on"],
            format!("depends_on forms a loop: {}", cycle.join(" → ")),
        );
    }
    c.problems
}

/// Services so that each comes after the ones it depends on. Err holds a loop.
pub fn order(file: &BerthFile) -> Result<Vec<String>, Vec<String>> {
    fn visit(
        name: &str,
        file: &BerthFile,
        done: &mut Vec<String>,
        path: &mut Vec<String>,
    ) -> Result<(), Vec<String>> {
        if done.iter().any(|d| d == name) {
            return Ok(());
        }
        if let Some(i) = path.iter().position(|p| p == name) {
            let mut cycle = path[i..].to_vec();
            cycle.push(name.to_owned());
            return Err(cycle);
        }
        path.push(name.to_owned());
        if let Some(s) = file.services.get(name) {
            for dep in &s.depends_on {
                visit(dep, file, done, path)?;
            }
        }
        path.pop();
        done.push(name.to_owned());
        Ok(())
    }
    let mut done = Vec::new();
    for name in file.services.keys() {
        visit(name, file, &mut done, &mut Vec::new())?;
    }
    Ok(done)
}

/// Line and column of a key path in block-style YAML, or of the deepest parent found.
fn locate(text: &str, path: &[&str]) -> (usize, usize) {
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut best = (0, 0, 0);
    for (i, raw) in text.lines().enumerate() {
        let trimmed = raw.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('-') {
            continue;
        }
        let indent = raw.len() - trimmed.len();
        let Some(colon) = trimmed.find(':') else {
            continue;
        };
        let key = trimmed[..colon]
            .trim()
            .trim_matches(|c| c == '"' || c == '\'');
        while stack.last().is_some_and(|(d, _)| *d >= indent) {
            stack.pop();
        }
        stack.push((indent, key.to_owned()));
        let depth = stack
            .iter()
            .zip(path)
            .take_while(|((_, k), p)| k == *p)
            .count();
        if depth == stack.len() && depth > best.0 {
            best = (depth, i + 1, indent + 1);
            if depth == path.len() {
                break;
            }
        }
    }
    (best.1, best.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "\
schema: 1
name: notepad
services:
  web:
    build: .
    port: 8080
    health: { http: /health }
    env:
      TITLE: Team notes
      WORKERS: 4
      DEBUG: false
    secrets: [PASSWORD]
    volumes:
      data: /app/data
    depends_on: [db]
    resources: { memory: 512m, cpus: 0.5 }
  db:
    image: postgres:17
    port: 5432
    expose: internal
    volumes:
      pg: /var/lib/postgresql/data
";

    fn problems(text: &str) -> Vec<Problem> {
        parse(text).unwrap_err()
    }

    #[test]
    fn routing_fields_are_checked() {
        let file = |web: &str, api: &str| {
            format!(
                "schema: 1\nname: n\nservices:\n  web:\n    image: a\n    port: 80\n{web}  api:\n    image: a\n    port: 81\n{api}"
            )
        };
        parse(&file(
            "    domains: [a.example.com]\n    redirects: [www.a.example.com]\n    login: { ada: PW }\n    headers: { X-Frame-Options: DENY }\n",
            "    path: /api/v1\n    strip_path: true\n",
        ))
        .unwrap();
        for (web, api, message) in [
            ("    redirects: [w.a.example.com]\n", "", "first of domains"),
            (
                "    domains: [a.b.c]\n    redirects: [a.b.c]\n",
                "",
                "already used",
            ),
            ("", "    path: /api/\n", "is not a path like /api"),
            ("", "    path: /a/../b\n", "is not a path like /api"),
            ("", "    path: /\n", "is not a path like /api"),
            ("", "    strip_path: true\n", "needs a path"),
            ("", "    auto_update: true\n    build: .\n", "not a build"),
            (
                "",
                "    expose: internal\n    path: /api\n",
                "path needs a port",
            ),
            (
                "    path: /api\n",
                "    path: /api\n",
                "already used by 'api'",
            ),
            (
                "    path: /web\n",
                "    path: /api\n",
                "needs a main service",
            ),
            ("    login: { ada: my-pass }\n", "", "name of a secret"),
            ("    login: { 'a:b': PW }\n", "", "is not a user name"),
            (
                "    headers: { Content-Length: '1' }\n",
                "",
                "cannot set the header",
            ),
        ] {
            let p = problems(&file(web, api));
            assert!(
                p.iter().any(|p| p.message.contains(message) && p.line > 0),
                "{message}: {p:?}"
            );
        }
    }

    #[test]
    fn reads_a_full_file() {
        let f = parse(GOOD).unwrap();
        assert_eq!(f.name, "notepad");
        let web = &f.services["web"];
        assert_eq!(web.build.as_ref().unwrap().context(), ".");
        assert_eq!(web.env_text()["WORKERS"], "4");
        assert_eq!(web.env_text()["DEBUG"], "false");
        assert_eq!(web.memory_bytes(), Some(512 * 1024 * 1024));
        assert_eq!(f.services["db"].expose, Expose::Internal);
        assert_eq!(order(&f).unwrap(), ["db", "web"]);
    }

    #[test]
    fn unknown_keys_and_types_point_at_the_line() {
        let p = problems("schema: 1\nname: x\nservices:\n  web:\n    image: a\n    prot: 80\n");
        assert_eq!(p[0].line, 6);
        assert!(p[0].message.contains("prot"), "{}", p[0].message);

        let p = problems("schema: 1\nname: x\nservices:\n  web:\n    image: a\n    port: eighty\n");
        assert_eq!(p[0].line, 6);
    }

    #[test]
    fn wildcards_are_domains_but_not_redirects() {
        assert!(valid_served_domain("*.example.com"));
        for bad in [
            "*.com.",
            "*",
            "a.*.example.com",
            "*.*.example.com",
            "*example.com",
        ] {
            assert!(!valid_served_domain(bad), "{bad}");
        }
        let file = |d: &str, r: &str| {
            format!(
                "schema: 1\nname: x\nservices:\n  web:\n    image: a\n    port: 1\n    domains: [{d}]\n    redirects: [{r}]\n"
            )
        };
        let ok = |t: String| parse(&t).is_ok();
        assert!(ok(file("'*.example.com', example.com", "www.example.com")));
        assert!(!ok(file("example.com", "'*.example.com'")));
        assert!(!ok(file("'*.example.com'", "www.example.org")));
    }

    #[test]
    fn domains_are_host_names_used_once() {
        let file = |web: &str, api: &str| {
            format!(
                "schema: 1\nname: x\nservices:\n  api:\n    image: a\n    port: 1\n    domains: [{api}]\n  web:\n    image: a\n    port: 2\n    domains: [{web}]\n"
            )
        };
        assert!(parse(&file("notes.example.com", "api.example.com")).is_ok());
        for bad in [
            "http://a.example.com",
            "a.example.com:80",
            "A.example.com",
            "example",
            "10.0.0.1",
            "x.localhost",
            "api.example.com",
        ] {
            let p = problems(&file(&format!("'{bad}'"), "api.example.com"));
            assert_eq!((p.len(), p[0].line), (1, 11), "{bad}: {p:?}");
        }
        let p = problems(
            "schema: 1\nname: x\nservices:\n  web:\n    image: a\n    port: 2\n    expose: internal\n    domains: [a.example.com]\n",
        );
        assert!(p[0].message.contains("expose: local"));
    }

    #[test]
    fn build_args_need_variable_names() {
        let p = problems(
            "schema: 1\nname: x\nservices:\n  web:\n    build:\n      args:\n        BUILD_MODE: prod\n        BAD-KEY: x\n",
        );
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0].line, 8);
        assert!(p[0].message.contains("BAD-KEY"));
    }

    #[test]
    fn extra_ports_are_read_and_checked() {
        let f = parse("schema: 1\nname: cam\nservices:\n  app:\n    image: x\n    ports: [1935, '5060:60/udp']\n").unwrap();
        let ports = &f.services["app"].ports;
        assert_eq!((ports[0].host, ports[0].container), (1935, 1935));
        assert!(ports[1].udp);
        let text = "schema: 1\nname: cam\nservices:\n  a:\n    image: x\n    port: 80\n    host_port: 1935\n  b:\n    image: x\n    ports: [1935, 1935/udp]\n  c:\n    image: x\n    expose: internal\n    ports: [7000]\n";
        let p = problems(text);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].line == 10 && p[0].message == "port 1935/tcp is already used by 'a'");
        assert!(p[1].line == 14 && p[1].message.contains("publishes no ports"));
        let p = problems(
            "schema: 1\nname: cam\nservices:\n  a:\n    image: x\n    public: true\n    ports: ['127.0.0.1:1:1']\n",
        );
        assert!(
            p[0].line == 6 && p[0].message.contains("public needs"),
            "{p:?}"
        );
        let p = problems("schema: 1\nname: cam\nservices:\n  a:\n    image: x\n    ports: [web]\n");
        assert!(p[0].message.contains("not a port like"), "{p:?}");
    }

    #[test]
    fn checks_meaning_with_lines() {
        let text = "\
schema: 1
name: shop
services:
  web:
    image: nginx
    host_port: 8080
    depends_on: [api]
  api:
    image: x
    build: .
    expose: internal
    env:
      1BAD: x
";
        let p = problems(text);
        let lines: Vec<_> = p.iter().map(|p| (p.line, p.message.as_str())).collect();
        assert!(lines.contains(&(6, "host_port needs a port")), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|(l, m)| *l == 10 && m.contains("either image or build")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(l, m)| *l == 13 && m.contains("1BAD")),
            "{lines:?}"
        );
    }

    #[test]
    fn finds_loops() {
        let text = "schema: 1\nname: x\nservices:\n  a:\n    image: i\n    depends_on: [b]\n  b:\n    image: i\n    depends_on: [a]\n";
        let p = problems(text);
        assert!(p[0].message.contains("a → b → a"), "{}", p[0].message);
        assert_eq!(p[0].line, 6);
    }

    #[test]
    fn memory_sizes() {
        assert_eq!(parse_memory("1g"), Some(1 << 30));
        assert_eq!(parse_memory("256MB"), Some(256 << 20));
        assert_eq!(parse_memory("1.5k"), Some(1536));
        assert_eq!(parse_memory("lots"), None);
        assert_eq!(parse_memory("-1m"), None);
    }

    #[test]
    fn health_needs_local_port() {
        let text = "schema: 1\nname: x\nservices:\n  a:\n    image: i\n    expose: internal\n    port: 80\n    health:\n      http: health\n";
        let p = problems(text);
        assert!(
            p.iter()
                .any(|p| p.message.contains("expose: local") && p.line == 8)
        );
        assert!(
            p.iter()
                .any(|p| p.message.contains("path like") && p.line == 9)
        );
    }
}

#[cfg(test)]
mod examples {
    #[test]
    fn shipped_examples_are_valid() {
        let file = super::parse(include_str!("../../../examples/hello/berth.yml")).unwrap();
        assert_eq!(file.name, "hello");
    }
}
