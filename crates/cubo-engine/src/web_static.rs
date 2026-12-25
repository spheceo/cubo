//! Serves the Vite `dist` that release builds embed next to Core. Debug
//! builds still proxy the local Vite server; this module is the release path
//! and the fallback when that proxy is unset.

use std::hash::{DefaultHasher, Hash, Hasher};

use axum::http::header::{CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH, VARY};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use include_dir::{include_dir, Dir};

use crate::catalog_cache::{accepts_gzip, decompress};

static WEB: Dir<'_> = include_dir!("$OUT_DIR/cubo-web");

/// An embedded file; `build.rs` stores text gzipped.
struct Embedded {
    bytes: &'static [u8],
    gzip: bool,
}

fn embedded(path: &str) -> Option<Embedded> {
    if let Some(file) = WEB.get_file(format!("{path}.gz")) {
        return Some(Embedded {
            bytes: file.contents(),
            gzip: true,
        });
    }
    WEB.get_file(path).map(|file| Embedded {
        bytes: file.contents(),
        gzip: false,
    })
}

pub fn serve(path: &str, request: &HeaderMap) -> Response {
    let relative = requested_file(path);
    if let Some(file) = embedded(&relative) {
        return file_response(&relative, file, request);
    }
    if looks_like_asset(&relative) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match embedded("index.html") {
        Some(index) => file_response("index.html", index, request),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn requested_file(path: &str) -> String {
    let trimmed = path.split('?').next().unwrap_or(path).trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains("..") {
        return "index.html".into();
    }
    trimmed.to_owned()
}

fn looks_like_asset(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| !ext.is_empty())
}

fn cache_policy(path: &str) -> &'static str {
    // Vite fingerprints generated assets. Public files keep stable names
    // and must revalidate after an upgrade (icons, manifests, etc.).
    if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

fn file_response(path: &str, file: Embedded, request: &HeaderMap) -> Response {
    let gzip = file.gzip && accepts_gzip(request);
    let mut hasher = DefaultHasher::new();
    file.bytes.hash(&mut hasher);
    // Weak: the same file may go out gzipped or not.
    let etag = format!("W/\"{:016x}\"", hasher.finish());
    let unchanged = request
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|known| known.split(',').any(|known| known.trim() == etag));
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else if gzip || !file.gzip {
        file.bytes.into_response()
    } else {
        match decompress(file.bytes) {
            Some(bytes) => bytes.into_response(),
            None => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    };
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(mime_for(path)));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_policy(path)));
    headers.insert(VARY, HeaderValue::from_static("accept-encoding"));
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        headers.insert(ETAG, etag);
    }
    if gzip && !unchanged {
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

fn mime_for(path: &str) -> &'static str {
    match std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "json" | "webmanifest" => "application/json",
        "map" => "application/json",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::ACCEPT_ENCODING;

    #[test]
    fn only_versioned_assets_are_immutable() {
        assert!(super::cache_policy("assets/app-123.js").contains("immutable"));
        for path in ["index.html", "manifest.webmanifest", "favicon.ico"] {
            assert_eq!(super::cache_policy(path), "no-cache");
        }
    }

    #[tokio::test]
    async fn text_goes_out_gzipped_and_unchanged_files_are_not_sent_again() {
        let browser = HeaderMap::from_iter([(ACCEPT_ENCODING, HeaderValue::from_static("gzip, br"))]);
        let page = |request: HeaderMap| async move {
            let (parts, body) = super::serve("/library", &request).into_parts();
            (parts, axum::body::to_bytes(body, usize::MAX).await.unwrap())
        };
        let (zipped, body) = page(browser.clone()).await;
        assert_eq!(zipped.headers[CONTENT_ENCODING], "gzip");
        assert_eq!(zipped.headers[CONTENT_TYPE], "text/html; charset=utf-8");
        let (plain, text) = page(HeaderMap::new()).await;
        assert!(!plain.headers.contains_key(CONTENT_ENCODING));
        assert_eq!(decompress(&body).unwrap(), text);
        assert!(text.to_ascii_lowercase().starts_with(b"<!doctype html>"));

        let mut again = browser;
        again.insert(IF_NONE_MATCH, zipped.headers[ETAG].clone());
        let (unchanged, body) = page(again).await;
        assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
    }

    #[test]
    fn root_and_dot_dot_become_index() {
        assert_eq!(requested_file("/"), "index.html");
        assert_eq!(requested_file("/../secret"), "index.html");
        assert_eq!(requested_file("/assets/app.js"), "assets/app.js");
    }
}
