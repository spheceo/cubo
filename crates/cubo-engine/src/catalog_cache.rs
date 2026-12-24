//! Keeps catalog answers (TMDB, stream lists, subtitle lists) on disk, so
//! pages open at the speed of this machine instead of three services.
//!
//! Stale-while-revalidate: an answer past its fresh time is still served at
//! once, marked `x-cubo-stale: 1`, while Core fetches the next one. If the
//! service is slow or down, the last answer is served however old it is. Only
//! successful, non-empty answers are kept.
//!
//! What viewers looked at in the last days is also asked for again a few
//! times a day (`due`), so the first page of the evening is both instant and
//! up to date.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::http::header::{ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, VARY};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// All saved answers together (they are gzipped; a title is about 5 KB).
const MAX_CACHE_BYTES: u64 = 48 * 1024 * 1024;
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;
/// How many answers are written between checks of the size cap.
const PRUNE_EVERY: usize = 50;
/// How long to wait for a new answer when an old one could be served.
const PATIENCE: Duration = Duration::from_millis(1500);
/// How long after a viewer last asked for something it is kept up to date,
/// how old it may get meanwhile, and for how many things at most.
const WARM_FOR: Duration = Duration::from_secs(3 * 24 * 3600);
const WARM_AFTER: Duration = Duration::from_secs(6 * 3600);
const MAX_WARM: usize = 24;
/// What browsers may reuse without asking Core.
const BROWSER_SECONDS: u64 = 300;
const ASKED_FILE: &str = "asked.json";
const STALE_HEADER: &str = "x-cubo-stale";

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// Served without asking the service again.
    pub fresh: Duration,
    /// Served while the next answer is fetched. Older ones only stand in for
    /// a service that does not answer (in time).
    pub stale: Duration,
    /// False: pass through without keeping anything (search terms).
    pub keep: bool,
}

#[derive(Debug, Clone)]
struct Answer {
    status: StatusCode,
    gzip: Bytes,
}

/// `None` when the service could not be reached.
type Pending = Shared<BoxFuture<'static, Option<Answer>>>;

/// Something a viewer asked for: the question as the browser put it, the
/// name of its answer, and when (Unix seconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Asked {
    question: String,
    key: String,
    at: u64,
}

pub struct CatalogCache {
    dir: PathBuf,
    pending: Mutex<HashMap<String, Pending>>,
    /// Newest first.
    asked: Mutex<Vec<Asked>>,
    writes: AtomicUsize,
}

pub struct Lookup<'a> {
    /// Names the answer. Must not contain a secret.
    pub key: String,
    pub url: String,
    pub timeout: Duration,
    pub policy: Policy,
    pub request: &'a HeaderMap,
}

