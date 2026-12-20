mod documents;
mod history;
mod library;
mod logging;
mod network;
mod results;

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use logging::{Level, event};
use network::{Credentials, Download, Job, Network};
use serde::{Deserialize, Serialize};
use soulseek_client::{DEFAULT_SERVER_ADDRESS, DEFAULT_SERVER_PORT};
use tokio::net::TcpListener;
use tower_http::services::ServeDir;

#[derive(Parser)]
#[command(about = "Share documents on Soulseek from a local browser")]
struct Args {
    /// Minimum severity for stderr logs.
    #[arg(short = 'l', long, value_enum, default_value_t = Level::Info)]
    log_level: Level,
    /// IPv4 address for the browser UI. Use 0.0.0.0 for all interfaces.
    #[arg(short = 'b', long, default_value_t = Ipv4Addr::LOCALHOST)]
    bind: Ipv4Addr,
    /// Port of the browser UI.
    #[arg(short = 'p', long, default_value_t = 57641)]
    port: u16,
    /// Port for incoming Soulseek connections. Use 0 to disable the listener.
    #[arg(short = 'P', long, default_value_t = 50301)]
    peer_port: u16,
    /// Document folder to publish. Repeat to add more folders.
    #[arg(short = 's', long = "share", value_name = "DIRECTORY")]
    shares: Vec<PathBuf>,
    #[arg(short = 'd', long, default_value = "downloads")]
    downloads: PathBuf,
    /// Prebuilt SvelteKit site. Defaults to ui/build in the working or build-time project directory.
    #[arg(short = 'u', long)]
    ui_dir: Option<PathBuf>,
    #[arg(short = 'S', long, default_value = DEFAULT_SERVER_ADDRESS)]
    server: String,
    #[arg(short = 'R', long, default_value_t = DEFAULT_SERVER_PORT)]
    server_port: u16,
}

#[derive(Serialize)]
struct Status {
    connected: bool,
    username: Option<String>,
    shared_folders: Vec<PathBuf>,
    download_folder: PathBuf,
    startup_error: Option<String>,
}

struct App {
    network: Arc<Network>,
    results: results::Results,
    startup_error: std::sync::Mutex<Option<String>>,
}

type SharedApp = Arc<App>;
type Api<T> = Result<T, ApiError>;

struct ApiError(anyhow::Error);

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct Error {
            error: String,
        }
        (
            StatusCode::BAD_REQUEST,
            Json(Error {
                error: self.0.to_string(),
            }),
        )
            .into_response()
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    logging::configure(args.log_level);
    if let Err(error) = run(args).await {
        event(Level::Error, format_args!("Nineveh stopped: {error:#}"));
        std::process::exit(1);
    }
}

/// Starts the local UI and runs until shutdown.
async fn run(args: Args) -> Result<()> {
    let ui = args.ui_dir.unwrap_or_else(|| {
        let local_ui = PathBuf::from("ui/build");
        if local_ui.join("index.html").is_file() {
            local_ui
        } else {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(local_ui)
        }
    });
    ensure!(
        ui.join("index.html").is_file(),
        "The UI is missing. Run npm ci and npm run build in ui/ or supply --ui-dir."
    );
    std::fs::create_dir_all(&args.downloads).context("Create the download folder")?;
    let network = Network::new(
        args.shares,
        args.downloads.canonicalize()?,
        (args.server, args.server_port),
        args.peer_port,
    )?;
    let listener = TcpListener::bind((args.bind, args.port))
        .await
        .context("Bind the local browser UI")?;
    let address = listener.local_addr()?;
    let app = Arc::new(App {
        network: network.clone(),
        results: results::Results::new(&std::env::current_dir()?),
        startup_error: Default::default(),
    });
    let router = routes(app.clone(), ui, address);

    event(Level::Info, format_args!("Nineveh: http://{address}"));
    if let Some(credentials) = startup_credentials()? {
        tokio::spawn(async move {
            if let Err(error) = app.network.connect(credentials).await {
                event(Level::Error, format_args!("Startup sign-in failed"));
                *app.startup_error.lock().unwrap() = Some(error.to_string());
            }
        });
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            event(Level::Info, format_args!("Shutting down Nineveh"));
            network.stopping.cancel();
            network.disconnect().await;
        })
        .await?;
    Ok(())
}

