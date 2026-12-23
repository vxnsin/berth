use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::serve::ListenerExt;
use berth_runtime::Docker;
use instant_acme::LetsEncrypt;
use rust_embed::{EmbeddedFile, RustEmbed};
use tokio::net::{TcpListener, TcpStream};

mod account_api;
mod accounts;
mod api;
#[cfg(test)]
mod api_tests;
mod auth;
mod certs;
mod crypto;
mod dns;
mod edge;
mod engine;
mod git;
mod git_api;
mod http;
mod images;
mod lan;
mod outside;
mod projects_api;
mod releases;
mod store;
mod update;
mod vault;

pub const VERSION: &str = env!("BERTH_VERSION");
pub const TARGET: &str = env!("BERTH_TARGET");
const DEFAULT_LISTEN: &str = "127.0.0.1:7070";
/// Port 80 needs root on Linux and is often taken, so there is a second choice.
const DEFAULT_EDGE: [&str; 2] = ["127.0.0.1:80", "127.0.0.1:7080"];
const RECONCILE_EVERY: Duration = Duration::from_secs(15);

#[derive(RustEmbed)]
#[folder = "../../web/dist"]
#[allow_missing = true]
struct Dashboard;

struct Options {
    listen: SocketAddr,
    data_dir: PathBuf,
    edge: EdgeOption,
    tls: Option<TlsOptions>,
}

#[derive(Debug, PartialEq)]
struct TlsOptions {
    listen: SocketAddr,
    acme: certs::AcmeOptions,
}

#[derive(Debug, PartialEq)]
enum EdgeOption {
    Default,
    At(SocketAddr),
    Off,
}

enum Command {
    Run(Box<Options>),
    Exit(ExitCode),
}

#[tokio::main]
async fn main() -> ExitCode {
    let opts = match parse_args(std::env::args().skip(1).collect()) {
        Command::Run(o) => *o,
        Command::Exit(code) => return code,
    };
    update::wait_for_exit();
    if let Err(e) = std::fs::create_dir_all(&opts.data_dir) {
        eprintln!("berthd: cannot create {}: {e}", opts.data_dir.display());
        return ExitCode::FAILURE;
    }
    let place = match update::Place::new(&opts.data_dir) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("berthd: cannot find my own program: {e}");
            return ExitCode::FAILURE;
        }
    };
    if place.starting() {
        return update::restart(&place);
    }
    // A panic must bring the old version back as well.
    let code = tokio::spawn(run(opts, place.clone()))
        .await
        .unwrap_or(ExitCode::FAILURE);
    let undone =
        code == ExitCode::FAILURE && place.give_up("the new version stopped while starting");
    if undone || update::restart_wanted() {
        return update::restart(&place);
    }
    code
}

