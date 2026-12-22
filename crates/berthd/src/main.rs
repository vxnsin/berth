use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use berth_runtime::Docker;
use rust_embed::{EmbeddedFile, RustEmbed};
use tokio::net::{TcpListener, TcpStream};

mod account_api;
mod accounts;
mod api;
#[cfg(test)]
mod api_tests;
mod auth;
mod crypto;
mod edge;
mod engine;
mod projects_api;
mod store;
mod vault;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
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
}

#[derive(Debug, PartialEq)]
enum EdgeOption {
    Default,
    At(SocketAddr),
    Off,
}

enum Command {
    Run(Options),
    Exit(ExitCode),
}

#[tokio::main]
async fn main() -> ExitCode {
    let opts = match parse_args(std::env::args().skip(1).collect()) {
        Command::Run(o) => o,
        Command::Exit(code) => return code,
    };

    if let Err(e) = std::fs::create_dir_all(&opts.data_dir) {
        eprintln!("berthd: cannot create {}: {e}", opts.data_dir.display());
        return ExitCode::FAILURE;
    }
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
    let engine = Arc::new(engine::Engine::new(Docker::connect(), store.clone(), vault));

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
    let ctx = Arc::new(api::Ctx {
        engine: engine.clone(),
        started: Instant::now(),
        data_dir: opts.data_dir.clone(),
        store,
        throttle: auth::Throttle::default(),
    });
    let app = api::router(ctx).fallback(dashboard);
    let routes = engine.clone();
    let proxy = edge::router(move || routes.routes(), app.clone());

    let listener = match TcpListener::bind(opts.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("berthd: cannot listen on {}: {e}", opts.listen);
            return ExitCode::FAILURE;
        }
    };
    println!("berthd {VERSION} listening on http://{}", opts.listen);
    match open_edge(&opts.edge).await {
        Ok(listeners) => {
            for (i, l) in listeners.into_iter().enumerate() {
                if let (0, Ok(addr)) = (i, l.local_addr()) {
                    engine.set_edge_port(addr.port());
                    println!(
                        "berthd proxy on {addr}, dashboard at {}",
                        edge::url(edge::DASHBOARD_HOST, addr.port())
                    );
                }
                let service = proxy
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
            if opts.edge != EdgeOption::Default {
                return ExitCode::FAILURE;
            }
        }
    }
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

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    {
        eprintln!("berthd: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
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
         --data <dir>      where berthd keeps its database (env BERTH_DATA)\n",
        DEFAULT_EDGE[0], DEFAULT_EDGE[1]
    )
}

fn parse_args(args: Vec<String>) -> Command {
    let mut listen = std::env::var("BERTH_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.into());
    let mut data_dir = std::env::var_os("BERTH_DATA").map(PathBuf::from);
    let mut edge = std::env::var("BERTH_EDGE").unwrap_or_default();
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
            "--listen" | "--data" | "--edge" => {
                let Some(v) = it.next() else {
                    eprintln!("berthd: {arg} needs a value");
                    return Command::Exit(ExitCode::from(2));
                };
                match arg.as_str() {
                    "--listen" => listen = v,
                    "--edge" => edge = v,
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
    Command::Run(Options {
        listen,
        edge,
        data_dir: data_dir.unwrap_or_else(default_data_dir),
    })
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
            Command::Run(o) => Some(o),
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
    fn refuses_bad_addresses() {
        assert!(run(&["--listen", "nope"]).is_none());
        assert!(run(&["--listen"]).is_none());
        assert!(run(&["--what"]).is_none());
        assert!(run(&["--listen", "0.0.0.0:7070"]).is_some());
        assert!(run(&["--listen", "[::1]:7070"]).is_some());
    }
}