impl CatalogCache {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        let asked = std::fs::read(dir.join(ASKED_FILE))
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default();
        Arc::new(Self {
            dir,
            pending: Mutex::new(HashMap::new()),
            asked: Mutex::new(asked),
            writes: AtomicUsize::new(0),
        })
    }

    /// Remembers what a viewer asked for, to keep it up to date.
    pub fn remember(&self, question: &str, key: &str) {
        let now = unix_seconds();
        let mut asked = self.asked.lock().unwrap();
        let known = asked.iter().position(|asked| asked.key == key);
        let since = known.map(|index| now.saturating_sub(asked.remove(index).at));
        asked.insert(
            0,
            Asked {
                question: question.to_owned(),
                key: key.to_owned(),
                at: now,
            },
        );
        asked.truncate(MAX_WARM);
        // Written now and then only: losing an hour of it costs nothing.
        if since.is_none_or(|since| since > 3600) {
            if let Ok(json) = serde_json::to_vec(&*asked) {
                self.replace(&self.dir.join(ASKED_FILE), &json);
            }
        }
    }

    /// Questions viewers asked lately whose answers are getting old.
    pub fn due(&self) -> Vec<String> {
        let now = unix_seconds();
        let asked = self.asked.lock().unwrap().clone();
        asked
            .into_iter()
            .filter(|asked| now.saturating_sub(asked.at) < WARM_FOR.as_secs())
            .filter(|asked| {
                std::fs::metadata(self.path(&asked.key))
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|written| written.elapsed().unwrap_or(Duration::MAX) >= WARM_AFTER)
            })
            .map(|asked| asked.question)
            .collect()
    }

    fn replace(&self, path: &Path, body: &[u8]) {
        let temp = self.dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        let saved = std::fs::create_dir_all(&self.dir)
            .and_then(|()| std::fs::write(&temp, body))
            .and_then(|()| std::fs::rename(&temp, path));
        if saved.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
    }

    pub fn clear(&self) {
        self.asked.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    pub async fn json(self: &Arc<Self>, client: &Client, lookup: Lookup<'_>) -> Response {
        let Lookup {
            key,
            url,
            timeout,
            policy,
            request,
        } = lookup;
        let gzip = accepts_gzip(request);
        let saved = match policy.keep {
            true => self.read(&key).await,
            false => None,
        };
        // A viewer who asks again wants a new answer.
        let reload = request
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("no-cache"));
        if let Some((age, body)) = saved.as_ref().filter(|_| !reload) {
            if *age < policy.fresh {
                let left = (policy.fresh - *age).as_secs().min(BROWSER_SECONDS);
                return respond(StatusCode::OK, body.clone(), gzip, Caching::For(left));
            }
            if *age < policy.stale {
                drop(self.fetch(client, key, url, timeout, policy));
                return respond(StatusCode::OK, body.clone(), gzip, Caching::Stale);
            }
        }
        let patience = if saved.is_some() { PATIENCE } else { timeout };
        let asked = self.fetch(client, key, url, timeout, policy);
        let answer = tokio::time::timeout(patience, asked).await.ok().flatten();
        match (answer, saved) {
            (Some(answer), _) if answer.status.is_success() => {
                let left = policy.fresh.as_secs().min(BROWSER_SECONDS);
                respond(answer.status, answer.gzip, gzip, Caching::For(left))
            }
            (Some(answer), Some((_, body))) if service_trouble(answer.status) => {
                respond(StatusCode::OK, body, gzip, Caching::Stale)
            }
            (Some(answer), _) => respond(answer.status, answer.gzip, gzip, Caching::Never),
            (None, Some((_, body))) => respond(StatusCode::OK, body, gzip, Caching::Stale),
            (None, None) => super::catalog::json_error(StatusCode::BAD_GATEWAY, "Upstream error"),
        }
    }

    /// Asks the service. Requests for the same thing share one answer, and
    /// it is kept even if everyone who asked has left.
    fn fetch(
        self: &Arc<Self>,
        client: &Client,
        key: String,
        url: String,
        timeout: Duration,
        policy: Policy,
    ) -> Pending {
        let mut pending = self.pending.lock().unwrap();
        if let Some(asked) = pending.get(&key) {
            return asked.clone();
        }
        let cache = self.clone();
        let client = client.clone();
        let name = key.clone();
        let task = tokio::spawn(async move {
            let answer = ask(&client, &url, timeout).await;
            if let Some(answer) = answer.as_ref().filter(|answer| policy.keep && worth_keeping(answer)) {
                cache.write(&name, answer.gzip.clone()).await;
            }
            cache.pending.lock().unwrap().remove(&name);
            answer
        });
        let asked = async move { task.await.ok().flatten() }.boxed().shared();
        pending.insert(key, asked.clone());
        asked
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}.gz", hex::encode(Sha256::digest(key))))
    }

    async fn read(&self, key: &str) -> Option<(Duration, Bytes)> {
        let path = self.path(key);
        let written = tokio::fs::metadata(&path).await.ok()?.modified().ok()?;
        let body = tokio::fs::read(&path).await.ok()?;
        // A clock set back makes an answer look newer than now; call it old.
        let age = SystemTime::now().duration_since(written).unwrap_or(Duration::MAX);
        Some((age, body.into()))
    }

    async fn write(self: &Arc<Self>, key: &str, body: Bytes) {
        let path = self.path(key);
        let cache = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            cache.replace(&path, &body);
            if cache.writes.fetch_add(1, Ordering::Relaxed).is_multiple_of(PRUNE_EVERY) {
                prune(&cache.dir, MAX_CACHE_BYTES);
            }
        })
        .await;
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Drops the oldest answers until the rest fit.
fn prune(dir: &Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            Some((metadata.modified().ok()?, metadata.len(), entry.path()))
        })
        .collect();
    files.sort_unstable_by(|a, b| b.cmp(a));
    let mut total = 0;
    for (_, bytes, path) in files {
        total += bytes;
        if total > max_bytes {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn ask(client: &Client, url: &str, timeout: Duration) -> Option<Answer> {
    let request = async {
        let mut response = client.get(url).header(ACCEPT_ENCODING, "gzip").send().await.ok()?;
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let zipped = response
            .headers()
            .get(CONTENT_ENCODING)
            .is_some_and(|encoding| encoding == "gzip");
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len() + chunk.len() > MAX_ANSWER_BYTES {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        let gzip = match zipped {
            true => body.into(),
            false => compress(&body)?,
        };
        Some(Answer { status, gzip })
    };
    tokio::time::timeout(timeout, request).await.ok().flatten()
}

/// An empty stream or subtitle list usually means "not yet", or that the
/// service had a bad moment. Neither should be remembered.
fn worth_keeping(answer: &Answer) -> bool {
    if !answer.status.is_success() {
        return false;
    }
    let Some(json) = decompress(&answer.gzip) else {
        return false;
    };
    match serde_json::from_slice::<serde_json::Value>(&json) {
        Ok(value) => !["streams", "subtitles"].iter().any(|list| {
            value
                .get(list)
                .and_then(|list| list.as_array())
                .is_some_and(|list| list.is_empty())
        }),
        Err(_) => false,
    }
}

fn service_trouble(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

pub fn accepts_gzip(request: &HeaderMap) -> bool {
    request
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|coding| {
            let mut parts = coding.split(';').map(str::trim);
            parts.next() == Some("gzip") && !parts.any(|weight| matches!(weight, "q=0" | "q=0.0"))
        })
}

fn compress(body: &[u8]) -> Option<Bytes> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(body).ok()?;
    Some(encoder.finish().ok()?.into())
}

pub fn decompress(gzip: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    flate2::read::GzDecoder::new(gzip)
        .take(64 * 1024 * 1024)
        .read_to_end(&mut body)
        .ok()?;
    Some(body)
}

enum Caching {
    /// Seconds a browser may reuse the answer.
    For(u64),
    /// Usable now, but a newer one is on its way.
    Stale,
    Never,
}

fn respond(status: StatusCode, body: Bytes, gzip: bool, caching: Caching) -> Response {
    let body = match gzip {
        true => body,
        false => match decompress(&body) {
            Some(body) => body.into(),
            None => return super::catalog::json_error(StatusCode::BAD_GATEWAY, "Upstream error"),
        },
    };
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    headers.insert(VARY, HeaderValue::from_static("accept-encoding"));
    if gzip {
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    let control = match caching {
        Caching::For(seconds) => format!("public, max-age={seconds}"),
        Caching::Stale | Caching::Never => "no-store".into(),
    };
    if let Ok(control) = HeaderValue::from_str(&control) {
        headers.insert(CACHE_CONTROL, control);
    }
    if matches!(caching, Caching::Stale) {
        headers.insert(STALE_HEADER, HeaderValue::from_static("1"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU16;

    /// A service that counts requests and answers with `body` and `status`.
    struct Service {
        url: String,
        hits: Arc<AtomicUsize>,
        status: Arc<AtomicU16>,
        body: Arc<Mutex<String>>,
    }

    async fn service(delay: Duration) -> Service {
        let hits = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(AtomicU16::new(200));
        let body = Arc::new(Mutex::new(r#"{"id":1}"#.to_owned()));
        let (count, code, text) = (hits.clone(), status.clone(), body.clone());
        let app = axum::Router::new().fallback(move || {
            let (count, code, text) = (count.clone(), code.clone(), text.clone());
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                let status = StatusCode::from_u16(code.load(Ordering::SeqCst)).unwrap();
                (status, text.lock().unwrap().clone())
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Service {
            url,
            hits,
            status,
            body,
        }
    }

    fn cache() -> Arc<CatalogCache> {
        CatalogCache::new(std::env::temp_dir().join(format!("cubo-catalog-{}", uuid::Uuid::new_v4())))
    }

    const HOUR: Duration = Duration::from_secs(3600);
    const KEEP: Policy = Policy {
        fresh: HOUR,
        stale: Duration::from_secs(24 * 3600),
        keep: true,
    };

    async fn get(cache: &Arc<CatalogCache>, service: &Service, policy: Policy, request: &HeaderMap) -> (Response, String) {
        let response = cache
            .json(
                &Client::new(),
                Lookup {
                    key: "movie/1".into(),
                    url: service.url.clone(),
                    timeout: Duration::from_secs(5),
                    policy,
                    request,
                },
            )
            .await;
        let (parts, body) = response.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let text = match parts.headers.contains_key(CONTENT_ENCODING) {
            true => decompress(&body).unwrap(),
            false => body.to_vec(),
        };
        (Response::from_parts(parts, axum::body::Body::empty()), String::from_utf8(text).unwrap())
    }

    fn age(cache: &CatalogCache, by: Duration) {
        let file = std::fs::File::options().write(true).open(cache.path("movie/1")).unwrap();
        file.set_modified(SystemTime::now() - by).unwrap();
    }

    #[tokio::test]
    async fn answers_are_reused_across_restarts_and_refreshed_behind_the_scenes() {
        let (cache, service, plain) = (cache(), service(Duration::ZERO).await, HeaderMap::new());
        assert_eq!(get(&cache, &service, KEEP, &plain).await.1, r#"{"id":1}"#);
        let cache = CatalogCache::new(cache.dir.clone());
        let (response, body) = get(&cache, &service, KEEP, &plain).await;
        assert_eq!(body, r#"{"id":1}"#);
        assert_eq!(response.headers()[CACHE_CONTROL], "public, max-age=300");
        assert_eq!(service.hits.load(Ordering::SeqCst), 1);

        *service.body.lock().unwrap() = r#"{"id":2}"#.into();
        age(&cache, 2 * HOUR);
        let (response, body) = get(&cache, &service, KEEP, &plain).await;
        assert_eq!(body, r#"{"id":1}"#);
        assert_eq!(response.headers()[STALE_HEADER], "1");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        for _ in 0..100 {
            if cache.pending.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (response, body) = get(&cache, &service, KEEP, &plain).await;
        assert_eq!(body, r#"{"id":2}"#);
        assert!(!response.headers().contains_key(STALE_HEADER));
        assert_eq!(service.hits.load(Ordering::SeqCst), 2);
        cache.clear();
    }

    #[tokio::test]
    async fn an_old_answer_stands_in_for_a_broken_service_only() {
        let (cache, service, plain) = (cache(), service(Duration::ZERO).await, HeaderMap::new());
        get(&cache, &service, KEEP, &plain).await;
        age(&cache, 1000 * HOUR);
        service.status.store(503, Ordering::SeqCst);
        let (response, body) = get(&cache, &service, KEEP, &plain).await;
        assert_eq!((response.status(), body.as_str()), (StatusCode::OK, r#"{"id":1}"#));
        // So it does for one that takes its time.
        service.status.store(200, Ordering::SeqCst);
        let slow = self::service(Duration::from_secs(4)).await;
        let started = std::time::Instant::now();
        let (response, body) = get(&cache, &slow, KEEP, &plain).await;
        assert_eq!((response.status(), body.as_str()), (StatusCode::OK, r#"{"id":1}"#));
        assert!(started.elapsed() < Duration::from_secs(3));
        cache.pending.lock().unwrap().clear();
        // The title is gone: say so.
        service.status.store(404, Ordering::SeqCst);
        assert_eq!(get(&cache, &service, KEEP, &plain).await.0.status(), StatusCode::NOT_FOUND);
        cache.clear();
    }

    #[tokio::test]
    async fn failures_and_empty_lists_are_not_kept() {
        let (cache, service, plain) = (cache(), service(Duration::ZERO).await, HeaderMap::new());
        for (status, body) in [(500, "{}"), (429, "{}"), (200, "<html>"), (200, r#"{"streams":[]}"#), (200, r#"{"subtitles":[]}"#)] {
            service.status.store(status, Ordering::SeqCst);
            *service.body.lock().unwrap() = body.into();
            let (response, text) = get(&cache, &service, KEEP, &plain).await;
            assert_eq!((response.status().as_u16(), text.as_str()), (status, body));
            assert!(!cache.path("movie/1").exists(), "{status} {body}");
        }
        let search = Policy { keep: false, ..KEEP };
        *service.body.lock().unwrap() = r#"{"results":[1]}"#.into();
        get(&cache, &service, search, &plain).await;
        assert!(!cache.path("movie/1").exists());
        cache.clear();
    }

    #[tokio::test]
    async fn the_same_question_is_asked_once_at_a_time() {
        let (cache, service, plain) = (cache(), service(Duration::from_millis(100)).await, HeaderMap::new());
        let asks = (0..5).map(|_| get(&cache, &service, KEEP, &plain));
        for (_, body) in futures_util::future::join_all(asks).await {
            assert_eq!(body, r#"{"id":1}"#);
        }
        assert_eq!(service.hits.load(Ordering::SeqCst), 1);
        // A reload asks again even though the answer is fresh.
        let reload = HeaderMap::from_iter([(CACHE_CONTROL, HeaderValue::from_static("no-cache"))]);
        get(&cache, &service, KEEP, &reload).await;
        assert_eq!(service.hits.load(Ordering::SeqCst), 2);
        cache.clear();
    }

    #[tokio::test]
    async fn gzip_only_for_those_who_take_it() {
        let (cache, service) = (cache(), service(Duration::ZERO).await);
        let browser = HeaderMap::from_iter([(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate, br"))]);
        let (response, body) = get(&cache, &service, KEEP, &browser).await;
        assert_eq!(response.headers()[CONTENT_ENCODING], "gzip");
        assert_eq!(body, r#"{"id":1}"#);
        let (response, _) = get(&cache, &service, KEEP, &HeaderMap::new()).await;
        assert!(!response.headers().contains_key(CONTENT_ENCODING));
        assert!(!accepts_gzip(&HeaderMap::from_iter([(ACCEPT_ENCODING, HeaderValue::from_static("gzip;q=0, br"))])));
        cache.clear();
    }

    #[tokio::test]
    async fn what_viewers_asked_for_lately_is_kept_up_to_date() {
        let (cache, service, plain) = (cache(), service(Duration::ZERO).await, HeaderMap::new());
        get(&cache, &service, KEEP, &plain).await;
        cache.remember("movie/1?x=y", "movie/1");
        cache.remember("movie/2", "never answered");
        assert!(cache.due().is_empty(), "the answer is still new");
        age(&cache, 7 * HOUR);
        let cache = CatalogCache::new(cache.dir.clone());
        assert_eq!(cache.due(), ["movie/1?x=y"]);
        for asked in cache.asked.lock().unwrap().iter_mut() {
            asked.at -= 4 * 24 * 3600;
        }
        assert!(cache.due().is_empty(), "nobody asked for days");
        for title in 0..100 {
            cache.remember(&title.to_string(), &title.to_string());
        }
        assert_eq!(cache.asked.lock().unwrap().len(), MAX_WARM);
        cache.clear();
        assert!(CatalogCache::new(cache.dir.clone()).asked.lock().unwrap().is_empty());
    }

    #[test]
    fn pruning_keeps_the_newest() {
        let cache = cache();
        std::fs::create_dir_all(&cache.dir).unwrap();
        for (name, hours) in [("new", 1), ("old", 9), ("middle", 5)] {
            let path = cache.dir.join(name);
            std::fs::write(&path, [0; 100]).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - hours * HOUR).unwrap();
        }
        prune(&cache.dir, 250);
        assert!(cache.dir.join("new").exists() && cache.dir.join("middle").exists());
        assert!(!cache.dir.join("old").exists());
        cache.clear();
    }
}