async fn run(opts: Options, place: update::Place) -> ExitCode {
    let db = opts.data_dir.join("berth.db");
    let store = match store::Store::open(&db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("berthd: cannot open {}: {e}", db.display());
            return ExitCode::FAILURE;
        }
    };
    let vault = match vault::Vault::open(&opts.data_dir) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("berthd: cannot open the secrets key: {e}");
            return ExitCode::FAILURE;
        }
    };
    let acme = opts.tls.as_ref().map(|t| t.acme.clone());
    let certs = match certs::Certs::open(store.clone(), vault.clone(), acme) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("berthd: cannot read certificates: {e}");
            return ExitCode::FAILURE;
        }
    };
    let dns = match dns::Dns::open(store.clone(), vault.clone()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("berthd: cannot set up HTTPS requests: {e}");
            return ExitCode::FAILURE;
        }
    };
    certs.set_dns(dns.clone());
    let updater = match update::Updater::new(place, store.clone()) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("berthd: cannot set up HTTPS requests: {e}");
            return ExitCode::FAILURE;
        }
    };
    let outside = match outside::Outside::new(store.clone()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("berthd: cannot set up HTTPS requests: {e}");
            return ExitCode::FAILURE;
        }
    };
    let engine = Arc::new(engine::Engine::new(
        Docker::connect(),
        store.clone(),
        vault.clone(),
    ));
    engine.set_certs(certs.clone());
    tokio::spawn(dns.clone().run(engine.clone()));
    tokio::spawn(dns.clone().follow(engine.clone()));
    let lan = match lan::Lan::open(store.clone()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("berthd: cannot read the network settings: {e}");
            return ExitCode::FAILURE;
        }
    };
    engine.set_lan(lan.clone());

    let bg = engine.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RECONCILE_EVERY);
        let mut last_error = String::new();
        loop {
            tick.tick().await;
            match bg.reconcile_all().await {
                Ok(()) => last_error.clear(),
                Err(e) if e != last_error => {
                    eprintln!("berthd: {e}");
                    last_error = e;
                }
                Err(_) => {}
            }
        }
    });

    let pruned = store.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tick.tick().await;
            if let Err(e) = pruned.prune() {
                eprintln!("berthd: cannot prune sessions: {e}");
            }
        }
    });

    let needs_setup = store.user_count().map(|n| n == 0).unwrap_or(false);
    let images = Arc::new(images::Images::new(engine.clone(), store.clone()));
    let git = match git::Git::new(engine.clone(), store.clone(), vault) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("berthd: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ctx = Arc::new(api::Ctx {
        engine: engine.clone(),
        started: Instant::now(),
        data_dir: opts.data_dir.clone(),
        store,
        certs: certs.clone(),
        dns,
        updater: updater.clone(),
        outside: outside.clone(),
        images: images.clone(),
        git: git.clone(),
        lan: lan.clone(),
        throttle: auth::Throttle::default(),
    });
    let app = api::router(ctx).fallback(dashboard);
    let proxy = |secure| {
        let engine = engine.clone();
        edge::router(move || engine.routes(), app.clone(), certs.clone(), secure)
    };

    let listener = match TcpListener::bind(opts.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("berthd: cannot listen on {}: {e}", opts.listen);
            return ExitCode::FAILURE;
        }
    };
    println!("berthd {VERSION} listening on http://{}", opts.listen);
    let mut edge_addr = None;
    match open_edge(&opts.edge).await {
        Ok(listeners) => {
            let http = proxy(false);
            for (i, l) in listeners.into_iter().enumerate() {
                if let (0, Ok(addr)) = (i, l.local_addr()) {
                    engine.set_edge_port(addr.port());
                    edge_addr = Some(addr);
                    println!(
                        "berthd proxy on {addr}, dashboard at {}",
                        edge::url(edge::DASHBOARD_HOST, addr.port())
                    );
                }
                let service = http
                    .clone()
                    .into_make_service_with_connect_info::<SocketAddr>();
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(l, service).await {
                        eprintln!("berthd: proxy stopped: {e}");
                    }
                });
            }
        }
        Err(e) => {
            eprintln!("berthd: {e}");
            if opts.edge != EdgeOption::Default || opts.tls.is_some() {
                return ExitCode::FAILURE;
            }
        }
    }
    tokio::spawn(lan.clone().run(engine.clone(), proxy(false), edge_addr));
    if let Some(tls) = &opts.tls {
        let listener = match TcpListener::bind(tls.listen).await {
            Ok(l) => certs::TlsListener::new(l, certs.clone()),
            Err(e) => Err(e.to_string()),
        };
        let listener = match listener {
            Ok(l) => l.tap_io(|_| {}),
            Err(e) => {
                eprintln!("berthd: cannot serve HTTPS on {}: {e}", tls.listen);
                return ExitCode::FAILURE;
            }
        };
        println!(
            "berthd HTTPS on {}, certificates from {}",
            tls.listen, tls.acme.directory
        );
        let service = proxy(true).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, service).await {
                eprintln!("berthd: HTTPS stopped: {e}");
            }
        });
        tokio::spawn(certs.clone().run(engine.clone()));
    }
    tokio::spawn(images.run());
    tokio::spawn(git.run());
    tokio::spawn(outside.run(edge_addr, opts.tls.as_ref().map(|t| t.listen)));
    println!("berthd data in {}", opts.data_dir.display());
    if Dashboard::get("index.html").is_none() {
        eprintln!("berthd: dashboard not embedded, build web/ before compiling");
    }
    if needs_setup {
        println!(
            "berthd has no accounts yet: open http://{} on this machine or run `berth init --local`",
            opts.listen
        );
    }
    if !opts.listen.ip().is_loopback() {
        eprintln!(
            "berthd: listening beyond this machine without TLS; put a TLS proxy in front before signing in over a network"
        );
    }

    let stopping = Arc::new(tokio::sync::Notify::new());
    let stopped = stopping.clone();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move { stopped.notified().await });
    updater.settled();
    tokio::spawn(updater.clone().run());
    let signal = async {
        tokio::select! {
            () = stop_signal() => {}
            () = updater.restart.notified() => {}
        }
        stopping.notify_one();
        // Open dashboards keep an event stream that never ends by itself.
        tokio::time::sleep(Duration::from_secs(3)).await;
    };
    tokio::select! {
        r = server => {
            if let Err(e) = r {
                eprintln!("berthd: {e}");
                return ExitCode::FAILURE;
            }
        }
        _ = signal => {}
    }
    lan.close().await;
    ExitCode::SUCCESS
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        // systemd and docker stop send SIGTERM.
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// The proxy's listeners: the chosen address, plus [::1] next to 127.0.0.1 when it is free.
async fn open_edge(edge: &EdgeOption) -> Result<Vec<TcpListener>, String> {
    let (candidates, explicit) = match edge {
        EdgeOption::Off => return Ok(Vec::new()),
        EdgeOption::At(a) => (vec![*a], true),
        EdgeOption::Default => (
            DEFAULT_EDGE.iter().filter_map(|a| a.parse().ok()).collect(),
            false,
        ),
    };
    let mut last = String::new();
    for addr in candidates {
        // Windows lets us bind 127.0.0.1:80 beside a server on 0.0.0.0:80 and take its traffic.
        let probe = tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr));
        if !explicit && matches!(probe.await, Ok(Ok(_))) {
            last = format!("{addr} is in use");
            continue;
        }
        match TcpListener::bind(addr).await {
            Ok(l) => {
                let mut all = vec![l];
                if addr.ip() == Ipv4Addr::LOCALHOST
                    && let Ok(l) = TcpListener::bind((Ipv6Addr::LOCALHOST, addr.port())).await
                {
                    all.push(l);
                }
                return Ok(all);
            }
            Err(e) => last = format!("{addr}: {e}"),
        }
    }
    Err(format!(
        "cannot start the proxy ({last}); choose an address with --edge"
    ))
}

