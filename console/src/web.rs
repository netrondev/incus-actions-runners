//! The page and its API.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    App,
    config::{Host, HostKind, Workload},
    hosts::{self, AgentAct, Ask, OtherAct, SandboxAct},
};

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/state", get(state))
        .route("/api/settings", put(save_ui))
        .route("/api/discover", post(discover))
        .route("/api/problem", post(page_problem))
        .route("/api/hosts", post(add_host))
        .route("/api/hosts/{host}", axum::routing::delete(remove_host))
        .route("/api/hosts/{host}/slots/{slot}/pause", post(pause))
        .route("/api/hosts/{host}/slots/{slot}/resume", post(resume))
        .route("/api/hosts/{host}/logs/{slot}", get(logs))
        .route("/api/hosts/{host}/cap/{rate}", put(cap))
        .route("/api/hosts/{host}/net/{group}", put(net))
        .route("/api/hosts/{host}/sandbox", post(sandbox_create))
        .route("/api/hosts/{host}/sandbox/{act}", post(sandbox))
        .route("/api/hosts/{host}/gpu", post(gpu_run).delete(gpu_release))
        .route("/api/hosts/{host}/agents/{name}/{act}", post(agent))
        .route("/api/hosts/{host}/others/{name}/{act}", post(other))
        .route("/mcp", post(crate::mcp::answer))
        .fallback(get(page))
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            only_this_page,
        ))
        .with_state(app)
}

/// The built front end (web/, `npm run build`).
static DIST: include_dir::Dir = include_dir::include_dir!("$CARGO_MANIFEST_DIR/web/dist");

async fn page(uri: Uri) -> Response {
    let path = match uri.path().trim_start_matches('/') {
        "" => "index.html",
        path => path,
    };
    let Some(file) = DIST.get_file(path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let kind = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    };
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "no-cache"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:",
        ),
    ];
    (headers, file.contents()).into_response()
}

/// Listening on localhost does not keep other web pages out: your browser can reach it for them.
/// The Host check stops DNS rebinding; the custom header can't be sent cross-site without a
/// preflight, which is never answered.
async fn only_this_page(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let headers: &HeaderMap = request.headers();
    let listen = app.config.listen;
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let known = host == listen.to_string()
        || (listen.ip().is_loopback() && host == format!("localhost:{}", listen.port()))
        || app.config.allowed_hosts.iter().any(|h| h == host);
    if !known {
        return (
            StatusCode::FORBIDDEN,
            "unknown host name; see allowed_hosts in the config",
        )
            .into_response();
    }
    if request.method() != Method::GET && !headers.contains_key("x-console") {
        return (StatusCode::FORBIDDEN, "missing x-console header").into_response();
    }
    let what = format!("{} {}", request.method(), request.uri().path());
    let response = next.run(request).await;
    let status = response.status();
    if what.contains(" /api/") && (status.is_client_error() || status.is_server_error()) {
        let why = response.extensions().get::<Why>();
        let why = why.map_or("", |Why(text)| text);
        tracing::error!(status = status.as_u16(), "{what}: {why}");
    }
    response
}

/// What a failed request was told, for the log.
#[derive(Clone)]
struct Why(String);

/// An error in the page itself.
async fn page_problem(Json(text): Json<String>) -> StatusCode {
    let text: String = text.chars().take(2000).collect();
    tracing::error!("in the page: {text:?}");
    StatusCode::NO_CONTENT
}

/// Errors reach the page as `{"error": "..."}`.
struct Failure(StatusCode, anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for Failure {
    fn from(e: E) -> Self {
        Self(StatusCode::BAD_GATEWAY, e.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let why = format!("{:#}", self.1);
        let mut response = (self.0, Json(json!({ "error": why }))).into_response();
        response.extensions_mut().insert(Why(why));
        response
    }
}

type Reply = Result<Json<Value>, Failure>;

fn refuse(code: StatusCode, why: &str) -> Failure {
    Failure(code, anyhow::anyhow!("{why}"))
}

async fn find(app: &App, name: &str) -> Result<Host, Failure> {
    app.all_hosts()
        .await
        .into_iter()
        .find(|h| h.name == name)
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "no such host"))
}

async fn find_runner(app: &App, name: &str) -> Result<Host, Failure> {
    let host = find(app, name).await?;
    if host.kind != HostKind::Runner {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "that machine has no runners",
        ));
    }
    Ok(host)
}

async fn state(State(app): State<Arc<App>>) -> Json<Value> {
    let settings = app.settings.read().await.clone();
    let answers = app.hosts.read().await;
    let hosts: Vec<Value> = app
        .all_hosts()
        .await
        .iter()
        .map(|host| {
            json!({
                "name": host.name, "address": host.address, "user": host.user, "kind": host.kind,
                "vram_gb": host.vram_gb, "added": settings.extra_hosts.contains(host),
                "now": answers.get(&host.name),
            })
        })
        .collect();
    Json(json!({
        "time": crate::now(),
        "hosts": hosts,
        "repos": app.config.repos.clone(),
        "github": *app.repos.read().await,
        "workloads": app.config.workloads,
        "release": hosts::release(),
        "can_discover": !app.config.discover.is_empty(),
        "ui": settings.ui,
    }))
}

async fn save_ui(State(app): State<Arc<App>>, Json(ui): Json<Value>) -> Reply {
    let mut settings = app.settings.write().await;
    settings.ui = ui;
    app.settings_file.save(&settings)?;
    Ok(Json(json!({ "ok": true })))
}

