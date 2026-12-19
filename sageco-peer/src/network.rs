//! Index discovery, offer renewal, and outbound callback handling.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use reqwest::{Client, Response, header};
use sageco_indexer::wire::{
    self, Action, Callback, Delivery, Document, Metadata, Offer, Page, Poll, Query,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use tokio_util::io::ReaderStream;

use crate::{
    App, library,
    state::{Announcement, Source},
    transport,
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchRequest {
    pub query: Query,
    pub cursors: Option<BTreeMap<String, String>>,
}

#[derive(Serialize)]
pub struct ResultGroup {
    pub file_id: String,
    pub size: u64,
    pub format: String,
    pub metadata: Metadata,
    pub sources: Vec<Source>,
}

#[derive(Default, Serialize)]
pub struct Results {
    pub groups: Vec<ResultGroup>,
    pub responded: Vec<String>,
    pub unavailable: Vec<String>,
    pub cursors: BTreeMap<String, String>,
}

pub fn client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .read_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?)
}

pub fn pinned(pin: String) -> Result<Client> {
    Ok(Client::builder()
        .use_preconfigured_tls(transport::pinned_client(pin)?)
        .connect_timeout(Duration::from_secs(4))
        .read_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?)
}

pub async fn json<T: DeserializeOwned>(response: Response) -> Result<T> {
    const LIMIT: usize = 2 * 1024 * 1024;
    let mut stream = response.error_for_status()?.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        ensure!(
            bytes.len() + chunk.len() <= LIMIT,
            "index response too large"
        );
        bytes.extend(chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn signed_post(client: &Client, url: String, record: String) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header(header::CONTENT_TYPE, "application/jose")
        .body(record)
}

/// Query each index independently and merge valid offers by file ID and publisher revision.
pub async fn search(app: &App, request: SearchRequest) -> Result<Results> {
    request.query.validate()?;
    ensure!(
        request.query.cursor.is_none(),
        "use index cursors with the management API"
    );
    let settings = app.store.read(|data| data.settings.clone());
    if request
        .query
        .format
        .as_deref()
        .is_some_and(|format| !settings.allows(format))
    {
        return Ok(Results::default());
    }
    let indexes = settings
        .indexes
        .iter()
        .filter(|index| {
            request
                .cursors
                .as_ref()
                .is_none_or(|cursors| cursors.contains_key(*index))
        })
        .cloned()
        .collect::<Vec<_>>();
    let requests = stream::iter(indexes.into_iter().map(|index| {
        let mut query = request.query.clone();
        query.cursor = request
            .cursors
            .as_ref()
            .and_then(|cursors| cursors.get(&index).cloned());
        async move {
            let response = async {
                let response = app
                    .http
                    .get(format!("{index}/v1/search"))
                    .query(&query)
                    .timeout(Duration::from_secs(6))
                    .send()
                    .await?;
                json::<Page>(response).await
            }
            .await;
            (index.clone(), response)
        }
    }))
    .buffer_unordered(16);
    futures_util::pin_mut!(requests);
    let mut results = Results::default();
    let mut offers: BTreeMap<(String, String), (Offer, Source)> = BTreeMap::new();
    while let Some((index, response)) = requests.next().await {
        let Ok(page) = response else {
            results.unavailable.push(index);
            continue;
        };
        results.responded.push(index.clone());
        if let Some(cursor) = page.cursor {
            results.cursors.insert(index.clone(), cursor);
        }
        for record in page.offers.into_iter().take(wire::PAGE_SIZE) {
            let Ok((publisher, offer)) = wire::verify::<Offer>(&record) else {
                continue;
            };
            if offer.validate(wire::now()).is_err() {
                continue;
            }
            let Some(file) = &offer.file else {
                continue;
            };
            if !settings.allows(&file.format)
                || request
                    .query
                    .file_id
                    .as_ref()
                    .is_some_and(|id| id != &offer.file_id)
            {
                continue;
            }
            let key = (offer.file_id.clone(), publisher.clone());
            let mut source = Source {
                publisher,
                offer: record,
                indexes: vec![index.clone()],
            };
            if let Some((old, previous)) = offers.get_mut(&key) {
                if !previous.indexes.contains(&index) {
                    previous.indexes.push(index.clone());
                }
                if old.revision >= offer.revision {
                    continue;
                }
                source.indexes.clone_from(&previous.indexes);
            }
            offers.insert(key, (offer, source));
        }
    }
    let mut groups = BTreeMap::<String, ResultGroup>::new();
    for ((id, _), (offer, source)) in offers {
        let Some(file) = offer.file else {
            continue;
        };
        let group = groups.entry(id.clone()).or_insert_with(|| ResultGroup {
            file_id: id,
            size: file.size,
            format: file.format.clone(),
            metadata: file.metadata,
            sources: Vec::new(),
        });
        if group.size == file.size && group.format == file.format {
            group.sources.push(source);
        }
    }
    results.groups = groups.into_values().collect();
    results
        .groups
        .sort_by_key(|group| group.metadata.title.to_lowercase());
    Ok(results)
}

type Job = (String, String, Announcement);

/// Prepare a single signed revision per file, reused across index retries.
fn announcements(app: &App) -> Result<Vec<Job>> {
    let own_listener = app.transfer.as_ref();
    app.store.update(|data| {
        let clock = wire::now();
        let mut jobs = Vec::new();
        for share in data.shares.values_mut() {
            if share.revision == 0 {
                continue;
            }
            let active = share.published && data.settings.allows(&share.format);
            let targets = if active {
                &data.settings.indexes
            } else {
                &share.used_indexes
            };
            if targets.is_empty() {
                continue;
            }
            let needs_record = match &share.announcement {
                None => true,
                Some(announcement) if active => announcement.expires_at <= clock + 2400,
                Some(_) => false,
            };
            if needs_record {
                if share.announcement.is_some() {
                    crate::library::invalidate(share);
                }
                let record = Offer {
                    version: wire::VERSION,
                    action: if active {
                        Action::Offer
                    } else {
                        Action::Withdraw
                    },
                    file_id: share.file_id.clone(),
                    revision: share.revision,
                    issued_at: clock,
                    expires_at: clock + wire::OFFER_TTL,
                    file: active.then(|| Document {
                        format: share.format.clone(),
                        size: share.size,
                        metadata: share.metadata.clone(),
                        listener: own_listener
                            .and_then(|listener| listener.advertise(&data.settings)),
                    }),
                };
                share.announcement = Some(Announcement {
                    revision: record.revision,
                    expires_at: record.expires_at,
                    record: app.identity.sign(&record)?,
                });
            }
            let announcement = share.announcement.as_ref().unwrap();
            if announcement.expires_at <= clock {
                continue;
            }
            let targets = if active {
                data.settings.indexes.clone()
            } else {
                share.used_indexes.clone()
            };
            for index in targets {
                if share.accepted.get(&index) == Some(&announcement.revision) {
                    continue;
                }
                if active && !share.used_indexes.contains(&index) {
                    share.used_indexes.push(index.clone());
                }
                jobs.push((index, share.file_id.clone(), announcement.clone()));
            }
        }
        Ok(jobs)
    })
}

pub async fn run_announcements(app: App) {
    loop {
        match announcements(&app) {
            Ok(jobs) => {
                let requests = stream::iter(jobs.into_iter().map(|(index, id, revision)| {
                    let app = app.clone();
                    async move {
                        let accepted =
                            signed_post(&app.http, format!("{index}/v1/offers"), revision.record)
                                .timeout(Duration::from_secs(6))
                                .send()
                                .await
                                .is_ok_and(|response| response.status().is_success());
                        if accepted
                            && let Err(error) = app.store.update(|data| {
                                if let Some(share) = data.shares.get_mut(&id)
                                    && share.revision == revision.revision
                                {
                                    share.accepted.insert(index, revision.revision);
                                }
                                Ok(())
                            })
                        {
                            eprintln!("saving index acknowledgement: {error:#}");
                        }
                    }
                }))
                .buffer_unordered(12);
                requests.for_each(|()| async {}).await;
            }
            Err(error) => eprintln!("preparing offers: {error:#}"),
        }
        tokio::select! {
            _ = app.announce.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(10)) => {}
        }
    }
}

