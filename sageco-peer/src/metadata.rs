//! Best-effort local metadata extraction with a filename fallback.

use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
};

use quick_xml::{Reader, events::Event};
use sageco_indexer::wire::Metadata;

pub fn extract(path: &Path, format: &str) -> Option<Metadata> {
    match format {
        "epub" => epub(path).or_else(|| calibre(path)),
        "djvu" | "mobi" => calibre(path),
        _ => None,
    }
}

/// Read the EPUB container and only its package metadata. No entries are extracted to disk.
fn epub(path: &Path) -> Option<Metadata> {
    let path = path.to_str()?;
    let container = tool("unzip", &["-p", path, "META-INF/container.xml"])?;
    let mut reader = Reader::from_str(&container);
    let package = loop {
        match reader.read_event().ok()? {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"rootfile" => {
                if let Some(attribute) = e
                    .attributes()
                    .flatten()
                    .find(|attr| attr.key.as_ref() == b"full-path")
                {
                    break attribute
                        .decoded_and_normalized_value(
                            quick_xml::XmlVersion::Implicit1_0,
                            reader.decoder(),
                        )
                        .ok()?
                        .into_owned();
                }
            }
            Event::DocType(_) | Event::Eof => return None,
            _ => {}
        }
    };
    // Info-ZIP accepts wildcard member patterns. Use only a literal relative package name.
    if package.is_empty()
        || package.starts_with(['/', '-'])
        || package.contains(['*', '?', '[', ']', '\\'])
        || package
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    let xml = tool("unzip", &["-p", path, &package])?;
    parse_package(&xml)
}

fn parse_package(xml: &str) -> Option<Metadata> {
    let mut reader = Reader::from_str(xml);
    let mut meta = Metadata::default();
    let mut inside = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == b"metadata" => inside = true,
            Event::End(e) if e.local_name().as_ref() == b"metadata" => break,
            Event::Start(e)
                if inside
                    && matches!(
                        e.local_name().as_ref(),
                        b"title" | b"creator" | b"language" | b"date" | b"rights" | b"identifier"
                    ) =>
            {
                let text = reader.read_text(e.name()).ok()?;
                let text = text.decode().ok()?;
                let value = quick_xml::escape::unescape(&text).ok()?;
                let value = value.trim();
                match e.local_name().as_ref() {
                    b"title" if meta.title.is_empty() => {
                        meta.title = clean(value, 512).unwrap_or_default()
                    }
                    b"creator" if meta.authors.len() < 32 => meta.authors.extend(clean(value, 256)),
                    b"language" => meta.language = clean(value, 512),
                    b"rights" => meta.rights = clean(value, 512),
                    b"date" => meta.year = year(value),
                    b"identifier" => identifier(&mut meta, value),
                    _ => {}
                }
            }
            Event::DocType(_) | Event::Eof => break,
            _ => {}
        }
    }
    Some(meta)
}

fn calibre(path: &Path) -> Option<Metadata> {
    let text = tool("ebook-meta", &[path.to_str()?])?;
    let mut meta = Metadata::default();
    for line in text.lines() {
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match field.trim() {
            "Title" => meta.title = clean(value, 512).unwrap_or_default(),
            "Author(s)" => {
                meta.authors = value
                    .split('&')
                    .filter_map(|value| clean(value, 256))
                    .take(32)
                    .collect()
            }
            "Published" => meta.year = year(value),
            "Languages" => meta.language = clean(value, 512),
            "Identifiers" => value
                .split(',')
                .for_each(|value| identifier(&mut meta, value.trim())),
            _ => {}
        }
    }
    Some(meta)
}

fn year(value: &str) -> Option<u16> {
    value.get(..4)?.parse().ok()
}

fn identifier(meta: &mut Metadata, value: &str) {
    let value = value.strip_prefix("urn:").unwrap_or(value);
    if let Some((scheme, value)) = value.split_once(':') {
        match scheme.to_ascii_lowercase().as_str() {
            "isbn" => meta.isbn = clean(value, 512),
            "doi" => meta.doi = clean(value, 512),
            "arxiv" => meta.arxiv = clean(value, 512),
            _ => {}
        }
    } else if value.starts_with("10.") {
        meta.doi = clean(value, 512);
    }
}

fn clean(value: &str, max: usize) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && value.len() <= max
        && !value.chars().any(|c| c.is_control() && !c.is_whitespace()))
    .then(|| value.to_owned())
}

/// Optional readers get a deadline and an output cap. Metadata failure leaves the file eligible for manual editing.
fn tool(name: &str, args: &[&str]) -> Option<String> {
    const LIMIT: u64 = 256 * 1024;
    let mut child = Command::new("timeout")
        .args(["--kill-after=1s", "4s", name])
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut bytes = Vec::new();
    let output = child.stdout.take()?.take(LIMIT + 1).read_to_end(&mut bytes);
    if output.is_err() || bytes.len() as u64 > LIMIT {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    if status.success() && output.is_ok() && bytes.len() as u64 <= LIMIT {
        String::from_utf8(bytes).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extracts_epub_fields_without_reading_manifest_or_body() {
        let pkg = r#"<package><metadata><dc:title>A &amp; B</dc:title>
          <dc:creator>Author</dc:creator><dc:language>en</dc:language><dc:date>2025-01-01</dc:date>
          <dc:identifier>urn:isbn:1234</dc:identifier></metadata><manifest/></package>"#;
        let meta = parse_package(pkg).unwrap();
        assert_eq!(meta.title, "A & B");
        assert_eq!(meta.authors, ["Author"]);
        assert_eq!(meta.year, Some(2025));
        assert_eq!(meta.isbn.as_deref(), Some("1234"));
    }
}