async fn discover(State(app): State<Arc<App>>) -> Json<Value> {
    let mut found = Vec::new();
    for net in &app.config.discover {
        found.extend(hosts::discover(net).await);
    }
    Json(json!({ "machines": found }))
}

async fn add_host(State(app): State<Arc<App>>, Json(host): Json<Host>) -> Reply {
    host.validate()
        .map_err(|e| Failure(StatusCode::BAD_REQUEST, e))?;
    if app.all_hosts().await.iter().any(|h| h.name == host.name) {
        return Err(refuse(
            StatusCode::CONFLICT,
            "there is already a machine with that name",
        ));
    }
    let mut settings = app.settings.write().await;
    settings.extra_hosts.push(host);
    app.settings_file.save(&settings)?;
    Ok(Json(json!({ "message": "added" })))
}

async fn remove_host(State(app): State<Arc<App>>, Path(name): Path<String>) -> Reply {
    let mut settings = app.settings.write().await;
    settings.extra_hosts.retain(|h| h.name != name);
    app.settings_file.save(&settings)?;
    Ok(Json(json!({ "message": "removed" })))
}

async fn act(app: &App, host: &Host, ask: Ask<'_>) -> Reply {
    tracing::info!(host = host.name, "{}", ask.label());
    let result = app.ssh.helper(host, ask).await;
    app.poke.notify_waiters();
    let out = result?;
    Ok(Json(
        json!({ "message": out.lines().last().unwrap_or("done") }),
    ))
}

async fn pause(State(app): State<Arc<App>>, Path((host, slot)): Path<(String, String)>) -> Reply {
    let host = find_runner(&app, &host).await?;
    let reply = act(&app, &host, Ask::Pause(&slot)).await?;
    app.pausing.lock().await.insert((host.name, slot));
    Ok(reply)
}

async fn resume(State(app): State<Arc<App>>, Path((host, slot)): Path<(String, String)>) -> Reply {
    let host = find_runner(&app, &host).await?;
    app.pausing
        .lock()
        .await
        .remove(&(host.name.clone(), slot.clone()));
    act(&app, &host, Ask::Resume(&slot)).await
}

async fn logs(State(app): State<Arc<App>>, Path((host, slot)): Path<(String, String)>) -> Reply {
    let host = find_runner(&app, &host).await?;
    let text = app.ssh.helper(&host, Ask::Logs(&slot)).await?;
    Ok(Json(json!({ "text": text })))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GpuRequest {
    /// One from the config, perhaps with other models.
    Preset {
        preset: String,
        #[serde(default)]
        ollama_models: Option<Vec<String>>,
    },
    Custom {
        custom: Workload,
    },
}

async fn gpu_run(
    State(app): State<Arc<App>>,
    Path(host): Path<String>,
    Json(request): Json<GpuRequest>,
) -> Reply {
    let host = find_runner(&app, &host).await?;
    let workload = match request {
        GpuRequest::Custom { custom } => custom,
        GpuRequest::Preset {
            preset,
            ollama_models,
        } => {
            let mut workload = app
                .config
                .workloads
                .iter()
                .find(|w| w.name == preset)
                .cloned()
                .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "no such workload"))?;
            if let Some(models) = ollama_models {
                if models != workload.ollama_models {
                    workload.ollama_create.clear(); // they are made from the preset's own models
                }
                workload.ollama_models = models;
            }
            workload
        }
    };
    let spec = serde_json::to_vec(&workload)?;
    act(&app, &host, Ask::GpuRun(spec)).await
}

async fn cap(State(app): State<Arc<App>>, Path((host, rate)): Path<(String, u16)>) -> Reply {
    if rate > 9999 {
        return Err(refuse(StatusCode::BAD_REQUEST, "that is over 9999 MB/s"));
    }
    let host = find_runner(&app, &host).await?;
    act(&app, &host, Ask::Cap(rate)).await
}

/// The helper checks the rules; here they only have to be JSON.
async fn net(
    State(app): State<Arc<App>>,
    Path((host, group)): Path<(String, String)>,
    Json(rules): Json<Value>,
) -> Reply {
    let host = find_runner(&app, &host).await?;
    act(&app, &host, Ask::Net(&group, serde_json::to_vec(&rules)?)).await
}

async fn sandbox_create(
    State(app): State<Arc<App>>,
    Path(host): Path<String>,
    Json(size): Json<Value>,
) -> Reply {
    let host = find_runner(&app, &host).await?;
    let size = serde_json::to_vec(&size)?;
    act(&app, &host, Ask::SandboxCreate(size)).await
}

async fn sandbox(
    State(app): State<Arc<App>>,
    Path((host, what)): Path<(String, SandboxAct)>,
) -> Reply {
    let host = find_runner(&app, &host).await?;
    act(&app, &host, Ask::Sandbox(what)).await
}

async fn agent(
    State(app): State<Arc<App>>,
    Path((host, name, what)): Path<(String, String, AgentAct)>,
) -> Reply {
    let host = find_runner(&app, &host).await?;
    act(&app, &host, Ask::Agent(what, &name, None)).await
}

async fn other(
    State(app): State<Arc<App>>,
    Path((host, name, what)): Path<(String, String, OtherAct)>,
) -> Reply {
    let host = find_runner(&app, &host).await?;
    act(&app, &host, Ask::Other(what, &name)).await
}

async fn gpu_release(State(app): State<Arc<App>>, Path(host): Path<String>) -> Reply {
    let host = find_runner(&app, &host).await?;
    act(&app, &host, Ask::GpuRelease).await
}
