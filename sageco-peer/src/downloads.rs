//! Durable queue, ranged downloads, and one-use callback receivers.

use std::{io::SeekFrom, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    body::Body,
    extract::{Path as RoutePath, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures_util::{Stream, StreamExt};
use sageco_indexer::wire::{self, Callback, Offer, Query};
use serde::Serialize;
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::oneshot,
};
use tokio_util::{io::ReaderStream, sync::CancellationToken};

use crate::{
    ApiError, ApiResult, App, library,
    network::{self, SearchRequest},
    state::{Download, Source, Status},
};

pub struct Ticket {
    id: String,
    offset: u64,
    remaining: u64,
    expires: i64,
    cancel: CancellationToken,
    done: oneshot::Sender<Result<()>>,
}

#[derive(Serialize)]
pub struct DownloadView {
    #[serde(flatten)]
    pub download: Download,
    pub received: u64,
}

pub async fn list(app: &App) -> Vec<DownloadView> {
    let queue = app
        .store
        .read(|data| data.downloads.values().cloned().collect::<Vec<_>>());
    let mut views = Vec::new();
    for download in queue {
        let received = if download.state == Status::Complete {
            download.size
        } else {
            partial_size(&app.partial(&download.file_id)).await
        };
        views.push(DownloadView { download, received });
    }
    views
}

pub fn enqueue(app: &App, sources: Vec<Source>) -> Result<String> {
    ensure!(
        !sources.is_empty() && sources.len() <= 64,
        "select at least one valid source"
    );
    let settings = app.store.read(|data| data.settings.clone());
    let mut selection = None;
    for source in &sources {
        let (publisher, offer) = wire::verify::<Offer>(&source.offer)?;
        offer.validate(wire::now())?;
        ensure!(
            publisher == source.publisher && source.indexes.len() <= 16,
            "invalid source"
        );
        let file = offer.file.context("file was withdrawn")?;
        ensure!(settings.allows(&file.format), "file format is disabled");
        if let Some((id, _, format, size)) = &selection {
            ensure!(
                id == &offer.file_id && format == &file.format && *size == file.size,
                "sources refer to different files"
            );
        } else {
            selection = Some((offer.file_id, file.metadata.title, file.format, file.size));
        }
    }
    let (id, title, format, size) = selection.context("no source")?;
    let destination = settings.download_dir.join(format!("{id}.{format}"));
    let _active = app.active.lock().expect("active download lock");
    app.store.update(|data| {
        ensure!(data.settings.allows(&format), "file format is disabled");
        if let Some(previous) = data.downloads.get_mut(&id) {
            if previous.state == Status::Complete || previous.state == Status::Running {
                return Ok(());
            }
            previous.sources = sources;
            previous.error = None;
            previous.state = Status::Queued;
        } else {
            data.downloads.insert(
                id.clone(),
                Download {
                    file_id: id.clone(),
                    title,
                    format,
                    size,
                    sources,
                    error: None,
                    state: Status::Queued,
                    destination,
                },
            );
        }
        Ok(())
    })?;
    app.queue.notify_one();
    Ok(id)
}

pub async fn control(app: &App, id: &str, action: &str) -> Result<()> {
    ensure!(wire::valid_id(id), "invalid file ID");
    {
        let active = app.active.lock().expect("active download lock");
        let token = active.get(id).cloned();
        app.store.update(|data| {
            let item = data.downloads.get_mut(id).context("unknown download")?;
            ensure!(item.state != Status::Complete, "download is complete");
            item.state = match action {
                "pause" => Status::Paused,
                "cancel" => Status::Cancelled,
                "resume" | "retry" => {
                    ensure!(
                        item.state != Status::Running && item.state != Status::Cancelled,
                        "download must be paused or failed before resuming"
                    );
                    Status::Queued
                }
                _ => bail!("unknown download action"),
            };
            item.error = None;
            Ok(())
        })?;
        if matches!(action, "pause" | "cancel")
            && let Some(token) = &token
        {
            token.cancel();
        }
        if action == "cancel" && token.is_none() {
            remove_file(&app.partial(id))?;
        }
    }
    app.queue.notify_one();
    Ok(())
}

pub async fn run_queue(app: App) {
    loop {
        let next = claim(&app);
        match next {
            Ok(Some((job, cancel))) => {
                let id = job.file_id.clone();
                let result = download(&app, &job, &cancel).await;
                let final_state = {
                    let mut active = app.active.lock().expect("active download lock");
                    let state = app.store.update(|data| {
                        let item = data
                            .downloads
                            .get_mut(&id)
                            .context("download disappeared")?;
                        if item.state == Status::Running {
                            match result {
                                Ok(()) => item.state = Status::Complete,
                                Err(error) => {
                                    item.state = Status::Failed;
                                    item.error = Some(error.to_string());
                                }
                            }
                        }
                        Ok(item.state)
                    });
                    if matches!(state, Ok(Status::Cancelled))
                        && let Err(error) = remove_file(&app.partial(&id))
                    {
                        eprintln!("discarding cancelled download: {error:#}");
                    }
                    active.remove(&id);
                    state
                };
                if let Err(error) = final_state {
                    eprintln!("saving download state: {error:#}");
                }
            }
            Ok(None) => app.queue.notified().await,
            Err(error) => {
                eprintln!("opening queued download: {error:#}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn claim(app: &App) -> Result<Option<(Download, CancellationToken)>> {
    let mut active = app.active.lock().expect("active download lock");
    let next = app.store.read(|data| {
        data.downloads
            .values()
            .find(|job| job.state == Status::Queued)
            .cloned()
    });
    let Some(mut job) = next else {
        return Ok(None);
    };
    app.store.update(|data| {
        job.state = Status::Running;
        data.downloads.insert(job.file_id.clone(), job.clone());
        Ok(())
    })?;
    let cancel = CancellationToken::new();
    active.insert(job.file_id.clone(), cancel.clone());
    Ok(Some((job, cancel)))
}

async fn download(app: &App, job: &Download, cancel: &CancellationToken) -> Result<()> {
    ensure!(
        app.store.read(|data| data.settings.allows(&job.format)),
        "file format is disabled"
    );
    if fs::try_exists(&job.destination).await? {
        return verify_existing(job).await;
    }
    let part = app.partial(&job.file_id);
    let offset = partial_size(&part).await;
    if offset == job.size && verify_file(&part, job).await.is_ok() {
        return finish(app, job, cancel).await;
    }
    if offset >= job.size {
        remove_partial(app, &job.file_id).await?;
    }
    let mut sources = job.sources.clone();
    let discover = network::search(
        app,
        SearchRequest {
            query: Query {
                file_id: Some(job.file_id.clone()),
                ..Query::default()
            },
            ..SearchRequest::default()
        },
    );
    let discovered = tokio::select! {
        _ = cancel.cancelled() => bail!("download paused or cancelled"),
        result = discover => result,
    };
    if let Ok(results) = discovered {
        for source in results.groups.into_iter().flat_map(|group| group.sources) {
            if let Some(saved) = sources.iter_mut().find(|s| s.publisher == source.publisher) {
                if wire::verify::<Offer>(&source.offer)
                    .ok()
                    .map(|(_, offer)| offer.revision)
                    >= wire::verify::<Offer>(&saved.offer)
                        .ok()
                        .map(|(_, offer)| offer.revision)
                {
                    *saved = source;
                }
            } else {
                sources.push(source);
            }
        }
    }
    let mut failure = "No reachable source".to_owned();
    for source in sources {
        ensure!(!cancel.is_cancelled(), "download paused or cancelled");
        let Ok((publisher, offer)) = wire::verify::<Offer>(&source.offer) else {
            continue;
        };
        if offer.validate(wire::now()).is_err()
            || publisher != source.publisher
            || offer.file_id != job.file_id
        {
            continue;
        }
        let Some(file) = offer.file else {
            continue;
        };
        if file.size != job.size || file.format != job.format {
            continue;
        }
        let mut transferred = false;
        if let Some(listener) = file.listener {
            let direct = direct(app, job, listener, cancel);
            let result = tokio::select! {
                _ = cancel.cancelled() => bail!("download paused or cancelled"),
                result = direct => result,
            };
            match result {
                Ok(()) => transferred = true,
                Err(error) => failure = format!("Direct connection failed: {error}"),
            }
        }
        if !transferred && let Some(transfer) = &app.transfer {
            for index in &source.indexes {
                let settings = app.store.read(|data| data.settings.clone());
                if !settings.indexes.contains(index) || !transfer.enabled(&settings) {
                    continue;
                }
                match callback(
                    app,
                    job,
                    &publisher,
                    index,
                    transfer.callback_port(&settings),
                    cancel,
                )
                .await
                {
                    Ok(()) => {
                        transferred = true;
                        break;
                    }
                    Err(error) => failure = format!("Callback failed: {error}"),
                }
                ensure!(!cancel.is_cancelled(), "download paused or cancelled");
            }
        }
        if transferred {
            match verify_file(&part, job).await {
                Ok(()) => return finish(app, job, cancel).await,
                Err(error) => {
                    failure = error.to_string();
                    remove_partial(app, &job.file_id).await?;
                }
            }
        }
    }
    bail!("{failure}")
}

async fn direct(
    app: &App,
    job: &Download,
    listener: wire::Listener,
    cancel: &CancellationToken,
) -> Result<()> {
    let allow_private = app.store.read(|data| data.settings.allow_private_peers);
    ensure!(
        wire::permitted_address(listener.address.ip(), allow_private),
        "peer address is outside peer policy"
    );
    let path = app.partial(&job.file_id);
    let offset = partial_size(&path).await;
    ensure!(offset < job.size, "partial download has an invalid size");
    let client = network::pinned(listener.pin)?;
    let mut request = client.get(format!(
        "https://{}/v1/files/{}",
        listener.address, job.file_id
    ));
    if offset > 0 {
        request = request.header(header::RANGE, format!("bytes={offset}-"));
    }
    let response = request.send().await?.error_for_status()?;
    let start = match response.status() {
        StatusCode::OK => 0,
        StatusCode::PARTIAL_CONTENT if offset > 0 => {
            let expected = format!("bytes {offset}-{}/{}", job.size - 1, job.size);
            ensure!(
                response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    == Some(expected.as_str()),
                "publisher returned an unexpected range"
            );
            offset
        }
        _ => bail!("unexpected transfer response"),
    };
    let remaining = job.size - start;
    ensure!(
        response.content_length() == Some(remaining),
        "incorrect transfer size"
    );
    receive_bytes(&path, start, remaining, response.bytes_stream(), cancel).await
}

async fn callback(
    app: &App,
    job: &Download,
    publisher: &str,
    index: &str,
    port: u16,
    cancel: &CancellationToken,
) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "download paused or cancelled");
    let offset = partial_size(&app.partial(&job.file_id)).await;
    ensure!(offset < job.size, "partial download has an invalid size");
    let ticket = wire::nonce()?;
    let transfer = app
        .transfer
        .as_ref()
        .context("set a peer transfer port to receive callbacks")?;
    let now = wire::now();
    let request = Callback {
        version: wire::VERSION,
        audience: index.into(),
        publisher: publisher.into(),
        file_id: job.file_id.clone(),
        offset,
        port,
        pin: transfer.pin.clone(),
        ticket: ticket.clone(),
        issued_at: now,
        expires_at: now + wire::CALLBACK_TTL,
    };
    let record = app.identity.sign(&request)?;
    let (send, mut receive) = oneshot::channel();
    app.tickets.lock().expect("ticket lock").insert(
        ticket.clone(),
        Ticket {
            id: job.file_id.clone(),
            offset,
            remaining: job.size - offset,
            expires: request.expires_at,
            cancel: cancel.clone(),
            done: send,
        },
    );

    let submitted = tokio::select! {
        _ = cancel.cancelled() => Err(anyhow::anyhow!("download paused or cancelled")),
        response = network::signed_post(&app.http, format!("{index}/v1/callbacks"), record)
            .timeout(Duration::from_secs(6)).send() => response.and_then(|r| r.error_for_status()).map(|_| ()).map_err(Into::into),
    };
    if let Err(error) = submitted
        && app
            .tickets
            .lock()
            .expect("ticket lock")
            .remove(&ticket)
            .is_some()
    {
        return Err(error);
    }

    tokio::select! {
        result = &mut receive => result.context("callback receiver disconnected")?,
        _ = tokio::time::sleep(Duration::from_secs((request.expires_at - wire::now()).max(0) as u64)) => {
            stop_waiting(app, &ticket, receive, "callback timed out").await
        }
        _ = cancel.cancelled() => {
            stop_waiting(app, &ticket, receive, "download paused or cancelled").await
        }
    }
}

async fn stop_waiting(
    app: &App,
    ticket: &str,
    receive: oneshot::Receiver<Result<()>>,
    reason: &str,
) -> Result<()> {
    let pending = app.tickets.lock().expect("ticket lock").remove(ticket);
    ensure!(pending.is_none(), "{reason}");
    // If the request already claimed the ticket, let the receiver close its file before trying another source.
    receive.await.context("callback receiver disconnected")?
}

pub async fn receive_callback(
    State(app): State<App>,
    RoutePath(ticket): RoutePath<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<StatusCode> {
    if !wire::valid_nonce(&ticket) {
        return Err(ApiError::missing("unknown callback ticket"));
    }
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let grant = {
        let mut tickets = app.tickets.lock().expect("ticket lock");
        let grant = tickets
            .get(&ticket)
            .ok_or_else(|| ApiError::missing("unknown callback ticket"))?;
        if grant.expires <= wire::now() || grant.cancel.is_cancelled() {
            return Err(ApiError::missing("expired callback ticket"));
        }
        if length != Some(grant.remaining) {
            return Err(ApiError::bad("incorrect callback size"));
        }
        tickets
            .remove(&ticket)
            .expect("ticket was held under the lock")
    };
    let result = receive_bytes(
        &app.partial(&grant.id),
        grant.offset,
        grant.remaining,
        body.into_data_stream(),
        &grant.cancel,
    )
    .await;
    let ok = result.is_ok();
    let _ = grant.done.send(result);
    if ok {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::bad("callback did not complete"))
    }
}

/// Append only a correctly positioned, bounded stream. Keep partial bytes after interruption.
async fn receive_bytes<S, E>(
    path: &Path,
    offset: u64,
    remaining: u64,
    stream: S,
    cancel: &CancellationToken,
) -> Result<()>
where
    S: Stream<Item = Result<axum::body::Bytes, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .await?;
    if offset == 0 {
        file.set_len(0).await?;
    }
    ensure!(
        file.metadata().await?.len() == offset,
        "partial file offset changed"
    );
    file.seek(SeekFrom::Start(offset)).await?;
    let mut outstanding = remaining;
    futures_util::pin_mut!(stream);
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => bail!("download paused or cancelled"),
            next = tokio::time::timeout(Duration::from_secs(20), stream.next()) => next.context("transfer idle timeout")?,
        };
        let Some(bytes) = next else {
            break;
        };
        let bytes = bytes?;
        ensure!(
            bytes.len() as u64 <= outstanding,
            "publisher sent excess bytes"
        );
        file.write_all(&bytes).await?;
        outstanding -= bytes.len() as u64;
    }
    file.sync_all().await?;
    ensure!(outstanding == 0, "transfer ended early");
    Ok(())
}

