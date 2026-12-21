use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Instant;

use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rust_embed::{EmbeddedFile, RustEmbed};
use serde::Serialize;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TARGET: &str = env!("BERTH_TARGET");
const DEFAULT_LISTEN: &str = "127.0.0.1:7070";

#[derive(RustEmbed)]
#[folder = "../../web/dist"]
#[allow_missing = true]
struct Dashboard;

#[derive(Clone)]
struct AppState {
    started: Instant,
}

#[derive(Serialize)]
struct Health {
    version: &'static str,
    target: &'static str,
    uptime_secs: u64,
}

#[derive(Serialize)]
struct ApiError {
    error: &'static str,
}

enum Command {
    Run(SocketAddr),
    Exit(ExitCode),
}

#[tokio::main]
async fn main() -> ExitCode {
    let listen = match parse_args(std::env::args().skip(1).collect()) {
        Command::Run(addr) => addr,
        Command::Exit(code) => return code,
    };

    let state = AppState {
        started: Instant::now(),
    };
    let app = Router::new()
        .route("/api/health", get(health))
        .route("/api/{*rest}", get(api_not_found))
        .fallback(dashboard)
        .with_state(state);

    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("berthd: cannot listen on {listen}: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("berthd {VERSION} listening on http://{listen}");
    if Dashboard::get("index.html").is_none() {
        eprintln!("berthd: dashboard not embedded, build web/ before compiling");
    }

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
    {
        eprintln!("berthd: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn parse_args(args: Vec<String>) -> Command {
    let mut listen = std::env::var("BERTH_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.into());
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-V" | "--version" => {
                println!("berthd {VERSION} ({TARGET})");
                return Command::Exit(ExitCode::SUCCESS);
            }
            "-h" | "--help" => {
                println!(
                    "berthd {VERSION}\n\n\
                     usage: berthd [--listen <addr>]\n\n  \
                     --listen <addr>   address to bind, default {DEFAULT_LISTEN} (env BERTH_LISTEN)"
                );
                return Command::Exit(ExitCode::SUCCESS);
            }
            "--listen" => match it.next() {
                Some(v) => listen = v,
                None => {
                    eprintln!("berthd: --listen needs an address");
                    return Command::Exit(ExitCode::from(2));
                }
            },
            other => {
                eprintln!("berthd: unknown argument '{other}'");
                return Command::Exit(ExitCode::from(2));
            }
        }
    }
    match listen.parse() {
        Ok(addr) => Command::Run(addr),
        Err(_) => {
            eprintln!("berthd: '{listen}' is not an address like {DEFAULT_LISTEN}");
            Command::Exit(ExitCode::from(2))
        }
    }
}

async fn health(State(state): State<AppState>) -> Json<Health> {
    Json(Health {
        version: VERSION,
        target: TARGET,
        uptime_secs: state.started.elapsed().as_secs(),
    })
}

async fn api_not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(ApiError { error: "not found" })).into_response()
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

    fn run_addr(args: &[&str]) -> Option<SocketAddr> {
        match parse_args(args.iter().map(|s| s.to_string()).collect()) {
            Command::Run(addr) => Some(addr),
            Command::Exit(_) => None,
        }
    }

    #[test]
    fn listen_flag_overrides_default() {
        assert_eq!(
            run_addr(&["--listen", "0.0.0.0:8080"]),
            "0.0.0.0:8080".parse().ok()
        );
    }

    #[test]
    fn bad_address_exits() {
        assert_eq!(run_addr(&["--listen", "nope"]), None);
        assert_eq!(run_addr(&["--listen"]), None);
        assert_eq!(run_addr(&["--what"]), None);
    }
}