/// The optional startup credentials stay in the Rust process and are never returned by the UI API.
fn startup_credentials() -> Result<Option<Credentials>> {
    let current = (
        std::env::var("SOULSEEK_USERNAME").ok(),
        std::env::var("SOULSEEK_PASSWORD").ok(),
    );
    let credentials = if current == (None, None) {
        (
            std::env::var("NINIVE_USERNAME").ok(),
            std::env::var("NINIVE_PASSWORD").ok(),
        )
    } else {
        current
    };
    match credentials {
        (Some(username), Some(password)) => Ok(Some(Credentials { username, password })),
        (None, None) => Ok(None),
        _ => anyhow::bail!("Set both SOULSEEK_USERNAME and SOULSEEK_PASSWORD to sign in at launch"),
    }
}

fn routes(app: SharedApp, ui: PathBuf, address: SocketAddr) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/connect", post(connect))
        .route("/disconnect", post(disconnect))
        .route("/search", post(search))
        .route("/browse", post(browse))
        .route("/results/{id}", get(result_page))
        .route("/shares", get(shares))
        .route("/shares/rescan", post(rescan))
        .route("/transfers", get(transfers))
        .route("/downloads", get(downloads).post(download))
        .route("/uploads", get(uploads))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(DefaultBodyLimit::max(32 * 1024));
    Router::new()
        .nest("/api", api)
        .route("/documents", get(documents::open))
        .fallback_service(ServeDir::new(ui))
        .layer(middleware::from_fn_with_state(address, same_origin))
        .with_state(app)
}

/// Allows any IPv4 interface address for a wildcard bind and the bound address otherwise.
fn valid_ui_host(host: &str, address: SocketAddr) -> bool {
    let candidate = host.parse::<SocketAddr>().ok().or_else(|| {
        host.parse::<Ipv4Addr>()
            .ok()
            .map(|ip| SocketAddr::from((ip, 80)))
    });
    candidate.is_some_and(|candidate| {
        candidate.is_ipv4()
            && candidate.port() == address.port()
            && (address.ip().is_unspecified() || candidate.ip() == address.ip())
    })
}

/// Accepts literal IP hosts on the UI port and rejects requests from another origin.
async fn same_origin(State(address): State<SocketAddr>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok());
    let Some(host) = host.filter(|host| valid_ui_host(host, address)) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let expected_origin = format!("http://{host}");
    let wrong_origin = headers
        .get(header::ORIGIN)
        .is_some_and(|origin| origin.as_bytes() != expected_origin.as_bytes());
    let cross_site = headers
        .get("sec-fetch-site")
        .is_some_and(|site| site != "same-origin" && site != "none");
    if wrong_origin || (request.method() != Method::GET && cross_site) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let method = request.method().clone();
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .cloned();
    let mut response = next.run(request).await;
    if let Some(route) = route {
        let status = response.status();
        let level = if status.is_server_error() {
            Level::Error
        } else if status.is_client_error() {
            Level::Warn
        } else {
            Level::Trace
        };
        event(
            level,
            format_args!("{method} {} -> {status}", route.as_str()),
        );
    }
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn status(State(app): State<SharedApp>) -> Json<Status> {
    Json(Status {
        connected: app.network.client.state().is_logged_in(),
        username: app.network.client.username(),
        shared_folders: app.network.roots.clone(),
        download_folder: app.network.destination.clone(),
        startup_error: app.startup_error.lock().unwrap().clone(),
    })
}

async fn connect(
    State(app): State<SharedApp>,
    Json(credentials): Json<Credentials>,
) -> Api<StatusCode> {
    app.network.connect(credentials).await?;
    *app.startup_error.lock().unwrap() = None;
    Ok(StatusCode::NO_CONTENT)
}

