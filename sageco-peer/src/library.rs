//! Scan opted-in folders and publish immutable, content-addressed snapshots.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use sageco_indexer::wire::{self, Metadata};
use walkdir::WalkDir;

use crate::{
    App,
    state::{Settings, Share, normalize_format},
};

/// Read regular files incrementally so large archives stay out of memory.
pub fn digest(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path)?;
    ensure!(file.metadata()?.is_file(), "not a regular file");
    let mut hash = blake3::Hasher::new();
    let size = std::io::copy(&mut file, &mut hash)?;
    Ok((hash.finalize().to_hex().to_string(), size))
}

/// Discover supported files without traversing symlinks or the private node directory.
pub fn scan(app: &App) -> Result<usize> {
    let settings = app.store.read(|data| data.settings.clone());
    let mut scanned = BTreeMap::new();
    for folder in &settings.share_dirs {
        let root = folder
            .canonicalize()
            .with_context(|| format!("open share folder {}", folder.display()))?;
        ensure!(
            root.is_dir() && !root.starts_with(&app.home),
            "invalid or private share folder"
        );
        for entry in WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| !e.path().starts_with(&app.home))
        {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.into_path();
            let Some(format) = path
                .extension()
                .and_then(|e| e.to_str())
                .map(normalize_format)
            else {
                continue;
            };
            if !settings.allows(&format) {
                continue;
            }
            let (file_id, size) = digest(&path)?;
            if size == 0 {
                continue;
            }
            scanned.entry(file_id.clone()).or_insert_with(|| Share {
                file_id,
                size,
                format: format.clone(),
                metadata: metadata(&path, &format),
                path,
                published: false,
                revision: 0,
                accepted: BTreeMap::new(),
                announcement: None,
                used_indexes: Vec::new(),
            });
        }
    }
    let count = scanned.len();
    app.store.update(|data| {
        data.shares
            .retain(|id, old| old.revision > 0 || scanned.contains_key(id));
        for (id, new) in scanned {
            if let Some(old) = data.shares.get_mut(&id) {
                old.path = new.path;
            } else {
                data.shares.insert(id, new);
            }
        }
        Ok(())
    })?;
    Ok(count)
}

/// Extract common uncompressed PDF document-info fields from a bounded sample.
/// Unavailable fields are editable in the browser.
fn metadata(path: &Path, format: &str) -> Metadata {
    let title: String = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    let mut meta = crate::metadata::extract(path, format).unwrap_or_default();
    if meta.title.is_empty() {
        meta.title = if title.trim().is_empty() {
            "Untitled".into()
        } else {
            title
        };
    }
    if format == "pdf"
        && let Ok(mut file) = File::open(path)
    {
        use std::io::{Seek, SeekFrom};
        let size = file.metadata().map_or(0, |m| m.len());
        let mut bytes = Vec::new();
        if file
            .seek(SeekFrom::Start(size.saturating_sub(256 * 1024)))
            .is_ok()
            && file.take(256 * 1024).read_to_end(&mut bytes).is_ok()
        {
            let text = String::from_utf8_lossy(&bytes);
            if let Some(title) = literal(&text, "/Title") {
                meta.title = title;
            }
            if let Some(author) = literal(&text, "/Author") {
                meta.authors.push(author);
            }
            meta.year = literal(&text, "/CreationDate")
                .and_then(|d| d.strip_prefix("D:")?.get(..4)?.parse().ok());
        }
    }
    meta
}

fn literal(text: &str, key: &str) -> Option<String> {
    let value = text
        .rsplit_once(key)?
        .1
        .trim_start()
        .strip_prefix('(')?
        .split_once(')')?
        .0;
    let value = value.trim();
    (!value.is_empty()
        && value.len() <= 240
        && !value.contains(['\\', '('])
        && !value.chars().any(|c| c.is_control() || c == '\u{fffd}'))
    .then(|| value.to_owned())
}

fn selected_path(path: &Path, settings: &Settings, home: &Path) -> Result<std::path::PathBuf> {
    let canonical = path.canonicalize()?;
    ensure!(
        !canonical.starts_with(home)
            && settings.share_dirs.iter().any(|root| {
                root.canonicalize()
                    .is_ok_and(|root| canonical.starts_with(root))
            }),
        "file is outside the configured share folders"
    );
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "share must be a regular file"
    );
    Ok(canonical)
}

/// Copy the exact scanned bytes into the private transfer store before enabling serving.
pub fn publish(app: &App, id: &str) -> Result<()> {
    ensure!(wire::valid_id(id), "invalid file ID");
    let _operation = app.library_lock.lock().expect("library lock");
    let (share, settings) = app
        .store
        .read(|data| (data.shares.get(id).cloned(), data.settings.clone()));
    let share = share.context("scan the file before sharing it")?;
    ensure!(settings.allows(&share.format), "file format is disabled");
    let source = selected_path(&share.path, &settings, &app.home)?;
    let blob = app.blob(id);
    let temporary = blob.with_extension(format!("tmp-{}", wire::nonce()?));
    let result = (|| {
        let mut source = File::open(source)?;
        ensure!(source.metadata()?.is_file(), "not a regular file");
        let mut target = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let mut hash = blake3::Hasher::new();
        let mut buffer = vec![0; 128 * 1024];
        let mut size = 0u64;
        loop {
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            size += count as u64;
            ensure!(size <= share.size, "file changed after scan");
            hash.update(&buffer[..count]);
            target.write_all(&buffer[..count])?;
        }
        ensure!(
            size == share.size && hash.finalize().to_hex().as_str() == id,
            "file changed after scan"
        );
        target.sync_all()?;
        fs::rename(&temporary, &blob)?;
        app.store.update(|data| {
            ensure!(
                data.settings.allows(&share.format),
                "file format is disabled"
            );
            let share = data.shares.get_mut(id).context("share disappeared")?;
            share.published = true;
            invalidate(share);
            Ok(())
        })
    })();
    let _ = fs::remove_file(temporary);
    result?;
    app.announce.notify_one();
    Ok(())
}

pub fn invalidate(share: &mut Share) {
    share.revision += 1;
    share.announcement = None;
    share.accepted.clear();
}

pub fn withdraw(app: &App, id: &str) -> Result<()> {
    let _operation = app.library_lock.lock().expect("library lock");
    app.store.update(|data| {
        let share = data.shares.get_mut(id).context("unknown share")?;
        if share.published {
            share.published = false;
            invalidate(share);
        }
        Ok(())
    })?;
    if wire::valid_id(id) {
        match fs::remove_file(app.blob(id)) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    app.announce.notify_one();
    Ok(())
}

pub fn served_size(app: &App, id: &str) -> Option<u64> {
    if !wire::valid_id(id) {
        return None;
    }
    app.store.read(|data| {
        data.shares
            .get(id)
            .filter(|share| share.published && data.settings.allows(&share.format))
            .map(|share| share.size)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_pdf_info_does_not_treat_nested_data_as_metadata() {
        assert_eq!(
            literal("<< /Title (A Document) >>", "/Title").as_deref(),
            Some("A Document")
        );
        assert_eq!(literal("<< /Title (A (document)) >>", "/Title"), None);
    }
}
