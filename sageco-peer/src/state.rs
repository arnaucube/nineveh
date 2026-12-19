//! Persistent local settings, share state, and the download queue.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use sageco_indexer::{
    db::Db,
    wire::{self, Identity, Listener, Metadata},
};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub indexes: Vec<String>,
    pub share_dirs: Vec<PathBuf>,
    pub download_dir: PathBuf,
    pub extra_formats: Vec<String>,
    pub transfer_listen: Option<SocketAddr>,
    pub transfer_advertise: Option<SocketAddr>,
    pub allow_private_peers: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            indexes: vec![],
            share_dirs: vec![],
            download_dir: PathBuf::from("downloads"),
            extra_formats: vec![],
            transfer_listen: None,
            transfer_advertise: None,
            allow_private_peers: false,
        }
    }
}

impl Settings {
    pub fn validate(&mut self, home: &Path) -> Result<()> {
        ensure!(
            self.indexes.len() <= 16
                && self.share_dirs.len() <= 32
                && self.extra_formats.len() <= 32,
            "too many indexes, folders, or formats"
        );
        for index in &mut self.indexes {
            let url = Url::parse(index).context("invalid index URL")?;
            ensure!(
                url.origin().is_tuple()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none(),
                "index URL must be a plain origin"
            );
            let loopback = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => url.host_str() == Some("localhost"),
            };
            ensure!(
                url.scheme() == "https" || (url.scheme() == "http" && loopback),
                "non-local indexes require HTTPS"
            );
            *index = url.origin().ascii_serialization();
        }
        self.indexes.sort();
        self.indexes.dedup();
        for path in &mut self.share_dirs {
            if path.is_relative() {
                *path = home.join(&*path);
            }
        }
        if self.download_dir.is_relative() {
            self.download_dir = home.join(&self.download_dir);
        }
        for format in &mut self.extra_formats {
            *format = normalize_format(format);
            ensure!(wire::valid_format(format), "invalid extra format");
        }
        self.extra_formats.sort();
        self.extra_formats.dedup();
        if let Some(advertise) = self.transfer_advertise {
            ensure!(
                self.transfer_listen.is_some()
                    && advertise.port() > 0
                    && wire::permitted_address(advertise.ip(), self.allow_private_peers),
                "advertised transfer address requires a configured listener and a reachable IP"
            );
        }
        Ok(())
    }

    pub fn allows(&self, format: &str) -> bool {
        wire::DEFAULT_FORMATS.contains(&format) || self.extra_formats.iter().any(|f| f == format)
    }
}

pub fn normalize_format(value: &str) -> String {
    let name = value.trim().trim_start_matches('.').to_ascii_lowercase();
    if name == "djv" { "djvu".into() } else { name }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Share {
    pub file_id: String,
    pub path: PathBuf,
    pub format: String,
    pub size: u64,
    pub metadata: Metadata,
    pub published: bool,
    pub revision: i64,
    #[serde(default)]
    pub accepted: BTreeMap<String, i64>,
    #[serde(default)]
    pub announcement: Option<Announcement>,
    #[serde(default)]
    pub used_indexes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Announcement {
    pub revision: i64,
    pub expires_at: i64,
    pub record: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Source {
    pub publisher: String,
    pub offer: String,
    pub indexes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Download {
    pub file_id: String,
    pub format: String,
    pub title: String,
    pub size: u64,
    pub sources: Vec<Source>,
    pub state: Status,
    pub error: Option<String>,
    pub destination: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Paused,
    Failed,
    Complete,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalState {
    pub settings: Settings,
    pub shares: BTreeMap<String, Share>,
    pub downloads: BTreeMap<String, Download>,
}

pub struct Store(Mutex<(Db, LocalState)>);

impl Store {
    pub fn open(path: &Path, settings: Settings) -> Result<Self> {
        let db = Db::open(path)?;
        db.run(
            "CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY, value TEXT NOT NULL)",
            &[],
        )?;
        let rows = db.query("SELECT value FROM state WHERE id=1", &[])?;
        let mut data = match rows.first() {
            Some(row) => serde_json::from_str::<LocalState>(&row[0])?,
            None => LocalState {
                settings: settings.clone(),
                shares: BTreeMap::new(),
                downloads: BTreeMap::new(),
            },
        };
        data.settings = settings;
        for download in data.downloads.values_mut() {
            if download.state == Status::Running {
                download.state = Status::Queued;
            }
        }
        db.run(
            "INSERT OR REPLACE INTO state VALUES(1,?)",
            &[&serde_json::to_string(&data)?],
        )?;
        Ok(Self(Mutex::new((db, data))))
    }

    pub fn read<T>(&self, access: impl FnOnce(&LocalState) -> T) -> T {
        let guard = self.0.lock().expect("local state lock");
        access(&guard.1)
    }

    /// Build and persist the next state before exposing it to handlers.
    pub fn update<T>(&self, edit: impl FnOnce(&mut LocalState) -> Result<T>) -> Result<T> {
        let mut guard = self.0.lock().expect("local state lock");
        let mut next = guard.1.clone();
        let result = edit(&mut next)?;
        guard.0.run(
            "UPDATE state SET value=? WHERE id=1",
            &[&serde_json::to_string(&next)?],
        )?;
        guard.1 = next;
        Ok(result)
    }
}

pub fn make_private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}

pub fn private_write(path: &Path, value: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", wire::nonce()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(value)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    Ok(result?)
}

pub fn private_read(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "private file has unsafe permissions: {}",
        path.display()
    );
    Ok(fs::read(path)?)
}

pub fn identity(home: &Path) -> Result<Arc<Identity>> {
    let path = home.join("identity.seed");
    if !path.exists() {
        let seed = wire::random::<32>()?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(&seed)?;
        file.sync_all()?;
    }
    let seed: [u8; 32] = private_read(&path)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid identity file"))?;
    Ok(Arc::new(Identity::from_seed(seed)?))
}

pub struct Transfer {
    pub configured: SocketAddr,
    pub bound: SocketAddr,
    pub pin: String,
}
impl Transfer {
    pub fn enabled(&self, settings: &Settings) -> bool {
        settings.transfer_listen == Some(self.configured)
    }

    pub fn advertise(&self, settings: &Settings) -> Option<Listener> {
        if !self.enabled(settings) {
            return None;
        }
        settings.transfer_advertise.map(|address| Listener {
            address,
            pin: self.pin.clone(),
        })
    }

    pub fn callback_port(&self, settings: &Settings) -> u16 {
        settings
            .transfer_advertise
            .map_or(self.bound.port(), |addr| addr.port())
    }
}
