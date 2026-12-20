use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use soulseek_client::soulseek_proto::{
    SearchQuery,
    peer::{Directory, File},
};
use walkdir::WalkDir;

pub const FORMATS: &[&str] = &["pdf", "djvu", "djv", "epub", "mobi", "txt", "md", "tex"];

/// Resolves cached share paths issued before the project was renamed.
pub fn current_share_path(path: &str) -> Cow<'_, str> {
    if let Some(suffix) = path.strip_prefix("@@Ninive-") {
        Cow::Owned(format!("@@Nineveh-{suffix}"))
    } else {
        Cow::Borrowed(path)
    }
}

/// Returns the leaf of a Soulseek path regardless of the peer's separator.
pub fn leaf(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or_default()
}

/// Accepts the same document extensions for sharing, search, and downloads.
pub fn document_format(path: &str) -> Option<&'static str> {
    let (stem, extension) = leaf(path).rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    FORMATS
        .iter()
        .copied()
        .find(|format| extension.eq_ignore_ascii_case(format))
}

#[derive(Clone, Serialize)]
pub struct SharedFile {
    pub name: String,
    pub remote: String,
    pub size: u64,
    #[serde(skip)]
    pub path: PathBuf,
}

#[derive(Default)]
pub struct Library {
    pub files: BTreeMap<String, SharedFile>,
    pub directories: Vec<Directory>,
}

impl Library {
    pub fn shared_file(&self, remote: &str) -> Option<&SharedFile> {
        self.files.get(current_share_path(remote).as_ref())
    }

    /// Builds a fresh catalogue from explicit roots without following links or sharing hidden files.
    pub fn scan(roots: &[PathBuf]) -> Result<Self> {
        let mut files = BTreeMap::new();
        let mut directories = BTreeMap::<String, Vec<File>>::new();
        for (index, root) in roots.iter().enumerate() {
            let root = root
                .canonicalize()
                .with_context(|| format!("Open share folder {}", root.display()))?;
            ensure!(root.is_dir(), "{} is not a folder", root.display());
            let alias = format!("@@Nineveh-{}", index + 1);
            let walk = WalkDir::new(&root)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|entry| {
                    entry.depth() == 0
                        || entry.file_name().to_str().is_some_and(|name| {
                            !name.starts_with('.')
                                && !name.contains(['\\', ':'])
                                && !name.chars().any(char::is_control)
                        })
                });
            for entry in walk {
                let entry = entry?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy();
                if document_format(&name).is_none() {
                    continue;
                }
                let relative = entry.path().strip_prefix(&root)?.to_string_lossy();
                let remote = format!("{alias}\\{}", relative.replace('/', "\\"));
                let folder = remote.rsplit_once('\\').expect("virtual root").0.to_owned();
                let file = SharedFile {
                    name: name.into_owned(),
                    size: entry.metadata()?.len(),
                    remote: remote.clone(),
                    path: entry.into_path(),
                };
                directories
                    .entry(folder)
                    .or_default()
                    .push(file.wire_file(false));
                files.insert(remote, file);
            }
        }
        let directories = directories
            .into_iter()
            .map(|(name, files)| Directory {
                name: name.into(),
                files,
            })
            .collect();
        Ok(Self { files, directories })
    }

    /// Selects document paths that match a Soulseek search, including exclusions.
    pub fn search(&self, query: &str) -> Vec<File> {
        let query = SearchQuery::parse(&query.to_lowercase());
        if query.terms.is_empty() {
            return Vec::new();
        }
        self.files
            .values()
            .filter(|file| {
                let path = file.remote.to_lowercase();
                query.terms.iter().all(|term| path.contains(term))
                    && !query.exclusions.iter().any(|term| path.contains(term))
            })
            .take(100)
            .map(|file| file.wire_file(true))
            .collect()
    }
}

impl SharedFile {
    /// Browse entries use basenames, while search entries carry the full virtual path.
    fn wire_file(&self, full_path: bool) -> File {
        File {
            code: 1,
            filename: if full_path {
                self.remote.as_str()
            } else {
                self.name.as_str()
            }
            .into(),
            size: self.size,
            extension: String::new(),
            attributes: Vec::new(),
        }
    }
}

/// Uses only a safe leaf for local storage while retaining the original remote path for the protocol.
pub fn download_name(remote: &str) -> Option<&str> {
    let name = leaf(remote);
    document_format(name)?;
    (name.len() <= 240
        && !name.starts_with('.')
        && !name.contains(':')
        && !name.chars().any(char::is_control))
    .then_some(name)
}

/// Checks that the recorded path still resolves to a regular file without symbolic links.
pub async fn verify_local_file(path: &Path) -> std::io::Result<()> {
    if tokio::fs::canonicalize(path).await? != path || !tokio::fs::metadata(path).await?.is_file() {
        return Err(std::io::Error::other(
            "The document path no longer resolves to the recorded file.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_formats_and_uses_only_the_remote_leaf() {
        assert_eq!(
            download_name("..\\notes/Research.DjV"),
            Some("Research.DjV")
        );
        assert_eq!(download_name("book.pdf.exe"), None);
        assert_eq!(download_name(".hidden.txt"), None);
        assert_eq!(download_name("draft.pdf\0"), None);
    }

    #[test]
    fn catalogue_exposes_only_documents_and_virtual_paths() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(root.join("Optics.PDF"), b"pdf")?;
        std::fs::write(root.join("Optics.mp3"), b"audio")?;
        std::fs::write(root.join(".hidden.txt"), b"hidden")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("Optics.PDF"), root.join("link.pdf"))?;
        let library = Library::scan(&[root.to_owned()])?;
        assert_eq!(library.files.len(), 1);
        assert_eq!(
            library
                .shared_file("@@Ninive-1\\Optics.PDF")
                .map(|file| file.path.as_path()),
            Some(root.join("Optics.PDF").as_path())
        );
        assert_eq!(
            library.search("OPTICS pdf")[0].filename.as_str(),
            "@@Nineveh-1\\Optics.PDF"
        );
        assert!(library.search("optics -pdf").is_empty());
        assert_eq!(
            library.directories[0].files[0].filename.as_str(),
            "Optics.PDF"
        );
        Ok(())
    }
}
