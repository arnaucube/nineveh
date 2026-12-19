use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query as Params, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use sageco_indexer::{
    db::Db,
    wire::{self, Action, Callback, Delivery, Offer, Page, Poll, Query},
};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore},
};
use url::Url;

#[derive(Parser)]
#[command(about = "Independent Sageco catalog and callback coordinator")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:57632")]
    listen: SocketAddr,
    #[arg(long, default_value = "sageco-index.sqlite")]
    database: PathBuf,
    /// Public origin used as the signed callback audience.
    #[arg(long)]
    origin: Option<String>,
    /// Permit loopback and LAN callback addresses on a private index.
    #[arg(long)]
    allow_private_callbacks: bool,
    #[arg(long, default_value_t = 240)]
    requests_per_minute: u32,
    /// Optional catalog allowlist. Repeat for each permitted format.
    #[arg(long = "allow-format")]
    formats: Vec<String>,
    #[arg(long, default_value_t = wire::MAX_RECORD)]
    max_offer_bytes: usize,
}

struct Index {
    db: Mutex<Db>,
    origin: String,
    allow_private: bool,
    limit: u32,
    formats: Vec<String>,
    max_offer_bytes: usize,
    clients: Mutex<HashMap<IpAddr, (i64, u32)>>,
    polls: Semaphore,
    pending: Notify,
}
type App = Arc<Index>;

struct Error(StatusCode, &'static str);
type Api<T> = Result<T, Error>;

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}
const BAD: Error = Error(
    StatusCode::BAD_REQUEST,
    "invalid signed request or parameters",
);
const INTERNAL: Error = Error(StatusCode::INTERNAL_SERVER_ERROR, "index storage error");

fn internal(error: anyhow::Error) -> Error {
    eprintln!("Index storage error: {error:#}");
    INTERNAL
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        args.requests_per_minute > 0,
        "requests-per-minute must be positive"
    );
    ensure!(
        args.formats.iter().all(|format| wire::valid_format(format)),
        "invalid allowed format identifier"
    );
    ensure!(
        (1..=wire::MAX_RECORD).contains(&args.max_offer_bytes),
        "max-offer-bytes exceeds the protocol body limit"
    );
    ensure!(
        args.listen.ip().is_loopback(),
        "the indexer listen address must be loopback"
    );
    let listener = TcpListener::bind(args.listen)
        .await
        .context("bind index listener")?;
    let origin = match args.origin {
        Some(origin) => origin,
        None => format!("http://{}", listener.local_addr()?),
    };
    let url = Url::parse(&origin)?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.origin().ascii_serialization() == origin,
        "origin must be an absolute HTTP or HTTPS origin without a trailing slash"
    );
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&args.database)
        .context("open index database")?;
    let db = Db::open(&args.database)?;
    schema(&db)?;
    let state = Arc::new(Index {
        db: Mutex::new(db),
        origin: origin.clone(),
        allow_private: args.allow_private_callbacks,
        limit: args.requests_per_minute,
        formats: args.formats,
        max_offer_bytes: args.max_offer_bytes,
        clients: Mutex::new(HashMap::new()),
        polls: Semaphore::new(192),
        pending: Notify::new(),
    });
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/v1/offers", post(offer))
        .route("/v1/search", get(search))
        .route("/v1/files/{file_id}", get(lookup))
        .route("/v1/callbacks", post(callback))
        .route("/v1/callbacks/poll", post(poll))
        .layer(DefaultBodyLimit::max(wire::MAX_RECORD))
        .layer(middleware::from_fn_with_state(state.clone(), rate_limit))
        .with_state(state)
        .into_make_service_with_connect_info::<SocketAddr>();
    println!("Sageco index: {origin}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}

fn schema(db: &Db) -> Result<()> {
    db.run(
        "CREATE TABLE IF NOT EXISTS offers (
        publisher TEXT, file_id TEXT, revision INTEGER, record TEXT, expires INTEGER,
        retained INTEGER, active INTEGER, size INTEGER, terms TEXT, year INTEGER,
        format TEXT, doi TEXT, isbn TEXT, arxiv TEXT, PRIMARY KEY(publisher,file_id))",
        &[],
    )?;
    db.run(
        "CREATE INDEX IF NOT EXISTS offers_file ON offers(file_id,publisher)",
        &[],
    )?;
    db.run(
        "CREATE TABLE IF NOT EXISTS callbacks (
        publisher TEXT, ticket TEXT, expires INTEGER, address TEXT, record TEXT,
        delivered INTEGER DEFAULT 0, PRIMARY KEY(publisher,ticket))",
        &[],
    )?;
    db.run(
        "CREATE TABLE IF NOT EXISTS polls (
        publisher TEXT, nonce TEXT, expires INTEGER, PRIMARY KEY(publisher,nonce))",
        &[],
    )?;
    Ok(())
}