fn default_data_dir() -> PathBuf {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        if let Some(p) = env("LOCALAPPDATA") {
            return p.join("berth");
        }
    } else if cfg!(target_os = "macos") {
        if let Some(h) = env("HOME") {
            return h.join("Library/Application Support/berth");
        }
    } else if let Some(p) = env("XDG_DATA_HOME") {
        return p.join("berth");
    } else if let Some(h) = env("HOME") {
        return h.join(".local/share/berth");
    }
    PathBuf::from("berth-data")
}

fn usage() -> String {
    format!(
        "berthd {VERSION}\n\n\
         usage: berthd [--listen <addr>] [--edge <addr>|off] [--data <dir>]\n\n  \
         --listen <addr>   address to bind, default {DEFAULT_LISTEN} (env BERTH_LISTEN)\n  \
         --edge <addr>     address of the proxy that serves apps by name (env BERTH_EDGE);\n                    \
         default {}, or {} when that is taken\n  \
         --acme-email <e>  serve domains over HTTPS with certificates from Let's Encrypt and accept\n                    \
         its terms of service (env BERTH_ACME_EMAIL)\n  \
         --edge-tls <addr>  address for HTTPS, default port 443 next to --edge (env BERTH_EDGE_TLS)\n  \
         --acme-directory <url>  another ACME CA (env BERTH_ACME_DIRECTORY)\n  \
         --acme-ca-root <pem>    root certificate of a private CA (env BERTH_ACME_CA_ROOT)\n  \
         --check <file>    try whether this berthd can use a copy of its database\n  \
         --data <dir>      where berthd keeps its database (env BERTH_DATA)\n",
        DEFAULT_EDGE[0], DEFAULT_EDGE[1]
    )
}

