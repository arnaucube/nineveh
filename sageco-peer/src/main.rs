mod downloads;
mod library;
mod metadata;
mod network;
mod state;
mod transport;

use std::{
    collections::HashMap,
    net::Ipv4Addr,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use clap::Parser;
use sageco_indexer::wire::{self, Identity, Metadata};
use serde::{Deserialize, Serialize};
use state::{Settings, Source, Status, Store, Transfer};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore},
};
use tokio_util::sync::CancellationToken;
use tower_http::services::ServeDir;
use transport::TlsListener;

#[derive(Parser)]
#[command(about = "Sageco peer and local browser interface")]
struct Args {
    #[arg(long, default_value_t = 57631)]
    port: u16,
    /// TOML settings file. Relative paths resolve from the working directory.
    #[arg(long, default_value = "config.toml")]
    config: PathBuf,
    /// Directory produced by npm run build in ui/.
    #[arg(long, env = "SAGECO_UI_DIR")]
    ui_dir: Option<PathBuf>,
}

struct Peer {
    home: PathBuf,
    config: PathBuf,
    config_base: PathBuf,
    store: Store,
    identity: Arc<Identity>,
    public_key: String,
    transfer: Option<Transfer>,
    management_port: u16,
    http: reqwest::Client,
    queue: Notify,
    announce: Notify,
    library_lock: Mutex<()>,
    active: Mutex<HashMap<String, CancellationToken>>,
    tickets: Mutex<HashMap<String, downloads::Ticket>>,
    sent: Mutex<HashMap<String, i64>>,
    uploads: Arc<Semaphore>,
}
type App = Arc<Peer>;

impl Peer {
    fn blob(&self, id: &str) -> PathBuf {
        self.home.join("shares").join(id)
    }
    fn partial(&self, id: &str) -> PathBuf {
        self.home.join("partials").join(id)
    }
}

pub struct ApiError(StatusCode, String);
pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    fn bad(message: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, message.to_string())
    }
    fn missing(message: &str) -> Self {
        Self(StatusCode::NOT_FOUND, message.into())
    }
    fn busy(message: &str) -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, message.into())
    }
    fn internal(error: impl std::fmt::Display) -> Self {
        eprintln!("Peer error: {error}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "peer operation failed".into(),
        )
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("could not initialize TLS"))?;
    let config = std::path::absolute(args.config)?;
    let config_base = config
        .parent()
        .context("missing config directory")?
        .to_owned();
    state::make_private_dir(&config_base)?;
    let config_base = config_base.canonicalize()?;
    let home = config_base.join("node");
    for path in [&home, &home.join("shares"), &home.join("partials")] {
        state::make_private_dir(path)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("lock"))?;
    lock.try_lock()
        .context("a Sageco peer is already using this data directory")?;
    let mut settings: Settings = if config.exists() {
        toml::from_str(&std::fs::read_to_string(&config)?)?
    } else {
        Settings::default()
    };
    settings.validate(&config_base)?;
    if !config.exists() {
        state::private_write(&config, toml::to_string_pretty(&settings)?.as_bytes())?;
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, args.port))
        .await
        .context("bind management port")?;
    let management_port = listener.local_addr()?.port();
    let transfer = if let Some(address) = settings.transfer_listen {
        let socket = TcpListener::bind(address)
            .await
            .context("bind transfer port")?;
        let (certificate, key) = transfer_identity(&home)?;
        let pin = blake3::hash(&certificate).to_hex().to_string();
        let server = transport::server_config(vec![certificate], key)?;
        let bound = socket.local_addr()?;
        Some((
            TlsListener::new(socket, server),
            Transfer {
                configured: address,
                bound,
                pin,
            },
        ))
    } else {
        None
    };
    let (tls_listener, transfer) = transfer.map_or((None, None), |(listener, info)| {
        (Some(listener), Some(info))
    });
    let identity = state::identity(&home)?;
    let public_key = identity.public_key();
    let store = Store::open(&home.join("state.sqlite"), settings)?;
    store.update(|data| {
        for share in data.shares.values_mut().filter(|share| share.published) {
            if !data.settings.allows(&share.format) {
                share.published = false;
            }
            library::invalidate(share);
        }
        Ok(())
    })?;
    let app = Arc::new(Peer {
        home,
        config,
        config_base,
        store,
        identity,
        public_key,
        transfer,
        management_port,
        http: network::client()?,
        queue: Notify::new(),
        announce: Notify::new(),
        library_lock: Mutex::new(()),
        active: Mutex::default(),
        tickets: Mutex::default(),
        sent: Mutex::default(),
        uploads: Arc::new(Semaphore::new(8)),
    });

    let ui_path = args
        .ui_dir
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/build"));
    if !ui_path.join("index.html").is_file() {
        eprintln!(
            "Management UI assets are missing at {}. Build the UI or pass --ui-dir.",
            ui_path.display()
        );
    }
    let management = management_routes(app.clone(), ui_path);
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    tokio::spawn(async move {
        shutdown().await;
        signal.cancel();
    });
    let _polls = tokio::spawn(network::run_polls(app.clone()));
    let _offers = tokio::spawn(network::run_announcements(app.clone()));
    let _queue = tokio::spawn(downloads::run_queue(app.clone()));
    if let Some(listener) = tls_listener {
        let transfer = Router::new()
            .route("/v1/files/{id}", get(downloads::serve_file))
            .route("/v1/receive/{ticket}", post(downloads::receive_callback))
            .with_state(app);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, transfer)
                .with_graceful_shutdown(cancel.cancelled_owned())
                .await
            {
                eprintln!("Peer transfer listener failed: {error}");
            }
        });
    }
    println!("Sageco: http://127.0.0.1:{management_port}");
    axum::serve(listener, management)
        .with_graceful_shutdown(cancel.cancelled_owned())
        .await?;
    Ok(())
}

