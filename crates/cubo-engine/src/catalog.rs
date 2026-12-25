//! Allowlisted catalog and subtitle proxies. TMDB goes through Cubo's
//! Cloudflare Worker (the key never lives in this binary). Torrentio and
//! OpenSubtitles have no secret and are called directly. JSON answers are
//! kept on disk (`catalog_cache`).

use std::sync::Arc;
use std::time::Duration;

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use reqwest::Client;

use crate::catalog_cache::{CatalogCache, Lookup, Policy};

/// Default catalog Worker. Override with `CUBO_CATALOG_URL`. Bring-your-own
/// TMDB key with `TMDB_API_KEY` (skips the Worker).
pub const DEFAULT_CATALOG_URL: &str = "https://cubo-catalog.sphe-g-personal.workers.dev";

const TMDB_BASE: &str = "https://api.themoviedb.org/3";
const TORRENTIO_BASE: &str = "https://torrentio.strem.fun";
const SUBTITLES_BASE: &str = "https://opensubtitles-v3.strem.io";

const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

pub async fn proxy(client: &Client, cache: &Arc<CatalogCache>, request: axum::extract::Request) -> Response {
    let headers = request.headers();
    let uri = request.uri();
    let path = uri.path();
    let query = uri.query().unwrap_or("");

    if let Some(rest) = path.strip_prefix("/api/tmdb") {
        let rest = rest.trim_start_matches('/');
        if stays_warm(rest) {
            cache.remember(&format!("{rest}?{query}"), &tmdb_key(rest, query));
        }
        return tmdb(client, cache, headers, rest.trim_start_matches('/'), query).await;
    }
    if let Some(rest) = path.strip_prefix("/api/torrentio") {
        return torrentio(client, cache, headers, rest.trim_start_matches('/'), query).await;
    }
    if let Some(rest) = path.strip_prefix("/api/subtitles") {
        return subtitles(client, cache, headers, rest.trim_start_matches('/'), query).await;
    }
    if path == "/api/subtitle-file" {
        return subtitle_file(client, query).await;
    }
    (StatusCode::NOT_FOUND, "Unknown API route").into_response()
}