fn parse_args(args: Vec<String>) -> Command {
    let mut listen = std::env::var("BERTH_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.into());
    let mut data_dir = std::env::var_os("BERTH_DATA").map(PathBuf::from);
    let mut edge = std::env::var("BERTH_EDGE").unwrap_or_default();
    let mut edge_tls = std::env::var("BERTH_EDGE_TLS").unwrap_or_default();
    let mut email = std::env::var("BERTH_ACME_EMAIL").unwrap_or_default();
    let mut directory = std::env::var("BERTH_ACME_DIRECTORY").unwrap_or_default();
    let mut ca_root = std::env::var("BERTH_ACME_CA_ROOT").unwrap_or_default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-V" | "--version" => {
                println!("berthd {VERSION} ({TARGET})");
                return Command::Exit(ExitCode::SUCCESS);
            }
            "-h" | "--help" => {
                print!("{}", usage());
                return Command::Exit(ExitCode::SUCCESS);
            }
            "--check" => {
                let opened = it.next().map(|f| store::Store::open(f.as_ref()));
                return Command::Exit(match opened {
                    Some(Ok(_)) => ExitCode::SUCCESS,
                    Some(Err(e)) => {
                        eprintln!("berthd: {e}");
                        ExitCode::FAILURE
                    }
                    None => {
                        eprintln!("berthd: --check needs a file");
                        ExitCode::from(2)
                    }
                });
            }
            "--listen" | "--data" | "--edge" | "--edge-tls" | "--acme-email"
            | "--acme-directory" | "--acme-ca-root" => {
                let Some(v) = it.next() else {
                    eprintln!("berthd: {arg} needs a value");
                    return Command::Exit(ExitCode::from(2));
                };
                match arg.as_str() {
                    "--listen" => listen = v,
                    "--edge" => edge = v,
                    "--edge-tls" => edge_tls = v,
                    "--acme-email" => email = v,
                    "--acme-directory" => directory = v,
                    "--acme-ca-root" => ca_root = v,
                    _ => data_dir = Some(PathBuf::from(v)),
                }
            }
            other => {
                eprintln!("berthd: unknown argument '{other}'");
                return Command::Exit(ExitCode::from(2));
            }
        }
    }
    let listen: SocketAddr = match listen.parse() {
        Ok(a) => a,
        Err(_) => {
            eprintln!("berthd: '{listen}' is not an address like {DEFAULT_LISTEN}");
            return Command::Exit(ExitCode::from(2));
        }
    };
    let edge = match edge.as_str() {
        "" => EdgeOption::Default,
        "off" => EdgeOption::Off,
        a => match a.parse() {
            Ok(a) => EdgeOption::At(a),
            Err(_) => {
                eprintln!(
                    "berthd: --edge takes off or an address like {}",
                    DEFAULT_EDGE[0]
                );
                return Command::Exit(ExitCode::from(2));
            }
        },
    };
    let tls = match tls_options(&edge, &edge_tls, email, directory, ca_root) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("berthd: {e}");
            return Command::Exit(ExitCode::from(2));
        }
    };
    Command::Run(Box::new(Options {
        listen,
        edge,
        tls,
        data_dir: data_dir.unwrap_or_else(default_data_dir),
    }))
}