async fn disconnect(State(app): State<SharedApp>) -> StatusCode {
    app.network.disconnect().await;
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct Search {
    query: String,
    #[serde(default)]
    peer: String,
    #[serde(flatten)]
    options: results::Options,
}

async fn search(
    State(app): State<SharedApp>,
    Json(body): Json<Search>,
) -> Api<Json<results::Page>> {
    let query = body.query.trim();
    let peer = body.peer.trim();
    if peer.is_empty() {
        event(
            Level::Info,
            format_args!("Searching Soulseek network for {query:?}"),
        );
    } else {
        event(
            Level::Info,
            format_args!("Searching shares from {peer:?} for {query:?}"),
        );
    }
    let hits = app
        .network
        .search(&body.query, &body.peer)
        .await
        .inspect_err(|error| {
            event(
                Level::Warn,
                format_args!(
                    "Soulseek search for {query:?} failed: {:?}",
                    error.to_string()
                ),
            );
        })?;
    let page =
        tokio::task::spawn_blocking(move || app.results.save(hits.into_iter(), body.options))
            .await
            .context("Save search results")??;
    event(
        Level::Info,
        format_args!("Search for {query:?} completed with {} matches", page.total),
    );
    Ok(Json(page))
}

#[derive(Deserialize)]
struct Browse {
    peer: String,
    #[serde(flatten)]
    options: results::Options,
}

async fn browse(
    State(app): State<SharedApp>,
    Json(body): Json<Browse>,
) -> Api<Json<results::Page>> {
    let peer = body.peer.trim();
    event(
        Level::Info,
        format_args!("Browsing Soulseek shares from {peer:?}"),
    );
    let hits = app.network.browse(&body.peer).await.inspect_err(|error| {
        event(
            Level::Warn,
            format_args!(
                "Soulseek browse for {peer:?} failed: {:?}",
                error.to_string()
            ),
        );
    })?;
    let page = tokio::task::spawn_blocking(move || app.results.save(hits, body.options))
        .await
        .context("Save browse results")??;
    event(
        Level::Info,
        format_args!("Browse for {peer:?} completed with {} matches", page.total),
    );
    Ok(Json(page))
}

async fn result_page(
    State(app): State<SharedApp>,
    Path(id): Path<String>,
    Query(options): Query<results::Options>,
) -> Api<Json<results::Page>> {
    event(Level::Debug, format_args!("Loading a saved result page"));
    let page = tokio::task::spawn_blocking(move || app.results.page(&id, options))
        .await
        .context("Load the result page")??;
    Ok(Json(page))
}

async fn shares(State(app): State<SharedApp>) -> Json<Vec<library::SharedFile>> {
    Json(app.network.shares())
}

async fn rescan(State(app): State<SharedApp>) -> Api<StatusCode> {
    event(Level::Info, format_args!("Rescanning shared folders"));
    app.network.rescan().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn transfers(State(app): State<SharedApp>) -> Json<Vec<Job>> {
    Json(app.network.transfers())
}

async fn downloads(State(app): State<SharedApp>) -> Api<Json<Vec<history::Receipt>>> {
    Ok(Json(app.network.saved_downloads().await?))
}

async fn uploads(State(app): State<SharedApp>) -> Api<Json<Vec<history::SavedUpload>>> {
    Ok(Json(app.network.completed_uploads().await?))
}

async fn download(State(app): State<SharedApp>, Json(request): Json<Download>) -> Api<StatusCode> {
    let id = app.network.download(request)?;
    event(Level::Info, format_args!("Queued download {id}"));
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_ui_accepts_lan_ip_on_the_listening_port() {
        let address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 57641));
        assert!(valid_ui_host("192.168.1.20:57641", address));
        assert!(!valid_ui_host("192.168.1.20:57642", address));
        assert!(!valid_ui_host("example.test:57641", address));
        let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 57641));
        assert!(valid_ui_host("127.0.0.1:57641", local));
        assert!(!valid_ui_host("192.168.1.20:57641", local));
    }
}
