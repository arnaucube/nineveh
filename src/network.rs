use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use soulseek_client::{
    BrowseOptions, BrowseReply, CancellationToken, Client, ClientOptions, DownloadOutput,
    DownloadRequest, Resolvers, SearchOptions, SearchReply, SearchRequest, SearchScope,
    UploadDecision, UploadInput, UploadRequest, UploadSource,
    soulseek_proto::{
        RemoteFilename,
        peer::{BrowseResponse, File, SearchResponse},
    },
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};

use crate::{
    history,
    library::{
        Library, SharedFile, current_share_path, document_format, download_name, verify_local_file,
    },
    logging::{Level, event},
};

#[derive(Deserialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Deserialize, Serialize)]
pub struct Hit {
    pub peer: String,
    pub path: String,
    pub name: String,
    pub filename: RemoteFilename,
    pub format: String,
    pub size: u64,
}

impl Hit {
    /// Keeps the original filename bytes for the transfer request.
    fn from_file(peer: &str, file: File) -> Option<Self> {
        let path = file.filename.as_str();
        let name = download_name(path)?;
        Some(Self {
            peer: peer.to_owned(),
            path: path.to_owned(),
            name: name.to_owned(),
            format: document_format(name)?.to_owned(),
            size: file.size,
            filename: file.filename,
        })
    }