pub async fn serve_file(
    State(app): State<App>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> ApiResult<Response<Body>> {
    if !app.store.read(|data| {
        app.transfer
            .as_ref()
            .is_some_and(|transfer| transfer.enabled(&data.settings))
    }) {
        return Err(ApiError::busy("transfer listener needs a restart"));
    }
    let size =
        library::served_size(&app, &id).ok_or_else(|| ApiError::missing("file is not shared"))?;
    let slot = app
        .uploads
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy("transfer slots occupied"))?;
    let mut file = File::open(app.blob(&id))
        .await
        .map_err(ApiError::internal)?;
    if file.metadata().await.map_err(ApiError::internal)?.len() != size {
        return Err(ApiError::missing("shared file is unavailable"));
    }
    let mut response = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "application/octet-stream");
    let (start, end) = if let Some(range) = headers.get(header::RANGE) {
        let Some((start, end)) = range.to_str().ok().and_then(|v| parse_range(v, size)) else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())
                .map_err(ApiError::internal);
        };
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
        (start, end)
    } else {
        (0, size - 1)
    };
    file.seek(SeekFrom::Start(start))
        .await
        .map_err(ApiError::internal)?;
    let length = end - start + 1;
    let stream = ReaderStream::new(file.take(length)).map(move |chunk| {
        let _ = &slot;
        chunk
    });
    response
        .header(header::CONTENT_LENGTH, length)
        .body(Body::from_stream(stream))
        .map_err(ApiError::internal)
}