async fn shutdown() {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM listener");
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = signal.recv() => {} }
}

fn transfer_identity(home: &std::path::Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let path = home.join("transfer.json");
    if path.exists() {
        return Ok(serde_json::from_slice(&state::private_read(&path)?)?);
    }
    let pair = transport::local_certificate()?;
    state::private_write(&path, &serde_json::to_vec(&pair)?)?;
    Ok(pair)
}

fn management_routes(app: App, ui_path: PathBuf) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/settings", get(get_settings).put(save_settings))
        .route("/api/search", post(search))
        .route("/api/shares", get(shares))
        .route("/api/shares/scan", post(scan))
        .route("/api/shares/{id}/metadata", put(edit_metadata))
        .route("/api/shares/{id}/publish", post(publish))
        .route("/api/shares/{id}/withdraw", post(withdraw))
        .route("/api/downloads", get(get_downloads).post(queue_download))
        .route("/api/downloads/{id}/{action}", post(control_download))
        .fallback_service(ServeDir::new(ui_path))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), local_only))
        .with_state(app)
}

/// Reject DNS rebinding and browser requests initiated by another origin.
async fn local_only(State(app): State<App>, request: Request, next: Next) -> ApiResult<Response> {
    let hosts = [
        format!("127.0.0.1:{}", app.management_port),
        format!("localhost:{}", app.management_port),
    ];
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !hosts.iter().any(|allowed| allowed == host) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "management host is not local".into(),
        ));
    }
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok());
    if request.headers().contains_key(header::ORIGIN)
        && origin != Some(format!("http://{host}").as_str())
    {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "cross-origin management request".into(),
        ));
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        && request
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|v| v != "same-origin" && v != "none")
    {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "cross-origin management request".into(),
        ));
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

async fn status(State(app): State<App>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "version": wire::VERSION,
        "public_key": app.public_key,
        "transfer_listen": app.transfer.as_ref().map(|transfer| transfer.bound),
        "index_count": app.store.read(|data| data.settings.indexes.len()),
    }))
}

async fn get_settings(State(app): State<App>) -> Json<Settings> {
    Json(app.store.read(|data| data.settings.clone()))
}