async fn rate_limit(State(state): State<App>, request: Request, next: Next) -> Api<Response> {
    let ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .ok_or(INTERNAL)?
        .0
        .ip();
    {
        let clock = wire::now();
        let mut clients = state.clients.lock().map_err(|_| INTERNAL)?;
        if clients.len() >= 16_384 {
            clients.retain(|_, (start, _)| clock.saturating_sub(*start) < 60);
        }
        if clients.len() >= 16_384 && !clients.contains_key(&ip) {
            return Err(Error(StatusCode::TOO_MANY_REQUESTS, "index is busy"));
        }
        let entry = clients.entry(ip).or_insert((clock, 0));
        if clock.saturating_sub(entry.0) >= 60 {
            *entry = (clock, 0);
        }
        if entry.1 >= state.limit {
            return Err(Error(StatusCode::TOO_MANY_REQUESTS, "index rate limit"));
        }
        entry.1 += 1;
    }
    Ok(next.run(request).await)
}

async fn offer(State(state): State<App>, record: String) -> Api<StatusCode> {
    if record.len() > state.max_offer_bytes {
        return Err(Error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "offer exceeds catalog record limit",
        ));
    }
    let (publisher, offer) = wire::verify::<Offer>(&record).map_err(|_| BAD)?;
    offer.validate(wire::now()).map_err(|_| BAD)?;
    if offer
        .file
        .as_ref()
        .is_some_and(|file| !state.formats.is_empty() && !state.formats.contains(&file.format))
    {
        return Err(Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "file format is excluded by this catalog",
        ));
    }
    if offer
        .file
        .as_ref()
        .and_then(|f| f.listener.as_ref())
        .is_some_and(|listener| {
            !wire::permitted_address(listener.address.ip(), state.allow_private)
        })
    {
        return Err(BAD);
    }
    let db = state.db.lock().map_err(|_| INTERNAL)?;
    let accepted = store_offer(&db, &publisher, &offer, &record, wire::now()).map_err(internal)?;
    if accepted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error(
            StatusCode::CONFLICT,
            "older or conflicting offer revision",
        ))
    }
}

/// Compare and replace one publisher's record atomically, retaining tombstones for replay checks.
fn store_offer(db: &Db, publisher: &str, offer: &Offer, record: &str, now: i64) -> Result<bool> {
    db.transaction(|db| {
        db.run(
            "DELETE FROM offers WHERE retained <= ?",
            &[&now.to_string()],
        )?;
        let old = db.query(
            "SELECT revision,record FROM offers WHERE publisher=? AND file_id=?",
            &[publisher, &offer.file_id],
        )?;
        if let Some(old) = old.first() {
            let revision: i64 = old[0].parse()?;
            if revision >= offer.revision {
                return Ok(revision == offer.revision && old[1] == record);
            }
        }
        let (size, terms, year, format, doi, isbn, arxiv) = match &offer.file {
            Some(file) => {
                let meta = &file.metadata;
                let searchable = format!("{} {}", meta.title, meta.authors.join(" "));
                (
                    file.size,
                    format!(" {} ", wire::words(&searchable).join(" ")),
                    meta.year.unwrap_or(0),
                    file.format.as_str(),
                    normalize(meta.doi.as_deref()),
                    normalize_isbn(meta.isbn.as_deref()),
                    normalize(meta.arxiv.as_deref()),
                )
            }
            None => (
                0,
                String::new(),
                0,
                "",
                String::new(),
                String::new(),
                String::new(),
            ),
        };
        let active = if offer.action == Action::Offer {
            "1"
        } else {
            "0"
        };
        db.run(
            "INSERT OR REPLACE INTO offers VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            &[
                publisher,
                &offer.file_id,
                &offer.revision.to_string(),
                record,
                &offer.expires_at.to_string(),
                &(now + 86_400).to_string(),
                active,
                &size.to_string(),
                &terms,
                &year.to_string(),
                format,
                &doi,
                &isbn,
                &arxiv,
            ],
        )?;
        Ok(true)
    })
}

