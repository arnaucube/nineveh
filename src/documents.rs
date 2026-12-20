use axum::{
    extract::{Query, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use tower_http::services::ServeFile;

use crate::{
    SharedApp,
    library::{document_format, verify_local_file},
};

#[derive(Deserialize)]
pub struct Document {
    share: Option<String>,
    transfer: Option<u64>,
    saved: Option<String>,
    #[serde(default)]
    attachment: bool,
}

/// Resolves only files listed by Nineveh and streams native previews with byte-range support.
pub async fn open(
    State(app): State<SharedApp>,
    Query(document): Query<Document>,
    request: Request,
) -> Response {
    if request
        .headers()
        .get("sec-fetch-site")
        .is_some_and(|site| site != "none" && site != "same-origin")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (path, selector) = match (&document.share, document.transfer, document.saved) {
        (Some(share), None, None) => (
            app.network.shared_path(share),
            format!("share={}", utf8_percent_encode(share, NON_ALPHANUMERIC)),
        ),
        (None, Some(id), None) => (app.network.transfer_path(id), format!("transfer={id}")),
        (None, None, Some(saved)) => {
            let selector = format!("saved={}", utf8_percent_encode(&saved, NON_ALPHANUMERIC));
            (app.network.saved_path(saved).await, selector)
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let Some(path) = path else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if verify_local_file(&path).await.is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (media_type, preview) = match document_format(name) {
        Some("pdf") => ("application/pdf", true),
        Some("txt" | "md" | "tex") => ("text/plain; charset=utf-8", true),
        Some("epub") => ("application/epub+zip", false),
        Some("djvu" | "djv") => ("image/vnd.djvu", false),
        Some("mobi") => ("application/x-mobipocket-ebook", false),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    if !preview && !document.attachment {
        return reader_fallback(name, &selector);
    }

    let disposition = if document.attachment {
        "attachment"
    } else {
        "inline"
    };
    let filename = utf8_percent_encode(name, NON_ALPHANUMERIC);
    let disposition = HeaderValue::from_str(&format!("{disposition}; filename*=UTF-8''{filename}"))
        .expect("percent-encoded filename is an ASCII header value");
    match ServeFile::new(path).try_call(request).await {
        Ok(response) if response.status().is_success() => {
            let mut response = response.into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
            response
                .headers_mut()
                .insert(header::CONTENT_DISPOSITION, disposition);
            response.headers_mut().insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            response
        }
        Ok(response) => response.into_response(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Keeps the new tab useful for formats that need a separate reader.
fn reader_fallback(name: &str, selector: &str) -> Response {
    let name = name
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let mut response = Html(format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{name} · Nineveh</title>\
         <style>body{{margin:3rem auto;padding:0 1.25rem;max-width:38rem;font:16px/1.5 system-ui,sans-serif}}\
         h1{{font-size:1.55rem;overflow-wrap:anywhere}}a{{color:#214766}}</style>\
         <main><h1>{name}</h1><p>Open this format in a document reader.</p>\
         <p><a href=\"/documents?{selector}&amp;attachment=true\">Download file</a></p></main></html>"
    )).into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        ),
    );
    response
}
