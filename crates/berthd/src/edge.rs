//! The proxy in front of the apps: it picks one by the Host header and forwards HTTP and WebSockets.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri, Version};
use axum::response::{Html, IntoResponse, Redirect, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use berth_spec::{Expose, main_service};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tower::ServiceExt;

use crate::certs::Certs;
use crate::crypto::sha256;
use crate::lan::{Names, reach_of};
use crate::store::{App, Desired};

pub const DASHBOARD_HOST: &str = "berth.localhost";
const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
const X_FORWARDED_PREFIX: HeaderName = HeaderName::from_static("x-forwarded-prefix");
const ACME_PATH: &str = "/.well-known/acme-challenge/";
const HOP_BY_HOP: [HeaderName; 7] = [
    header::CONNECTION,
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    HeaderName::from_static("keep-alive"),
];

/// Where a request comes from, or how far a name is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    Here,
    Lan,
    Public,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub app: String,
    pub project: Option<String>,
    pub port: u16,
    pub running: bool,
    /// `.localhost` names answer only to this machine, whatever the proxy listens on.
    pub reach: Reach,
    /// Visitors are sent to this host instead.
    pub to: Option<String>,
}

/// Whose requests an app answers, and what the proxy adds.
#[derive(Debug, Default)]
struct Rules {
    login: Option<Login>,
    headers: HeaderMap,
    /// Services that serve a path under this app's names, longest path first.
    below: Vec<Below>,
}

#[derive(Debug)]
struct Below {
    path: String,
    strip: bool,
    app: String,
    port: u16,
    running: bool,
}

/// Hashes of `user:password`. Empty when no password is set, so nobody gets in.
#[derive(Debug)]
struct Login(Vec<String>);

impl Login {
    fn accepts(&self, given: &str) -> bool {
        let given = sha256(given);
        self.0.contains(&given)
    }
}

#[derive(Debug, Default)]
pub struct Routes {
    by_host: HashMap<String, Route>,
    by_app: HashMap<String, Vec<String>>,
    rules: HashMap<String, Rules>,
    /// App with a `path` → main service and path.
    under: HashMap<String, (String, String)>,
    /// The dashboard's name in the local network.
    lan_dashboard: Option<String>,
}

impl Routes {
    /// `password` reads the value of a secret that belongs to the app.
    pub fn build(
        apps: &[App],
        lan: Option<Names>,
        password: &dyn Fn(&App, &str) -> Option<String>,
    ) -> Routes {
        let mut routes = Routes {
            lan_dashboard: lan.as_ref().map(|l| l.host.clone()),
            ..Routes::default()
        };
        let mut in_lan: Vec<(&str, &App)> = Vec::new();
        let published: Vec<&App> = apps
            .iter()
            .filter(|a| a.port.is_some() && a.host_port.is_some())
            .collect();
        for a in &published {
            for d in &a.extra.domains {
                routes.add(d.clone(), a, Reach::Public, None);
            }
            if let Some(to) = a.extra.domains.iter().find(|d| !d.starts_with("*.")) {
                for d in &a.extra.redirects {
                    routes.add(d.clone(), a, Reach::Public, Some(to));
                }
            }
            let login = &a.extra.login;
            routes.rules.insert(
                a.name.clone(),
                Rules {
                    login: (!login.is_empty()).then(|| {
                        let known = |(user, secret): (&String, &String)| {
                            Some(sha256(&format!("{user}:{}", password(a, secret)?)))
                        };
                        Login(login.iter().filter_map(known).collect())
                    }),
                    headers: a
                        .extra
                        .headers
                        .iter()
                        .filter_map(|(k, v)| {
                            Some((
                                k.parse::<HeaderName>().ok()?,
                                v.parse::<HeaderValue>().ok()?,
                            ))
                        })
                        .collect(),
                    below: Vec::new(),
                },
            );
        }
        // An app's own name wins over a project of the same name.
        let mut projects: BTreeMap<&str, Vec<&App>> = BTreeMap::new();
        for a in &published {
            if let Some(p) = &a.project {
                projects.entry(p).or_default().push(a);
            }
        }
        for (project, members) in projects {
            let services: Vec<&str> = members
                .iter()
                .filter(|a| a.extra.path.is_none())
                .filter_map(|a| a.service.as_deref())
                .collect();
            let main = main_service(&services)
                .and_then(|n| members.iter().find(|a| a.service.as_deref() == Some(n)));
            let Some(a) = main else { continue };
            let mut below = Vec::new();
            for m in &members {
                let (Some(path), Some(port)) = (&m.extra.path, m.host_port) else {
                    continue;
                };
                routes
                    .under
                    .insert(m.name.clone(), (a.name.clone(), path.clone()));
                below.push(Below {
                    path: path.clone(),
                    strip: m.extra.strip_path,
                    app: m.name.clone(),
                    port,
                    running: m.desired == Desired::Running,
                });
            }
            below.sort_by_key(|b| std::cmp::Reverse(b.path.len()));
            routes.rules.entry(a.name.clone()).or_default().below = below;
            if published.iter().any(|a| a.name == project) {
                continue;
            }
            routes.add(format!("{project}.localhost"), a, Reach::Here, None);
            in_lan.push((project, a));
        }
        for a in &published {
            routes.add(format!("{}.localhost", a.name), a, Reach::Here, None);
            in_lan.push((&a.name, a));
        }
        if let Some(lan) = lan {
            for (name, a) in in_lan {
                if a.expose == Expose::Lan {
                    routes.add(lan.of(name), a, Reach::Lan, None);
                }
            }
        }
        routes
    }

