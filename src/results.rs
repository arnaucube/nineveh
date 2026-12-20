use std::{
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{library::FORMATS, network::Hit};

const PAGE_SIZE: usize = 25;

#[derive(Default, Deserialize)]
pub struct Options {
    #[serde(default)]
    pub format: String,
    pub page: Option<usize>,
}

#[derive(Serialize)]
pub struct Page {
    pub id: String,
    pub hits: Vec<Hit>,
    pub total: usize,
    pub matching: usize,
    pub page: usize,
    pub pages: usize,
}

#[derive(Deserialize, Serialize)]
struct Row {
    offset: u64,
    format: String,
}

pub struct Results {
    searches: PathBuf,
    legacy_searches: PathBuf,
}

impl Results {
    /// Locates the on-disk search and browse history.
    pub fn new(working: &Path) -> Self {
        Self {
            searches: working.join(".nineveh-searches"),
            legacy_searches: working.join(".ninive-searches"),
        }
    }

    /// Writes each result once alongside a compact index of formats and byte offsets.
    pub fn save(&self, hits: impl Iterator<Item = Hit>, options: Options) -> Result<Page> {
        fs::create_dir_all(&self.searches).context("Create the search results folder")?;
        let snapshot = tempfile::Builder::new()
            .prefix("search-")
            .rand_bytes(24)
            .tempdir_in(&self.searches)?;
        let name = snapshot
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .context("Missing snapshot ID")?
            .to_owned();
        let mut output = BufWriter::new(File::create(snapshot.path().join("files.jsonl"))?);
        let mut offset = 0;
        let mut index = Vec::new();
        for hit in hits {
            let bytes = serde_json::to_vec(&hit)?;
            output.write_all(&bytes)?;
            output.write_all(b"\n")?;
            index.push(Row {
                offset,
                format: hit.format,
            });
            offset += bytes.len() as u64 + 1;
        }
        output.flush()?;
        let path = snapshot.path().join("index.json");
        serde_json::to_writer(File::create(path)?, &index)?;
        let page = self.page(&name, options)?;
        let _ = snapshot.keep();
        Ok(page)
    }

    /// Filters across the whole snapshot and deserializes only the selected page of files.
    pub fn page(&self, id: &str, options: Options) -> Result<Page> {
        let (prefix, token) = id.split_once('-').context("Invalid result ID")?;
        ensure!(
            token.len() == 24 && token.bytes().all(|byte| byte.is_ascii_alphanumeric()),
            "Invalid result ID"
        );
        ensure!(prefix == "search", "Invalid result ID");
        let mut directory = self.searches.join(id);
        if !directory.try_exists()? {
            directory = self.legacy_searches.join(id);
        }
        let format = options.format.to_ascii_lowercase();
        ensure!(
            format.is_empty() || FORMATS.contains(&format.as_str()),
            "Unknown document format"
        );
        let index = File::open(directory.join("index.json"))
            .context("These results are no longer available")?;
        let index: Vec<Row> = serde_json::from_reader(BufReader::new(index))?;
        let total = index.len();
        let matching: Vec<_> = index
            .into_iter()
            .filter(|row| {
                format.is_empty()
                    || row.format == format
                    || (format == "djvu" && row.format == "djv")
            })
            .collect();
        let pages = matching.len().div_ceil(PAGE_SIZE).max(1);
        let page = options.page.unwrap_or(1).clamp(1, pages);
        let mut input = BufReader::new(File::open(directory.join("files.jsonl"))?);
        let mut hits = Vec::with_capacity(PAGE_SIZE);
        let mut line = Vec::new();
        for row in matching.iter().skip((page - 1) * PAGE_SIZE).take(PAGE_SIZE) {
            input.seek(SeekFrom::Start(row.offset))?;
            line.clear();
            input.read_until(b'\n', &mut line)?;
            hits.push(serde_json::from_slice(&line)?);
        }
        Ok(Page {
            id: id.to_owned(),
            hits,
            total,
            matching: matching.len(),
            page,
            pages,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_and_filters_a_saved_search_after_restart() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let archive = Results::new(folder.path());
        let hits = (0..60).map(|id| {
            let extension = if id % 2 == 0 { "txt" } else { "djv" };
            let name = format!("Document {id:02}.{extension}");
            Hit {
                peer: "friend".to_owned(),
                path: name.clone(),
                filename: name.clone().into(),
                name,
                format: extension.into(),
                size: id,
            }
        });
        let first = archive.save(hits, Options::default())?;
        assert_eq!((first.total, first.hits.len(), first.pages), (60, 25, 3));
        assert_eq!(first.hits[0].name, "Document 00.txt");
        fs::rename(&archive.searches, &archive.legacy_searches)?;
        drop(archive);
        let archive = Results::new(folder.path());
        let second = archive.page(
            &first.id,
            Options {
                format: "DjVu".to_owned(),
                page: Some(2),
            },
        )?;
        assert_eq!(
            (second.matching, second.hits.len(), second.pages),
            (30, 5, 2)
        );
        assert_eq!(second.hits[0].name, "Document 51.djv");
        assert!(
            archive
                .page("search-../../outside", Options::default())
                .is_err()
        );
        Ok(())
    }
}