    /// Removes repeated paths without losing legacy filename bytes.
    fn unique(hits: impl Iterator<Item = Self>) -> impl Iterator<Item = Self> {
        let mut seen = HashSet::new();
        hits.filter(move |hit| seen.insert((hit.peer.clone(), hit.filename.as_bytes().to_vec())))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Download {
    pub peer: String,
    pub filename: RemoteFilename,
    pub size: u64,
}

#[derive(Clone, Serialize)]
pub struct Job {
    pub id: u64,
    pub direction: &'static str,
    pub peer: String,
    pub name: String,
    pub size: u64,
    pub bytes: u64,
    pub state: &'static str,
    pub detail: Option<String>,
    pub shared: Option<String>,
    pub started_at: u64,
    pub completed_at: Option<u64>,
    pub upload_receipt: Option<String>,
    #[serde(skip)]
    owner: String,
}

type Catalogue = Arc<RwLock<Arc<Library>>>;

pub struct Network {
    pub client: Client,
    pub roots: Vec<PathBuf>,
    pub destination: PathBuf,
    pub stopping: CancellationToken,
    library: Catalogue,
    username: Arc<RwLock<String>>,
    history_owner: RwLock<Option<String>>,
    jobs: RwLock<Vec<Job>>,
    search_slot: Semaphore,
    download_slots: Arc<Semaphore>,
    refresh_lock: Mutex<()>,
    session_lock: Mutex<()>,
    server: (String, u16),
}

struct Upload {
    peer: String,
    file: SharedFile,
    _slot: OwnedSemaphorePermit,
}

impl Network {
    /// Connects Soulseek's upload requests to a bounded local worker and loads the share catalogue.
    pub fn new(
        roots: Vec<PathBuf>,
        destination: PathBuf,
        server: (String, u16),
        port: u16,
    ) -> Result<Arc<Self>> {
        let catalogue = Arc::new(RwLock::new(Arc::new(Library::scan(&roots)?)));
        let username = Arc::new(RwLock::new(String::new()));
        let (uploads, worker) = mpsc::channel(2);
        let client = Client::new(ClientOptions {
            listen_port: port,
            enable_listener: port != 0,
            accept_distributed_children: false,
            resolvers: share_resolvers(catalogue.clone(), username.clone(), uploads),
            ..ClientOptions::default()
        })?;
        let network = Arc::new(Self {
            client,
            roots,
            destination,
            server,
            library: catalogue,
            username,
            history_owner: RwLock::default(),
            jobs: RwLock::default(),
            search_slot: Semaphore::new(1),
            download_slots: Arc::new(Semaphore::new(6)),
            refresh_lock: Mutex::new(()),
            session_lock: Mutex::new(()),
            stopping: CancellationToken::new(),
        });
        tokio::spawn(upload_worker(network.clone(), worker));
        Ok(network)
    }

    pub async fn connect(&self, credentials: Credentials) -> Result<()> {
        let _session = self.session_lock.lock().await;
        ensure!(
            !self.client.state().is_logged_in(),
            "Already connected to Soulseek"
        );
        ensure!(
            !credentials.username.trim().is_empty() && !credentials.password.is_empty(),
            "Enter a Soulseek username and password"
        );
        let username = credentials.username.trim();
        *self.username.write().unwrap() = username.to_owned();
        event(
            Level::Info,
            format_args!("Connecting to the Soulseek server as {username:?}"),
        );
        let connected = self
            .client
            .connect(
                &self.server.0,
                self.server.1,
                username,
                &credentials.password,
                &self.stopping,
            )
            .await;
        if connected.is_err() {
            event(
                Level::Warn,
                format_args!("Soulseek sign-in failed for {username:?}"),
            );
            self.username.write().unwrap().clear();
        }
        if matches!(
            &connected,
            Err(soulseek_client::ClientError::LoginRejected(_))
        ) {
            anyhow::bail!("Soulseek rejected the sign-in. Check your username and password.");
        }
        connected?;
        event(
            Level::Info,
            format_args!("Signed in to Soulseek as {username:?}"),
        );
        *self.history_owner.write().unwrap() = Some(username.to_owned());
        self.publish_counts().await;
        Ok(())
    }

    pub async fn disconnect(&self) {
        let _session = self.session_lock.lock().await;
        self.client.disconnect(None, None).await;
        self.username.write().unwrap().clear();
    }

    async fn publish_counts(&self) {
        let catalogue = self.library.read().unwrap().clone();
        if self.client.state().is_logged_in() {
            let _ = self
                .client
                .set_shared_counts(
                    catalogue.directories.len() as u32,
                    catalogue.files.len() as u32,
                )
                .await;
        }
    }

    /// Readers see either the entire previous scan or the entire new scan.
    pub async fn rescan(&self) -> Result<()> {
        let _running = self
            .refresh_lock
            .try_lock()
            .context("A share scan is already running")?;
        let roots = self.roots.clone();
        let next = tokio::task::spawn_blocking(move || Library::scan(&roots)).await??;
        *self.library.write().unwrap() = Arc::new(next);
        self.publish_counts().await;
        Ok(())
    }

    pub fn shares(&self) -> Vec<SharedFile> {
        let catalogue = self.library.read().unwrap().clone();
        catalogue.files.values().cloned().collect()
    }

    /// Resolves the virtual path of a file in the current share catalogue.
    pub fn shared_path(&self, remote: &str) -> Option<PathBuf> {
        self.library
            .read()
            .unwrap()
            .shared_file(remote)
            .map(|file| file.path.clone())
    }

    /// Requests one network or user search and filters documents before applying result limits.
    pub async fn search(&self, query: &str, peer: &str) -> Result<Vec<Hit>> {
        self.require_connection()?;
        let _slot = self
            .search_slot
            .try_acquire()
            .context("Another search is still running")?;
        ensure!(
            !query.trim().is_empty() && query.len() <= 240,
            "Enter a search term of up to 240 bytes"
        );
        ensure!(peer.len() <= 128, "The Soulseek username is too long");
        let scope = if peer.trim().is_empty() {
            SearchScope::Network
        } else {
            SearchScope::Users(vec![peer.trim().to_owned()])
        };
        let options = SearchOptions {
            search_timeout: Duration::from_secs(5),
            maximum_duration: Some(Duration::from_secs(10)),
            file_filter: Some(Arc::new(|file| {
                download_name(file.filename.as_str()).is_some()
            })),
            file_limit: 1000,
            ..SearchOptions::default()
        };
        let request = SearchRequest::new(query.trim(), scope, options)?;
        event(
            Level::Debug,
            format_args!("Sending search request through the Soulseek server"),
        );
        let (_, responses) = self.client.search(request, &self.stopping).await?;
        event(
            Level::Debug,
            format_args!("Received {} Soulseek search responses", responses.len()),
        );
        Ok(Hit::unique(responses.into_iter().flat_map(|response| {
            response
                .files
                .into_iter()
                .filter_map(move |file| Hit::from_file(&response.username, file))
        }))
        .take(1000)
        .collect())
    }

    /// Browses public folders offered by one Soulseek username.
    pub async fn browse(&self, peer: &str) -> Result<impl Iterator<Item = Hit> + use<>> {
        self.require_connection()?;
        let _slot = self
            .search_slot
            .try_acquire()
            .context("Another search is still running")?;
        let peer = peer.trim().to_owned();
        ensure!(
            !peer.is_empty() && peer.len() <= 128,
            "Enter a Soulseek username"
        );
        event(
            Level::Debug,
            format_args!("Requesting peer data through Soulseek"),
        );
        let listed = self
            .client
            .browse(&peer, BrowseOptions::default(), &self.stopping)
            .await?;
        event(
            Level::Debug,
            format_args!(
                "Received {} shared folders from peer",
                listed.directories.len()
            ),
        );
        Ok(Hit::unique(listed.directories.into_iter().flat_map(
            move |directory| {
                let peer = peer.clone();
                directory.files.into_iter().filter_map(move |mut file| {
                    // Browse replies carry the directory and filename separately.
                    let mut path = directory.name.as_bytes().to_vec();
                    if !path.ends_with(b"\\") && !path.ends_with(b"/") {
                        path.push(b'\\');
                    }
                    path.extend(file.filename.as_bytes());
                    file.filename = RemoteFilename::from_bytes(path);
                    Hit::from_file(&peer, file)
                })
            },
        )))
    }

    fn require_connection(&self) -> Result<()> {
        ensure!(
            self.client.state().is_logged_in(),
            "Connect to Soulseek first"
        );
        Ok(())
    }

    pub fn transfers(&self) -> Vec<Job> {
        let owner = self.history_owner.read().unwrap();
        self.jobs
            .read()
            .unwrap()
            .iter()
            .rev()
            .filter(|job| owner.as_ref() == Some(&job.owner))
            .cloned()
            .collect()
    }

    /// Resolves an upload's shared source or the saved file from a completed download.
    pub fn transfer_path(&self, id: u64) -> Option<PathBuf> {
        let owner = self.history_owner.read().unwrap();
        let jobs = self.jobs.read().unwrap();
        let job = jobs
            .iter()
            .find(|job| job.id == id && owner.as_ref() == Some(&job.owner))?;
        if let Some(remote) = &job.shared {
            return self.shared_path(remote);
        }
        let name = job.detail.as_deref()?;
        (job.state == "Complete" && history::valid_name(name)).then(|| self.destination.join(name))
    }

    /// Lists saved files independently of this process's transfer queue.
    pub async fn saved_downloads(&self) -> Result<Vec<history::Receipt>> {
        let Some(owner) = self.history_owner.read().unwrap().clone() else {
            return Ok(Vec::new());
        };
        let folder = self.destination.clone();
        let server = self.server.clone();
        tokio::task::spawn_blocking(move || history::list(&folder, &server, &owner)).await?
    }

    pub async fn completed_uploads(&self) -> Result<Vec<history::SavedUpload>> {
        let Some(owner) = self.history_owner.read().unwrap().clone() else {
            return Ok(Vec::new());
        };
        let folder = self.destination.clone();
        let server = self.server.clone();
        let library = self.library.read().unwrap().clone();
        tokio::task::spawn_blocking(move || {
            Ok(history::list_uploads(&folder, &server, &owner)?
                .into_iter()
                .map(|receipt| {
                    let mut upload = receipt.transfer;
                    // A reordered share root can reuse an alias for a different local file.
                    upload.shared = upload.shared.filter(|remote| {
                        library.shared_file(remote).is_some_and(|file| {
                            file.path == receipt.path && file.size == upload.size
                        })
                    });
                    upload
                })
                .collect())
        })
        .await?
    }

    /// Resolves a saved document only if its completion record still matches the file.
    pub async fn saved_path(&self, name: String) -> Option<PathBuf> {
        let owner = self.history_owner.read().unwrap().clone()?;
        let folder = self.destination.clone();
        let server = self.server.clone();
        tokio::task::spawn_blocking(move || {
            history::find(&folder, &server, &owner, &name).map(|_| folder.join(name))
        })
        .await
        .ok()
        .flatten()
    }

    fn add_job(
        &self,
        owner: String,
        direction: &'static str,
        peer: String,
        name: String,
        size: u64,
    ) -> u64 {
        let mut jobs = self.jobs.write().unwrap();
        let id = jobs.last().map_or(1, |job| job.id + 1);
        if jobs.len() >= 200
            && let Some(index) = jobs
                .iter()
                .position(|job| matches!(job.state, "Complete" | "Failed"))
        {
            jobs.remove(index);
        }
        jobs.push(Job {
            id,
            direction,
            peer,
            name,
            size,
            bytes: 0,
            state: "Queued",
            detail: None,
            shared: None,
            started_at: timestamp(),
            completed_at: None,
            upload_receipt: None,
            owner,
        });
        id
    }

    fn update_job(&self, id: u64, change: impl FnOnce(&mut Job)) {
        if let Some(job) = self
            .jobs
            .write()
            .unwrap()
            .iter_mut()
            .find(|job| job.id == id)
        {
            change(job);
        }
    }

    fn progress(self: &Arc<Self>, id: u64) -> soulseek_client::TransferProgressUpdated {
        let network = self.clone();
        Arc::new(move |_, transfer| {
            network.update_job(id, |job| {
                job.state = "Transferring";
                job.bytes = transfer.bytes_transferred;
            })
        })
    }

    fn finish(&self, id: u64, result: Result<Option<String>>) {
        self.update_job(id, |job| match result {
            Ok(detail) => {
                event(
                    Level::Info,
                    format_args!("{} {id} completed", job.direction),
                );
                job.state = "Complete";
                job.bytes = job.size;
                job.detail = detail;
                job.completed_at = Some(timestamp());
            }
            Err(error) => {
                event(
                    Level::Error,
                    format_args!("{} {id} failed: {:?}", job.direction, error.to_string()),
                );
                job.state = "Failed";
                job.detail = Some(error.to_string());
            }
        });
    }

    /// Queues a document download without letting the peer choose its local directory.
    pub fn download(self: &Arc<Self>, request: Download) -> Result<u64> {
        self.require_connection()?;
        let owner = self
            .client
            .username()
            .context("Connect to Soulseek first")?;
        ensure!(
            !request.peer.trim().is_empty()
                && request.peer.len() <= 128
                && request.filename.as_bytes().len() <= 4096,
            "Invalid Soulseek source"
        );
        let name = download_name(request.filename.as_str())
            .context("Choose a supported document with a valid filename")?
            .to_owned();
        let permit = self
            .download_slots
            .clone()
            .try_acquire_owned()
            .context("All download slots are in use")?;
        let id = self.add_job(
            owner.clone(),
            "Download",
            request.peer.clone(),
            name.clone(),
            request.size,
        );
        let network = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let result = network.receive(id, owner, request, &name).await;
            network.finish(id, result);
        });
        Ok(id)
    }