fn normalize(value: Option<&str>) -> String {
    value.unwrap_or_default().trim().to_lowercase()
}
fn normalize_isbn(value: Option<&str>) -> String {
    normalize(value)
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect()
}

async fn lookup(
    State(state): State<App>,
    Path(file_id): Path<String>,
    Params(mut query): Params<Query>,
) -> Api<Json<Page>> {
    query.file_id = Some(file_id);
    catalog(&state, query)
}
async fn search(State(state): State<App>, Params(query): Params<Query>) -> Api<Json<Page>> {
    catalog(&state, query)
}

/// Use a keyset cursor and limit before returning signed records.
fn catalog(state: &Index, query: Query) -> Api<Json<Page>> {
    query.validate().map_err(|_| BAD)?;
    let mut sql =
        String::from("SELECT record,file_id,publisher FROM offers WHERE active=1 AND expires>?");
    let mut params = vec![wire::now().to_string()];
    let filters = [
        ("file_id", query.file_id),
        ("format", query.format),
        ("year", query.year.map(|year| year.to_string())),
        ("doi", query.doi.as_deref().map(|s| normalize(Some(s)))),
        (
            "isbn",
            query.isbn.as_deref().map(|s| normalize_isbn(Some(s))),
        ),
        ("arxiv", query.arxiv.as_deref().map(|s| normalize(Some(s)))),
    ];
    for (col, value) in filters {
        if let Some(value) = value {
            sql.push_str(&format!(" AND {col}=?"));
            params.push(value);
        }
    }
    for word in wire::words(&query.q) {
        sql.push_str(" AND instr(terms,?)>0");
        params.push(format!(" {word} "));
    }
    if let Some(cursor) = query.cursor {
        let (file, publisher) = cursor.split_once('.').ok_or(BAD)?;
        if !wire::valid_id(file) || !wire::valid_public_key(publisher) {
            return Err(BAD);
        }
        sql.push_str(" AND (file_id,publisher)>(?,?)");
        params.extend([file.to_owned(), publisher.to_owned()]);
    }
    sql.push_str(" ORDER BY file_id,publisher LIMIT ?");
    params.push((wire::PAGE_SIZE + 1).to_string());
    let args = params.iter().map(String::as_str).collect::<Vec<_>>();
    let mut rows = state
        .db
        .lock()
        .map_err(|_| INTERNAL)?
        .query(&sql, &args)
        .map_err(internal)?;
    let cursor = if rows.len() > wire::PAGE_SIZE {
        rows.pop();
        rows.last().map(|row| format!("{}.{}", row[1], row[2]))
    } else {
        None
    };
    Ok(Json(Page {
        offers: rows.into_iter().map(|mut row| row.swap_remove(0)).collect(),
        cursor,
    }))
}

