use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};

use crate::accounts::{NewAudit, Role, Scope, User};
use crate::api::{Ctx, Failure};
use crate::crypto;
use crate::store::{Store, now};

pub const COOKIE: &str = "berth_session";
const MAX_FAILS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Perm {
    Read,
    Logs,
    Deploy,
    Delete,
    Admin,
}

impl Perm {
    pub const ALL: [Perm; 5] = [
        Perm::Read,
        Perm::Logs,
        Perm::Deploy,
        Perm::Delete,
        Perm::Admin,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Perm::Read => "read",
            Perm::Logs => "logs",
            Perm::Deploy => "deploy",
            Perm::Delete => "delete",
            Perm::Admin => "admin",
        }
    }
}

pub fn role_allows(role: Role, perm: Perm) -> bool {
    match perm {
        Perm::Read => true,
        Perm::Logs | Perm::Deploy | Perm::Delete => role >= Role::Developer,
        Perm::Admin => role >= Role::Admin,
    }
}

pub fn scope_allows(scopes: &[Scope], perm: Perm) -> bool {
    match perm {
        Perm::Read => !scopes.is_empty(),
        Perm::Logs | Perm::Deploy => scopes.contains(&Scope::Deploy),
        Perm::Delete => scopes.contains(&Scope::Delete),
        Perm::Admin => scopes.contains(&Scope::Admin),
    }
}

pub fn scope_perm(scope: Scope) -> Perm {
    match scope {
        Scope::Read => Perm::Read,
        Scope::Deploy => Perm::Deploy,
        Scope::Delete => Perm::Delete,
        Scope::Admin => Perm::Admin,
    }
}

/// The scopes a role may hand out to its tokens.
pub fn role_scopes(role: Role) -> Vec<Scope> {
    Scope::ALL
        .into_iter()
        .filter(|&s| role_allows(role, scope_perm(s)))
        .collect()
}

#[derive(Debug, Clone)]
pub enum Kind {
    Session(i64),
    Token {
        id: i64,
        name: String,
        scopes: Vec<Scope>,
    },
}

#[derive(Debug, Clone)]
pub struct Principal {
    pub user: User,
    pub kind: Kind,
    pub ip: String,
}

impl Principal {
    pub fn can(&self, perm: Perm) -> bool {
        role_allows(self.user.role, perm)
            && match &self.kind {
                Kind::Session(_) => true,
                Kind::Token { scopes, .. } => scope_allows(scopes, perm),
            }
    }

    pub fn require(&self, perm: Perm) -> Result<(), Failure> {
        if self.can(perm) {
            return Ok(());
        }
        let msg = match &self.kind {
            Kind::Token { .. } if role_allows(self.user.role, perm) => {
                format!("this token lacks the scope for {}", perm.as_str())
            }
            _ => format!(
                "your role ({}) does not allow {}",
                self.user.role.as_str(),
                perm.as_str()
            ),
        };
        Err(Failure(StatusCode::FORBIDDEN, msg))
    }

    pub fn require_session(&self) -> Result<i64, Failure> {
        match self.kind {
            Kind::Session(id) => Ok(id),
            Kind::Token { .. } => Err(Failure(
                StatusCode::FORBIDDEN,
                "sign in to the dashboard to change account settings".into(),
            )),
        }
    }

    pub fn scopes(&self) -> Vec<Scope> {
        match &self.kind {
            Kind::Session(_) => role_scopes(self.user.role),
            Kind::Token { scopes, .. } => scopes.clone(),
        }
    }

    /// Routes that answer with values of variables. A browser session has to enter the
    /// password instead, so an unattended dashboard gives nothing away.
    pub fn require_values(&self) -> Result<(), Failure> {
        self.require(Perm::Deploy)?;
        match self.kind {
            Kind::Token { .. } => Ok(()),
            Kind::Session(_) => Err(Failure(
                StatusCode::FORBIDDEN,
                "enter your password to see this".into(),
            )),
        }
    }

    pub fn via(&self) -> String {
        match &self.kind {
            Kind::Session(_) => "dashboard".into(),
            Kind::Token { name, .. } => format!("token {name}"),
        }
    }

    pub fn audit(&self, store: &Store, action: &str, target: &str, detail: &str) {
        let via = self.via();
        record(
            store,
            NewAudit {
                actor_id: Some(self.user.id),
                actor: &self.user.email,
                via: &via,
                action,
                target,
                detail,
                ip: &self.ip,
            },
        );
    }
}

pub fn record(store: &Store, entry: NewAudit<'_>) {
    if let Err(e) = store.audit(&entry) {
        eprintln!("berthd: cannot write audit log: {e}");
    }
}

fn peer(parts: &Parts) -> Option<SocketAddr> {
    let ext = &parts.extensions;
    ext.get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
        .or_else(|| {
            ext.get::<axum::extract::connect_info::MockConnectInfo<SocketAddr>>()
                .map(|m| m.0)
        })
}

pub fn agent(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then(|| v.to_owned())
        })
}

fn secure(headers: &HeaderMap) -> bool {
    let https = |h: header::HeaderName| {
        headers
            .get(h)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("https"))
    };
    https(header::ORIGIN) || https(header::HeaderName::from_static("x-forwarded-proto"))
}