    async fn receive(
        self: &Arc<Self>,
        id: u64,
        owner: String,
        request: Download,
        name: &str,
    ) -> Result<Option<String>> {
        let temporary = tempfile::Builder::new()
            .prefix(".nineveh-")
            .suffix(".part")
            .tempfile_in(&self.destination)?
            .into_temp_path();
        let mut download = DownloadRequest::new(
            request.peer.clone(),
            request.filename.clone(),
            request.size,
            DownloadOutput::File(temporary.to_path_buf()),
        );
        download.options.queued_timeout = Some(Duration::from_secs(30 * 60));
        download.options.progress_updated = Some(self.progress(id));
        let done = self.client.download(download, &self.stopping).await?;
        ensure!(
            done.bytes_transferred == request.size
                && tokio::fs::metadata(&temporary).await?.len() == request.size,
            "Incomplete download"
        );
        let folder = self.destination.clone();
        let server = self.server.clone();
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            let saved = persist_download(temporary, &folder, &name)?;
            if let Err(error) = history::record(&folder, server, owner, request, &saved) {
                event(
                    Level::Warn,
                    format_args!("Could not record completed download: {error:#}"),
                );
            }
            Ok(Some(saved))
        })
        .await?
    }
}

/// Moves completed files into place without replacing an earlier download.
fn persist_download(
    mut temporary: tempfile::TempPath,
    folder: &Path,
    name: &str,
) -> Result<String> {
    let (stem, extension) = name.rsplit_once('.').context("Document has no extension")?;
    for suffix in 0..1000 {
        let candidate = if suffix == 0 {
            name.to_owned()
        } else {
            format!("{stem} ({suffix}).{extension}")
        };
        match temporary.persist_noclobber(folder.join(&candidate)) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                temporary = error.path
            }
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("Too many downloads with this name")
}