    #[cfg(test)]
    pub fn plain(apps: &[App], lan: Option<Names>) -> Routes {
        Routes::build(apps, lan, &|_, _| None)
    }

    fn add(&mut self, host: String, app: &App, reach: Reach, to: Option<&String>) {
        let Some(port) = app.host_port else { return };
        if host == DASHBOARD_HOST
            || self.lan_dashboard.as_ref() == Some(&host)
            || self.by_host.contains_key(&host)
        {
            return;
        }
        if to.is_none() {
            self.by_app
                .entry(app.name.clone())
                .or_default()
                .push(host.clone());
        }
        self.by_host.insert(
            host,
            Route {
                app: app.name.clone(),
                project: app.project.clone(),
                port,
                running: app.desired == Desired::Running,
                reach,
                to: to.cloned(),
            },
        );
    }

    pub fn find(&self, host: &str, from: Reach) -> Option<&Route> {
        self.by_host
            .get(host)
            .or_else(|| self.by_host.get(&wildcard(host)?))
            .filter(|r| from <= r.reach)
    }

    fn is_dashboard(&self, host: &str, from: Reach) -> bool {
        (from == Reach::Here && host == DASHBOARD_HOST)
            || (from <= Reach::Lan && self.lan_dashboard.as_deref() == Some(host))
    }

    /// Every name to announce in the local network.
    pub fn lan_hosts(&self) -> BTreeSet<String> {
        self.by_host
            .iter()
            .filter(|(_, r)| r.reach == Reach::Lan)
            .map(|(h, _)| h.clone())
            .chain(self.lan_dashboard.clone())
            .collect()
    }

    /// The app that answers `path` on this route.
    fn serving(&self, route: &Route, path: &str) -> Serving<'_> {
        let own = self.rules.get(&route.app);
        let below = own.and_then(|r| {
            r.below.iter().find(|b| {
                path.strip_prefix(b.path.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        });
        let rules = match below {
            Some(b) => self.rules.get(&b.app),
            None => own,
        };
        Serving {
            app: below.map_or(route.app.clone(), |b| b.app.clone()),
            port: below.map_or(route.port, |b| b.port),
            running: below.map_or(route.running, |b| b.running),
            strip: below.filter(|b| b.strip).map(|b| b.path.as_str()),
            // A path is protected like the site it belongs to, unless it has its own login.
            login: rules
                .and_then(|r| r.login.as_ref())
                .or_else(|| own.and_then(|r| r.login.as_ref())),
            headers: rules.map(|r| &r.headers),
        }
    }

    /// The main service and the path an app with `path` sits under.
    pub fn under(&self, app: &str) -> Option<(&str, &str)> {
        self.under.get(app).map(|(a, p)| (a.as_str(), p.as_str()))
    }

    /// The names from `domains` and `redirects` in berth.yml, in no particular order.
    pub fn domains(&self) -> impl Iterator<Item = (&str, &Route)> {
        self.by_host
            .iter()
            .filter(|(_, r)| r.reach == Reach::Public)
            .map(|(h, r)| (h.as_str(), r))
    }

    pub fn hosts(&self, app: &str) -> &[String] {
        self.by_app.get(app).map_or(&[], Vec::as_slice)
    }
}

struct Serving<'a> {
    app: String,
    port: u16,
    running: bool,
    strip: Option<&'a str>,
    login: Option<&'a Login>,
    headers: Option<&'a HeaderMap>,
}

/// `user:password` of a Basic Authorization header.
fn basic(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, data) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    String::from_utf8(BASE64.decode(data.trim()).ok()?).ok()
}

