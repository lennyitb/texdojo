//! HTTP API.

use std::convert::Infallible;
use std::sync::atomic::Ordering;

use anyhow::Result;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bollard::container::LogOutput;
use futures_util::StreamExt;
use subtle::ConstantTimeEq;
use texdojo_api::{
    safe_rel_path, ApiError, CompileRequest, CreateEnv, DeleteFiles, Env, Event, ExecRequest,
    Health, ImageInfo, Manifest, Stream, SyncResult, NDJSON,
};
use texdojo_runner::{compile_command, RunSpec};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tower_http::trace::TraceLayer;
use tracing::warn;

use crate::workspace::{self, Owner};
use crate::{db, image, SharedState};

pub struct AppError(StatusCode, String);

impl AppError {
    fn new(code: StatusCode, msg: impl Into<String>) -> Self {
        AppError(code, msg.into())
    }
    fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "no such environment")
    }
    fn busy() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "this environment is busy with another compile or sync",
        )
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        let e = e.into();
        warn!("request failed: {e:#}");
        AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

type ApiResult<T> = Result<T, AppError>;

pub fn router(state: SharedState) -> Router {
    let protected = Router::new()
        .route("/envs", post(create_env).get(list_envs))
        .route("/envs/{id}", get(get_env).delete(delete_env))
        .route(
            "/envs/{id}/files",
            get(get_manifest).put(put_files).delete(delete_files),
        )
        .route("/envs/{id}/compile", post(compile))
        .route("/envs/{id}/exec", post(exec))
        .route("/envs/{id}/output/{*path}", get(get_output))
        .route("/image", get(image_status))
        .route("/classes/sync", post(classes_sync))
        .layer(DefaultBodyLimit::max(state.cfg.max_upload_bytes))
        .layer(middleware::from_fn_with_state(state.clone(), auth));

    let api = Router::new()
        .route("/healthz", get(health))
        .merge(protected)
        .with_state(state.clone());

    let app = if state.cfg.base_path.is_empty() {
        api
    } else {
        Router::new().nest(&state.cfg.base_path, api)
    };
    app.layer(TraceLayer::new_for_http())
}

async fn auth(State(state): State<SharedState>, req: Request, next: Next) -> Response {
    let Some(token) = &state.cfg.token else {
        return next.run(req).await;
    };
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if bool::from(given.as_bytes().ct_eq(token.as_bytes())) {
        next.run(req).await
    } else {
        AppError::new(StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response()
    }
}

async fn health() -> Json<Health> {
    Json(Health {
        ok: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

fn owner(state: &SharedState) -> Owner {
    Owner(state.cfg.run_ids())
}

fn check_id(id: &str) -> ApiResult<()> {
    if id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(AppError::not_found())
    }
}

async fn load_env(state: &SharedState, id: &str) -> ApiResult<Env> {
    check_id(id)?;
    db::get(&state.db, id)
        .await?
        .ok_or_else(AppError::not_found)
}

fn check_main(main: &str) -> ApiResult<()> {
    if safe_rel_path(main).is_none() || !main.ends_with(".tex") {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            format!("main file must be a relative .tex path, got {main:?}"),
        ));
    }
    Ok(())
}

async fn create_env(
    State(state): State<SharedState>,
    Json(req): Json<CreateEnv>,
) -> ApiResult<(StatusCode, Json<Env>)> {
    let main = req.main.unwrap_or_else(|| "main.tex".into());
    check_main(&main)?;
    let name = req.name.trim();
    if name.is_empty() || name.len() > 200 {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "name must be 1-200 characters",
        ));
    }
    let env = Env {
        id: uuid::Uuid::new_v4().simple().to_string(),
        name: name.to_string(),
        engine: req.engine.unwrap_or_default(),
        main,
        created_at: db::now(),
        last_compiled_at: None,
        last_exit_code: None,
    };
    workspace::create_dir(&state.cfg.env_dir(&env.id), owner(&state))?;
    db::insert(&state.db, &env).await?;
    Ok((StatusCode::CREATED, Json(env)))
}

async fn list_envs(State(state): State<SharedState>) -> ApiResult<Json<Vec<Env>>> {
    Ok(Json(db::list(&state.db).await?))
}