/// Answers peer searches, browses and upload requests from the same document catalogue.
fn share_resolvers(
    library: Catalogue,
    username: Arc<RwLock<String>>,
    uploads: mpsc::Sender<Upload>,
) -> Resolvers {
    let (search, browse, folders) = (library.clone(), library.clone(), library.clone());
    let slots = Arc::new(Semaphore::new(2));
    let availability = slots.clone();
    Resolvers {
        search_response: Some(Arc::new(move |peer, token, query| {
            let library = search.read().unwrap().clone();
            let available = availability.available_permits();
            let username = username.read().unwrap().clone();
            Box::pin(async move {
                let files = library.search(&query);
                event(
                    Level::Debug,
                    format_args!(
                        "Incoming Soulseek search from {peer:?} for {query:?}: {} matches",
                        files.len()
                    ),
                );
                Ok((!files.is_empty()).then(|| {
                    SearchReply::Response(SearchResponse {
                        username,
                        token,
                        files,
                        has_free_upload_slot: available > 0,
                        upload_speed: 0,
                        queue_length: 0,
                        locked_files: Vec::new(),
                    })
                }))
            })
        })),
        browse_response: Some(Arc::new(move |peer| {
            event(
                Level::Debug,
                format_args!("Incoming Soulseek browse from {:?}", peer.username),
            );
            let library = browse.read().unwrap().clone();
            Box::pin(async move {
                Ok(Some(BrowseReply::Response(BrowseResponse {
                    directories: library.directories.clone(),
                    locked_directories: Vec::new(),
                })))
            })
        })),
        folder_contents: Some(Arc::new(move |peer, _, folder| {
            event(
                Level::Debug,
                format_args!(
                    "Incoming Soulseek folder request from {:?} for {:?}",
                    peer.username,
                    folder.as_str()
                ),
            );
            let library = folders.read().unwrap().clone();
            Box::pin(async move {
                let folder = current_share_path(folder.as_str());
                let prefix = format!("{folder}\\");
                Ok(Some(
                    library
                        .directories
                        .iter()
                        .filter(|entry| {
                            entry.name.as_str() == folder.as_ref()
                                || entry.name.as_str().starts_with(&prefix)
                        })
                        .cloned()
                        .collect(),
                ))
            })
        })),
        upload_request: Some(Arc::new(move |peer, request| {
            event(
                Level::Debug,
                format_args!(
                    "Incoming Soulseek file request from {:?} for {:?}",
                    peer.username,
                    request.filename.as_str()
                ),
            );
            let file = library
                .read()
                .unwrap()
                .shared_file(request.filename.as_str())
                .cloned();
            let sender = uploads.clone();
            let slots = slots.clone();
            Box::pin(async move {
                let Some(mut file) = file else {
                    return Ok(UploadDecision::Deny("File not shared".into()));
                };
                file.remote = request.filename.as_str().to_owned();
                let Ok(slot) = slots.try_acquire_owned() else {
                    return Ok(UploadDecision::Later);
                };
                let upload = Upload {
                    peer: peer.username,
                    file,
                    _slot: slot,
                };
                Ok(if sender.try_send(upload).is_ok() {
                    UploadDecision::Queue
                } else {
                    UploadDecision::Later
                })
            })
        })),
        ..Resolvers::default()
    }
}