/// *.example.com for notes.example.com.
pub fn wildcard(host: &str) -> Option<String> {
    host.split_once('.').map(|(_, rest)| format!("*.{rest}"))
}

pub fn url(host: &str, port: u16) -> String {
    if port == 80 {
        format!("http://{host}")
    } else {
        format!("http://{host}:{port}")
    }
}

pub fn https_url(host: &str, port: u16) -> String {
    if port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{port}")
    }
}

struct Edge {
    certs: Arc<Certs>,
    /// Requests come in over TLS.
    secure: bool,
    routes: Box<dyn Fn() -> Arc<Routes> + Send + Sync>,
    dashboard: Router,
    client: Client<HttpConnector, Body>,
}

pub fn router(
    routes: impl Fn() -> Arc<Routes> + Send + Sync + 'static,
    dashboard: Router,
    certs: Arc<Certs>,
    secure: bool,
) -> Router {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(5)));
    connector.set_nodelay(true);
    // No idle connections: a host port can belong to another container a moment later.
    let client = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(0)
        .build(connector);
    Router::new().fallback(handle).with_state(Arc::new(Edge {
        certs,
        secure,
        routes: Box::new(routes),
        dashboard,
        client,
    }))
}

/// The host a request is for: lower case, without port or trailing dot.
fn host_of(req: &Request) -> Option<String> {
    let raw = match req.headers().get(header::HOST) {
        Some(h) => h.to_str().ok()?,
        None => req.uri().authority()?.as_str(),
    };
    let host = match raw.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => raw,
    };
    Some(host.trim_end_matches('.').to_ascii_lowercase())
}

async fn handle(
    State(edge): State<Arc<Edge>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    let peer = peer.ip().to_canonical();
    let proxied = came_through_proxy(req.headers());
    let from = reach_of(peer, proxied);
    if let Some(answer) = req
        .uri()
        .path()
        .strip_prefix(ACME_PATH)
        .and_then(|token| edge.certs.challenge(token))
    {
        return answer.into_response();
    }
    let Some(host) = host_of(&req) else {
        return page(StatusCode::BAD_REQUEST, "This request names no host.");
    };
    let routes = (edge.routes)();
    if routes.is_dashboard(&host, from) {
        return edge
            .dashboard
            .clone()
            .oneshot(req)
            .await
            .unwrap_or_else(|e| match e {});
    }
    let Some(route) = routes.find(&host, from) else {
        return page(StatusCode::NOT_FOUND, "No app answers to this name.");
    };
    let https = |headers: &HeaderMap| {
        edge.secure || headers.get(X_FORWARDED_PROTO).is_some_and(|v| v == "https")
    };
    if let Some(to) = &route.to {
        let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
        let base = match edge.certs.https_port(to) {
            Some(port) if !proxied => https_url(to, port),
            _ if https(req.headers()) => https_url(to, 443),
            _ => url(to, port_of(&req).unwrap_or(80)),
        };
        return Redirect::permanent(&format!("{base}{path}")).into_response();
    }
    if !edge.secure
        && route.reach == Reach::Public
        && !proxied
        && !req.headers().contains_key(X_FORWARDED_PROTO)
        && let Some(port) = edge.certs.https_port(&host)
    {
        let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
        return Redirect::permanent(&format!("{}{path}", https_url(&host, port))).into_response();
    }
    let site = routes.serving(route, req.uri().path());
    let mut req = req;
    if let Some(login) = site.login {
        let given = basic(req.headers());
        if !given.as_ref().is_some_and(|g| login.accepts(g)) {
            if given.is_some() {
                // Slows down guessing.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let mut res = page(StatusCode::UNAUTHORIZED, "This site asks for a login.");
            res.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"berth\", charset=\"UTF-8\""),
            );
            return res;
        }
        // The password is for the proxy, the app does not need to see it.
        req.headers_mut().remove(header::AUTHORIZATION);
    }
    if !site.running {
        return page(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("{} is stopped.", site.app),
        );
    }
    match forward(&edge, req, site.port, peer, &host, site.strip).await {
        Ok(mut res) => {
            for (name, value) in site.headers.into_iter().flatten() {
                res.headers_mut().insert(name, value.clone());
            }
            res
        }
        Err(e) => {
            eprintln!("berthd: proxy to {}: {e}", site.app);
            page(
                StatusCode::BAD_GATEWAY,
                &format!("{} does not answer.", site.app),
            )
        }
    }
}

