use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{library::document_format, network::Download};

const DIRECTORY: &str = ".nineveh-downloads";
const UPLOAD_DIRECTORY: &str = ".nineveh-uploads";
const LEGACY_DIRECTORY: &str = ".ninive-downloads";
const LEGACY_UPLOAD_DIRECTORY: &str = ".ninive-uploads";

#[derive(Deserialize, Serialize)]
pub struct Receipt {
    pub saved: String,
    pub source: Download,
    server: (String, u16),
    owner: String,
    modified: SystemTime,
}

#[derive(Deserialize, Serialize)]
pub struct SavedUpload {
    pub id: String,
    pub peer: String,
    pub name: String,
    pub shared: Option<String>,
    pub size: u64,
    pub started_at: u64,
    pub completed_at: u64,
}

#[derive(Deserialize, Serialize)]
pub struct UploadReceipt {
    pub transfer: SavedUpload,
    pub path: PathBuf,
    pub server: (String, u16),
    pub owner: String,
}

/// Keeps completed uploads separate from the live queue, including the receiving peer.
pub fn record_upload(folder: &Path, mut receipt: UploadReceipt) -> Result<String> {
    let directory = folder.join(UPLOAD_DIRECTORY);
    fs::create_dir_all(&directory).context("Create the upload history folder")?;
    let mut temporary = tempfile::Builder::new()
        .prefix("upload-")
        .tempfile_in(&directory)?;
    let id = temporary
        .path()
        .file_name()
        .context("Missing upload receipt name")?
        .to_string_lossy()
        .into_owned();
    receipt.transfer.id = id.clone();
    serde_json::to_writer(temporary.as_file_mut(), &receipt)?;
    temporary.as_file().sync_all()?;
    temporary.persist_noclobber(directory.join(format!("{id}.json")))?;
    Ok(id)
}

/// Lists recorded uploads for this Soulseek server, newest first.
pub fn list_uploads(
    folder: &Path,
    server: &(String, u16),
    owner: &str,
) -> Result<Vec<UploadReceipt>> {
    let entries = history_entries(folder, [UPLOAD_DIRECTORY, LEGACY_UPLOAD_DIRECTORY])?;
    let mut receipts = Vec::new();
    let mut ids = HashSet::new();
    for entry in entries {
        if entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "json")
            && let Ok(bytes) = fs::read(entry.path())
            && let Ok(receipt) = serde_json::from_slice::<UploadReceipt>(&bytes)
            && &receipt.server == server
            && receipt.owner == owner
            && ids.insert(receipt.transfer.id.clone())
        {
            receipts.push(receipt);
        }
    }
    receipts.sort_by(|left, right| {
        right
            .transfer
            .completed_at
            .cmp(&left.transfer.completed_at)
            .then_with(|| left.transfer.id.cmp(&right.transfer.id))
    });
    Ok(receipts)
}

/// Validates a basename including the suffix Nineveh adds to repeated downloads.
pub fn valid_name(name: &str) -> bool {
    name.len() <= 250
        && !name.starts_with('.')
        && !name.contains(['\\', '/', ':'])
        && !name.chars().any(char::is_control)
        && document_format(name).is_some()
}

fn receipt_path(folder: &Path, name: &str) -> PathBuf {
    folder.join(DIRECTORY).join(format!("{name}.json"))
}

/// Writes one atomic receipt per saved file so concurrent peers can share a download folder.
pub fn record(
    folder: &Path,
    server: (String, u16),
    owner: String,
    source: Download,
    saved: &str,
) -> Result<()> {
    ensure!(valid_name(saved), "Invalid saved filename");
    let modified = fs::symlink_metadata(folder.join(saved))?.modified()?;
    let receipt = Receipt {
        saved: saved.to_owned(),
        source,
        server,
        owner,
        modified,
    };
    let directory = folder.join(DIRECTORY);
    fs::create_dir_all(&directory).context("Create the download history folder")?;
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
    serde_json::to_writer(temporary.as_file_mut(), &receipt)?;
    temporary.as_file().sync_all()?;
    temporary.persist(receipt_path(folder, saved))?;
    Ok(())
}

/// Looks up a receipt only while the saved path still names the expected local file.
pub fn find(folder: &Path, server: &(String, u16), owner: &str, name: &str) -> Option<Receipt> {
    if !valid_name(name) {
        return None;
    }
    let file = fs::symlink_metadata(folder.join(name)).ok()?;
    let modified = file.modified().ok()?;
    if !file.is_file() {
        return None;
    }
    let entry = format!("{name}.json");
    [DIRECTORY, LEGACY_DIRECTORY]
        .into_iter()
        .find_map(|directory| {
            let receipt: Receipt =
                serde_json::from_slice(&fs::read(folder.join(directory).join(&entry)).ok()?)
                    .ok()?;
            (receipt.saved == name
                && &receipt.server == server
                && receipt.owner == owner
                && file.len() == receipt.source.size
                && modified == receipt.modified)
                .then_some(receipt)
        })
}

/// Lists available downloads newest first, skipping stale receipts and partial writes.
pub fn list(folder: &Path, server: &(String, u16), owner: &str) -> Result<Vec<Receipt>> {
    let entries = history_entries(folder, [DIRECTORY, LEGACY_DIRECTORY])?;
    let mut receipts = Vec::new();
    let mut names = HashSet::new();
    for entry in entries {
        let filename = entry.file_name();
        if let Some(name) = filename
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            && names.insert(name.to_owned())
            && let Some(receipt) = find(folder, server, owner, name)
        {
            receipts.push(receipt);
        }
    }
    receipts.sort_by(|left, right| {
        right
            .modified
            .cmp(&left.modified)
            .then_with(|| left.saved.cmp(&right.saved))
    });
    Ok(receipts)
}

/// Reads both storage names without moving or overwriting existing history.
fn history_entries(folder: &Path, directories: [&str; 2]) -> Result<Vec<fs::DirEntry>> {
    let mut entries = Vec::new();
    for directory in directories {
        match fs::read_dir(folder.join(directory)) {
            Ok(files) => entries.extend(files.collect::<io::Result<Vec<_>>>()?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("Read transfer history"),
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_remote_identity_and_ignores_changed_or_removed_copies() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let folder = directory.path();
        let name = "paper (1).pdf";
        let server = ("example.org".into(), 2271);
        let filename =
            soulseek_proto::RemoteFilename::from_bytes(b"my library\\caf\xe9.pdf".to_vec());
        fs::write(folder.join(name), b"test")?;
        record(
            folder,
            server.clone(),
            "reader".into(),
            Download {
                peer: "friend".into(),
                filename: filename.clone(),
                size: 4,
            },
            name,
        )?;
        let saved = list(folder, &server, "reader")?;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].source.filename.as_bytes(), filename.as_bytes());
        fs::rename(folder.join(DIRECTORY), folder.join(LEGACY_DIRECTORY))?;
        assert_eq!(list(folder, &server, "reader")?.len(), 1);
        assert!(find(folder, &server, "reader", name).is_some());
        assert!(find(folder, &("other.example".into(), 2271), "reader", name).is_none());
        assert!(find(folder, &server, "another-reader", name).is_none());
        assert!(find(folder, &server, "reader", "../paper (1).pdf").is_none());
        fs::write(folder.join(name), b"different bytes")?;
        assert!(list(folder, &server, "reader")?.is_empty());
        fs::remove_file(folder.join(name))?;
        assert!(find(folder, &server, "reader", name).is_none());
        Ok(())
    }
}