/// Services accepted uploads without retaining a client reference inside its own callbacks.
async fn upload_worker(network: Arc<Network>, mut pending: mpsc::Receiver<Upload>) {
    loop {
        let upload = tokio::select! {
            _ = network.stopping.cancelled() => break,
            upload = pending.recv() => match upload { Some(upload) => upload, None => break },
        };
        let network = network.clone();
        tokio::spawn(async move {
            let Upload { peer, file, _slot } = upload;
            let Some(owner) = network.client.username() else {
                return;
            };
            let started_at = timestamp();
            let id = network.add_job(
                owner.clone(),
                "Upload",
                peer.clone(),
                file.name.clone(),
                file.size,
            );
            network.update_job(id, |job| job.shared = Some(file.remote.clone()));
            let path = file.path.clone();
            let size = file.size;
            let source = UploadInput::Stream {
                size,
                open: Box::new(move |_| {
                    Box::pin(async move {
                        verify_local_file(&path).await?;
                        let file = tokio::fs::File::open(path).await?;
                        if file.metadata().await?.len() != size {
                            return Err(io::Error::other(
                                "The shared file size has changed. Rescan the library.",
                            ));
                        }
                        Ok(Box::new(file) as Box<dyn UploadSource>)
                    })
                }),
            };
            let mut request = UploadRequest::new(peer.clone(), file.remote.clone(), source);
            request.options.progress_updated = Some(network.progress(id));
            let result = network
                .client
                .upload(request, &network.stopping)
                .await
                .map(|_| None)
                .map_err(Into::into);
            if result.is_ok() {
                let folder = network.destination.clone();
                let receipt = history::UploadReceipt {
                    transfer: history::SavedUpload {
                        id: String::new(),
                        peer,
                        name: file.name,
                        shared: Some(file.remote),
                        size,
                        started_at,
                        completed_at: timestamp(),
                    },
                    path: file.path,
                    server: network.server.clone(),
                    owner,
                };
                match tokio::task::spawn_blocking(move || history::record_upload(&folder, receipt))
                    .await
                {
                    Ok(Ok(receipt)) => {
                        network.update_job(id, |job| job.upload_receipt = Some(receipt))
                    }
                    Ok(Err(error)) => event(
                        Level::Warn,
                        format_args!("Could not record completed upload: {error:#}"),
                    ),
                    Err(error) => event(
                        Level::Warn,
                        format_args!("Upload history task failed: {error}"),
                    ),
                }
            }
            network.finish(id, result);
        });
    }
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_downloads_never_replace_existing_files() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let folder = directory.path();
        std::fs::write(folder.join("notes.txt"), b"original")?;
        let file = tempfile::NamedTempFile::new_in(folder)?;
        std::fs::write(file.path(), b"new")?;
        let saved = persist_download(file.into_temp_path(), folder, "notes.txt")?;
        assert_eq!(saved, "notes (1).txt");
        assert_eq!(std::fs::read(folder.join("notes.txt"))?, b"original");
        assert_eq!(std::fs::read(folder.join(saved))?, b"new");
        Ok(())
    }
}