async fn save_settings(
    State(app): State<App>,
    Json(mut settings): Json<Settings>,
) -> ApiResult<Json<serde_json::Value>> {
    settings.validate(&app.config_base).map_err(ApiError::bad)?;
    let restart =
        settings.transfer_listen != app.transfer.as_ref().map(|transfer| transfer.configured);
    let app = app.clone();
    let settings = tokio::task::spawn_blocking(move || -> Result<Settings> {
        let _library = app.library_lock.lock().expect("library lock");
        let active = app.active.lock().expect("active download lock");
        state::private_write(&app.config, toml::to_string_pretty(&settings)?.as_bytes())?;
        app.store.update(|data| {
            let changed_listener = data.settings.transfer_advertise != settings.transfer_advertise
                || data.settings.transfer_listen != settings.transfer_listen;
            for share in data.shares.values_mut().filter(|share| share.published) {
                if !settings.allows(&share.format) {
                    share.published = false;
                    library::invalidate(share);
                } else if changed_listener {
                    library::invalidate(share);
                }
            }
            for download in data.downloads.values_mut() {
                if !settings.allows(&download.format)
                    && matches!(download.state, Status::Running | Status::Queued)
                {
                    download.state = Status::Paused;
                    download.error = Some("format is disabled".into());
                    if let Some(cancel) = active.get(&download.file_id) {
                        cancel.cancel();
                    }
                }
            }
            data.settings = settings.clone();
            Ok(())
        })?;
        app.announce.notify_one();
        app.queue.notify_one();
        Ok(settings)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    Ok(Json(
        serde_json::json!({ "settings": settings, "restart_required": restart }),
    ))
}

async fn search(
    State(app): State<App>,
    Json(request): Json<network::SearchRequest>,
) -> ApiResult<Json<network::Results>> {
    Ok(Json(
        network::search(&app, request)
            .await
            .map_err(ApiError::bad)?,
    ))
}

#[derive(Serialize)]
struct ShareView {
    file_id: String,
    path: PathBuf,
    format: String,
    size: u64,
    metadata: Metadata,
    published: bool,
    indexes: Vec<String>,
    replica_target: usize,
}

async fn shares(State(app): State<App>) -> Json<Vec<ShareView>> {
    Json(app.store.read(|data| {
        data.shares
            .values()
            .map(|share| ShareView {
                file_id: share.file_id.clone(),
                path: share.path.clone(),
                format: share.format.clone(),
                size: share.size,
                metadata: share.metadata.clone(),
                published: share.published,
                indexes: share
                    .accepted
                    .iter()
                    .filter(|(index, revision)| {
                        data.settings.indexes.contains(index)
                            && **revision == share.revision
                            && share
                                .announcement
                                .as_ref()
                                .is_some_and(|entry| entry.expires_at > wire::now())
                    })
                    .map(|(index, _)| index.clone())
                    .collect(),
                replica_target: 3,
            })
            .collect()
    }))
}

async fn scan(State(app): State<App>) -> ApiResult<Json<serde_json::Value>> {
    let count = tokio::task::spawn_blocking(move || {
        let _operation = app.library_lock.lock().expect("library lock");
        library::scan(&app)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::bad)?;
    Ok(Json(serde_json::json!({ "files": count })))
}

async fn edit_metadata(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(metadata): Json<Metadata>,
) -> ApiResult<StatusCode> {
    metadata.validate().map_err(ApiError::bad)?;
    app.store
        .update(|data| {
            let share = data.shares.get_mut(&id).context("unknown share")?;
            share.metadata = metadata;
            if share.published {
                library::invalidate(share);
            }
            Ok(())
        })
        .map_err(ApiError::bad)?;
    app.announce.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn publish(State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    tokio::task::spawn_blocking(move || library::publish(&app, &id))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad)?;
    Ok(StatusCode::ACCEPTED)
}

async fn withdraw(State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    tokio::task::spawn_blocking(move || library::withdraw(&app, &id))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad)?;
    Ok(StatusCode::ACCEPTED)
}

async fn get_downloads(State(app): State<App>) -> Json<Vec<downloads::DownloadView>> {
    Json(downloads::list(&app).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    sources: Vec<Source>,
}

async fn queue_download(
    State(app): State<App>,
    Json(selection): Json<Selection>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let id = downloads::enqueue(&app, selection.sources).map_err(ApiError::bad)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "file_id": id })),
    ))
}

async fn control_download(
    State(app): State<App>,
    Path((id, action)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    downloads::control(&app, &id, &action)
        .await
        .map_err(ApiError::bad)?;
    Ok(StatusCode::NO_CONTENT)
}