/// The port the visitor used, from the Host header.
fn port_of(req: &Request) -> Option<u16> {
    let host = req.headers().get(header::HOST)?.to_str().ok()?;
    host.rsplit_once(':')?.1.parse().ok()
}

/// A TLS proxy on this machine connects from loopback on behalf of anyone.
fn came_through_proxy(headers: &HeaderMap) -> bool {
    headers.contains_key(X_FORWARDED_FOR)
        || headers.contains_key(header::FORWARDED)
        || headers.contains_key("x-real-ip")
}

fn page(status: StatusCode, text: &str) -> Response {
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{0}</title>\
         <style>body{{background:#000;color:#ddd;font:15px monospace;padding:12vh 8vw}}b{{color:#ff2a2a}}</style>\
         <p><b>{0}</b> {text}</p>\n",
        status.as_u16()
    );
    (status, Html(html)).into_response()
}

fn upgrade_of(headers: &HeaderMap) -> Option<HeaderValue> {
    let asked = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
    headers.get(header::UPGRADE).filter(|_| asked).cloned()
}

/// Drops headers that concern only one connection, including those `Connection` lists.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let listed: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| t.trim().parse().ok())
        .collect();
    for h in listed.iter().chain(&HOP_BY_HOP) {
        headers.remove(h);
    }
}

fn set_upgrade(headers: &mut HeaderMap, protocol: HeaderValue) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, protocol);
}