/// Asks again, a few times a day, for what viewers looked at lately.
pub async fn keep_warm(client: Client, cache: Arc<CatalogCache>) {
    let nobody = HeaderMap::new();
    tokio::time::sleep(Duration::from_secs(15)).await;
    loop {
        for question in cache.due() {
            let (path, query) = question.split_once('?').unwrap_or((&question, ""));
            tmdb(&client, &cache, &nobody, path, query).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
}

/// What Home and title pages open with.
fn stays_warm(path: &str) -> bool {
    tmdb_allowed(path) && (path.starts_with("trending/") || is_title(path))
}

fn is_title(path: &str) -> bool {
    path.split_once('/')
        .is_some_and(|(kind, id)| matches!(kind, "movie" | "tv") && is_digits(id))
}

/// Names the answer to a TMDB question. The API key must stay out of it.
fn tmdb_key(path: &str, query: &str) -> String {
    let own_key = std::env::var("TMDB_API_KEY").is_ok_and(|key| !key.trim().is_empty());
    let source = if own_key { TMDB_BASE.to_owned() } else { catalog_base() };
    format!("{source}/{path}?{query}")
}

pub fn catalog_base() -> String {
    std::env::var("CUBO_CATALOG_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CATALOG_URL.to_string())
        .trim_end_matches('/')
        .to_string()
}

async fn tmdb(
    client: &Client,
    cache: &Arc<CatalogCache>,
    request: &HeaderMap,
    path: &str,
    query: &str,
) -> Response {
    if !tmdb_allowed(path) {
        return json_error(StatusCode::NOT_FOUND, "Unknown catalog endpoint");
    }
    let lookup = |url: String| Lookup {
        key: tmdb_key(path, query),
        url,
        timeout: Duration::from_secs(10),
        policy: tmdb_policy(path),
        request,
    };
    if let Ok(key) = std::env::var("TMDB_API_KEY") {
        if !key.trim().is_empty() {
            let mut params = query_params(query);
            params.insert("api_key".into(), key);
            let encoded = params
                .iter()
                .map(|(name, value)| {
                    format!("{}={}", urlencoding::encode(name), urlencoding::encode(value))
                })
                .collect::<Vec<_>>()
                .join("&");
            let url = format!("{TMDB_BASE}/{path}?{encoded}");
            return cache.json(client, lookup(url)).await;
        }
    }
    let base = catalog_base();
    let url = if query.is_empty() {
        format!("{base}/{path}")
    } else {
        format!("{base}/{path}?{query}")
    };
    cache.json(client, lookup(url)).await
}

async fn torrentio(
    client: &Client,
    cache: &Arc<CatalogCache>,
    request: &HeaderMap,
    path: &str,
    query: &str,
) -> Response {
    if !torrentio_allowed(path) {
        return json_error(StatusCode::NOT_FOUND, "Unknown stream endpoint");
    }
    let url = if query.is_empty() {
        format!("{TORRENTIO_BASE}/{path}")
    } else {
        format!("{TORRENTIO_BASE}/{path}?{query}")
    };
    let lookup = Lookup {
        key: url.clone(),
        url,
        timeout: Duration::from_secs(20),
        policy: Policy {
            fresh: Duration::from_secs(300),
            stale: 2 * HOUR,
            keep: true,
        },
        request,
    };
    cache.json(client, lookup).await
}

async fn subtitles(
    client: &Client,
    cache: &Arc<CatalogCache>,
    request: &HeaderMap,
    path: &str,
    query: &str,
) -> Response {
    if !subtitles_allowed(path) {
        return json_error(StatusCode::NOT_FOUND, "Unknown subtitle endpoint");
    }
    let url = build_opensubtitles_url(path, query);
    let lookup = Lookup {
        key: url.clone(),
        url,
        timeout: Duration::from_secs(20),
        policy: Policy {
            fresh: 6 * HOUR,
            stale: 7 * DAY,
            keep: true,
        },
        request,
    };
    cache.json(client, lookup).await
}

async fn subtitle_file(client: &Client, query: &str) -> Response {
    let params = query_params(query);
    let Some(value) = params.get("url") else {
        return (StatusCode::BAD_REQUEST, "Missing subtitle URL").into_response();
    };
    let Ok(source) = reqwest::Url::parse(value) else {
        return (StatusCode::BAD_REQUEST, "Invalid subtitle URL").into_response();
    };
    if source.scheme() != "https"
        || !source
            .host_str()
            .is_some_and(|host| host.ends_with(".strem.io"))
    {
        return (StatusCode::BAD_REQUEST, "Unsupported subtitle host").into_response();
    }
    match client.get(source).timeout(Duration::from_secs(20)).send().await {
        Ok(upstream) if upstream.status().is_success() => match upstream.bytes().await {
            Ok(body) => {
                let vtt = to_web_vtt(&decode_subtitle_bytes(&body));
                (
                    [
                        (
                            CONTENT_TYPE,
                            HeaderValue::from_static("text/vtt; charset=utf-8"),
                        ),
                        (
                            axum::http::header::CACHE_CONTROL,
                            HeaderValue::from_static("public, max-age=86400"),
                        ),
                    ],
                    vtt,
                )
                    .into_response()
            }
            Err(_) => (StatusCode::BAD_GATEWAY, "Subtitle unavailable").into_response(),
        },
        Ok(upstream) => (
            StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            "Subtitle unavailable",
        )
            .into_response(),
        Err(_) => (StatusCode::BAD_GATEWAY, "Subtitle unavailable").into_response(),
    }
}

/// What a movie is rarely changes. A show gets new episodes, and Continue
/// Watching goes by them. Search terms are not written down.
fn tmdb_policy(path: &str) -> Policy {
    let stale = match path.split('/').next() {
        Some("tv") if path.split('/').nth(1).is_some_and(is_digits) => DAY,
        Some("movie") if path.split('/').nth(1).is_some_and(is_digits) => 30 * DAY,
        _ => 3 * DAY,
    };
    Policy {
        fresh: HOUR,
        stale,
        keep: !path.starts_with("search/"),
    }
}

pub fn json_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        format!(r#"{{"error":"{message}"}}"#),
    )
        .into_response()
}

fn query_params(query: &str) -> std::collections::HashMap<String, String> {
    let mut url = reqwest::Url::parse("http://localhost/").expect("valid base URL");
    url.set_query(Some(query));
    url.query_pairs()
        .into_owned()
        .collect()
}

fn build_opensubtitles_url(path: &str, query: &str) -> String {
    let params = query_params(query);
    let mut hints = Vec::new();
    if let Some(hash) = params.get("videoHash").filter(|hash| {
        hash.len() == 16 && hash.chars().all(|ch| ch.is_ascii_hexdigit())
    }) {
        hints.push(format!("videoHash={}", hash.to_ascii_lowercase()));
    }
    if let Some(size) = params.get("videoSize").filter(|size| is_digits(size)) {
        hints.push(format!("videoSize={size}"));
    }
    if let Some(filename) = params.get("filename").filter(|filename| {
        !filename.is_empty()
            && filename.chars().count() <= 240
            && !filename.contains('/')
            && !filename.contains('\\')
            && !filename.contains("..")
            && !filename.chars().any(char::is_control)
    }) {
        hints.push(format!("filename={}", urlencoding::encode(filename)));
    }
    if !hints.is_empty() {
        if let Some(base) = path.strip_suffix(".json") {
            let mut parts = base.split('/');
            let simple_path = parts.next() == Some("subtitles")
                && parts.next().is_some_and(|part| !part.is_empty())
                && parts.next().is_some_and(|part| !part.is_empty())
                && parts.next().is_none();
            if simple_path {
                return format!("{SUBTITLES_BASE}/{base}/{}.json", hints.join("&"));
            }
        }
    }
    format!("{SUBTITLES_BASE}/{path}")
}

pub fn tmdb_allowed(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    match parts.as_slice() {
        ["trending", "movie" | "tv", "day" | "week"] => true,
        ["movie" | "tv", id] if is_digits(id) => true,
        ["movie" | "tv", id, "recommendations" | "similar"] if is_digits(id) => true,
        ["movie" | "tv", "now_playing" | "on_the_air" | "popular" | "top_rated"] => true,
        ["discover", "movie" | "tv"] => true,
        ["tv", id, "season", season] if is_digits(id) && is_digits(season) => true,
        ["search", "movie" | "tv" | "multi"] => true,
        ["watch", "providers", "movie" | "tv" | "regions"] => true,
        _ => false,
    }
}

fn torrentio_allowed(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("stream/") else {
        return false;
    };
    imdb_json_path(rest, false)
}

fn subtitles_allowed(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("subtitles/") else {
        return false;
    };
    imdb_json_path(rest, true)
}

fn imdb_json_path(path: &str, extra_segment: bool) -> bool {
    let Some(path) = path.strip_suffix(".json") else {
        return false;
    };
    let mut parts = path.split('/');
    let Some(kind) = parts.next() else {
        return false;
    };
    if kind != "movie" && kind != "series" {
        return false;
    }
    let Some(id) = parts.next() else {
        return false;
    };
    if !imdb_id(id) {
        return false;
    }
    if extra_segment {
        if let Some(extra) = parts.next() {
            if extra.is_empty()
                || !extra
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '=' | '.' | '-'))
            {
                return false;
            }
        }
    }
    parts.next().is_none()
}