pub fn session_cookie(headers: &HeaderMap, secret: &str) -> String {
    format!(
        "{COOKIE}={secret}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{}",
        crate::accounts::SESSION_IDLE,
        if secure(headers) { "; Secure" } else { "" }
    )
}

pub fn clear_cookie() -> String {
    format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

/// Cookie sessions only accept writes from pages served by this berthd.
fn same_origin(parts: &Parts) -> bool {
    if matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    let host = parts
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
    let origin = parts
        .headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok());
    match (origin, host) {
        (Some(o), Some(h)) => o
            .split_once("://")
            .is_some_and(|(_, rest)| rest.trim_end_matches('/') == h),
        _ => false,
    }
}

pub fn identify(parts: &Parts, store: &Store) -> Result<Option<Principal>, Failure> {
    let ip = peer(parts).map(|a| a.ip().to_string()).unwrap_or_default();
    let bearer = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if let Some(secret) = bearer {
        let Some((token, user)) = store.token(&crypto::sha256(secret.trim()))? else {
            return Err(Failure(
                StatusCode::UNAUTHORIZED,
                "this token is invalid or expired".into(),
            ));
        };
        return Ok(Some(Principal {
            user,
            kind: Kind::Token {
                id: token.id,
                name: token.name,
                scopes: token.scopes,
            },
            ip,
        }));
    }
    let Some(secret) = cookie(&parts.headers, COOKIE) else {
        return Ok(None);
    };
    let Some((id, user)) = store.session(&crypto::sha256(&secret), &ip)? else {
        return Ok(None);
    };
    if !same_origin(parts) {
        return Err(Failure(
            StatusCode::FORBIDDEN,
            "request did not come from the berth dashboard".into(),
        ));
    }
    Ok(Some(Principal {
        user,
        kind: Kind::Session(id),
        ip,
    }))
}

impl FromRequestParts<Arc<Ctx>> for Principal {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, ctx: &Arc<Ctx>) -> Result<Self, Failure> {
        identify(parts, &ctx.store)?
            .ok_or_else(|| Failure(StatusCode::UNAUTHORIZED, "sign in first".into()))
    }
}

pub struct MaybePrincipal(pub Option<Principal>);

impl FromRequestParts<Arc<Ctx>> for MaybePrincipal {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, ctx: &Arc<Ctx>) -> Result<Self, Failure> {
        Ok(MaybePrincipal(identify(parts, &ctx.store).unwrap_or(None)))
    }
}

pub struct ClientInfo {
    pub ip: String,
    pub loopback: bool,
    pub headers: HeaderMap,
}

impl<S: Send + Sync> FromRequestParts<S> for ClientInfo {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Failure> {
        let addr = peer(parts);
        Ok(ClientInfo {
            ip: addr.map(|a| a.ip().to_string()).unwrap_or_default(),
            loopback: addr.is_some_and(|a| a.ip().is_loopback()),
            headers: parts.headers.clone(),
        })
    }
}

/// Slows down guessing: after five misses a key is locked, twice as long each time.
#[derive(Default)]
pub struct Throttle {
    fails: Mutex<HashMap<String, (u32, i64)>>,
}

impl Throttle {
    pub fn wait(&self, keys: &[String]) -> Option<i64> {
        let t = now();
        let map = self.fails.lock().unwrap();
        keys.iter()
            .filter_map(|k| map.get(k))
            .map(|&(_, until)| until - t)
            .filter(|&s| s > 0)
            .max()
    }

    pub fn fail(&self, keys: &[String]) {
        let t = now();
        let mut map = self.fails.lock().unwrap();
        if map.len() > 10_000 {
            map.retain(|_, &mut (_, until)| until > t);
        }
        for k in keys {
            let e = map.entry(k.clone()).or_insert((0, 0));
            e.0 += 1;
            if e.0 >= MAX_FAILS {
                let secs = 15i64 << (e.0 - MAX_FAILS).min(6);
                e.1 = t + secs.min(900);
            }
        }
    }

    pub fn clear(&self, keys: &[String]) {
        let mut map = self.fails.lock().unwrap();
        for k in keys {
            map.remove(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_and_scopes() {
        assert!(role_allows(Role::Viewer, Perm::Read));
        assert!(!role_allows(Role::Viewer, Perm::Logs));
        assert!(role_allows(Role::Developer, Perm::Delete));
        assert!(!role_allows(Role::Developer, Perm::Admin));
        assert!(role_allows(Role::Owner, Perm::Admin));
        assert_eq!(role_scopes(Role::Viewer), vec![Scope::Read]);
        assert!(scope_allows(&[Scope::Deploy], Perm::Logs));
        assert!(!scope_allows(&[Scope::Read], Perm::Deploy));
        assert!(!scope_allows(&[], Perm::Read));
    }

    #[test]
    fn throttle_locks_after_five() {
        let t = Throttle::default();
        let keys = vec!["ip:1".to_string()];
        for _ in 0..4 {
            t.fail(&keys);
        }
        assert!(t.wait(&keys).is_none());
        t.fail(&keys);
        assert!(t.wait(&keys).is_some_and(|s| s > 0 && s <= 15));
        t.clear(&keys);
        assert!(t.wait(&keys).is_none());
    }
}