fn parse_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        return (suffix > 0).then(|| (size.saturating_sub(suffix), size - 1));
    }
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        size - 1
    } else {
        end.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

async fn partial_size(path: &Path) -> u64 {
    fs::metadata(path).await.map_or(0, |meta| meta.len())
}

async fn remove_partial(app: &App, id: &str) -> Result<()> {
    match fs::remove_file(app.partial(id)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn verify_existing(job: &Download) -> Result<()> {
    verify_file(&job.destination, job)
        .await
        .context("destination exists and does not contain this document")
}

async fn verify_file(path: &Path, job: &Download) -> Result<()> {
    let path = path.to_owned();
    let (hash, size) = tokio::task::spawn_blocking(move || library::digest(&path)).await??;
    ensure!(
        hash == job.file_id && size == job.size,
        "file size or BLAKE3 digest mismatch"
    );
    Ok(())
}

/// Publish a verified file atomically, even when the download directory is on another disk.
async fn finish(app: &App, job: &Download, cancel: &CancellationToken) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "download paused or cancelled");
    let directory = job
        .destination
        .parent()
        .context("missing download directory")?;
    fs::create_dir_all(directory).await?;
    let part = app.partial(&job.file_id);
    if fs::hard_link(&part, &job.destination).await.is_err() {
        if fs::try_exists(&job.destination).await? {
            verify_existing(job).await?;
        } else {
            let temporary = directory.join(format!(".sageco-{}.part", wire::nonce()?));
            let result = async {
                let mut target = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temporary)
                    .await?;
                let mut source = File::open(&part).await?;
                let bytes = tokio::io::copy(&mut source, &mut target).await?;
                ensure!(
                    bytes == job.size && !cancel.is_cancelled(),
                    "download interrupted"
                );
                target.sync_all().await?;
                fs::hard_link(&temporary, &job.destination).await?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let _ = fs::remove_file(temporary).await;
            result?;
        }
    }
    remove_partial(app, &job.file_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_single_http_ranges() {
        assert_eq!(parse_range("bytes=7-", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=2-100", 10), Some((2, 9)));
        assert_eq!(parse_range("bytes=10-", 10), None);
        assert_eq!(parse_range("bytes=0-1,4-5", 10), None);
    }
}