fn imdb_id(value: &str) -> bool {
    let mut parts = value.split(':');
    let Some(tt) = parts.next() else {
        return false;
    };
    if !tt.starts_with("tt") || !is_digits(&tt[2..]) || tt.len() <= 2 {
        return false;
    }
    match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => true,
        (Some(season), Some(episode), None) => is_digits(season) && is_digits(episode),
        _ => false,
    }
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit())
}

/// OpenSubtitles and the Stremio CDN often label a UTF-8 SRT as Latin-1.
/// Trust the bytes: UTF-8 first, then Windows-1252. Never honor the
/// Content-Type charset — ASCII dialogue survives either way, but music
/// notes (`♪`) and other non-ASCII get turned into `Ã¢â„¢Âª` if we
/// decode UTF-8 as Latin-1 and then re-emit UTF-8.
fn decode_subtitle_bytes(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned(),
    };
    repair_utf8_mojibake(&text)
}

/// One or two CP1252→UTF-8 passes undo the usual double-encoded `♪`
/// (`Ã¢â„¢Âª` / `â™ª`). Stop if a character cannot map into CP1252 so
/// real UTF-8 (CJK, etc.) is left alone.
fn repair_utf8_mojibake(text: &str) -> String {
    let mut current = text.to_owned();
    for _ in 0..2 {
        if !looks_like_utf8_mojibake(&current) {
            break;
        }
        let (bytes, _, unmappable) = encoding_rs::WINDOWS_1252.encode(&current);
        if unmappable {
            break;
        }
        match std::str::from_utf8(&bytes) {
            Ok(fixed) if fixed != current => current = fixed.to_owned(),
            _ => break,
        }
    }
    current
}

fn looks_like_utf8_mojibake(text: &str) -> bool {
    text.contains('\u{00C3}') // Ã
        || text.contains('\u{00C2}') // Â
        || text.contains('\u{2122}') // ™  from `â™ª`
        || text.contains('\u{201E}') // „  from a Latin-1 read of UTF-8 ™
        || text.contains('\u{0084}')
}