/// Forwarded headers from another machine could be made up; only a proxy on this one may set them.
fn set_forwarded(headers: &mut HeaderMap, peer: IpAddr, host: &str, secure: bool) {
    let trusted = peer.is_loopback();
    let mut chain = peer.to_string();
    if trusted && let Some(before) = headers.get(X_FORWARDED_FOR).and_then(|v| v.to_str().ok()) {
        chain = format!("{before}, {chain}");
    }
    if let Ok(v) = HeaderValue::from_str(&chain) {
        headers.insert(X_FORWARDED_FOR, v);
    }
    if secure {
        headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static("https"));
    } else if !trusted || !headers.contains_key(X_FORWARDED_PROTO) {
        headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static("http"));
    }
    if !trusted || !headers.contains_key(X_FORWARDED_HOST) {
        let v = headers
            .get(header::HOST)
            .cloned()
            .or_else(|| HeaderValue::from_str(host).ok());
        if let Some(v) = v {
            headers.insert(X_FORWARDED_HOST, v);
        }
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

async fn forward(
    edge: &Edge,
    mut req: Request,
    port: u16,
    peer: IpAddr,
    host: &str,
    strip: Option<&str>,
) -> Result<Response, BoxError> {
    if req.method() == Method::CONNECT {
        return Ok(page(
            StatusCode::METHOD_NOT_ALLOWED,
            "CONNECT is not supported.",
        ));
    }
    let upgrade = upgrade_of(req.headers());
    let incoming = upgrade.is_some().then(|| hyper::upgrade::on(&mut req));

    let (parts, body) = req.into_parts();
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let rest = strip.and_then(|p| path.strip_prefix(p)).unwrap_or(path);
    let slash = if rest.starts_with('/') { "" } else { "/" };
    let mut out = Request::new(body);
    *out.method_mut() = parts.method;
    *out.version_mut() = Version::HTTP_11;
    *out.uri_mut() = format!("http://127.0.0.1:{port}{slash}{rest}").parse::<Uri>()?;
    *out.headers_mut() = parts.headers;
    strip_hop_by_hop(out.headers_mut());
    set_forwarded(out.headers_mut(), peer, host, edge.secure);
    if !out.headers().contains_key(header::HOST) {
        out.headers_mut()
            .insert(header::HOST, HeaderValue::from_str(host)?);
    }
    if let Some(p) = strip {
        out.headers_mut()
            .insert(X_FORWARDED_PREFIX, HeaderValue::from_str(p)?);
    } else if !peer.is_loopback() {
        out.headers_mut().remove(X_FORWARDED_PREFIX);
    }
    if let Some(p) = upgrade {
        set_upgrade(out.headers_mut(), p);
    }

    let mut res = edge.client.request(out).await?;
    if res.status() == StatusCode::SWITCHING_PROTOCOLS {
        let (Some(incoming), Some(protocol)) = (incoming, upgrade_of(res.headers())) else {
            return Err("the app switched protocols without being asked".into());
        };
        let outgoing = hyper::upgrade::on(&mut res);
        tokio::spawn(async move {
            if let (Ok(a), Ok(b)) = tokio::join!(incoming, outgoing) {
                let (mut a, mut b) = (TokioIo::new(a), TokioIo::new(b));
                let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
            }
        });
        let mut headers = std::mem::take(res.headers_mut());
        strip_hop_by_hop(&mut headers);
        set_upgrade(&mut headers, protocol);
        let mut switched = StatusCode::SWITCHING_PROTOCOLS.into_response();
        *switched.headers_mut() = headers;
        return Ok(switched);
    }
    let (mut parts, body) = res.into_parts();
    parts.version = Version::HTTP_11;
    strip_hop_by_hop(&mut parts.headers);
    Ok(Response::from_parts(parts, Body::new(body)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certs::TlsListener;
    use crate::store::Store;
    use crate::vault::Vault;
    use axum::routing::{any, get};
    use axum::serve::ListenerExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn app(name: &str, project: Option<&str>, port: u16) -> App {
        App {
            name: name.into(),
            port: Some(80),
            host_port: Some(port),
            project: project.map(Into::into),
            service: project.map(|p| name[p.len() + 1..].into()),
            ..Default::default()
        }
    }

    async fn serve(router: Router) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(l, service).await.unwrap() });
        port
    }

    async fn edge(apps: Vec<App>) -> u16 {
        let routes = Arc::new(Routes::plain(&apps, None));
        let dashboard = Router::new().route("/", get(|| async { "dashboard" }));
        serve(router(move || routes.clone(), dashboard, no_certs(), false)).await
    }

    fn no_certs() -> Arc<Certs> {
        crate::certs::tests::open(&Store::memory(), &Vault::ephemeral())
    }

    async fn send(port: u16, request: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    async fn fetch(port: u16, host: &str, headers: &str) -> String {
        send(
            port,
            &format!("GET /a?b=1 HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n"),
        )
        .await
    }

    #[test]
    fn a_wildcard_takes_the_names_nobody_else_has() {
        let mut all = app("all", None, 1);
        all.extra.domains = vec!["*.example.com".into()];
        let mut shop = app("shop", None, 2);
        shop.extra.domains = vec!["shop.example.com".into()];
        let r = Routes::plain(&[all, shop], None);
        let port = |h| r.find(h, Reach::Public).map(|r| r.port);
        assert_eq!(port("other.example.com"), Some(1));
        assert_eq!(port("shop.example.com"), Some(2));
        assert_eq!(port("a.b.example.com"), None);
        assert_eq!(port("example.com"), None);
    }

    #[test]
    fn names_of_apps_and_projects() {
        let mut shop = app("shop-web", Some("shop"), 1);
        shop.extra.domains = vec!["shop.example.com".into()];
        let r = Routes::plain(
            &[
                shop,
                app("shop-admin", Some("shop"), 2),
                app("solo-api", Some("solo"), 3),
                app("two-a", Some("two"), 4),
                app("two-b", Some("two"), 5),
                app("berth", None, 6),
                App {
                    name: "db".into(),
                    port: Some(5432),
                    ..Default::default()
                },
            ],
            None,
        );
        assert_eq!(
            r.hosts("shop-web"),
            ["shop.example.com", "shop.localhost", "shop-web.localhost"]
        );
        assert_eq!(r.hosts("shop-admin"), ["shop-admin.localhost"]);
        assert_eq!(
            r.hosts("solo-api"),
            ["solo.localhost", "solo-api.localhost"]
        );
        assert!(r.find("two.localhost", Reach::Here).is_none());
        assert!(r.hosts("berth").is_empty());
        assert!(r.hosts("db").is_empty());

        assert!(r.find("shop.localhost", Reach::Public).is_none());
        assert_eq!(r.find("shop.example.com", Reach::Public).unwrap().port, 1);
    }

    #[test]
    fn an_app_keeps_its_name_against_a_project() {
        let r = Routes::plain(
            &[app("shop-web", Some("shop"), 1), app("shop", None, 2)],
            None,
        );
        assert_eq!(r.find("shop.localhost", Reach::Here).unwrap().app, "shop");
    }

    #[tokio::test]
    async fn forwards_by_host_and_sets_headers() {
        let echo = |req: Request| async move {
            let h = |n: &str| {
                req.headers()
                    .get(n)
                    .map_or("-", |v| v.to_str().unwrap())
                    .to_owned()
            };
            format!(
                "uri={} host={} for={} proto={} secret={}",
                req.uri(),
                h("host"),
                h("x-forwarded-for"),
                h("x-forwarded-proto"),
                h("x-secret")
            )
        };
        let upstream = serve(Router::new().fallback(any(echo))).await;
        let mut stopped = app("off", None, 1);
        stopped.desired = Desired::Stopped;
        let mut web = app("web", None, upstream);
        web.extra.domains = vec!["web.example.com".into()];
        let port = edge(vec![web, stopped, app("dead", None, 1)]).await;

        let res = fetch(port, "WEB.localhost:7080", "").await;
        assert!(
            res.contains("uri=/a?b=1 host=WEB.localhost:7080 for=127.0.0.1 proto=http secret=-"),
            "{res}"
        );
        let res = fetch(
            port,
            "web.example.com",
            "X-Forwarded-For: 9.9.9.9\r\nX-Forwarded-Proto: https\r\nConnection: x-secret\r\nX-Secret: 1\r\n",
        )
        .await;
        assert!(
            res.contains("for=9.9.9.9, 127.0.0.1 proto=https secret=-"),
            "{res}"
        );
        assert!(
            fetch(port, "nope.localhost", "")
                .await
                .starts_with("HTTP/1.1 404")
        );
        assert!(
            fetch(port, "off.localhost", "")
                .await
                .starts_with("HTTP/1.1 503")
        );
        assert!(
            fetch(port, "dead.localhost", "")
                .await
                .starts_with("HTTP/1.1 502")
        );
        for h in [
            "X-Forwarded-For: 9.9.9.9",
            "Forwarded: for=9.9.9.9",
            "X-Real-IP: 9.9.9.9",
        ] {
            for host in ["berth.localhost", "web.localhost"] {
                let res = fetch(port, host, &format!("{h}\r\n")).await;
                assert!(res.starts_with("HTTP/1.1 404"), "{host} {h}: {res}");
            }
        }
        let dash = send(
            port,
            "GET / HTTP/1.1\r\nHost: berth.localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(dash.ends_with("dashboard"), "{dash}");
    }

    #[test]
    fn forwarded_headers_from_other_machines_are_replaced() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("a.example"));
        for name in [X_FORWARDED_FOR, X_FORWARDED_PROTO, X_FORWARDED_HOST] {
            h.insert(name, HeaderValue::from_static("fake"));
        }
        set_forwarded(&mut h, "192.168.1.5".parse().unwrap(), "a.example", false);
        assert_eq!(h[X_FORWARDED_FOR], "192.168.1.5");
        assert_eq!(h[X_FORWARDED_PROTO], "http");
        assert_eq!(h[X_FORWARDED_HOST], "a.example");
        set_forwarded(&mut h, "127.0.0.1".parse().unwrap(), "a.example", true);
        assert_eq!(h[X_FORWARDED_PROTO], "https");
    }

    #[tokio::test]
    async fn the_local_network_sees_only_lan_names() {
        let mut notes = app("notes-web", Some("notes"), 1);
        notes.expose = Expose::Lan;
        let lan = crate::lan::tests::names("berth");
        let r = Routes::plain(&[notes.clone(), app("secret", None, 2)], Some(lan));
        for host in ["notes-berth.local", "notes-web-berth.local"] {
            assert_eq!(r.find(host, Reach::Lan).unwrap().port, 1);
            assert!(r.find(host, Reach::Here).is_some());
            assert!(r.find(host, Reach::Public).is_none());
        }
        assert!(r.find("secret-berth.local", Reach::Lan).is_none());
        assert!(r.find("notes.localhost", Reach::Lan).is_none());
        assert!(r.is_dashboard("berth.local", Reach::Lan));
        assert!(!r.is_dashboard("berth.local", Reach::Public));
        assert!(!r.is_dashboard("berth.localhost", Reach::Lan));
        assert_eq!(r.lan_hosts().len(), 3);
        assert_eq!(r.domains().count(), 0);

        let off = Routes::plain(&[notes], None);
        assert!(off.find("notes-berth.local", Reach::Here).is_none());
        assert!(!off.is_dashboard("berth.local", Reach::Here));
    }

    #[tokio::test]
    async fn serves_https_and_sends_http_there() {
        use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
        use tokio_rustls::rustls::{ClientConfig, RootCertStore};

        let proto =
            |req: Request| async move { format!("proto={:?}", req.headers()["x-forwarded-proto"]) };
        let upstream = serve(Router::new().fallback(any(proto))).await;
        let mut web = app("web", None, upstream);
        web.extra.domains = vec!["web.example.com".into()];
        let routes = Arc::new(Routes::plain(&[web], None));
        let certs = no_certs();
        let pem = crate::certs::tests::self_signed(&certs, "web.example.com", 30);
        let of = |secure| {
            let routes = routes.clone();
            router(move || routes.clone(), Router::new(), certs.clone(), secure)
        };
        let http = serve(of(false)).await;
        assert!(
            fetch(http, "web.example.com", "")
                .await
                .contains("proto=\"http\"")
        );

        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let https = l.local_addr().unwrap().port();
        let tls = TlsListener::new(l, certs.clone()).unwrap();
        let service = of(true).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(tls.tap_io(|_| {}), service).await.unwrap() });

        let res = fetch(http, "web.example.com", "").await;
        assert!(res.starts_with("HTTP/1.1 308"), "{res}");
        assert!(
            res.contains(&format!("location: https://web.example.com:{https}/a?b=1")),
            "{res}"
        );
        let behind = fetch(http, "web.example.com", "X-Forwarded-For: 9.9.9.9\r\n").await;
        assert!(behind.starts_with("HTTP/1.1 200"), "{behind}");
        let behind = fetch(http, "web.example.com", "X-Forwarded-Proto: https\r\n").await;
        assert!(behind.starts_with("HTTP/1.1 200"), "{behind}");

        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(pem.as_bytes()).unwrap())
            .unwrap();
        let config = ClientConfig::builder_with_provider(crate::certs::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let connect = |name: &'static str| {
            let connector = connector.clone();
            async move {
                let tcp = TcpStream::connect(("127.0.0.1", https)).await.unwrap();
                connector
                    .connect(ServerName::try_from(name).unwrap(), tcp)
                    .await
            }
        };
        let mut s = connect("web.example.com").await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: web.example.com\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("proto=\"https\""), "{out}");
        assert!(connect("other.example.com").await.is_err());
    }

    #[tokio::test]
    async fn passes_websocket_upgrades_through() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            assert!(head.contains("upgrade: websocket"), "{head}");
            s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: x\r\n\r\n")
                .await
                .unwrap();
            let mut buf = [0; 4];
            s.read_exact(&mut buf).await.unwrap();
            buf.reverse();
            s.write_all(&buf).await.unwrap();
        });
        let port = edge(vec![app("ws", None, upstream)]).await;
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /ws HTTP/1.1\r\nHost: ws.localhost\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap().to_lowercase();
        assert!(head.starts_with("http/1.1 101"), "{head}");
        assert!(head.contains("sec-websocket-accept: x"), "{head}");
        s.write_all(b"ping").await.unwrap();
        let mut buf = [0; 4];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"gnip");
    }

    async fn echo() -> u16 {
        let echo = |req: Request| async move {
            let h = |n: &str| {
                req.headers()
                    .get(n)
                    .map_or("-".into(), |v| format!("{v:?}"))
            };
            (
                [("x-powered-by", "app")],
                format!(
                    "uri={} prefix={} auth={}",
                    req.uri(),
                    h("x-forwarded-prefix"),
                    h("authorization")
                ),
            )
        };
        serve(Router::new().fallback(any(echo))).await
    }

    #[tokio::test]
    async fn paths_login_redirects_and_headers() {
        let mut web = app("shop-web", Some("shop"), echo().await);
        web.extra.domains = vec!["shop.example.com".into()];
        web.extra.redirects = vec!["www.shop.example.com".into()];
        web.extra.login = BTreeMap::from([("ada".into(), "PW".into())]);
        web.extra.headers = BTreeMap::from([("X-Powered-By".into(), "berth".into())]);
        let mut api = app("shop-api", Some("shop"), echo().await);
        api.extra.path = Some("/api".into());
        api.extra.strip_path = true;
        let mut docs = app("shop-docs", Some("shop"), echo().await);
        docs.extra.path = Some("/api/docs".into());
        docs.extra.login = BTreeMap::from([("bob".into(), "UNSET".into())]);
        let apps = [web, api, docs];
        let routes = Arc::new(Routes::build(&apps, None, &|_, name| {
            (name == "PW").then(|| "se:cret".into())
        }));
        assert_eq!(routes.under("shop-api"), Some(("shop-web", "/api")));
        assert_eq!(
            routes.hosts("shop-web"),
            ["shop.example.com", "shop.localhost", "shop-web.localhost"]
        );
        assert_eq!(
            routes.domains().count(),
            2,
            "redirects need a certificate too"
        );
        let r = routes.clone();
        let port = serve(router(move || r.clone(), Router::new(), no_certs(), false)).await;
        let get = async |path: &str, user: &str| {
            let auth = match user {
                "" => String::new(),
                u => format!("Authorization: Basic {}\r\n", BASE64.encode(u)),
            };
            send(
                port,
                &format!("GET {path} HTTP/1.1\r\nHost: shop.example.com\r\nConnection: close\r\n{auth}\r\n"),
            )
            .await
        };
        for user in ["", "ada:wrong", "ada:", "bob:se:cret"] {
            for path in ["/", "/api", "/api/x"] {
                if user.is_empty() || path == "/" {
                    let res = get(path, user).await;
                    assert!(res.starts_with("HTTP/1.1 401"), "{user} {path}: {res}");
                    assert!(res.contains("www-authenticate: Basic"), "{res}");
                }
            }
        }
        let ada = "ada:se:cret";
        let res = get("/apis?q=1", ada).await;
        assert!(res.contains("uri=/apis?q=1 prefix=- auth=-"), "{res}");
        assert!(res.contains("x-powered-by: berth"), "{res}");
        let res = get("/api/users?q=1", ada).await;
        assert!(
            res.contains("uri=/users?q=1 prefix=\"/api\" auth=-"),
            "{res}"
        );
        assert!(res.contains("x-powered-by: app"), "{res}");
        assert!(get("/api?q=1", ada).await.contains("uri=/?q=1 "));
        let res = get("/api/docs/a", ada).await;
        assert!(
            res.starts_with("HTTP/1.1 401"),
            "its secret has no value: {res}"
        );

        for (headers, to) in [
            ("", "http://shop.example.com:81/a?b=1"),
            (
                "X-Forwarded-For: 9.9.9.9\r\nX-Forwarded-Proto: https\r\n",
                "https://shop.example.com/a?b=1",
            ),
        ] {
            let res = fetch(port, "www.shop.example.com:81", headers).await;
            assert!(res.starts_with("HTTP/1.1 308"), "{res}");
            assert!(res.contains(&format!("location: {to}\r\n")), "{res}");
        }
    }
}