async fn callback(
    State(state): State<App>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    record: String,
) -> Api<StatusCode> {
    let (_, request) = wire::verify::<Callback>(&record).map_err(|_| BAD)?;
    let clock = wire::now();
    if request.version != wire::VERSION
        || request.audience != state.origin
        || request.port == 0
        || !wire::permitted_address(address.ip(), state.allow_private)
        || !wire::valid_id(&request.file_id)
        || !wire::valid_id(&request.pin)
        || !wire::valid_nonce(&request.ticket)
        || !wire::valid_public_key(&request.publisher)
        || !wire::valid_window(
            request.issued_at,
            request.expires_at,
            wire::CALLBACK_TTL,
            clock,
        )
    {
        return Err(BAD);
    }
    let result = state.db.lock().map_err(|_| INTERNAL)?.transaction(|db| {
        let clock = clock.to_string();
        db.run("DELETE FROM callbacks WHERE expires<=?", &[&clock])?;
        let row = db.query("SELECT size FROM offers WHERE publisher=? AND file_id=? AND active=1 AND expires>?",
            &[&request.publisher, &request.file_id, &clock])?;
        if row.first().and_then(|r| r[0].parse::<u64>().ok()).is_none_or(|size| request.offset >= size) {
            return Ok(StatusCode::NOT_FOUND);
        }
        let count = db.query("SELECT count(*) FROM callbacks WHERE publisher=?", &[&request.publisher])?;
        if count[0][0].parse::<usize>()? >= 64 { return Ok(StatusCode::TOO_MANY_REQUESTS); }
        let changes = db.run("INSERT OR IGNORE INTO callbacks(publisher,ticket,expires,address,record) VALUES(?,?,?,?,?)",
            &[&request.publisher, &request.ticket, &request.expires_at.to_string(), &address.ip().to_string(), &record])?;
        Ok(if changes == 1 { StatusCode::ACCEPTED } else { StatusCode::CONFLICT })
    }).map_err(internal)?;
    if result == StatusCode::ACCEPTED {
        state.pending.notify_waiters();
        Ok(result)
    } else {
        Err(Error(result, "callback unavailable or already used"))
    }
}

async fn poll(State(state): State<App>, record: String) -> Api<Json<Vec<Delivery>>> {
    let (publisher, poll) = wire::verify::<Poll>(&record).map_err(|_| BAD)?;
    let clock = wire::now();
    if poll.version != wire::VERSION
        || poll.audience != state.origin
        || !wire::valid_nonce(&poll.nonce)
        || !wire::valid_window(poll.issued_at, poll.expires_at, wire::CALLBACK_TTL, clock)
    {
        return Err(BAD);
    }
    let _slot = state
        .polls
        .try_acquire()
        .map_err(|_| Error(StatusCode::TOO_MANY_REQUESTS, "too many waiting polls"))?;
    let fresh = state
        .db
        .lock()
        .map_err(|_| INTERNAL)?
        .transaction(|db| {
            db.run("DELETE FROM polls WHERE expires<=?", &[&clock.to_string()])?;
            db.run(
                "INSERT OR IGNORE INTO polls VALUES(?,?,?)",
                &[&publisher, &poll.nonce, &poll.expires_at.to_string()],
            )
        })
        .map_err(internal)?;
    if fresh == 0 {
        return Err(Error(StatusCode::CONFLICT, "poll nonce already used"));
    }
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < until && wire::now() < poll.expires_at {
        let changed = state.pending.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let deliveries = {
            let db = state.db.lock().map_err(|_| INTERNAL)?;
            db.transaction(|db| {
                let rows = db.query("SELECT ticket,address,record FROM callbacks WHERE publisher=? AND delivered=0 AND expires>? ORDER BY expires LIMIT 8",
                    &[&publisher, &wire::now().to_string()])?;
                rows.into_iter().map(|row| {
                    let delivery = Delivery { address: row[1].parse()?, request: row[2].clone() };
                    db.run("UPDATE callbacks SET delivered=1 WHERE publisher=? AND ticket=?", &[&publisher, &row[0]])?;
                    Ok(delivery)
                }).collect::<Result<Vec<_>>>()
            }).map_err(internal)?
        };
        if !deliveries.is_empty() {
            return Ok(Json(deliveries));
        }
        if tokio::time::timeout_at(until, changed).await.is_err() {
            break;
        }
    }
    Ok(Json(Vec::new()))
}