fn to_web_vtt(source: &str) -> String {
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.trim_start().starts_with("WEBVTT") {
        return normalized;
    }
    let mut out = String::from("WEBVTT\n\n");
    out.push_str(&srt_commas_to_dots(&normalized));
    out
}

fn srt_commas_to_dots(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 12 <= bytes.len()
            && bytes[i].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2] == b':'
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
            && bytes[i + 5] == b':'
            && bytes[i + 6].is_ascii_digit()
            && bytes[i + 7].is_ascii_digit()
            && bytes[i + 8] == b','
            && bytes[i + 9].is_ascii_digit()
            && bytes[i + 10].is_ascii_digit()
            && bytes[i + 11].is_ascii_digit()
        {
            out.push_str(&source[i..i + 8]);
            out.push('.');
            out.push_str(&source[i + 9..i + 12]);
            i += 12;
            continue;
        }
        let ch = source[i..].chars().next().expect("i is on a UTF-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        build_opensubtitles_url, decode_subtitle_bytes, imdb_id, srt_commas_to_dots, tmdb_allowed,
        to_web_vtt, torrentio_allowed,
    };

    #[test]
    fn query_parameters_decode_form_spaces_and_literal_plus() {
        let params = super::query_params("query=The+Matrix&literal=a%2Bb&unicode=caf%C3%A9");
        assert_eq!(params["query"], "The Matrix");
        assert_eq!(params["literal"], "a+b");
        assert_eq!(params["unicode"], "café");
    }

    #[test]
    fn opensubtitles_hints_move_into_the_path_in_order() {
        let url = build_opensubtitles_url(
            "subtitles/series/tt0944947:1:2.json",
            "filename=My+Movie+%5BEN%5D.mkv&videoSize=123456789&videoHash=ABCDEF0123456789",
        );
        assert_eq!(
            url,
            "https://opensubtitles-v3.strem.io/subtitles/series/tt0944947:1:2/videoHash=abcdef0123456789&videoSize=123456789&filename=My%20Movie%20%5BEN%5D.mkv.json"
        );
    }

    #[test]
    fn opensubtitles_accepts_any_subset_of_valid_hints() {
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523.json", "videoHash=abcdef0123456789"),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/videoHash=abcdef0123456789.json"
        );
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523.json", "videoSize=42"),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/videoSize=42.json"
        );
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523.json", "filename=release.mkv"),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/filename=release.mkv.json"
        );
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523.json", "filename=caf%C3%A9+release.mkv"),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/filename=caf%C3%A9%20release.mkv.json"
        );
    }

    #[test]
    fn opensubtitles_invalid_hash_and_size_are_ignored() {
        for query in [
            "videoHash=abcdef012345678&videoSize=123",
            "videoHash=abcdef012345678x&videoSize=123",
            "videoHash=&videoSize=123",
        ] {
            assert_eq!(
                build_opensubtitles_url("subtitles/movie/tt0137523.json", query),
                "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/videoSize=123.json",
                "{query}"
            );
        }
        for query in ["videoSize=&videoHash=abcdef0123456789", "videoSize=12a3&videoHash=abcdef0123456789"] {
            assert_eq!(
                build_opensubtitles_url("subtitles/movie/tt0137523.json", query),
                "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/videoHash=abcdef0123456789.json",
                "{query}"
            );
        }
    }

    #[test]
    fn opensubtitles_unsafe_filenames_are_ignored() {
        for filename in [
            "a/b.mkv",
            "a%5Cb.mkv",
            "..%2Fsecret.mkv",
            "line%0Abreak.mkv",
        ] {
            let query = format!("videoSize=123&filename={filename}");
            assert_eq!(
                build_opensubtitles_url("subtitles/movie/tt0137523.json", &query),
                "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/videoSize=123.json",
                "{query}"
            );
        }
        let long = "a".repeat(241);
        let query = format!("videoSize=123&filename={long}");
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523.json", &query),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/videoSize=123.json"
        );
    }

    #[test]
    fn opensubtitles_does_not_rewrite_paths_that_already_have_hints() {
        let query = "videoHash=abcdef0123456789";
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523/videoSize=123.json", query),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523/videoSize=123.json"
        );
    }

    #[test]
    fn opensubtitles_without_valid_hints_drops_unknown_query_params() {
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523.json", "videoHash=nothex&lang=eng"),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523.json"
        );
        assert_eq!(
            build_opensubtitles_url("subtitles/movie/tt0137523.json", ""),
            "https://opensubtitles-v3.strem.io/subtitles/movie/tt0137523.json"
        );
    }

    #[test]
    fn answers_age_by_what_they_are_and_searches_are_not_kept() {
        for (path, days) in [
            ("trending/movie/week", 3),
            ("movie/popular", 3),
            ("tv/on_the_air", 3),
            ("discover/tv", 3),
            ("movie/550", 30),
            ("movie/550/similar", 30),
            ("tv/1396", 1),
            ("tv/1396/season/2", 1),
        ] {
            assert_eq!(super::tmdb_policy(path).stale, days * super::DAY, "{path}");
        }
        assert!(super::tmdb_policy("movie/550").keep);
        assert!(!super::tmdb_policy("search/multi").keep);
        for (path, warm) in [
            ("trending/tv/week", true),
            ("movie/550", true),
            ("tv/1396", true),
            ("tv/1396/season/2", false),
            ("movie/popular", false),
            ("search/tv", false),
            ("movie/550/credits", false),
        ] {
            assert_eq!(super::stays_warm(path), warm, "{path}");
        }
    }

    #[test]
    fn tmdb_allowlist_matches_the_app() {
        assert!(tmdb_allowed("trending/movie/week"));
        assert!(tmdb_allowed("movie/550"));
        assert!(tmdb_allowed("movie/550/recommendations"));
        assert!(tmdb_allowed("tv/1396/similar"));
        assert!(!tmdb_allowed("movie/550/credits"));
        assert!(tmdb_allowed("tv/1396/season/1"));
        assert!(tmdb_allowed("discover/movie"));
        assert!(tmdb_allowed("discover/tv"));
        assert!(!tmdb_allowed("discover/multi"));
        assert!(tmdb_allowed("search/multi"));
        assert!(!tmdb_allowed("movie/550/credits"));
        assert!(!tmdb_allowed("configuration"));
        assert!(tmdb_allowed("watch/providers/tv"));
        assert!(tmdb_allowed("watch/providers/regions"));
        assert!(!tmdb_allowed("watch/providers"));
        assert!(!tmdb_allowed("movie/550/watch/providers"));
    }

    #[test]
    fn torrentio_allowlist_is_one_title() {
        assert!(torrentio_allowed("stream/movie/tt0137523.json"));
        assert!(torrentio_allowed("stream/series/tt0944947:1:1.json"));
        assert!(!torrentio_allowed("stream/movie/not-imdb.json"));
        assert!(!torrentio_allowed("catalog/movie/top.json"));
    }

    #[test]
    fn imdb_ids_accept_optional_episode() {
        assert!(imdb_id("tt0137523"));
        assert!(imdb_id("tt0944947:2:3"));
        assert!(!imdb_id("tt"));
        assert!(!imdb_id("tt0944947:2"));
    }

    #[test]
    fn srt_timestamps_become_webvtt() {
        assert_eq!(
            srt_commas_to_dots("00:01:02,345 --> 00:01:03,000"),
            "00:01:02.345 --> 00:01:03.000"
        );
    }

    #[test]
    fn music_notes_survive_srt_to_vtt() {
        let srt = "1\n00:01:02,000 --> 00:01:04,000\n♪ Krunk, you sick fuck\nThey're fat enough creature ♪\n";
        let vtt = to_web_vtt(srt);
        assert!(vtt.contains("♪ Krunk, you sick fuck"));
        assert!(vtt.contains("They're fat enough creature ♪"));
        assert!(vtt.contains("00:01:02.000 --> 00:01:04.000"));
        assert!(!vtt.contains("Ã"));
    }

    #[test]
    fn utf8_music_notes_are_not_read_as_latin1() {
        let bytes = "♪ lyrics ♪".as_bytes();
        assert_eq!(decode_subtitle_bytes(bytes), "♪ lyrics ♪");
    }

    #[test]
    fn double_encoded_music_notes_are_repaired() {
        // UTF-8 ♪ read as CP1252, then saved as UTF-8 again — the on-screen
        // `Ã¢â„¢Âª` / `Ã¢â  ¢Âª` junk around songs.
        let once = encoding_rs::WINDOWS_1252
            .decode("♪".as_bytes())
            .0
            .into_owned();
        let twice = encoding_rs::WINDOWS_1252.decode(once.as_bytes()).0.into_owned();
        assert_eq!(decode_subtitle_bytes(twice.as_bytes()), "♪");
        assert_eq!(decode_subtitle_bytes(once.as_bytes()), "♪");
    }

    #[test]
    fn windows_1252_srt_still_decodes() {
        // 0x92 is a curly apostrophe in CP1252; it is not valid UTF-8.
        let bytes = b"They\x92re here";
        assert_eq!(decode_subtitle_bytes(bytes), "They’re here");
    }
}