/// Keep an outbound long poll on each configured index while sharing.
pub async fn run_polls(app: App) {
    let mut tasks: BTreeMap<String, tokio::task::JoinHandle<()>> = BTreeMap::new();
    loop {
        let desired = app.store.read(|data| {
            if data.shares.values().any(|share| share.published) {
                data.settings
                    .indexes
                    .iter()
                    .cloned()
                    .collect::<BTreeSet<_>>()
            } else {
                BTreeSet::new()
            }
        });
        tasks.retain(|index, task| {
            let keep = desired.contains(index) && !task.is_finished();
            if !keep {
                task.abort();
            }
            keep
        });
        for index in desired {
            tasks
                .entry(index.clone())
                .or_insert_with(|| tokio::spawn(poll_index(app.clone(), index)));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn poll_index(app: App, index: String) {
    loop {
        let poll = async {
            let now = wire::now();
            let request = Poll {
                version: wire::VERSION,
                audience: index.clone(),
                nonce: wire::nonce()?,
                issued_at: now,
                expires_at: now + wire::CALLBACK_TTL,
            };
            let signed = app.identity.sign(&request)?;
            let response = signed_post(&app.http, format!("{index}/v1/callbacks/poll"), signed)
                .timeout(Duration::from_secs(18))
                .send()
                .await?;
            json::<Vec<Delivery>>(response).await
        }
        .await;
        match poll {
            Ok(deliveries) => {
                for delivery in deliveries.into_iter().take(8) {
                    let Ok(slot) = app.uploads.clone().try_acquire_owned() else {
                        break;
                    };
                    let app = app.clone();
                    let index = index.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        let _ = send_callback(app, &index, delivery).await;
                    });
                }
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(5)).await,
        }
    }
}

/// Serve a requested suffix over a pinned outbound connection to the reader.
async fn send_callback(app: App, index: &str, delivery: Delivery) -> Result<()> {
    let (_, request) = wire::verify::<Callback>(&delivery.request)?;
    let now = wire::now();
    ensure!(
        request.version == wire::VERSION
            && request.audience == index
            && request.publisher == app.public_key
            && request.port > 0
            && wire::valid_id(&request.file_id)
            && wire::valid_id(&request.pin)
            && wire::valid_nonce(&request.ticket)
            && wire::valid_window(
                request.issued_at,
                request.expires_at,
                wire::CALLBACK_TTL,
                now
            ),
        "invalid callback"
    );
    let private = app.store.read(|data| data.settings.allow_private_peers);
    ensure!(
        wire::permitted_address(delivery.address, private),
        "callback address is outside peer policy"
    );
    let size = library::served_size(&app, &request.file_id).context("file was withdrawn")?;
    ensure!(request.offset < size, "invalid callback offset");
    {
        let mut seen = app.sent.lock().expect("callback history lock");
        seen.retain(|_, expiry| *expiry > now);
        ensure!(
            seen.len() < 1024 && !seen.contains_key(&request.ticket),
            "callback already handled or busy"
        );
        seen.insert(request.ticket.clone(), request.expires_at);
    }
    let mut file = File::open(app.blob(&request.file_id)).await?;
    ensure!(file.metadata().await?.len() == size, "share size changed");
    file.seek(std::io::SeekFrom::Start(request.offset)).await?;
    let remaining = size - request.offset;
    let body = ReaderStream::new(file.take(remaining));
    let address = SocketAddr::new(delivery.address, request.port);
    pinned(request.pin)?
        .post(format!("https://{address}/v1/receive/{}", request.ticket))
        .header(header::CONTENT_LENGTH, remaining)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(reqwest::Body::wrap_stream(body))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}