fn tls_options(
    edge: &EdgeOption,
    listen: &str,
    email: String,
    directory: String,
    ca_root: String,
) -> Result<Option<TlsOptions>, String> {
    if email.is_empty() {
        return if listen.is_empty() {
            Ok(None)
        } else {
            Err("--edge-tls needs --acme-email to get certificates".into())
        };
    }
    if !email.contains('@') {
        return Err(format!("'{email}' is not an email address"));
    }
    let ip = match edge {
        EdgeOption::Off => {
            return Err("--acme-email needs the proxy, which --edge off disables".into());
        }
        EdgeOption::At(a) => a.ip(),
        EdgeOption::Default => Ipv4Addr::LOCALHOST.into(),
    };
    let listen = if listen.is_empty() {
        SocketAddr::new(ip, 443)
    } else {
        listen
            .parse()
            .map_err(|_| "--edge-tls takes an address like 0.0.0.0:443".to_owned())?
    };
    Ok(Some(TlsOptions {
        listen,
        acme: certs::AcmeOptions {
            email,
            directory: if directory.is_empty() {
                LetsEncrypt::Production.url().to_owned()
            } else {
                directory
            },
            ca_root: Some(ca_root).filter(|p| !p.is_empty()).map(PathBuf::from),
        },
    }))
}

async fn dashboard(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    if let Some(file) = Dashboard::get(path) {
        return serve(path, file);
    }
    // Client-side routes have no file extension; let the SPA handle them.
    if !path.contains('.') {
        if let Some(file) = Dashboard::get("index.html") {
            return serve("index.html", file);
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "dashboard not embedded: run `npm run build` in web/ and rebuild berthd\n",
        )
            .into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

fn serve(path: &str, file: EmbeddedFile) -> Response {
    let cache = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        [
            (header::CONTENT_TYPE, file.metadata.mimetype().to_owned()),
            (header::CACHE_CONTROL, cache.to_owned()),
        ],
        file.data,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Option<Options> {
        match parse_args(args.iter().map(|s| s.to_string()).collect()) {
            Command::Run(o) => Some(*o),
            Command::Exit(_) => None,
        }
    }

    #[test]
    fn listen_and_data_flags() {
        let o = run(&["--listen", "127.0.0.1:8080", "--data", "x"]).unwrap();
        assert_eq!(o.listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(o.data_dir, PathBuf::from("x"));
    }

    #[test]
    fn edge_flag() {
        assert_eq!(
            run(&["--edge", "off"]).map(|o| o.edge),
            Some(EdgeOption::Off)
        );
        assert_eq!(
            run(&["--edge", "0.0.0.0:80"]).map(|o| o.edge),
            Some(EdgeOption::At("0.0.0.0:80".parse().unwrap()))
        );
        assert!(run(&["--edge", "80"]).is_none());
    }

    #[test]
    fn https_flags() {
        let tls = |args: &[&str]| run(args).map(|o| o.tls);
        assert_eq!(tls(&["--edge", "0.0.0.0:80"]), Some(None));
        let t = tls(&["--edge", "0.0.0.0:80", "--acme-email", "a@b.c"])
            .flatten()
            .unwrap();
        assert_eq!(t.listen, "0.0.0.0:443".parse().unwrap());
        assert!(t.acme.directory.contains("letsencrypt.org"));
        assert!(tls(&["--edge-tls", "0.0.0.0:443"]).is_none());
        assert!(tls(&["--acme-email", "nobody"]).is_none());
        assert!(tls(&["--edge", "off", "--acme-email", "a@b.c"]).is_none());
    }

    #[test]
    fn refuses_bad_addresses() {
        assert!(run(&["--listen", "nope"]).is_none());
        assert!(run(&["--listen"]).is_none());
        assert!(run(&["--what"]).is_none());
        assert!(run(&["--listen", "0.0.0.0:7070"]).is_some());
        assert!(run(&["--listen", "[::1]:7070"]).is_some());
    }
}