async fn get_env(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult<Json<Env>> {
    Ok(Json(load_env(&state, &id).await?))
}

async fn delete_env(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    load_env(&state, &id).await?;
    let _busy = state.try_busy(&id).ok_or_else(AppError::busy)?;
    let dir = state.cfg.env_dir(&id);
    tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    })
    .await??;
    db::delete(&state.db, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_manifest(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Manifest>> {
    load_env(&state, &id).await?;
    let dir = state.cfg.env_dir(&id);
    Ok(Json(
        tokio::task::spawn_blocking(move || workspace::manifest(&dir)).await??,
    ))
}

async fn put_files(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<SyncResult>> {
    load_env(&state, &id).await?;
    let busy = state.try_busy(&id).ok_or_else(AppError::busy)?;
    let dir = state.cfg.env_dir(&id);
    let own = owner(&state);
    let written = tokio::task::spawn_blocking(move || {
        let _busy = busy;
        workspace::extract(&dir, &body[..], own)
    })
    .await?
    .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok(Json(SyncResult {
        written,
        deleted: 0,
    }))
}

async fn delete_files(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<DeleteFiles>,
) -> ApiResult<Json<SyncResult>> {
    load_env(&state, &id).await?;
    let busy = state.try_busy(&id).ok_or_else(AppError::busy)?;
    let dir = state.cfg.env_dir(&id);
    let deleted = tokio::task::spawn_blocking(move || {
        let _busy = busy;
        workspace::delete(&dir, &req.paths)
    })
    .await?
    .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok(Json(SyncResult {
        written: 0,
        deleted,
    }))
}

async fn get_output(
    State(state): State<SharedState>,
    Path((id, path)): Path<(String, String)>,
) -> ApiResult<Response> {
    load_env(&state, &id).await?;
    let dir = state.cfg.env_dir(&id);
    let p = path.clone();
    let data = tokio::task::spawn_blocking(move || workspace::read_file(&dir, &p))
        .await?
        .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, format!("{path} not found")))?;
    let mime = match path.rsplit('.').next().unwrap_or("") {
        "pdf" => "application/pdf",
        "gz" => "application/gzip",
        "log" | "tex" | "txt" | "aux" | "bib" | "cls" | "sty" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    Ok(([(header::CONTENT_TYPE, mime)], data).into_response())
}

/// An NDJSON response fed by `rx`. `X-Accel-Buffering: no` tells nginx to pass it through live.
fn event_stream(rx: mpsc::UnboundedReceiver<Event>) -> Response {
    let body = UnboundedReceiverStream::new(rx).map(|ev| {
        let mut line = serde_json::to_vec(&ev).unwrap_or_default();
        line.push(b'\n');
        Ok::<_, Infallible>(Bytes::from(line))
    });
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    (headers, Body::from_stream(body)).into_response()
}

fn log_event(out: LogOutput) -> Option<Event> {
    let (stream, bytes) = match out {
        LogOutput::StdOut { message } | LogOutput::Console { message } => (Stream::Stdout, message),
        LogOutput::StdErr { message } => (Stream::Stderr, message),
        LogOutput::StdIn { .. } => return None,
    };
    Some(Event::Log {
        stream,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

async fn require_image(state: &SharedState) -> ApiResult<()> {
    if state.building.load(Ordering::SeqCst) {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the compile image is being built; try again in a few minutes",
        ));
    }
    if texdojo_runner::image_info(&state.docker, &state.cfg.tex_image)
        .await
        .is_none()
    {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "compile image {} is missing; run `texdojo classes sync` to build it",
                state.cfg.tex_image
            ),
        ));
    }
    Ok(())
}

/// Runs `cmd` in a fresh container on the environment's workspace and streams events.
fn spawn_run(
    state: SharedState,
    env_id: String,
    cmd: Vec<String>,
    busy: crate::BusyGuard,
    record: bool,
) -> Response {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _busy = busy;
        let permit = match state.slots.try_acquire() {
            Ok(p) => p,
            Err(_) => {
                let _ = tx.send(Event::Log {
                    stream: Stream::Stderr,
                    text: "texdojo: waiting for a free compile slot\n".into(),
                });
                match state.slots.acquire().await {
                    Ok(p) => p,
                    Err(_) => return,
                }
            }
        };
        let spec = RunSpec {
            host_workspace: state.cfg.host_env_dir(&env_id),
            cmd,
            image: state.cfg.tex_image.clone(),
            user: state.cfg.run_user.clone(),
            limits: state.cfg.limits.clone(),
        };
        let log_tx = tx.clone();
        let result = texdojo_runner::run(&state.docker, &spec, move |out| {
            if let Some(ev) = log_event(out) {
                let _ = log_tx.send(ev);
            }
        })
        .await;
        drop(permit);
        match result {
            Ok(outcome) => {
                if outcome.oom_killed {
                    let _ = tx.send(Event::Log {
                        stream: Stream::Stderr,
                        text: format!(
                            "texdojo: the compile ran out of memory ({} MB limit); \
                             raise TEXDOJO_MEMORY_MB on the server\n",
                            state.cfg.limits.memory_bytes / (1024 * 1024)
                        ),
                    });
                }
                if record {
                    if let Err(e) = db::record_compile(&state.db, &env_id, outcome.exit_code).await
                    {
                        warn!("recording compile result: {e:#}");
                    }
                }
                let _ = tx.send(Event::Done {
                    exit_code: outcome.exit_code,
                    timed_out: outcome.timed_out,
                    elapsed_ms: outcome.elapsed.as_millis() as u64,
                });
            }
            Err(e) => {
                warn!("run in {env_id} failed: {e:#}");
                let _ = tx.send(Event::Error {
                    message: format!("{e:#}"),
                });
            }
        }
    });
    event_stream(rx)
}

