use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use berth_runtime::{Docker, Runtime};
use futures_util::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

use crate::engine::{AppInput, Engine, EngineError, Event};
use crate::store::Desired;

pub struct Ctx {
    pub engine: Arc<Engine<Docker>>,
    pub started: Instant,
    pub data_dir: PathBuf,
}

type S = State<Arc<Ctx>>;

#[derive(Serialize)]
struct ApiError {
    error: String,
}

pub struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

impl From<EngineError> for Failure {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::BadRequest(m) => Failure(StatusCode::BAD_REQUEST, m),
            EngineError::NotFound(m) => Failure(StatusCode::NOT_FOUND, m),
            EngineError::Conflict(m) => Failure(StatusCode::CONFLICT, m),
            EngineError::Internal(m) => Failure(StatusCode::INTERNAL_SERVER_ERROR, m),
        }
    }
}

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/apps", get(list_apps).post(apply))
        .route("/api/apps/{name}", get(get_app).delete(delete_app))
        .route("/api/apps/{name}/logs", get(logs))
        .route("/api/apps/{name}/{action}", post(action))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/{id}", get(get_job))
        .route("/api/events", get(events))
        .route(
            "/api/{*rest}",
            get(not_found).post(not_found).delete(not_found),
        )
        .with_state(ctx)
}

#[derive(Serialize)]
struct Health {
    version: &'static str,
    target: &'static str,
    uptime_secs: u64,
    data_dir: String,
    runtime: RuntimeHealth,
}

#[derive(Serialize)]
struct RuntimeHealth {
    driver: &'static str,
    ok: bool,
    version: Option<String>,
    os: Option<String>,
    error: Option<String>,
}

async fn health(State(ctx): S) -> Json<Health> {
    let runtime = match ctx.engine.runtime.info().await {
        Ok(i) => RuntimeHealth {
            driver: i.driver,
            ok: true,
            version: Some(i.version),
            os: Some(i.os),
            error: None,
        },
        Err(e) => RuntimeHealth {
            driver: "docker",
            ok: false,
            version: None,
            os: None,
            error: Some(e.to_string()),
        },
    };
    Json(Health {
        version: crate::VERSION,
        target: crate::TARGET,
        uptime_secs: ctx.started.elapsed().as_secs(),
        data_dir: ctx.data_dir.display().to_string(),
        runtime,
    })
}

async fn list_apps(State(ctx): S) -> Result<Response, Failure> {
    Ok(Json(ctx.engine.views().await?).into_response())
}

async fn get_app(State(ctx): S, Path(name): Path<String>) -> Result<Response, Failure> {
    Ok(Json(ctx.engine.view(&name).await?).into_response())
}

#[derive(Serialize)]
struct Accepted<T: Serialize> {
    job: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<T>,
}

async fn apply(
    State(ctx): S,
    body: Result<Json<AppInput>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Failure> {
    let Json(input) = body.map_err(|e| Failure(StatusCode::BAD_REQUEST, e.body_text()))?;
    let (app, job) = ctx.engine.apply(input)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            job,
            app: Some(app),
        }),
    )
        .into_response())
}

async fn delete_app(State(ctx): S, Path(name): Path<String>) -> Result<Response, Failure> {
    let job = ctx.engine.delete(&name)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted::<()> { job, app: None }),
    )
        .into_response())
}

async fn action(
    State(ctx): S,
    Path((name, action)): Path<(String, String)>,
) -> Result<Response, Failure> {
    let job = match action.as_str() {
        "start" => ctx.engine.set_desired(&name, Desired::Running)?,
        "stop" => ctx.engine.set_desired(&name, Desired::Stopped)?,
        "restart" => ctx.engine.restart(&name)?,
        other => {
            return Err(Failure(
                StatusCode::NOT_FOUND,
                format!("unknown action '{other}'"),
            ));
        }
    };
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted::<()> { job, app: None }),
    )
        .into_response())
}

async fn list_jobs(State(ctx): S) -> Response {
    Json(ctx.engine.jobs()).into_response()
}

async fn get_job(State(ctx): S, Path(id): Path<u64>) -> Result<Response, Failure> {
    ctx.engine
        .job(id)
        .map(|j| Json(j).into_response())
        .ok_or_else(|| Failure(StatusCode::NOT_FOUND, format!("no job {id}")))
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    follow: bool,
    tail: Option<usize>,
}

async fn logs(
    State(ctx): S,
    Path(name): Path<String>,
    Query(q): Query<LogQuery>,
) -> Result<Response, Failure> {
    let id = ctx.engine.log_container(&name).await?;
    let tail = q.tail.unwrap_or(200).min(10_000);
    let lines = ctx.engine.runtime.logs(&id, q.follow, tail).map(|item| {
        Ok::<Bytes, Infallible>(match item {
            Ok(line) => Bytes::from(line.text),
            Err(e) => Bytes::from(format!("berthd: {e}\n")),
        })
    });
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
        ],
        Body::from_stream(lines),
    )
        .into_response())
}

async fn events(State(ctx): S) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = ctx.engine.subscribe();
    let stream = stream::unfold(rx, |mut rx| async move {
        let event = match rx.recv().await {
            Ok(Event::Job(job)) => SseEvent::default()
                .event("job")
                .data(serde_json::to_string(&job).unwrap_or_default()),
            // Lagged means this client missed events, so it reloads everything.
            Ok(Event::Apps) | Err(RecvError::Lagged(_)) => {
                SseEvent::default().event("apps").data("{}")
            }
            Err(RecvError::Closed) => return None,
        };
        Some((Ok(event), rx))
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20)))
}

async fn not_found() -> Failure {
    Failure(StatusCode::NOT_FOUND, "not found".into())
}