async fn compile(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Option<Json<CompileRequest>>,
) -> ApiResult<Response> {
    let mut env = load_env(&state, &id).await?;
    let req = body.map(|Json(r)| r).unwrap_or_default();
    if let Some(main) = req.main {
        check_main(&main)?;
        env.main = main;
    }
    if let Some(engine) = req.engine {
        env.engine = engine;
    }
    db::update_settings(&state.db, &id, env.engine, &env.main).await?;
    require_image(&state).await?;
    let busy = state.try_busy(&id).ok_or_else(AppError::busy)?;
    // After a failed or killed compile, make latexmk run again even if no source changed.
    let force = env.last_exit_code != Some(0);
    let cmd = compile_command(env.engine, &env.main, force);
    Ok(spawn_run(state, id, cmd, busy, true))
}

async fn exec(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<ExecRequest>,
) -> ApiResult<Response> {
    load_env(&state, &id).await?;
    let Some(program) = req.cmd.first() else {
        return Err(AppError::new(StatusCode::BAD_REQUEST, "empty command"));
    };
    if !state.cfg.exec_allow.iter().any(|p| p == program) {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            format!(
                "{program:?} is not allowed; allowed: {}",
                state.cfg.exec_allow.join(", ")
            ),
        ));
    }
    let tex_program = ["lualatex", "pdflatex", "xelatex", "latexmk"].contains(&program.as_str());
    let escapes = |a: &String| {
        a.contains("shell-escape") || a.contains("shell-restricted") || a == "-r" || a == "-e"
    };
    if tex_program && req.cmd.iter().any(escapes) {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "shell escape and latexmk -r/-e are not allowed",
        ));
    }
    require_image(&state).await?;
    let busy = state.try_busy(&id).ok_or_else(AppError::busy)?;
    Ok(spawn_run(state, id, req.cmd, busy, false))
}

async fn image_status(State(state): State<SharedState>) -> ApiResult<Json<ImageInfo>> {
    let info = texdojo_runner::image_info(&state.docker, &state.cfg.tex_image).await;
    Ok(Json(ImageInfo {
        image: state.cfg.tex_image.clone(),
        present: info.is_some(),
        id: info.as_ref().map(|i| i.0.clone()),
        created: info.map(|i| i.1),
        building: state.building.load(Ordering::SeqCst),
        class_repos: state.cfg.class_repos.clone(),
    }))
}

/// Builds the compile image. The caller must hold the build guard.
pub async fn build_tex_image(state: &SharedState, mut on_line: impl FnMut(&str)) -> Result<()> {
    // Pull the TeX Live base only when it is missing, so a rebuild never moves to a
    // newer TeX Live by surprise. Pin TEXDOJO_BASE_IMAGE to a year tag to be explicit.
    texdojo_runner::ensure_image(&state.docker, &state.cfg.base_image, |l| {
        on_line(&format!("{l}\n"))
    })
    .await?;
    let cfg = state.cfg.clone();
    let (context, _fonts) =
        tokio::task::spawn_blocking(move || image::build_context(&cfg)).await??;
    texdojo_runner::build_image(
        &state.docker,
        &state.cfg.tex_image,
        context,
        &image::build_args(&state.cfg),
        on_line,
    )
    .await
}

async fn classes_sync(State(state): State<SharedState>) -> ApiResult<Response> {
    let guard = state
        .try_build()
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "an image build is already running"))?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _guard = guard;
        let started = std::time::Instant::now();
        let fonts = image::font_files(&state.cfg.fonts_dir)
            .map(|f| f.len())
            .unwrap_or(0);
        let _ = tx.send(Event::Log {
            stream: Stream::Stdout,
            text: format!(
                "texdojo: building {} from {} with {fonts} font file(s) and class repos: {}\n",
                state.cfg.tex_image,
                state.cfg.base_image,
                if state.cfg.class_repos.is_empty() {
                    "none".to_string()
                } else {
                    state.cfg.class_repos.join(", ")
                }
            ),
        });
        let log_tx = tx.clone();
        let result = build_tex_image(&state, move |line| {
            let _ = log_tx.send(Event::Log {
                stream: Stream::Stdout,
                text: line.to_string(),
            });
        })
        .await;
        let _ = tx.send(match result {
            Ok(()) => Event::Done {
                exit_code: Some(0),
                timed_out: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            },
            Err(e) => Event::Error {
                message: format!("{e:#}"),
            },
        });
    });
    Ok(event_stream(rx))
}
