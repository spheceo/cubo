use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::ws::{Message as AxumMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use librqbit::http_api::{HttpApi, HttpApiOptions};
use librqbit::{Api, DhtSessionConfig, ListenerMode, ListenerOptions, Session, SessionOptions};
use librqbit_dualstack_sockets::TcpListener as RqbitListener;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OnceCell, RwLock};
use tokio_util::io::ReaderStream;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

use crate::cache;
use crate::catalog_cache::CatalogCache;
use crate::pairing::{PairAttempt, PairingManager};
use crate::paths::home_dir;
use crate::preview::PreviewRequest;
use crate::remuxer::RemuxError;
use crate::session::{
    CreateSessionRequest, Mode as SessionMode, Phase as SessionPhase, SessionManager,
};
use crate::store::{self, CoreStore, PlaybackUpdate, WatchLaterUpdate};
use crate::system;
use crate::transcode::{
    align_credits_to_chapters, align_intro_to_chapters, chapter_sections, chapter_skip_segments, SkipSegment, TranscodeManager,
};
use crate::trim;
use crate::update::UpdateManager;

/// The installed Core (release builds, `cubo persist`) always owns 8765.
pub const PROD_CORE_PORT: u16 = 8765;
/// A development Core (debug builds, `just dev`) gets its own fixed slot, so
/// it runs beside the installed one and the web app always knows where.
pub const DEV_CORE_PORT: u16 = 8764;
/// This build's slot. There is no scanning: a busy slot means that Core is
/// already running, and starting a second one is refused.
pub const CORE_PORT: u16 = if cfg!(debug_assertions) { DEV_CORE_PORT } else { PROD_CORE_PORT };
/// Where the other kind of Core would be, working on the same data folder.
const OTHER_CORE_PORT: u16 = if cfg!(debug_assertions) { PROD_CORE_PORT } else { DEV_CORE_PORT };

/// Each Core cleans up its own stale HLS jobs at startup. The installed
/// Core keeps the original path, including when it predates this split.
fn session_folder(port: u16) -> &'static str {
    if port == DEV_CORE_PORT {
        "sessions-dev"
    } else {
        "sessions"
    }
}

/// Persist often starts at login before Tailscale has an address. Retry soon,
/// then keep polling so a later connect still gets :8765 on the tailnet IP.
const TAILSCALE_REBIND_FIRST: Duration = Duration::from_secs(2);
const TAILSCALE_REBIND_INTERVAL: Duration = Duration::from_secs(15);
const WEB_PROXY_BODY_LIMIT: usize = 10 * 1024 * 1024;
/// Catalog pages and static assets. Fail before the old 45 s hang when the
/// Vite origin is unreachable. `/api/*` is handled by Core itself.
const WEB_PROXY_TIMEOUT: Duration = Duration::from_secs(8);
// The Vite dev server uses the loopback pair.
const DEFAULT_ALLOWED_ORIGINS: [&str; 2] = ["http://localhost:4200", "http://127.0.0.1:4200"];
/// Ports a loopback or own-hostname origin may always use, plus the port
/// this process actually bound (see `OriginPolicy::allowed_ports`).
const BASE_ALLOWED_ORIGIN_PORTS: [u16; 2] = [PROD_CORE_PORT, 4200];

pub struct Engine {
    bridge_port: u16,
    bridge_addresses: Arc<StdRwLock<Vec<SocketAddr>>>,
    download_dir: Arc<RwLock<PathBuf>>,
    // Held for the app's lifetime so the session and its DHT tasks stay alive.
    _session: Arc<Session>,
}

#[derive(Clone)]
struct BridgeState {
    rqbit_port: u16,
    token: Arc<str>,
    client: reqwest::Client,
    web_origin: Option<Arc<str>>,
    /// Hostnames/IPs this machine answers to (hostname, Tailscale IP). Pages
    /// served from e.g. http://kenobi:4200 on another tailnet device carry
    /// that origin, so the CORS layer accepts host matches — but only on
    /// Cubo's own ports (see `allowed_origin_ports`). Shared so a Tailscale
    /// IP that appears after boot can be trusted without a restart.
    allowed_hosts: Arc<StdRwLock<Vec<String>>>,
    bridge_port: u16,
    download_dir: Arc<RwLock<PathBuf>>,
    default_download_dir: PathBuf,
    cache_swap: Arc<RwLock<()>>,
    /// True while the cache volume has no more than 1 GiB free. The web UI
    /// reads this from /v1/cache and shows a banner; maintenance pauses
    /// background torrents for as long as it stays set.
    disk_pressure: Arc<AtomicBool>,
    store: CoreStore,
    transcode: Arc<TranscodeManager>,
    /// Computed OpenSubtitles release matches, keyed by `{torrent}:{file}`.
    /// Each one costs two ranged reads through rqbit (the tail can pull
    /// pieces from peers), so results are remembered for the session.
    subtitle_matches: Arc<Mutex<HashMap<String, SubtitleMatchInfo>>>,
    /// Authenticator-style pairing: verifies offline codes and remembers
    /// device tokens issued to remote (non-loopback) clients.
    pairing: Arc<PairingManager>,
    updater: Arc<UpdateManager>,
    /// Core-owned playback sessions (the rebuilt playback pipeline).
    sessions: Arc<SessionManager>,
    previews: Arc<crate::preview::PreviewManager>,
    catalog: Arc<CatalogCache>,
    /// Port to look for another Core on this data folder before trimming.
    other_core: Option<u16>,
}

impl BridgeState {
    async fn current_download_dir(&self) -> PathBuf {
        self.download_dir.read().await.clone()
    }

    /// Something is playing (or starting) right now.
    fn is_playback_active(&self) -> bool {
        self.sessions.has_live_sessions()
    }
}

#[derive(Deserialize)]
struct StreamQuery {
    token: String,
}

#[derive(Deserialize)]
struct SkipSegmentsQuery {
    torrent: String,
    file: usize,
    #[serde(default, rename = "type")]
    media_type: String,
    tmdb: Option<u64>,
    imdb: Option<String>,
    season: Option<u32>,
    episode: Option<u32>,
}

/// Untracked files written this recently are never reclaimed: they may
/// belong to a title that is just starting.
const UNTRACKED_GRACE: Duration = Duration::from_secs(600);

static ENGINE: OnceCell<Engine> = OnceCell::const_new();

/// Starts rqbit on a private ephemeral port and Cubo Core on the permanent
/// loopback and detected Tailscale addresses. Repeated calls reuse the engine.
pub async fn start(download_dir: PathBuf) -> Result<u16, String> {
    let engine = ENGINE
        .get_or_try_init(|| async {
            // Claim this build's port before touching any shared state: a
            // Core refused because its slot is taken must not reconcile the
            // cache index or start a torrent engine on the same data.
            // Tailscale is probed once here so the first bind can include it
            // when it is already up; a later loop retries if it was not.
            let tailscale_address = detect_tailscale_ipv4();
            let (bridge_port, bridge_listeners) = bind_bridges(tailscale_address).await?;
            let state_path = download_dir
                .parent()
                .unwrap_or(download_dir.as_path())
                .join("cubo-state.json");
            let store = CoreStore::load(state_path.clone()).await?;
            // Pairing state lives in the SHARED Cubo data dir, not next to
            // this process's store: `cubo pair` (a separate process) reads
            // paths::data_dir() — both must see one secret, or codes printed
            // in the terminal would never match a running Core.
            let pairing = Arc::new(PairingManager::load(&crate::paths::data_dir())?);
            let default_dir = download_dir;
            let mut download_dir = resolve_startup_download_dir(&store, default_dir.clone()).await;
            // Only use a folder Cubo owns: the default cache location, a
            // folder carrying our claim marker, or an empty folder we can
            // claim now. A custom folder that picked up foreign files since
            // it was selected is left untouched; the engine falls back to the
            // default instead of touching user data.
            if !paths_match(&download_dir, &default_dir) && !cache_dir_is_claimed(&download_dir)? {
                tracing::warn!(
                    target: "engine",
                    path = %download_dir.display(),
                    "configured cache folder holds files Cubo did not create; using the default cache folder"
                );
                tokio::fs::create_dir_all(&default_dir).await.map_err(|e| e.to_string())?;
                download_dir = default_dir.clone();
            }
            // Downloads survive restarts: sessions re-add a source from its
            // saved metadata and rqbit's saved piece records, so a title
            // watched yesterday reopens from disk. Torrent ids are
            // per-process, so the cache index forgets them (entries are then
            // addressed by info hash) along with entries whose files are gone.
            let _ = std::fs::write(download_dir.join(CACHE_CLAIM), b"");
            // Do not remove the previous Core's piece store here: an older
            // installed Core may still be using this shared data directory.
            store.reconcile_cache_entries_after_restart().await?;
            let data_root = state_path
                .parent()
                .unwrap_or(download_dir.as_path())
                .to_path_buf();
            let session = open_rqbit_session(download_dir.clone(), data_root.join("piece-state")).await?;

            let api = Api::new(session.clone(), None, None);
            let http_api = HttpApi::new(
                api,
                Some(HttpApiOptions {
                    read_only: false,
                    allow_create: true,
                    ..Default::default()
                }),
            );

            let rqbit_listener = RqbitListener::bind_tcp(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                Default::default(),
            )
            .map_err(|e| format!("failed to bind rqbit server: {e:#}"))?;
            let rqbit_port = rqbit_listener.bind_addr().port();

            tokio::spawn(async move {
                if let Err(error) = http_api.make_http_api_and_run(rqbit_listener, None).await {
                    tracing::error!(target: "engine", error = %error, "rqbit HTTP API exited");
                }
            });

            let bridge_addresses = Arc::new(StdRwLock::new(
                bridge_listeners
                    .iter()
                    .filter_map(|listener| listener.local_addr().ok())
                    .collect::<Vec<_>>(),
            ));
            let transcode = Arc::new(TranscodeManager::new());
            let download_dir = Arc::new(RwLock::new(download_dir));
            let sessions_dir = state_path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join(session_folder(bridge_port));
            let sessions = SessionManager::new(
                session.clone(),
                rqbit_port,
                transcode.clone(),
                store.clone(),
                download_dir.clone(),
                sessions_dir.clone(),
            );
            let allowed_hosts = Arc::new(StdRwLock::new(local_machine_hosts(tailscale_address)));
            let state = BridgeState {
                rqbit_port,
                token: Uuid::new_v4().simple().to_string().into(),
                client: reqwest::Client::new(),
                web_origin: resolve_web_origin()?,
                allowed_hosts: allowed_hosts.clone(),
                bridge_port,
                download_dir: download_dir.clone(),
                default_download_dir: default_dir,
                cache_swap: Arc::new(RwLock::new(())),
                disk_pressure: Arc::new(AtomicBool::new(false)),
                store,
                transcode,
                subtitle_matches: Arc::new(Mutex::new(HashMap::new())),
                pairing,
                updater: Arc::new(UpdateManager::new()),
                sessions,
                previews: Arc::new(crate::preview::PreviewManager::new(
                    sessions_dir.with_file_name("preview-clips"),
                )),
                catalog: CatalogCache::new(sessions_dir.with_file_name("catalog-cache")),
                other_core: Some(OTHER_CORE_PORT),
            };
            tokio::spawn(crate::catalog::keep_warm(state.client.clone(), state.catalog.clone()));
            let router = bridge_router(state.clone());

            let maintenance_state = state.clone();
            tokio::spawn(async move {
                cache_maintenance_loop(maintenance_state).await;
            });
            tokio::spawn(runtime_watchdog());

            tracing::info!(
                target: "engine",
                bridge_port,
                rqbit_port,
                addresses = ?snapshot_addresses(&bridge_addresses),
                "Cubo engine started"
            );

            for listener in bridge_listeners {
                spawn_bridge_listener(listener, router.clone());
            }

            tokio::spawn(tailscale_rebind_loop(
                router,
                bridge_port,
                allowed_hosts,
                bridge_addresses.clone(),
            ));

            Ok::<Engine, String>(Engine {
                bridge_port,
                bridge_addresses,
                download_dir,
                _session: session,
            })
        })
        .await?;

    Ok(engine.bridge_port)
}

pub async fn cache_directory() -> Option<PathBuf> {
    match ENGINE.get() {
        Some(engine) => Some(engine.download_dir.read().await.clone()),
        None => None,
    }
}

async fn resolve_startup_download_dir(store: &CoreStore, default_dir: PathBuf) -> PathBuf {
    let configured = store
        .cache_snapshot()
        .await
        .cache
        .directory
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let candidate = configured.unwrap_or(default_dir.clone());
    match tokio::fs::create_dir_all(&candidate).await {
        Ok(()) => candidate,
        Err(error) => {
            tracing::warn!(
                target: "engine",
                path = %candidate.display(),
                error = %error,
                "configured cache directory is not usable; falling back to default"
            );
            let _ = tokio::fs::create_dir_all(&default_dir).await;
            default_dir
        }
    }
}

#[allow(dead_code)]
pub fn status() -> serde_json::Value {
    match ENGINE.get() {
        Some(engine) => json!({
            "state": "running",
            "engine": "rqbit",
            "version": librqbit::version(),
            "port": engine.bridge_port,
            "addresses": snapshot_addresses(&engine.bridge_addresses),
        }),
        None => json!({
            "state": "idle",
            "engine": null,
        }),
    }
}

enum BindAttempt {
    Ready(Vec<TcpListener>),
    Busy,
    Failed(String),
}

/// Port Core prefers for incoming peer connections (TCP and uTP), one per
/// slot like the bridge port.
const PEER_PORT: u16 = if cfg!(debug_assertions) { 48764 } else { 48765 };

/// Starts rqbit. Core accepts incoming peers over TCP and uTP and asks the
/// router to forward the port (UPnP), like any desktop torrent client.
/// Without a listener only peers Core can dial ever connect: seeders behind
/// NAT stay out of reach and the same swarm streams far slower here than in
/// other apps. Ports already taken (another Core, a DHT socket in use) fall
/// back to free ones.
async fn open_rqbit_session(
    download_dir: PathBuf,
    piece_state_dir: PathBuf,
) -> Result<Arc<Session>, String> {
    let attempts = [(PEER_PORT, false), (0, false), (0, true)];
    let mut last_error = None;
    for (peer_port, ephemeral_dht) in attempts {
        let options = SessionOptions {
            bitv_folder: Some(piece_state_dir.clone()),
            listen: Some(ListenerOptions {
                mode: ListenerMode::TcpAndUtp,
                listen_addr: (Ipv6Addr::UNSPECIFIED, peer_port).into(),
                enable_upnp_port_forwarding: true,
                ..Default::default()
            }),
            dht: Some(if ephemeral_dht {
                DhtSessionConfig {
                    port: Some(0),
                    persistence: None,
                    ..Default::default()
                }
            } else {
                DhtSessionConfig::default()
            }),
            ..Default::default()
        };
        match Session::new_with_opts(download_dir.clone(), options).await {
            Ok(session) => return Ok(session),
            Err(error) if is_addr_in_use(&error) => {
                tracing::info!(
                    target: "engine",
                    peer_port,
                    ephemeral_dht,
                    "torrent ports already in use; trying free ones"
                );
                last_error = Some(error);
            }
            Err(error) => return Err(format!("rqbit session init failed: {error:#}")),
        }
    }
    Err(format!(
        "rqbit session init failed: {:#}",
        last_error.expect("at least one attempt")
    ))
}

fn is_addr_in_use(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
            || cause.to_string().contains("Address already in use")
    })
}

async fn bind_bridges(
    tailscale_address: Option<IpAddr>,
) -> Result<(u16, Vec<TcpListener>), String> {
    let mut addresses = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];
    if let Some(address) = tailscale_address {
        if !address.is_loopback() && !addresses.contains(&address) {
            addresses.push(address);
        }
    }

    match try_bind_port(&addresses, CORE_PORT).await {
        BindAttempt::Ready(listeners) => Ok((CORE_PORT, listeners)),
        BindAttempt::Busy => Err(slot_busy_message(CORE_PORT)),
        BindAttempt::Failed(error) => Err(error),
    }
}

fn slot_busy_message(port: u16) -> String {
    if port == DEV_CORE_PORT {
        format!(
            "port {port} is in use. A development Core is probably already running \
             (dev builds always use {port}; the installed Cubo keeps {PROD_CORE_PORT})."
        )
    } else {
        format!(
            "port {port} is in use. Cubo is probably already running, for example \
             through `cubo persist`. Open http://localhost:{port}, or stop it first."
        )
    }
}

async fn try_bind_port(addresses: &[IpAddr], port: u16) -> BindAttempt {
    let mut listeners = Vec::new();
    for address in addresses {
        match TcpListener::bind((*address, port)).await {
            Ok(listener) => listeners.push(listener),
            Err(error) if *address == IpAddr::V4(Ipv4Addr::LOCALHOST) => {
                return if error.kind() == std::io::ErrorKind::AddrInUse {
                    BindAttempt::Busy
                } else {
                    BindAttempt::Failed(format!(
                        "Cubo Core could not bind {address}:{port}: {error}"
                    ))
                };
            }
            Err(error) => {
                tracing::warn!(
                    target: "engine",
                    %address, port, %error,
                    "Cubo Core could not bind optional address"
                );
            }
        }
    }
    if listeners.is_empty() {
        BindAttempt::Failed(format!(
            "Cubo Core could not bind any address on port {port}"
        ))
    } else {
        BindAttempt::Ready(listeners)
    }
}

fn spawn_bridge_listener(listener: TcpListener, router: Router) {
    tokio::spawn(async move {
        // Connect info lets /v1/health tell loopback callers
        // (handed the session token) from remote ones (must pair).
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        if let Err(error) = axum::serve(listener, service).await {
            tracing::error!(target: "engine", error = %error, "Cubo bridge exited");
        }
    });
}

fn snapshot_addresses(addresses: &StdRwLock<Vec<SocketAddr>>) -> Vec<SocketAddr> {
    addresses
        .read()
        .map(|value| value.clone())
        .unwrap_or_default()
}

/// Bind this IPv4 when Tailscale is up and Core is not already listening on it.
fn pending_tailscale_bind(
    already_bound: Option<IpAddr>,
    detected: Option<IpAddr>,
) -> Option<IpAddr> {
    let address = detected?;
    if address.is_loopback() || already_bound == Some(address) {
        None
    } else {
        Some(address)
    }
}

fn bound_non_loopback_ipv4(addresses: &[SocketAddr]) -> Option<IpAddr> {
    addresses
        .iter()
        .map(SocketAddr::ip)
        .find(|ip| matches!(ip, IpAddr::V4(v4) if !v4.is_loopback()))
}

fn remember_bound_address(
    allowed_hosts: &StdRwLock<Vec<String>>,
    bridge_addresses: &StdRwLock<Vec<SocketAddr>>,
    address: IpAddr,
    socket: SocketAddr,
) {
    if let Ok(mut hosts) = allowed_hosts.write() {
        let host = address.to_string();
        if !hosts.iter().any(|existing| existing == &host) {
            hosts.push(host);
        }
    }
    if let Ok(mut addresses) = bridge_addresses.write() {
        if !addresses.contains(&socket) {
            addresses.push(socket);
        }
    }
}

/// Tailscale often comes up after persist. Keep trying the current IPv4 on
/// the already-chosen Core port and grow CORS when a bind succeeds.
async fn tailscale_rebind_loop(
    router: Router,
    port: u16,
    allowed_hosts: Arc<StdRwLock<Vec<String>>>,
    bridge_addresses: Arc<StdRwLock<Vec<SocketAddr>>>,
) {
    let mut bound = bound_non_loopback_ipv4(&snapshot_addresses(&bridge_addresses));
    let mut delay = TAILSCALE_REBIND_FIRST;
    loop {
        tokio::time::sleep(delay).await;
        delay = TAILSCALE_REBIND_INTERVAL;
        let detected = tokio::task::spawn_blocking(detect_tailscale_ipv4)
            .await
            .ok()
            .flatten();
        let Some(address) = pending_tailscale_bind(bound, detected) else {
            continue;
        };
        match TcpListener::bind((address, port)).await {
            Ok(listener) => {
                let socket = listener
                    .local_addr()
                    .unwrap_or(SocketAddr::new(address, port));
                remember_bound_address(&allowed_hosts, &bridge_addresses, address, socket);
                bound = Some(address);
                tracing::info!(
                    target: "engine",
                    %address,
                    port,
                    "Cubo Core bound Tailscale address"
                );
                spawn_bridge_listener(listener, router.clone());
            }
            Err(error) => {
                tracing::warn!(
                    target: "engine",
                    %address, port, %error,
                    "Cubo Core could not bind optional address"
                );
            }
        }
    }
}

fn detect_tailscale_ipv4() -> Option<IpAddr> {
    let candidates = [
        "tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ];

    for executable in candidates {
        let Ok(output) = Command::new(executable).args(["ip", "-4"]).output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        if let Some(address) = String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.trim().parse::<IpAddr>().ok())
        {
            return Some(address);
        }
    }

    None
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// Lowercased host and effective port of an Origin header.
fn origin_host_port(origin: &HeaderValue) -> Option<(String, Option<u16>)> {
    let origin = origin.to_str().ok()?;
    let url = reqwest::Url::parse(origin).ok()?;
    let host = url
        .host_str()
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())?;
    Some((host, url.port_or_known_default()))
}

/// Which browser origins may call the /v1 API. Exact allowlisted origins
/// (dev servers and the web deployment) pass as-is; loopback
/// and own-hostname/Tailscale origins pass only on Cubo's own ports, so an
/// unrelated local app on some other port is not silently trusted.
struct OriginPolicy {
    allowed_origins: Arc<Vec<HeaderValue>>,
    allowed_hosts: Arc<StdRwLock<Vec<String>>>,
    allowed_ports: Arc<Vec<u16>>,
}

impl OriginPolicy {
    fn allows(&self, origin: &HeaderValue) -> bool {
        if self.allowed_origins.iter().any(|allowed| allowed == origin) {
            return true;
        }
        let Some((host, port)) = origin_host_port(origin) else {
            return false;
        };
        if !port.is_some_and(|port| self.allowed_ports.contains(&port)) {
            return false;
        }
        is_loopback_host(&host) || self.host_allowed(&host)
    }

    fn host_allowed(&self, host: &str) -> bool {
        self.allowed_hosts
            .read()
            .map(|hosts| hosts.iter().any(|allowed| allowed == host))
            .unwrap_or(false)
    }
}

fn allowed_origin_ports(bridge_port: u16) -> Arc<Vec<u16>> {
    let mut ports = BASE_ALLOWED_ORIGIN_PORTS.to_vec();
    if !ports.contains(&bridge_port) {
        ports.push(bridge_port);
    }
    Arc::new(ports)
}

/// Hostnames and addresses pages can use to reach this machine over the
/// network: the system hostname and the detected Tailscale IPv4.
fn local_machine_hosts(tailscale_address: Option<IpAddr>) -> Vec<String> {
    let mut hosts = Vec::new();
    for executable in ["hostname", "/bin/hostname"] {
        if let Ok(output) = Command::new(executable).output() {
            if output.status.success() {
                let name = String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .to_ascii_lowercase();
                if !name.is_empty() {
                    hosts.push(name.clone());
                    // macOS reports "<name>.local"; peers reach the machine by
                    // the bare name (MagicDNS/LAN), so allow both forms.
                    if let Some(bare) = name.strip_suffix(".local") {
                        hosts.push(bare.to_string());
                    }
                    break;
                }
            }
        }
    }
    if let Some(address) = tailscale_address {
        hosts.push(address.to_string());
    }
    hosts
}

fn bridge_router(state: BridgeState) -> Router {
    let policy = Arc::new(OriginPolicy {
        allowed_origins: allowed_origins(state.web_origin.as_deref()),
        allowed_hosts: state.allowed_hosts.clone(),
        allowed_ports: allowed_origin_ports(state.bridge_port),
    });
    let cors_policy = policy.clone();
    let allow_origin =
        AllowOrigin::predicate(move |origin: &HeaderValue, _| cors_policy.allows(origin));
    let cors = CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            AUTHORIZATION,
            CONTENT_TYPE,
            RANGE,
            HeaderName::from_static("x-cubo-media-key"),
            HeaderName::from_static("x-cubo-title"),
            HeaderName::from_static("x-cubo-file-index"),
        ])
        .expose_headers([
            ACCEPT_RANGES,
            CONTENT_LENGTH,
            CONTENT_RANGE,
            CONTENT_TYPE,
            HeaderName::from_static("x-cubo-duration"),
            HeaderName::from_static("x-cubo-start"),
            HeaderName::from_static("x-cubo-window-start"),
        ]);

    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/pair", post(pair_device))
        .route("/v1/system", get(system_stats))
        .route("/v1/folders", get(list_folders).post(create_folder))
        .route(
            "/v1/torrents/{id}/files/{file_index}/subtitle-match",
            get(torrent_subtitle_match),
        )
        .route("/v1/sessions", post(create_session))
        .route("/v1/prefetch", post(prefetch_source))
        .route(
            "/v1/sessions/{id}",
            get(session_status).delete(close_session),
        )
        .route("/v1/sessions/{id}/heartbeat", post(session_heartbeat))
        .route("/v1/sessions/{id}/close", post(close_session_beacon))
        .route("/v1/sessions/{id}/subtitle-sync", post(session_subtitle_sync))
        .route("/v1/sessions/{id}/subtitles/{track}", get(session_subtitles))
        .route("/v1/sessions/{id}/stream", get(session_stream))
        .route("/v1/sessions/{id}/hls/{file}", get(session_hls))
        .route("/v1/preview", post(create_preview_clip))
        .route("/v1/preview/clips/{key}", get(serve_preview_clip))
        .route("/v1/skip-segments", get(skip_segments))
        .route("/v1/library", get(library_snapshot))
        .route("/v1/library/progress", post(record_playback))
        .route("/v1/library/watch-later", post(update_watch_later))
        .route(
            "/v1/library/continue-watching/{key}",
            put(set_continue_watching).delete(set_continue_watching),
        )
        // Older tabs send DELETE on history for the card's ×. Make that
        // non-destructive too when they reconnect to an upgraded Core.
        .route("/v1/library/history/{key}", axum::routing::delete(set_continue_watching))
        .route("/v1/cache", get(cache_status).delete(clear_cache))
        .route("/v1/cache/settings", put(update_cache_settings))
        .route(
            "/v1/cache/directory",
            put(update_cache_directory).delete(reset_cache_directory),
        )
        .route("/v1/cache/{id}", axum::routing::delete(delete_cache_item))
        .route("/v1/client-log", post(client_log))
        .route("/v1/update", get(update_status).post(download_update))
        .route("/v1/update/apply", post(apply_update))
        .fallback(web_fallback)
        .with_state(state)
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn(move |request, next| {
            let policy = policy.clone();
            add_private_network_header(policy, request, next)
        }))
}

fn allowed_origins(web_origin: Option<&str>) -> Arc<Vec<HeaderValue>> {
    let origins = DEFAULT_ALLOWED_ORIGINS
        .into_iter()
        .chain(web_origin)
        .filter_map(|value| HeaderValue::from_str(value).ok())
        .collect();
    Arc::new(origins)
}

/// Debug builds proxy the local Vite server. Release builds serve the
/// embedded Vite `dist` and leave this unset.
fn resolve_web_origin() -> Result<Option<Arc<str>>, String> {
    if cfg!(debug_assertions) {
        Ok(Some("http://127.0.0.1:4200".into()))
    } else {
        Ok(None)
    }
}

/// Browsers gate public-site requests to local servers behind a preflight
/// asking for private-network access. Grant it only to origins that already
/// pass the CORS policy — answering "yes" unconditionally would erode the
/// exact protection the browser is trying to provide.
async fn add_private_network_header(
    policy: Arc<OriginPolicy>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let wants_private_network = request
        .headers()
        .get("access-control-request-private-network")
        .is_some_and(|value| value == "true");
    let origin_allowed = request
        .headers()
        .get(axum::http::header::ORIGIN)
        .is_some_and(|origin| policy.allows(origin));
    let mut response = next.run(request).await;
    if wants_private_network && origin_allowed {
        response.headers_mut().insert(
            HeaderName::from_static("access-control-allow-private-network"),
            HeaderValue::from_static("true"),
        );
    }
    response
}

/// Ingests a diagnostic event emitted by the web app (stream selection,
/// fallback switches, playback errors) into the same structured log the
/// engine writes to, so one file tells the whole story of a session.
async fn client_log(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(payload): Json<ClientLogPayload>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }

    let data = payload
        .data
        .as_ref()
        .map(serde_json::Value::to_string)
        .unwrap_or_default();

    match payload.level.as_str() {
        "error" => tracing::error!(
            target: "client",
            event = %payload.event,
            data = %data,
            "web app report",
        ),
        "warn" => tracing::warn!(
            target: "client",
            event = %payload.event,
            data = %data,
            "web app report",
        ),
        _ => tracing::info!(
            target: "client",
            event = %payload.event,
            data = %data,
            "web app report",
        ),
    }

    StatusCode::OK.into_response()
}

async fn update_status(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    Json(state.updater.status().await).into_response()
}

async fn download_update(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    match state.updater.download().await {
        Ok(status) => Json(status).into_response(),
        Err(error) => bridge_error(StatusCode::BAD_GATEWAY, error),
    }
}

async fn apply_update(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    match state.updater.apply().await {
        Ok(status) => Json(status).into_response(),
        Err(error) => bridge_error(StatusCode::CONFLICT, error),
    }
}

#[derive(Deserialize)]
struct ClientLogPayload {
    level: String,
    event: String,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

/// Discovery endpoint. With pairing enabled, the session token — full
/// control of this Core — is only handed to callers on this same machine
/// (loopback); a remote device (another tailnet machine) gets
/// `pairingRequired` instead and must present a pairing code at /v1/pair to
/// receive its own token. While PAIRING_ENABLED is false, every caller gets
/// the token (pre-pairing behavior).
async fn health(
    State(state): State<BridgeState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    let is_local_caller = !crate::pairing::PAIRING_ENABLED || peer.ip().is_loopback();
    let mut body = json!({
        "name": "cubo-core",
        "version": env!("CARGO_PKG_VERSION"),
        "timeZone": iana_time_zone::get_timezone().ok(),
        "engine": "rqbit",
        "engineVersion": librqbit::version(),
        "webUrl": state.web_origin,
        "transcode": state.transcode.available(),
        // Clients use /v1/sessions (full-length playlists, Core-owned
        // playback state) when this is set.
        "sessions": true,
        // Cubo Player (crates/cubo-player) asks for `native` sessions.
        "nativePlayer": true,
        "pairingRequired": !is_local_caller,
    });
    if is_local_caller {
        body["sessionToken"] = json!(state.token.as_ref());
    }
    Json(body)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairBody {
    code: String,
    #[serde(default)]
    device_name: Option<String>,
}

/// Exchanges a current pairing code (shown by `cubo pair` on the machine
/// running Core) for a long-lived device token.
async fn pair_device(State(state): State<BridgeState>, Json(body): Json<PairBody>) -> Response {
    if !crate::pairing::PAIRING_ENABLED {
        return bridge_error(
            StatusCode::NOT_FOUND,
            "Pairing is not enabled on this Core.".into(),
        );
    }
    let pairing = state.pairing.clone();
    let attempt =
        tokio::task::spawn_blocking(move || pairing.attempt_pair(&body.code, body.device_name))
            .await;
    match attempt {
        Ok(PairAttempt::Accepted(token)) => Json(json!({ "token": token })).into_response(),
        Ok(PairAttempt::Rejected) => bridge_error(
            StatusCode::UNAUTHORIZED,
            "That code is not right or has expired. Run `cubo pair` on the machine running Cubo for a fresh one.".into(),
        ),
        Ok(PairAttempt::Throttled) => bridge_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Wait a minute, then try a fresh code.".into(),
        ),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn system_stats(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    // Sampling CPU takes ~250ms; keep it off the async runtime.
    let download_dir = state.current_download_dir().await;
    let snapshot = tokio::task::spawn_blocking(move || system::snapshot(&download_dir)).await;
    match snapshot {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[derive(Deserialize)]
struct FoldersQuery {
    path: Option<String>,
}

async fn list_folders(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Query(query): Query<FoldersQuery>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let path = query.path;
    match tokio::task::spawn_blocking(move || system::list_folders(path.as_deref())).await {
        Ok(Ok(listing)) => Json(listing).into_response(),
        Ok(Err(error)) => bridge_error(StatusCode::BAD_REQUEST, error),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[derive(Deserialize)]
struct CreateFolderBody {
    parent: String,
    name: String,
}

async fn create_folder(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(body): Json<CreateFolderBody>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    match tokio::task::spawn_blocking(move || system::create_folder(&body.parent, &body.name)).await
    {
        Ok(Ok(folder)) => Json(folder).into_response(),
        Ok(Err(error)) => bridge_error(StatusCode::BAD_REQUEST, error),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheSettingsUpdate {
    max_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheDirectoryUpdate {
    directory: String,
}

#[derive(Deserialize)]
struct TorrentListResponse {
    #[serde(default)]
    torrents: Vec<TorrentListItem>,
}

#[derive(Deserialize)]
struct TorrentListItem {
    id: Option<u64>,
    info_hash: String,
}

async fn library_snapshot(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    Json(state.store.snapshot().await).into_response()
}

async fn record_playback(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(update): Json<PlaybackUpdate>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    // Ticks arrive every ~10 s; echoing the whole library back each time
    // serialized hundreds of items for a response nobody reads.
    match state.store.record_playback(update).await {
        Ok(()) => {
            let maintenance = state.clone();
            tokio::spawn(async move {
                if let Err(error) = apply_download_window(&maintenance).await {
                    tracing::warn!(target: "engine", error = %error, "download window failed");
                }
            });
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn update_watch_later(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(update): Json<WatchLaterUpdate>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    match state.store.update_watch_later(update).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn set_continue_watching(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    method: Method,
    Path(key): Path<String>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    match state.store.set_continue_watching(&key, method == Method::PUT).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn update_cache_settings(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(update): Json<CacheSettingsUpdate>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let _swap = state.cache_swap.write().await;
    let next = update
        .max_bytes
        .clamp(1024 * 1024 * 1024, 1024 * 1024 * 1024 * 1024);
    match state.store.update_cache_limit(next).await {
        Ok(snapshot) => {
            // A lower cap takes effect on the next maintenance pass, which
            // never evicts what a live session is playing.
            Json(snapshot.cache).into_response()
        }
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn update_cache_directory(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(update): Json<CacheDirectoryUpdate>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }

    let _swap = state.cache_swap.write().await;
    if state.is_playback_active() {
        return bridge_error(
            StatusCode::CONFLICT,
            "Pause playback before changing the cache folder.".into(),
        );
    }

    let old_dir = state.current_download_dir().await;
    let new_dir = match prepare_cache_directory(&update.directory, state.store.path(), &old_dir) {
        Ok(path) => path,
        Err(error) => return bridge_error(StatusCode::BAD_REQUEST, error),
    };
    if paths_match(&old_dir, &new_dir) {
        let snapshot = state.store.cache_snapshot().await;
        return Json(json!({
            "maxBytes": snapshot.cache.max_bytes,
            "directory": old_dir.to_string_lossy(),
        }))
        .into_response();
    }

    match system::folder_contains_files(&new_dir) {
        Ok(true) => {
            return bridge_error(
                StatusCode::BAD_REQUEST,
                "That folder already has files. Pick an empty folder.".into(),
            );
        }
        Ok(false) => {}
        Err(error) => return bridge_error(StatusCode::BAD_REQUEST, error),
    }

    if let Err(error) = empty_cache(&state, &old_dir).await {
        return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error);
    }

    match state.store.update_cache_directory(new_dir.clone()).await {
        Ok(snapshot) => {
            // Claim the freshly selected folder so a later startup wipe knows
            // its contents are Cubo's.
            let _ = std::fs::write(new_dir.join(CACHE_CLAIM), b"");
            *state.download_dir.write().await = new_dir.clone();
            tracing::info!(
                target: "engine",
                from = %old_dir.display(),
                to = %new_dir.display(),
                "cache directory changed"
            );
            Json(json!({
                "maxBytes": snapshot.cache.max_bytes,
                "directory": new_dir.to_string_lossy(),
            }))
            .into_response()
        }
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn reset_cache_directory(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }

    let _swap = state.cache_swap.write().await;
    if state.is_playback_active() {
        return bridge_error(
            StatusCode::CONFLICT,
            "Pause playback before changing the cache folder.".into(),
        );
    }

    let old_dir = state.current_download_dir().await;
    let default_dir = &state.default_download_dir;
    if !paths_match(&old_dir, default_dir) {
        if let Err(error) = std::fs::create_dir_all(default_dir) {
            return bridge_error(StatusCode::BAD_REQUEST, error.to_string());
        }
        match cache_dir_is_claimed(default_dir) {
            Ok(true) => {}
            Ok(false) => {
                return bridge_error(
                    StatusCode::BAD_REQUEST,
                    "The default cache folder contains files Cubo does not own.".into(),
                )
            }
            Err(error) => return bridge_error(StatusCode::BAD_REQUEST, error),
        }
        if let Err(error) = empty_cache(&state, &old_dir).await {
            return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error);
        }
        let default_path = default_dir.clone();
        match tokio::task::spawn_blocking(move || wipe_dir_contents(&default_path)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
            Err(error) => {
                return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        }
    }

    match state.store.reset_cache_directory().await {
        Ok(snapshot) => {
            let _ = std::fs::write(default_dir.join(CACHE_CLAIM), b"");
            *state.download_dir.write().await = default_dir.clone();
            Json(json!({
                "maxBytes": snapshot.cache.max_bytes,
                "directory": default_dir.to_string_lossy(),
            }))
            .into_response()
        }
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn cache_status(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let snapshot = state.store.cache_snapshot().await;
    let download_dir = state.current_download_dir().await;
    let free_bytes = system::volume_free_bytes(&download_dir);
    let tight = cache::disk_is_tight(free_bytes);
    state.disk_pressure.store(tight, Ordering::Release);
    match cache_size(&state.sessions, download_dir.clone()).await {
        Ok(used_bytes) => Json(json!({
            "usedBytes": used_bytes,
            "maxBytes": snapshot.cache.max_bytes,
            "directory": download_dir.to_string_lossy(),
            "defaultDirectory": state.default_download_dir.to_string_lossy(),
            "itemCount": snapshot.cache_entries.len(),
            "entries": snapshot.cache_entries,
            "diskFreeBytes": free_bytes,
            "diskReserveBytes": cache::DISK_RESERVE_BYTES,
            "diskPressure": tight,
        }))
        .into_response(),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn delete_cache_item(
    State(state): State<BridgeState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }

    let _cache_operation = state.cache_swap.write().await;
    tracing::info!(target: "engine", id, "viewer deleted a cached source");
    state.sessions.close_torrent(&id).await;

    // rqbit forgets its torrents when the app restarts, so it deleting the
    // torrent is the happy path, not the source of truth. "Unknown torrent"
    // is fine — the recorded file paths get removed from disk either way.
    if let Err(error) = rqbit_delete(&state, &id).await {
        return bridge_error(StatusCode::BAD_GATEWAY, error);
    }

    let snapshot = state.store.cache_snapshot().await;
    let entry_files = snapshot
        .cache_entries
        .iter()
        .find(|entry| {
            entry.info_hash == id
                || entry.torrent_id.map(|value| value.to_string()).as_deref() == Some(id.as_str())
        })
        .map(|entry| entry.files.clone())
        .unwrap_or_default();
    let info_hash = snapshot
        .cache_entries
        .iter()
        .find(|entry| {
            entry.info_hash == id
                || entry.torrent_id.map(|value| value.to_string()).as_deref() == Some(id.as_str())
        })
        .map(|entry| entry.info_hash.as_str())
        .unwrap_or(&id);
    state.sessions.forget_pieces(info_hash);
    let download_dir = state.current_download_dir().await;
    if let Err(error) = remove_entry_files(&download_dir, &entry_files).await {
        return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error);
    }
    if let Err(error) = state.store.remove_cache_entry(&id).await {
        return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error);
    }
    let remaining = state.store.cache_snapshot().await.cache_entries;
    remove_deleted_torrent_trees(&download_dir, &entry_files, &remaining).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn clear_cache(State(state): State<BridgeState>, headers: HeaderMap) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let _cache_operation = state.cache_swap.write().await;
    tracing::info!(target: "engine", "viewer cleared the cache");
    let download_dir = state.current_download_dir().await;
    match empty_cache(&state, &download_dir).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

/// Deletes every torrent rqbit still knows, drops the cache index, and wipes
/// `download_dir`. Used by explicit clear and by a directory swap.
async fn empty_cache(state: &BridgeState, download_dir: &std::path::Path) -> Result<(), String> {
    state.previews.clear().await?;
    state.sessions.close_all().await;
    state.sessions.clear_metadata();
    state.subtitle_matches.lock().await.clear();
    state.catalog.clear();
    state.transcode.clear_cache().await;
    delete_all_torrents(state).await?;
    let download_path = download_dir.to_path_buf();
    tokio::task::spawn_blocking(move || wipe_dir_contents(&download_path))
        .await
        .map_err(|error| error.to_string())??;
    if cache_size(&state.sessions, download_dir.to_path_buf()).await? != 0 {
        return Err("Some video files could not be cleared. Please try again.".into());
    }
    state.store.clear_cache_entries().await?;
    Ok(())
}

/// Asks rqbit to delete a torrent and its files. Returns Ok whether it
/// deleted or simply didn't know the torrent (post-restart orphans).
async fn rqbit_delete(state: &BridgeState, id: &str) -> Result<(), String> {
    let response = state
        .client
        .post(format!(
            "http://127.0.0.1:{}/torrents/{}/delete",
            state.rqbit_port,
            urlencoding::encode(id)
        ))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
        return Ok(());
    }
    // rqbit answers deleting a torrent it does not manage with a 500 ("no
    // such torrent in db"), not a 404. Treating that as a refusal made every
    // entry from before a restart unevictable, so the budget fell on the
    // title just watched instead. Ask whether rqbit knows the torrent at all.
    let status = response.status();
    let lookup = state
        .client
        .get(format!(
            "http://127.0.0.1:{}/torrents/{}",
            state.rqbit_port,
            urlencoding::encode(id)
        ))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if lookup.status() == StatusCode::NOT_FOUND {
        return Ok(());
    }
    Err(format!("rqbit could not delete torrent {id} ({status})"))
}

/// Removes an entry's recorded files from disk and prunes the empty folders
/// they leave behind. Paths outside the download directory are refused.
async fn remove_entry_files(
    download_dir: &std::path::Path,
    files: &[String],
) -> Result<(), String> {
    let download_dir = download_dir.to_path_buf();
    let files = files.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut failures = Vec::new();
        for file in &files {
            let path = std::path::Path::new(file);
            // `starts_with` compares components without collapsing "..", so
            // "<cache>/../../etc/x" would pass it while remove_file resolves
            // the ".." and escapes. Recorded names come from torrent metadata
            // (untrusted); refuse any parent-directory component outright.
            let has_parent_component = path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir));
            if has_parent_component || !path.starts_with(&download_dir) {
                failures.push(format!("refused unsafe cache path {}", path.display()));
                continue;
            }
            if let Err(error) = std::fs::remove_file(path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    failures.push(format!("could not remove {}: {error}", path.display()));
                }
            }
            let mut parent = path.parent();
            while let Some(dir) = parent {
                if dir == download_dir.as_path() {
                    break;
                }
                // remove_dir only succeeds on empty directories, so this
                // stops naturally at folders that still hold other files.
                if std::fs::remove_dir(dir).is_err() {
                    break;
                }
                parent = dir.parent();
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

/// After a torrent drop, wipe that title's top-level folder (or file) if
/// nothing still in the index lives there. rqbit delete can leave sparse
/// siblings that `metadata.len()` still counts against the cache cap.
async fn remove_deleted_torrent_trees(
    download_dir: &std::path::Path,
    deleted_files: &[String],
    remaining: &[store::CacheEntry],
) {
    let download_dir = download_dir.to_path_buf();
    let deleted = deleted_files.to_vec();
    let remaining_files: Vec<String> = remaining
        .iter()
        .flat_map(|entry| entry.files.iter().cloned())
        .collect();
    let _ = tokio::task::spawn_blocking(move || {
        wipe_unclaimed_roots(&download_dir, &deleted, &remaining_files);
    })
    .await;
}

fn wipe_unclaimed_roots(
    download_dir: &std::path::Path,
    deleted_files: &[String],
    remaining_files: &[String],
) {
    let mut roots = HashSet::new();
    for file in deleted_files {
        if let Some(root) = cache_root_of(download_dir, std::path::Path::new(file)) {
            roots.insert(root);
        }
    }
    for root in roots {
        let claimed = remaining_files
            .iter()
            .any(|path| std::path::Path::new(path).starts_with(&root));
        if claimed {
            continue;
        }
        if root.is_dir() {
            let _ = std::fs::remove_dir_all(&root);
        } else {
            let _ = std::fs::remove_file(&root);
        }
    }
}

fn cache_root_of(
    download_dir: &std::path::Path,
    file: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let relative = file.strip_prefix(download_dir).ok()?;
    let first = relative.components().next()?;
    Some(download_dir.join(first))
}

/// Marker written into folders Cubo owns. Clearing the cache wipes its
/// contents, so it must never run on a folder that could hold user files.
const CACHE_CLAIM: &str = ".cubo-cache";

/// A folder is safe to wipe when it carries our claim marker (Cubo owns its
/// whole contents) or when it is empty and can be claimed now.
fn cache_dir_is_claimed(dir: &std::path::Path) -> Result<bool, String> {
    let mut marker = false;
    let mut foreign = false;
    let entries = std::fs::read_dir(dir).map_err(|error| error.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry.file_name() == CACHE_CLAIM {
            marker = true;
        } else {
            foreign = true;
        }
    }
    Ok(marker || !foreign)
}

fn wipe_dir_contents(dir: &std::path::Path) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = std::fs::read_dir(dir).map_err(|error| error.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = result {
            return Err(format!("could not remove {}: {error}", path.display()));
        }
    }
    Ok(())
}

/// Logs when Core's async workers fall behind: a one-second timer firing
/// late means something blocked them, and every request, session and
/// torrent waits with it. On 2026-11-04 a session took 24 s to reuse a
/// torrent rqbit already had while the web app's library read took 8 s,
/// and nothing in the log said why.
async fn runtime_watchdog() {
    const TICK: Duration = Duration::from_secs(1);
    loop {
        let started = std::time::Instant::now();
        tokio::time::sleep(TICK).await;
        let late = started.elapsed().saturating_sub(TICK);
        if late >= Duration::from_secs(1) {
            tracing::warn!(target: "engine", late_ms = late.as_millis() as u64, "async runtime stalled");
        }
    }
}

/// How often to look for titles that have settled and can shrink.
const TRIM_EVERY: Duration = Duration::from_secs(10 * 60);

async fn cache_maintenance_loop(state: BridgeState) {
    // Not right away: whoever just started Core wants to watch something.
    let mut trim_at = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if tokio::time::Instant::now() >= trim_at {
            state.previews.enforce_cache_limit(None).await;
            trim_settled(&state, store::now_millis()).await;
            trim_at = tokio::time::Instant::now() + TRIM_EVERY;
        }
        if let Err(error) = enforce_cache_limit(&state).await {
            tracing::warn!(target: "engine", error = %error, "cache maintenance failed");
        }
        if let Err(error) = apply_download_window(&state).await {
            tracing::warn!(target: "engine", error = %error, "download window failed");
        }
    }
}

/// Whether a second Core is running. Cores released before trimming existed do
/// not mark what they use (`SessionManager::claim`), and a hole shows through
/// files they have open. So nothing is trimmed next to another Core.
async fn beside_another_core(state: &BridgeState) -> bool {
    let Some(port) = state.other_core else {
        return false;
    };
    let connect = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    matches!(tokio::time::timeout(Duration::from_secs(1), connect).await, Ok(Ok(_)))
}

/// Shrinks titles nobody has watched for a while to what is still needed of
/// them (see `trim`), without waiting for the budget to run out.
async fn trim_settled(state: &BridgeState, now: u64) {
    if beside_another_core(state).await {
        return;
    }
    let _cache_operation = state.cache_swap.read().await;
    let data = state.store.snapshot().await;
    let unfinished = cache::unfinished_keys(&data.history, now);
    for entry in &data.cache_entries {
        let Some(key) = entry.media_key.as_deref() else {
            continue;
        };
        state
            .sessions
            .trim(&entry.info_hash, &entry.files, |file, only| {
                trim::item_for_file(&data.history, key, only, file)
                    .filter(|item| now.saturating_sub(item.last_watched_at) >= trim::SETTLED_MS)
                    .map(|item| trim::need_of(item, &unfinished))
            })
            .await;
    }
}

async fn enforce_cache_limit(state: &BridgeState) -> Result<(), String> {
    let _cache_operation = state.cache_swap.read().await;
    let snapshot = state.store.cache_snapshot().await;
    let download_dir = state.current_download_dir().await;
    let free_bytes = system::volume_free_bytes(&download_dir);
    let mut tight = cache::disk_is_tight(free_bytes);
    state.disk_pressure.store(tight, Ordering::Release);

    let mut used_bytes = cache_size(&state.sessions, download_dir.clone()).await?;
    let over_budget = used_bytes > snapshot.cache.max_bytes;
    if !over_budget && !tight {
        state
            .sessions
            .release_idle_handles(&snapshot.cache_entries)
            .await;
        return Ok(());
    }

    // The file an open session plays is never evicted, even after the
    // session failed: the player recovers on the same source. The budget
    // applies to everything else, least recently used first, with titles
    // the viewer is part-way through last. While Cubo is within its own
    // budget, a tight disk (someone else's files) does not take those
    // unless the volume is about to run out. A closed session's file is
    // otherwise ordinary cache.
    let history = state.store.snapshot().await.history;
    let unfinished = cache::unfinished_keys(&history, store::now_millis());
    let is_unfinished = |entry: &store::CacheEntry| {
        entry.media_key.as_ref().is_some_and(|key| unfinished.contains(key))
    };
    let mut critical = cache::disk_is_critical(free_bytes);
    let mut deleted_files: Vec<String> = Vec::new();
    let mut eviction_guards = Vec::new();
    let mut entries = snapshot.cache_entries;
    entries.sort_by_key(|entry| (is_unfinished(entry), entry.last_accessed_at));

    // Shrinking comes first: a title cut to its opening frees nearly as much
    // as deleting it, and still starts at once.
    let may_trim = (used_bytes > snapshot.cache.max_bytes || tight) && !beside_another_core(state).await;
    for entry in entries.iter().filter(|_| may_trim) {
        if used_bytes <= snapshot.cache.max_bytes && !tight {
            break;
        }
        let key = entry.media_key.as_deref().unwrap_or_default();
        let freed = state
            .sessions
            .trim(&entry.info_hash, &entry.files, |file, only| {
                match trim::item_for_file(&history, key, only, file) {
                    Some(item) => Some(trim::need_of(item, &unfinished)),
                    // The viewer is part-way through something in here, and
                    // the name does not say what: leave it whole.
                    None if is_unfinished(entry) => None,
                    None => Some(trim::Need::Opening),
                }
            })
            .await;
        if freed > 0 {
            used_bytes = cache_size(&state.sessions, download_dir.clone()).await?;
            let free_bytes = system::volume_free_bytes(&download_dir);
            tight = cache::disk_is_tight(free_bytes);
            critical = cache::disk_is_critical(free_bytes);
        }
    }

    for entry in entries {
        if used_bytes <= snapshot.cache.max_bytes && !tight {
            break;
        }
        // Eviction and trimming must agree on reservations. A source
        // skipped while handing off to the player must not be deleted
        // in its entirety by the second pass.
        if is_unfinished(&entry) && used_bytes <= snapshot.cache.max_bytes && !critical {
            continue;
        }
        let Some(guard) = state.sessions.reserve_eviction(&entry.info_hash).await else {
            continue;
        };
        // A trim detaches the torrent and clears its numeric id in the
        // store. The hash still identifies this entry throughout the pass.
        let id = &entry.info_hash;
        // Delete through rqbit when it still knows the torrent, and always
        // remove the recorded files — after a restart only the files exist.
        if !guard.needs_rqbit_delete || rqbit_delete(state, id).await.is_ok() {
            tracing::info!(
                target: "engine",
                info_hash = %entry.info_hash,
                used_bytes,
                max_bytes = snapshot.cache.max_bytes,
                disk_tight = tight,
                "cache eviction removed a source"
            );
            state.sessions.forget_pieces(&entry.info_hash);
            if let Err(error) = remove_entry_files(&download_dir, &entry.files).await {
                tracing::warn!(target: "engine", error = %error, id, "cache eviction could not remove files");
                continue;
            }
            deleted_files.extend(entry.files.iter().cloned());
            eviction_guards.push(guard);
            state.store.remove_cache_entry(id).await?;
            used_bytes = cache_size(&state.sessions, download_dir.clone()).await?;
            let free_bytes = system::volume_free_bytes(&download_dir);
            tight = cache::disk_is_tight(free_bytes);
            critical = cache::disk_is_critical(free_bytes);
        } else {
            state.sessions.cancel_eviction(guard, id).await;
        }
    }

    state.disk_pressure.store(tight, Ordering::Release);
    if !deleted_files.is_empty() {
        let remaining = state.store.cache_snapshot().await.cache_entries;
        remove_deleted_torrent_trees(&download_dir, &deleted_files, &remaining).await;
        // Directory cleanup can remove sparse siblings. Reconcile from disk
        // instead of trusting estimated freed bytes.
        used_bytes = cache_size(&state.sessions, download_dir.clone()).await?;
    }
    drop(eviction_guards);

    if used_bytes <= snapshot.cache.max_bytes || state.sessions.has_live_sessions() {
        return Ok(());
    }

    // Still over with nothing playing: untracked leftovers (files the index
    // never recorded). Never remove a root still in the cache index, even if
    // rqbit refused to delete it. Recently written files are skipped.
    let tracked_roots: HashSet<PathBuf> = state
        .store
        .cache_snapshot()
        .await
        .cache_entries
        .iter()
        .flat_map(|entry| &entry.files)
        .filter_map(|file| {
            std::path::Path::new(file)
                .strip_prefix(&download_dir)
                .ok()?
                .components()
                .next()
                .map(|component| download_dir.join(component))
        })
        .collect();
    let max_bytes = snapshot.cache.max_bytes;
    tokio::task::spawn_blocking(move || reclaim_untracked(&download_dir, max_bytes, &tracked_roots))
        .await
        .map_err(|error| error.to_string())?
}

/// Only playback sessions and prefetch warm-ups may transfer. Cached torrents
/// pause when idle, so they cannot keep downloading or uploading in the
/// background. Everything pauses when the disk is nearly full.
async fn apply_download_window(state: &BridgeState) -> Result<(), String> {
    let download_dir = state.current_download_dir().await;
    let critical = cache::disk_is_critical(system::volume_free_bytes(&download_dir));
    if critical {
        state.sessions.fail_downloading(
            "disk_full",
            "Cubo's cache disk is almost full. Free disk space before trying playback again.",
        );
    }
    state.sessions.apply_download_window(critical).await;
    Ok(())
}

fn reclaim_untracked(
    dir: &std::path::Path,
    max_bytes: u64,
    tracked_roots: &HashSet<PathBuf>,
) -> Result<(), String> {
    let mut used_bytes = directory_size(dir).map_err(|error| error.to_string())?;
    let mut items: Vec<(std::path::PathBuf, std::time::SystemTime)> = std::fs::read_dir(dir)
        .map_err(|error| error.to_string())?
        .flatten()
        .filter(|entry| entry.file_name() != CACHE_CLAIM && entry.file_name() != ".cubo-pieces")
        .filter(|entry| !tracked_roots.contains(&entry.path()))
        .filter_map(|entry| {
            let modified = entry.metadata().and_then(|meta| meta.modified()).ok()?;
            Some((entry.path(), modified))
        })
        .collect();
    items.sort_by_key(|(_, modified)| *modified);
    let grace_floor = std::time::SystemTime::now()
        .checked_sub(UNTRACKED_GRACE)
        .unwrap_or(std::time::UNIX_EPOCH);

    for (path, modified) in items {
        if used_bytes <= max_bytes {
            return Ok(());
        }
        if modified > grace_floor {
            continue;
        }
        let freed = if path.is_dir() {
            directory_size(&path).unwrap_or(0)
        } else {
            path.metadata()
                .map(|meta| allocated_bytes(&meta))
                .unwrap_or(0)
        };
        let _ = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        used_bytes = used_bytes.saturating_sub(freed);
    }
    Ok(())
}

async fn delete_all_torrents(state: &BridgeState) -> Result<(), String> {
    let response = state
        .client
        .get(format!("http://127.0.0.1:{}/torrents", state.rqbit_port))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let list = response
        .json::<TorrentListResponse>()
        .await
        .map_err(|error| error.to_string())?;
    // Attempt every torrent, but never report success while a failed writer
    // may still own files or refill the directory.
    let mut failures = Vec::new();
    for torrent in list.torrents {
        let id = torrent
            .id
            .map(|value| value.to_string())
            .unwrap_or(torrent.info_hash);
        if let Err(error) = rqbit_delete(state, &id).await {
            failures.push(error);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

async fn cache_size(sessions: &SessionManager, download_dir: PathBuf) -> Result<u64, String> {
    let handles = sessions.managed_torrents();
    tokio::task::spawn_blocking(move || {
        // Anonymous playback files survive neither crashes nor process
        // exit. They still occupy real blocks while watching.
        let scratch: u64 = handles
            .iter()
            .filter_map(|handle| handle.stream_window_metadata())
            .map(|meta| allocated_bytes(&meta))
            .sum();
        directory_size(&download_dir).map(|bytes| bytes.saturating_add(scratch))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

fn directory_size(path: &std::path::Path) -> std::io::Result<u64> {
    let mut size = 0;
    if !path.exists() {
        return Ok(0);
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            size += directory_size(&entry.path())?;
        } else {
            size += allocated_bytes(&metadata);
        }
    }
    Ok(size)
}

/// Return physical space consumed where the platform exposes it. Torrent
/// downloads are commonly sparse files, so logical length can greatly
/// overstate the cache and make the limit appear broken. Fall back to length
/// on platforms without allocated-block metadata.
#[cfg(unix)]
fn allocated_bytes(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.blocks().saturating_mul(512)
}

#[cfg(not(unix))]
fn allocated_bytes(metadata: &std::fs::Metadata) -> u64 {
    metadata.len()
}

/// `/api/*` is Core's catalog/stream/subtitle proxies. Everything else is
/// the Vite app: debug proxies the local dev server (including HMR sockets);
/// release serves the embedded `dist`.
async fn web_fallback(
    State(state): State<BridgeState>,
    request: axum::extract::Request,
) -> Response {
    if request.uri().path().starts_with("/api/") {
        return crate::catalog::proxy(&state.client, &state.catalog, request).await;
    }

    let Some(web_origin) = state.web_origin.clone() else {
        return crate::web_static::serve(request.uri().path(), request.headers());
    };

    let is_socket_upgrade = request
        .headers()
        .get(axum::http::header::UPGRADE)
        .is_some_and(|value| value == "websocket");
    if is_socket_upgrade {
        let (mut parts, body) = request.into_parts();
        return match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            Ok(upgrade) => proxy_web_socket(
                web_origin,
                upgrade,
                axum::extract::Request::from_parts(parts, body),
            ),
            Err(_) => StatusCode::BAD_REQUEST.into_response(),
        };
    }

    proxy_web_app(state, web_origin, request).await
}

async fn proxy_web_app(
    state: BridgeState,
    web_origin: Arc<str>,
    request: axum::extract::Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let upstream_url = format!("{}{path}", web_origin);
    let mut upstream = state.client.request(parts.method, upstream_url);

    for (name, value) in &parts.headers {
        if !is_hop_by_hop(name.as_str()) && name.as_str() != "host" {
            upstream = upstream.header(name, value);
        }
    }

    let body = match to_bytes(body, WEB_PROXY_BODY_LIMIT).await {
        Ok(body) => body,
        Err(error) => return bridge_error(StatusCode::PAYLOAD_TOO_LARGE, error.to_string()),
    };
    if !body.is_empty() {
        upstream = upstream.body(body);
    }

    match upstream.timeout(WEB_PROXY_TIMEOUT).send().await {
        Ok(response) => proxy_web_response(response),
        Err(error) => bridge_error(StatusCode::BAD_GATEWAY, error.to_string()),
    }
}

fn proxy_web_socket(
    web_origin: Arc<str>,
    web_socket: WebSocketUpgrade,
    request: axum::extract::Request,
) -> Response {
    let mut upstream_url = match reqwest::Url::parse(web_origin.as_ref()) {
        Ok(url) => url,
        Err(error) => return bridge_error(StatusCode::BAD_GATEWAY, error.to_string()),
    };
    let scheme = if upstream_url.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    if upstream_url.set_scheme(scheme).is_err() {
        return bridge_error(StatusCode::BAD_GATEWAY, "invalid web socket scheme".into());
    }
    upstream_url.set_path(request.uri().path());
    upstream_url.set_query(request.uri().query());

    web_socket.on_upgrade(move |socket| relay_web_socket(socket, upstream_url.to_string()))
}

async fn relay_web_socket(client: WebSocket, upstream_url: String) {
    let Ok((upstream, _)) = tokio_tungstenite::connect_async(upstream_url).await else {
        return;
    };
    let (mut client_sender, mut client_receiver) = client.split();
    let (mut upstream_sender, mut upstream_receiver) = upstream.split();

    loop {
        tokio::select! {
            client_message = client_receiver.next() => {
                let Some(Ok(message)) = client_message else { break };
                let close = matches!(message, AxumMessage::Close(_));
                if let Some(message) = to_upstream_message(message) {
                    if upstream_sender.send(message).await.is_err() { break; }
                }
                if close { break; }
            }
            upstream_message = upstream_receiver.next() => {
                let Some(Ok(message)) = upstream_message else { break };
                let close = matches!(message, TungsteniteMessage::Close(_));
                if let Some(message) = to_client_message(message) {
                    if client_sender.send(message).await.is_err() { break; }
                }
                if close { break; }
            }
        }
    }
}

fn to_upstream_message(message: AxumMessage) -> Option<TungsteniteMessage> {
    match message {
        AxumMessage::Text(value) => Some(TungsteniteMessage::Text(value.to_string().into())),
        AxumMessage::Binary(value) => Some(TungsteniteMessage::Binary(value)),
        AxumMessage::Ping(value) => Some(TungsteniteMessage::Ping(value)),
        AxumMessage::Pong(value) => Some(TungsteniteMessage::Pong(value)),
        AxumMessage::Close(_) => Some(TungsteniteMessage::Close(None)),
    }
}

fn to_client_message(message: TungsteniteMessage) -> Option<AxumMessage> {
    match message {
        TungsteniteMessage::Text(value) => Some(AxumMessage::Text(value.to_string().into())),
        TungsteniteMessage::Binary(value) => Some(AxumMessage::Binary(value)),
        TungsteniteMessage::Ping(value) => Some(AxumMessage::Ping(value)),
        TungsteniteMessage::Pong(value) => Some(AxumMessage::Pong(value)),
        TungsteniteMessage::Close(_) => Some(AxumMessage::Close(None)),
        TungsteniteMessage::Frame(_) => None,
    }
}

/// Skip windows for the playing file: named container chapters first (exact,
/// free, per-release), then TheIntroDB and IntroDB crowd data to fill gaps.
/// Chapters come from the probe the playback session already ran, so this is
/// usually a cache hit by the time the player asks.
async fn skip_segments(
    State(state): State<BridgeState>,
    Query(query): Query<SkipSegmentsQuery>,
    headers: HeaderMap,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }

    let mut duration = None;
    let mut intro: Option<(SkipSegment, &'static str)> = None;
    let mut credits: Option<(SkipSegment, &'static str)> = None;

    let key = format!("{}:{}", query.torrent, query.file);
    let probe = 'probe: {
        if let Some(probe) = state.transcode.cached_probe(&key).await {
            break 'probe Some(probe);
        }
        let input_url = format!(
            "http://127.0.0.1:{}/torrents/{}/stream/{}",
            state.rqbit_port, query.torrent, query.file
        );
        match state.transcode.probe(&input_url).await {
            Ok(probe) => {
                state.transcode.remember_probe(&key, probe.clone()).await;
                Some(probe)
            }
            Err(error) => {
                tracing::info!(target: "skip-segments", %error, "chapter probe failed");
                None
            }
        }
    };
    if let Some(probe) = &probe {
        duration = probe.duration_seconds;
        let (found_intro, found_credits) =
            chapter_skip_segments(&probe.chapters, duration.unwrap_or(0.0));
        if let Some(segment) = found_intro {
            intro = Some((segment, "chapters"));
        }
        if let Some(segment) = found_credits {
            credits = Some((segment, "chapters"));
        }
    }

    let mut remote = fill_remote_skip_segments(&state.client, &query, duration).await;
    if let (Some(probe), Some(total)) = (&probe, duration) {
        for section in remote.iter_mut().filter(|section| section.kind == "credits") {
            if let Some(aligned) =
                align_credits_to_chapters(section.segment, &probe.chapters, total)
            {
                tracing::info!(
                    target: "skip-segments",
                    source = section.source,
                    crowd_start = section.segment.start,
                    aligned_start = aligned.start,
                    "crowd credits moved to the file's credits chapter"
                );
                section.segment = aligned;
                section.source = "chapters";
            }
        }
    }
    if let Some(probe) = &probe {
        for section in remote.iter_mut().filter(|section| section.kind == "intro") {
            if let Some(aligned) = align_intro_to_chapters(section.segment, &probe.chapters) {
                tracing::info!(
                    target: "skip-segments",
                    source = section.source,
                    crowd_start = section.segment.start,
                    crowd_end = section.segment.end,
                    aligned_start = aligned.start,
                    aligned_end = aligned.end,
                    "crowd intro moved to the file's intro chapter"
                );
                section.segment = aligned;
                section.source = "chapters";
            }
        }
    }
    if intro.is_none() {
        if let Some(found) = remote.iter().find(|s| s.kind == "intro") {
            intro = Some((found.segment, found.source));
        }
    }
    if credits.is_none() {
        if let Some(found) = remote.iter().find(|s| s.kind == "credits") {
            credits = Some((found.segment, found.source));
        }
    }

    // A mismatched cut (extended/director's) can hand back timestamps past
    // the end of this file — drop anything obviously impossible. Credits
    // legitimately sit in the last percent of a file, so the bound is the
    // file's own end, not a fraction of it.
    let plausible = |segment: SkipSegment| {
        duration.is_none_or(|total| segment.start < total) && segment.end > 0.0
    };

    let segment_json = |segment: Option<(SkipSegment, &'static str)>| {
        segment
            .filter(|(segment, _)| plausible(*segment))
            .map(|(segment, source)| {
                json!({
                    "start": segment.start,
                    // f64::MAX means the source said "runs to the end".
                    "end": if segment.end == f64::MAX {
                        serde_json::Value::Null
                    } else {
                        json!(segment.end)
                    },
                    "source": source,
                })
            })
    };

    // Dev overlay data: every chapter the file declares, then remote
    // sections for kinds the container didn't carry (recap, preview, …).
    let mut sections: Vec<serde_json::Value> = Vec::new();
    let mut covered: Vec<&'static str> = Vec::new();
    if let Some(probe) = &probe {
        for section in chapter_sections(&probe.chapters) {
            covered.push(section.kind);
            sections.push(json!({
                "start": section.start,
                "end": section.end,
                "kind": section.kind,
                "label": section.label,
                "source": "chapters",
            }));
        }
    }
    // Interior chapter boundaries are the file's own structural cut points
    // (the trivial file start/end don't count). Display-only crowd sections
    // — recap, preview, post-credits — are only trusted against a chaptered
    // file when they land on a real boundary; a "recap" that fits none
    // describes a different cut. Intro/credits stay unverified: they drive
    // the skip actions and crowd coverage beats caution there.
    let boundaries: Vec<f64> = probe
        .as_ref()
        .map(|p| {
            p.chapters
                .iter()
                .flat_map(|c| [c.start_seconds, c.end_seconds])
                .filter(|at| *at > 5.0 && duration.is_none_or(|total| *at < total - 5.0))
                .collect()
        })
        .unwrap_or_default();
    for section in &remote {
        if covered.contains(&section.kind) || !plausible(section.segment) {
            continue;
        }
        if !boundaries.is_empty() && section.kind != "intro" && section.kind != "credits" {
            let end = if section.segment.end == f64::MAX {
                duration.unwrap_or(f64::MAX)
            } else {
                section.segment.end
            };
            let verified = boundaries.iter().any(|b| {
                (b - section.segment.start).abs() <= 5.0
                    || (end.is_finite() && (b - end).abs() <= 5.0)
            });
            if !verified {
                continue;
            }
        }
        covered.push(section.kind);
        sections.push(json!({
            "start": section.segment.start,
            "end": if section.segment.end == f64::MAX {
                serde_json::Value::Null
            } else {
                json!(section.segment.end)
            },
            "kind": section.kind,
            "label": section.label,
            "source": section.source,
        }));
    }

    Json(json!({
        "intro": segment_json(intro),
        "credits": segment_json(credits),
        "sections": sections,
        "durationSeconds": duration,
    }))
    .into_response()
}

struct RemoteSection {
    segment: SkipSegment,
    kind: &'static str,
    label: &'static str,
    source: &'static str,
}

/// Crowd-sourced sections: TheIntroDB (TMDB-keyed, movies + episodes) first,
/// IntroDB (IMDb-keyed, confidence-voted) second. Each kind keeps the first
/// answer — TheIntroDB is the better-keyed, broader dataset.
async fn fill_remote_skip_segments(
    client: &reqwest::Client,
    query: &SkipSegmentsQuery,
    duration_seconds: Option<f64>,
) -> Vec<RemoteSection> {
    let mut sections: Vec<RemoteSection> = Vec::new();

    if let Some(tmdb_id) = query.tmdb {
        let url = theintrodb_media_url(tmdb_id, query, duration_seconds);
        if let Ok(response) = client
            .get(&url)
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            if let Ok(body) = response.json::<serde_json::Value>().await {
                for (key, kind, label) in [
                    ("intro", "intro", "Intro"),
                    ("recap", "recap", "Recap"),
                    ("credits", "credits", "Credits"),
                    ("preview", "preview", "Preview"),
                ] {
                    let Some(list) = body.get(key).and_then(|value| value.as_array()) else {
                        continue;
                    };
                    let found = list.iter().find_map(theintrodb_segment);
                    if let Some(segment) = found {
                        sections.push(RemoteSection {
                            segment,
                            kind,
                            label,
                            source: "theintrodb",
                        });
                    }
                }
            }
        }
    }

    let Some(imdb_id) = query.imdb.as_deref().filter(|id| id.starts_with("tt")) else {
        return sections;
    };
    let mut url = format!("https://api.introdb.app/segments?imdb_id={imdb_id}");
    if query.media_type == "tv" {
        if let (Some(season), Some(episode)) = (query.season, query.episode) {
            url.push_str(&format!("&season={season}&episode={episode}"));
        }
    } else {
        url.push_str("&is_movie=true");
    }
    if let Ok(response) = client
        .get(&url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        if let Ok(body) = response.json::<serde_json::Value>().await {
            for (key, kind, label) in [
                ("intro", "intro", "Intro"),
                ("recap", "recap", "Recap"),
                ("outro", "credits", "Credits"),
                ("post_credits", "postcredits", "Post-credits"),
            ] {
                // TheIntroDB is preferred — skip kinds it already provided.
                if sections.iter().any(|section| section.kind == kind) {
                    continue;
                }
                let found = body.get(key).and_then(|entry| {
                    let start = entry.get("start_sec")?.as_f64()?;
                    let end = entry
                        .get("end_sec")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(f64::MAX);
                    (start >= 0.0 && end > start).then_some(SkipSegment { start, end })
                });
                if let Some(segment) = found {
                    sections.push(RemoteSection {
                        segment,
                        kind,
                        label,
                        source: "introdb",
                    });
                }
            }
        }
    }

    sections
}

/// TheIntroDB v4 `GET /media`. TVDB is its identity, but it resolves a TMDB
/// id server-side, TMDB's own season/episode numbering included, so no
/// `mapping` is needed. The file's duration picks the release version
/// (theatrical, extended…) closest to this copy; with none within five
/// minutes the API falls back to the most-submitted one.
fn theintrodb_media_url(
    tmdb_id: u64,
    query: &SkipSegmentsQuery,
    duration_seconds: Option<f64>,
) -> String {
    let mut url = format!("https://api.theintrodb.org/v4/media?tmdb_id={tmdb_id}");
    if query.media_type == "tv" {
        if let (Some(season), Some(episode)) = (query.season, query.episode) {
            url.push_str(&format!("&season={season}&episode={episode}"));
        }
    }
    let duration = duration_seconds.filter(|seconds| seconds.is_finite() && *seconds > 0.0);
    if let Some(seconds) = duration {
        url.push_str(&format!("&duration_ms={}", (seconds * 1000.0).round() as u64));
    }
    url
}

/// One TheIntroDB timestamp. A null start means "from the very beginning"
/// (a cold-open-free intro), a null end "runs to the end of the media".
fn theintrodb_segment(entry: &serde_json::Value) -> Option<SkipSegment> {
    let start = match entry.get("start_ms")? {
        serde_json::Value::Null => 0.0,
        value => value.as_f64()? / 1000.0,
    };
    let end = entry
        .get("end_ms")
        .and_then(|value| value.as_f64())
        .map(|ms| ms / 1000.0)
        .unwrap_or(f64::MAX);
    (start >= 0.0 && end > start).then_some(SkipSegment { start, end })
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleMatchInfo {
    video_hash: String,
    video_size: u64,
    filename: String,
}

/// Release-matching data for external subtitles. OpenSubtitles hashes
/// identify the EXACT release, so a matched track is synced by construction
/// instead of being timed against whatever copy its author used — the root
/// cause of badly-synced subs when matching by IMDb ID alone.
async fn torrent_subtitle_match(
    State(state): State<BridgeState>,
    Path((id, file_index)): Path<(String, usize)>,
    headers: HeaderMap,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let key = format!("{id}:{file_index}");
    if let Some(hit) = state.subtitle_matches.lock().await.get(&key) {
        return Json(hit.clone()).into_response();
    }

    // File metadata from rqbit. Some responses keep details under "details",
    // others at the top level; accept both, like add_torrent does.
    let details = match state
        .client
        .get(format!(
            "http://127.0.0.1:{}/torrents/{id}",
            state.rqbit_port
        ))
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => return bridge_error(StatusCode::BAD_GATEWAY, error.to_string()),
    };
    if !details.status().is_success() {
        return bridge_error(
            StatusCode::NOT_FOUND,
            format!("torrent {id} is not known to this Core"),
        );
    }
    let parsed = match details.json::<serde_json::Value>().await {
        Ok(value) => value,
        Err(error) => return bridge_error(StatusCode::BAD_GATEWAY, error.to_string()),
    };
    let files = parsed
        .pointer("/files")
        .or_else(|| parsed.pointer("/details/files"))
        .and_then(serde_json::Value::as_array);
    let Some(files) = files else {
        return bridge_error(StatusCode::BAD_GATEWAY, "torrent has no file list".into());
    };
    let Some(file) = files.get(file_index) else {
        return bridge_error(StatusCode::NOT_FOUND, "file index out of range".into());
    };
    let Some(filename) = file.get("name").and_then(serde_json::Value::as_str) else {
        return bridge_error(StatusCode::BAD_GATEWAY, "torrent file has no name".into());
    };
    let Some(size) = file.get("length").and_then(serde_json::Value::as_u64) else {
        return bridge_error(StatusCode::BAD_GATEWAY, "torrent file has no length".into());
    };

    let stream_url = format!(
        "http://127.0.0.1:{}/torrents/{id}/stream/{file_index}",
        state.rqbit_port
    );
    let hash = match release_hash(&state.client, &stream_url, size).await {
        Ok(hash) => hash,
        Err(error) => return bridge_error(StatusCode::BAD_GATEWAY, error),
    };

    let info = SubtitleMatchInfo {
        video_hash: format!("{hash:016x}"),
        video_size: size,
        filename: filename.to_owned(),
    };
    {
        let mut cached = state.subtitle_matches.lock().await;
        if cached.len() >= 16 {
            cached.clear();
        }
        cached.insert(key, info.clone());
    }
    Json(info).into_response()
}

const RELEASE_HASH_CHUNK: u64 = 65_536;

/// OpenSubtitles movie hash: the file size plus wrapped u64 sums over both
/// edge 64 KiB chunks. Reads go through rqbit's ranged stream endpoint, so
/// the tail is pulled from peers on demand — this works even while the
/// torrent is still downloading, and piece verification guarantees the bytes
/// are the real release's.
async fn release_hash(
    client: &reqwest::Client,
    stream_url: &str,
    size: u64,
) -> Result<u64, String> {
    if size < RELEASE_HASH_CHUNK * 2 {
        return Err("file too small for release hashing".into());
    }
    let head = read_stream_range(client, stream_url, 0, RELEASE_HASH_CHUNK - 1).await?;
    let tail = read_stream_range(client, stream_url, size - RELEASE_HASH_CHUNK, size - 1).await?;
    combine_release_hash(size, &head, &tail)
}

/// OpenSubtitles hash arithmetic over the two edge chunks: seed with the
/// file size, then wrapped-add every little-endian u64 word.
fn combine_release_hash(size: u64, head: &[u8], tail: &[u8]) -> Result<u64, String> {
    if head.len() as u64 != RELEASE_HASH_CHUNK || tail.len() as u64 != RELEASE_HASH_CHUNK {
        return Err("short read while hashing".into());
    }
    let mut hash = size;
    for chunk in [head, tail] {
        for word in chunk.chunks_exact(8) {
            hash = hash.wrapping_add(u64::from_le_bytes(word.try_into().expect("8 bytes")));
        }
    }
    Ok(hash)
}

async fn read_stream_range(
    client: &reqwest::Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
) -> Result<Bytes, String> {
    let response = client
        .get(url)
        .header(RANGE, format!("bytes={start}-{end_inclusive}"))
        .timeout(Duration::from_secs(45))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("stream range read failed ({})", response.status()));
    }
    response.bytes().await.map_err(|error| error.to_string())
}

async fn create_session(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(request): Json<CreateSessionRequest>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let download_dir = state.current_download_dir().await;
    if cache::disk_is_critical(system::volume_free_bytes(&download_dir)) {
        return bridge_error(
            StatusCode::INSUFFICIENT_STORAGE,
            "Cubo's cache disk is almost full. Free disk space before trying playback again."
                .into(),
        );
    }
    let session = state.sessions.create(request);
    (StatusCode::CREATED, Json(state.sessions.status(&session))).into_response()
}

/// Warms a source the viewer is likely to open next (the next episode, the
/// title on screen) so its session starts in about a second. Returns at once.
async fn prefetch_source(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(request): Json<CreateSessionRequest>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let download_dir = state.current_download_dir().await;
    if cache::disk_is_critical(system::volume_free_bytes(&download_dir)) {
        return StatusCode::NO_CONTENT.into_response();
    }
    // A 204 leaves the player's next-episode timer free to retry. A 202
    // would suppress the next request for ten minutes, even on timeout.
    if request.next_for_session.as_deref().is_some_and(|id| {
        state.sessions.get(id).is_none_or(|session| !session.can_warm_next())
    }) {
        return StatusCode::NO_CONTENT.into_response();
    }
    state.sessions.prefetch(request);
    StatusCode::ACCEPTED.into_response()
}

async fn session_status(
    State(state): State<BridgeState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    match state.sessions.get(&id) {
        Some(session) => {
            session.touch();
            Json(state.sessions.status(&session)).into_response()
        }
        None => bridge_error(StatusCode::NOT_FOUND, "playback session not found".into()),
    }
}

async fn close_session(
    State(state): State<BridgeState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    state.sessions.close(&id, "player closed it").await;
    StatusCode::NO_CONTENT.into_response()
}

/// `navigator.sendBeacon` cannot set headers, so page unload closes the
/// session with the token in the query string.
async fn close_session_beacon(
    State(state): State<BridgeState>,
    Path(id): Path<String>,
    Query(query): Query<StreamQuery>,
) -> Response {
    if !is_valid_token(&state, &query.token) {
        return unauthorized();
    }
    state.sessions.close(&id, "page closed").await;
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeartbeatBody {
    position_seconds: f64,
    #[serde(default)]
    playing: bool,
}

async fn session_heartbeat(
    State(state): State<BridgeState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<HeartbeatBody>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    match state.sessions.get(&id) {
        Some(session) => {
            let backup_at = state.sessions.heartbeat(&session, body.position_seconds, body.playing);
            // What is on disk, in movie time, for the player's download bar.
            let ranges: Vec<[f64; 2]> = state
                .sessions
                .available_ranges(&session)
                .into_iter()
                .map(|(start, end)| [start, end])
                .collect();
            Json(serde_json::json!({ "availableRanges": ranges, "backupAtSeconds": backup_at })).into_response()
        }
        None => bridge_error(StatusCode::NOT_FOUND, "playback session not found".into()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleQuery {
    position_seconds: f64,
}

async fn session_subtitles(
    State(state): State<BridgeState>,
    Path((id, track)): Path<(String, u32)>,
    headers: HeaderMap,
    Query(query): Query<SubtitleQuery>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    if !query.position_seconds.is_finite() || query.position_seconds < 0.0 {
        return bridge_error(StatusCode::BAD_REQUEST, "invalid subtitle position".into());
    }
    let Some(session) = state.sessions.get(&id) else {
        return bridge_error(StatusCode::NOT_FOUND, "playback session not found".into());
    };
    match tokio::task::spawn_blocking(move || session.subtitle_window(track, query.position_seconds)).await {
        Ok(Some(window)) => ([(CACHE_CONTROL, "no-store")], Json(window)).into_response(),
        Ok(None) => bridge_error(StatusCode::NOT_FOUND, "subtitle track not found".into()),
        Err(_) => bridge_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not read subtitles".into(),
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleSyncBody {
    position_seconds: f64,
    #[serde(default)]
    max_offset_seconds: Option<f64>,
    candidates: Vec<crate::subtitle_sync::SyncCandidate>,
}

async fn session_subtitle_sync(
    State(state): State<BridgeState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SubtitleSyncBody>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    let Some(session) = state.sessions.get(&id) else {
        return bridge_error(StatusCode::NOT_FOUND, "playback session not found".into());
    };
    if body.candidates.is_empty() || !body.position_seconds.is_finite() || body.position_seconds < 0.0 {
        return StatusCode::NO_CONTENT.into_response();
    }
    let mut candidates = body.candidates;
    candidates.truncate(5);
    for candidate in &mut candidates {
        candidate.cues.truncate(6000);
    }
    let max_offset = body.max_offset_seconds.unwrap_or(60.0);
    let max_offset = if max_offset.is_finite() {
        max_offset.clamp(5.0, 180.0)
    } else {
        60.0
    };

    let extraction = if let Some(remuxer) = session.remuxer() {
        let Some((init, paths, fallback_start, origin)) =
            remuxer.ready_audio_window(body.position_seconds, 120.0)
        else {
            tracing::info!(
                target: "subtitle-sync",
                session = %id,
                position = body.position_seconds.round(),
                "subtitle sync skipped: not enough converted audio yet"
            );
            return StatusCode::NO_CONTENT.into_response();
        };
        crate::subtitle_sync::extract_pcm_from_hls(
            remuxer.ffmpeg_path(),
            init,
            &paths,
            fallback_start,
            origin,
            crate::remuxer::OUTPUT_TS_OFFSET,
        )
        .await
    } else {
        let Some(ffmpeg) = state.transcode.ffmpeg_path() else {
            return StatusCode::NO_CONTENT.into_response();
        };
        let Some(stream_url) = state.sessions.source_stream_url(&session) else {
            return StatusCode::NO_CONTENT.into_response();
        };
        let ranges = state.sessions.available_ranges(&session);
        let position = body.position_seconds;
        let minimum = crate::subtitle_sync::MIN_WINDOW_SECONDS as f64;
        let Some((range_start, range_end)) = ranges
            .iter()
            .copied()
            .find(|(start, end)| position >= *start && position <= *end && end - start >= minimum)
        else {
            return StatusCode::NO_CONTENT.into_response();
        };
        let window_start = (position - 15.0).min(range_end - 75.0).max(range_start);
        let window_end = (window_start + 75.0).min(range_end);
        crate::subtitle_sync::extract_pcm_from_direct(
            ffmpeg,
            &stream_url,
            session.audio_index(),
            window_start,
            window_end - window_start,
        )
        .await
    };

    let (audio_start, pcm) = match extraction {
        Ok(result) => result,
        Err(error) => {
            tracing::info!(
                target: "subtitle-sync",
                session = %id,
                %error,
                "subtitle sync audio extraction failed"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
    };
    if pcm.len()
        < crate::subtitle_sync::SAMPLE_RATE as usize * crate::subtitle_sync::MIN_WINDOW_SECONDS
    {
        tracing::info!(
            target: "subtitle-sync",
            session = %id,
            samples = pcm.len(),
            "subtitle sync audio window too short"
        );
        return StatusCode::NO_CONTENT.into_response();
    }

    let candidate_count = candidates.len();
    let audio_seconds = pcm.len() as f64 / f64::from(crate::subtitle_sync::SAMPLE_RATE);
    let aligned = tokio::task::spawn_blocking(move || {
        let vad = crate::subtitle_sync::detect_speech_activity(&pcm);
        crate::subtitle_sync::align_candidates(&vad, audio_start, &candidates, max_offset)
    })
    .await;
    let matched = match aligned {
        Ok(Some(matched)) => {
            tracing::info!(
                target: "subtitle-sync",
                session = %id,
                candidates = candidate_count,
                audio_start = (audio_start * 10.0).round() / 10.0,
                audio_seconds = (audio_seconds * 10.0).round() / 10.0,
                track_id = %matched.track_id,
                offset_seconds = (matched.offset_seconds * 100.0).round() / 100.0,
                confidence = (matched.confidence * 100.0).round() / 100.0,
                "subtitle sync matched"
            );
            matched
        }
        Ok(None) => {
            tracing::info!(
                target: "subtitle-sync",
                session = %id,
                candidates = candidate_count,
                audio_start = (audio_start * 10.0).round() / 10.0,
                audio_seconds = (audio_seconds * 10.0).round() / 10.0,
                "subtitle sync found no confident match"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
        Err(error) => {
            tracing::info!(
                target: "subtitle-sync",
                session = %id,
                %error,
                "subtitle sync alignment failed"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
    };

    if let (Some(info_hash), Some(file_index)) = (session.info_hash(), session.file_index()) {
        if let Err(error) = state
            .store
            .save_subtitle_sync(
                format!(
                    "{info_hash}:{file_index}:{:?}:{}",
                    session.audio_index(),
                    matched.track_id
                ),
                matched.track_id.clone(),
                matched.offset_seconds,
            )
            .await
        {
            tracing::info!(
                target: "subtitle-sync",
                session = %id,
                %error,
                "could not persist subtitle sync"
            );
        }
    }
    (StatusCode::OK, Json(matched)).into_response()
}

async fn create_preview_clip(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(body): Json<PreviewRequest>,
) -> Response {
    if !is_authorized(&state, &headers) {
        return unauthorized();
    }
    if body.sources.is_empty() {
        return match state.previews.cached(&body.cache_key).await {
            Some(hit) => Json(hit).into_response(),
            None => StatusCode::NO_CONTENT.into_response(),
        };
    }
    if state.cache_swap.try_read().is_err() || (body.background && state.is_playback_active()) {
        return StatusCode::NO_CONTENT.into_response();
    }
    let download_dir = state.current_download_dir().await;
    if cache::disk_is_critical(system::volume_free_bytes(&download_dir)) {
        return StatusCode::NO_CONTENT.into_response();
    }
    match state
        .previews
        .get_or_build(&state.sessions, &state.transcode, body)
        .await
    {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => {
            tracing::info!(target: "preview", %error, "preview clip unavailable");
            StatusCode::NO_CONTENT.into_response()
        }
    }
}

#[derive(Deserialize)]
struct PreviewClipQuery {
    #[serde(default)]
    token: Option<String>,
}

fn parse_bytes_range(value: &str, len: u64) -> Result<(u64, u64), ()> {
    if len == 0 {
        return Err(());
    }
    let spec = value.strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') {
        return Err(());
    }
    let (start_raw, end_raw) = spec.split_once('-').ok_or(())?;
    let start_raw = start_raw.trim();
    let end_raw = end_raw.trim();
    if start_raw.is_empty() {
        let suffix = end_raw.parse::<u64>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = len.saturating_sub(suffix);
        return Ok((start, len - 1));
    }
    let start = start_raw.parse::<u64>().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if end_raw.is_empty() {
        len - 1
    } else {
        end_raw.parse::<u64>().map_err(|_| ())?.min(len - 1)
    };
    if end < start {
        return Err(());
    }
    Ok((start, end))
}

fn preview_range_not_satisfiable(len: u64) -> Response {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_RANGE, format!("bytes */{len}"))
        .body(Body::empty())
        .unwrap_or_else(|error| bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

async fn serve_preview_clip(
    State(state): State<BridgeState>,
    Path(key): Path<String>,
    Query(query): Query<PreviewClipQuery>,
    headers: HeaderMap,
) -> Response {
    let authorized = query
        .token
        .as_deref()
        .is_some_and(|token| is_valid_token(&state, token));
    if !authorized {
        return unauthorized();
    }
    let Some(path) = state.previews.clip_path(&key) else {
        return bridge_error(StatusCode::BAD_REQUEST, "invalid preview key".into());
    };
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return bridge_error(StatusCode::NOT_FOUND, "preview clip not found".into()),
    };
    let len = metadata.len();
    let mut start = 0;
    let mut end = len.saturating_sub(1);
    let mut partial = false;
    if let Some(range) = headers.get(RANGE) {
        let parsed = range
            .to_str()
            .ok()
            .and_then(|value| parse_bytes_range(value, len).ok());
        let Some((range_start, range_end)) = parsed else {
            return preview_range_not_satisfiable(len);
        };
        start = range_start;
        end = range_end;
        partial = true;
    }

    let length = if len == 0 {
        0
    } else {
        end.saturating_sub(start).saturating_add(1)
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return bridge_error(StatusCode::NOT_FOUND, "preview clip not found".into());
        }
        Err(error) => {
            return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        }
    };
    if start > 0 {
        if let Err(error) = file.seek(SeekFrom::Start(start)).await {
            return bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        }
    }
    let status = if partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "video/mp4")
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_LENGTH, length.to_string())
        .header(CACHE_CONTROL, "no-store");
    if partial {
        response = response.header(CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    response
        .body(media_body(file, length))
        .unwrap_or_else(|error| bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

/// Backpressure from a slow device stays in the file. Each viewer only
/// needs a small read buffer, regardless of the size of the clip or segment.
fn media_body(file: tokio::fs::File, length: u64) -> Body {
    Body::from_stream(ReaderStream::with_capacity(file.take(length), 64 * 1024))
}

/// Direct play: ranged bytes of the session's file.
async fn session_stream(
    State(state): State<BridgeState>,
    Path(id): Path<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    if !is_valid_token(&state, &query.token) {
        return unauthorized();
    }
    let Some(session) = state.sessions.get(&id) else {
        return bridge_error(StatusCode::NOT_FOUND, "playback session not found".into());
    };
    if session.mode() != Some(SessionMode::Direct) {
        return bridge_error(
            StatusCode::CONFLICT,
            "this session does not play directly".into(),
        );
    }
    let Some(url) = state.sessions.source_stream_url(&session) else {
        return bridge_error(StatusCode::CONFLICT, "playback session is not ready".into());
    };
    session.touch();
    let mut request = state.client.get(url);
    if let Some(range) = headers.get(RANGE) {
        request = request.header(RANGE, range);
    }
    match request.send().await {
        Ok(response) => {
            session.note_media_served();
            proxy_response(response)
        }
        Err(error) => bridge_error(StatusCode::BAD_GATEWAY, error.to_string()),
    }
}

/// Segment requests waiting at least this long on conversion are logged.
const SLOW_SEGMENT: Duration = Duration::from_secs(2);

/// Remuxed play: the complete VOD playlist, the shared init segment, and
/// numbered media segments cut at fixed keyframe boundaries.
async fn session_hls(
    State(state): State<BridgeState>,
    Path((id, file)): Path<(String, String)>,
    Query(query): Query<StreamQuery>,
) -> Response {
    if !is_valid_token(&state, &query.token) {
        return unauthorized();
    }
    let Some(session) = state.sessions.get(&id) else {
        return bridge_error(StatusCode::NOT_FOUND, "playback session not found".into());
    };
    session.touch();
    let status = state.sessions.status(&session);
    match status.phase {
        SessionPhase::Ready => {}
        SessionPhase::Failed => {
            let message = status
                .error
                .map(|failure| failure.message)
                .unwrap_or_else(|| "playback session failed".into());
            return bridge_error(StatusCode::BAD_GATEWAY, message);
        }
        SessionPhase::Closed => {
            return bridge_error(StatusCode::GONE, "playback session closed".into());
        }
        _ => {
            return bridge_error(StatusCode::CONFLICT, "playback session is not ready".into());
        }
    }
    let Some(remuxer) = session.remuxer() else {
        return bridge_error(StatusCode::CONFLICT, "this session plays directly".into());
    };

    if file == "media.m3u8" {
        // Echo the caller's own token, never the session token.
        let token = urlencoding::encode(&query.token).into_owned();
        return (
            [
                (CONTENT_TYPE, "application/vnd.apple.mpegurl"),
                (HeaderName::from_static("cache-control"), "no-store"),
            ],
            remuxer.plan().playlist(&format!("token={token}")),
        )
            .into_response();
    }

    let result = if file == "init.mp4" {
        remuxer.init_segment(Duration::from_secs(60)).await
            .map(|bytes| (bytes.len() as u64, Body::from(bytes)))
    } else if let Some(index) = file
        .strip_suffix(".m4s")
        .and_then(|number| number.parse::<usize>().ok())
    {
        let asked = Instant::now();
        let result = remuxer.open_segment(index, Duration::from_secs(55)).await;
        if result.is_ok() {
            session.note_media_served();
        }
        // A player waiting on Core shows up here; a stall with no slow
        // segment around it happened in the browser.
        let waited = asked.elapsed();
        if waited >= SLOW_SEGMENT || result.is_err() {
            tracing::info!(
                target: "session",
                session = %id,
                index,
                waited_ms = waited.as_millis() as u64,
                error = result.as_ref().err().map(ToString::to_string).as_deref().unwrap_or("-"),
                "segment request slow or failed"
            );
        }
        match result {
            Ok(file) => file
                .metadata()
                .await
                .map(|meta| (meta.len(), media_body(file, meta.len())))
                .map_err(|error| RemuxError::Failed(error.to_string())),
            Err(error) => Err(error),
        }
    } else {
        return bridge_error(StatusCode::NOT_FOUND, "unknown playlist file".into());
    };
    match result {
        // A segment URL always names the same stretch of the movie, so
        // short-lived browser caching is safe (unlike the legacy pipeline,
        // where restarts reused names for different content).
        Ok((length, body)) => (
            [
                (CONTENT_TYPE, HeaderValue::from_static("video/mp4")),
                (CONTENT_LENGTH, HeaderValue::from(length)),
                (
                    HeaderName::from_static("cache-control"),
                    HeaderValue::from_static("no-store"),
                ),
            ],
            body,
        )
            .into_response(),
        Err(RemuxError::TimedOut) => bridge_error(
            StatusCode::GATEWAY_TIMEOUT,
            "the source has not delivered this part yet".into(),
        ),
        Err(RemuxError::Closed) => bridge_error(StatusCode::GONE, "playback session closed".into()),
        Err(RemuxError::Failed(error)) => bridge_error(StatusCode::BAD_GATEWAY, error),
    }
}

fn is_authorized(state: &BridgeState, headers: &HeaderMap) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| is_valid_token(state, token))
}

/// The per-run session token (local callers) or any paired device token.
fn is_valid_token(state: &BridgeState, token: &str) -> bool {
    token == state.token.as_ref() || state.pairing.is_device_token(token)
}

fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(trimmed));
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(trimmed));
    }
    PathBuf::from(trimmed)
}

fn paths_match(left: &std::path::Path, right: &std::path::Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn is_too_shallow(path: &std::path::Path) -> bool {
    let mut components = path.components();
    match components.next() {
        Some(std::path::Component::RootDir) => components.next().is_none(),
        Some(std::path::Component::Prefix(_)) => matches!(
            (components.next(), components.next()),
            (None, None) | (Some(std::path::Component::RootDir), None)
        ),
        _ => false,
    }
}

fn is_system_path(path: &std::path::Path) -> bool {
    let lowered = path.to_string_lossy().to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "/system",
        "/bin",
        "/sbin",
        "/usr",
        "/etc",
        "/private/var",
        "/windows",
        "/program files",
        "/program files (x86)",
        "c:\\windows",
        "c:\\program files",
    ];
    PREFIXES.iter().any(|prefix| {
        lowered == *prefix
            || lowered.starts_with(&format!("{prefix}/"))
            || lowered.starts_with(&format!("{prefix}\\"))
    })
}

fn prepare_cache_directory(
    raw: &str,
    store_path: &std::path::Path,
    old_dir: &std::path::Path,
) -> Result<PathBuf, String> {
    let path = expand_user_path(raw);
    if !path.is_absolute() {
        return Err("Use an absolute path on the machine running Cubo Core.".into());
    }
    if is_too_shallow(&path) {
        return Err("That location is too close to the system root.".into());
    }
    if is_system_path(&path) {
        return Err("That folder is a system location and cannot be used as the cache.".into());
    }
    if !path.is_dir() {
        return Err("Pick an existing folder on this Core.".into());
    }
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("Could not open that folder: {error}"))?;
    if !canonical.is_dir() {
        return Err("That path is not a folder.".into());
    }

    let store = store_path
        .canonicalize()
        .unwrap_or_else(|_| store_path.to_path_buf());
    if store.starts_with(&canonical) {
        return Err("That folder holds Cubo library data and cannot be wiped as cache.".into());
    }

    let old = old_dir
        .canonicalize()
        .unwrap_or_else(|_| old_dir.to_path_buf());
    if canonical != old && canonical.starts_with(&old) {
        return Err(
            "Pick a folder outside the current cache. A subfolder would be deleted when the old cache is cleared.".into(),
        );
    }
    Ok(canonical)
}

fn unauthorized() -> Response {
    bridge_error(StatusCode::UNAUTHORIZED, "invalid Cubo session".into())
}

fn bridge_error(status: StatusCode, message: String) -> Response {
    if status.is_server_error() {
        tracing::error!(target: "engine", status = %status, error = %message, "request failed");
    }
    (status, Json(json!({ "error": message }))).into_response()
}

fn proxy_response(upstream: reqwest::Response) -> Response {
    let status = upstream.status();
    let headers = upstream.headers().clone();
    let mut response = Response::builder().status(status);

    for name in [ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE] {
        if let Some(value) = headers.get(&name) {
            response = response.header(name, value);
        }
    }

    response
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|error| bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

fn proxy_web_response(upstream: reqwest::Response) -> Response {
    let status = upstream.status();
    let headers = upstream.headers().clone();
    let mut response = Response::builder().status(status);

    for (name, value) in &headers {
        if !is_hop_by_hop(name.as_str()) {
            response = response.header(name, value);
        }
    }

    response
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|error| bridge_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

fn is_hop_by_hop(header: &str) -> bool {
    matches!(
        header,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::ORIGIN;

    fn skip_query(
        media_type: &str,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> SkipSegmentsQuery {
        SkipSegmentsQuery {
            torrent: "abc".into(),
            file: 0,
            media_type: media_type.into(),
            tmdb: Some(1399),
            imdb: None,
            season,
            episode,
        }
    }

    #[test]
    fn theintrodb_lookup_uses_v4_with_this_files_duration() {
        let episode = skip_query("tv", Some(1), Some(6));
        assert_eq!(
            theintrodb_media_url(1399, &episode, Some(2642.451)),
            "https://api.theintrodb.org/v4/media?tmdb_id=1399&season=1&episode=6&duration_ms=2642451"
        );
        assert_eq!(
            theintrodb_media_url(1399, &episode, None),
            "https://api.theintrodb.org/v4/media?tmdb_id=1399&season=1&episode=6"
        );
        // A movie sends no season/episode, which v4 would read as TV.
        let movie = skip_query("movie", Some(1), Some(6));
        assert_eq!(
            theintrodb_media_url(27205, &movie, Some(0.0)),
            "https://api.theintrodb.org/v4/media?tmdb_id=27205"
        );
    }

    #[test]
    fn theintrodb_null_start_is_the_beginning() {
        let intro = serde_json::json!({ "start_ms": null, "end_ms": 38000 });
        let segment = theintrodb_segment(&intro).unwrap();
        assert_eq!((segment.start, segment.end), (0.0, 38.0));
        let credits = serde_json::json!({ "start_ms": 3630687, "end_ms": null });
        let segment = theintrodb_segment(&credits).unwrap();
        assert_eq!((segment.start, segment.end), (3630.687, f64::MAX));
        assert!(theintrodb_segment(&serde_json::json!({ "end_ms": 1000 })).is_none());
    }

    #[test]
    fn only_use_claimed_cache_directories() {
        let root = std::env::temp_dir().join(format!("cubo-claim-{}", Uuid::new_v4()));
        let foreign = root.join("foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("holiday.mov"), b"mine").unwrap();
        assert_eq!(cache_dir_is_claimed(&foreign), Ok(false));

        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(cache_dir_is_claimed(&empty), Ok(true));

        let claimed = root.join("claimed");
        std::fs::create_dir_all(&claimed).unwrap();
        std::fs::write(claimed.join(CACHE_CLAIM), b"").unwrap();
        std::fs::create_dir_all(claimed.join(".cubo-pieces")).unwrap();
        assert_eq!(cache_dir_is_claimed(&claimed), Ok(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unclaimed_cache_roots_are_wiped() {
        let root = std::env::temp_dir().join(format!("cubo-orphan-{}", Uuid::new_v4()));
        let pack = root.join("season-pack");
        std::fs::create_dir_all(&pack).expect("pack dir");
        std::fs::write(pack.join("s02e01.mkv"), b"keep-me-not").expect("episode");
        std::fs::write(pack.join("s02e02.mkv"), b"sparse-leftover").expect("sibling");
        let other = root.join("other-title.mp4");
        std::fs::write(&other, b"keep").expect("other");

        wipe_unclaimed_roots(
            &root,
            &[pack.join("s02e01.mkv").to_string_lossy().into_owned()],
            &[other.to_string_lossy().into_owned()],
        );
        assert!(!pack.exists());
        assert!(other.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn addr_in_use_is_detected_from_anyhow_chain() {
        let io = std::io::Error::from(std::io::ErrorKind::AddrInUse);
        let nested = anyhow::anyhow!(io).context("error initializing persistent DHT");
        assert!(is_addr_in_use(&nested));
        assert!(!is_addr_in_use(&anyhow::anyhow!("some other failure")));
    }

    #[test]
    fn bound_core_port_is_trusted_for_cors() {
        let ports = allowed_origin_ports(DEV_CORE_PORT);
        assert!(ports.contains(&4200));
        assert!(ports.contains(&DEV_CORE_PORT));
        assert!(allowed_origin_ports(PROD_CORE_PORT).contains(&PROD_CORE_PORT));
    }

    #[test]
    fn pending_tailscale_bind_skips_loopback_and_already_bound() {
        let ip: IpAddr = "100.80.66.124".parse().unwrap();
        let other: IpAddr = "100.1.2.3".parse().unwrap();
        assert_eq!(pending_tailscale_bind(None, Some(ip)), Some(ip));
        assert_eq!(pending_tailscale_bind(Some(ip), Some(ip)), None);
        assert_eq!(
            pending_tailscale_bind(None, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))),
            None
        );
        assert_eq!(pending_tailscale_bind(None, None), None);
        assert_eq!(pending_tailscale_bind(Some(ip), Some(other)), Some(other));
    }

    #[test]
    fn bound_non_loopback_ipv4_ignores_localhost() {
        let addresses = vec![
            "127.0.0.1:8765".parse().unwrap(),
            "[::1]:8765".parse().unwrap(),
            "100.80.66.124:8765".parse().unwrap(),
        ];
        assert_eq!(
            bound_non_loopback_ipv4(&addresses),
            Some("100.80.66.124".parse().unwrap())
        );
        assert_eq!(bound_non_loopback_ipv4(&addresses[..2]), None);
    }

    #[test]
    fn origin_policy_sees_hosts_added_after_startup() {
        let hosts = Arc::new(StdRwLock::new(vec!["kenobi".into()]));
        let policy = OriginPolicy {
            allowed_origins: allowed_origins(None),
            allowed_hosts: hosts.clone(),
            allowed_ports: allowed_origin_ports(PROD_CORE_PORT),
        };
        let late = HeaderValue::from_static("http://100.80.66.124:8765");
        assert!(!policy.allows(&late));
        hosts.write().unwrap().push("100.80.66.124".into());
        assert!(policy.allows(&late));
        remember_bound_address(
            &hosts,
            &StdRwLock::new(vec!["127.0.0.1:8765".parse().unwrap()]),
            "100.64.0.1".parse().unwrap(),
            "100.64.0.1:8765".parse().unwrap(),
        );
        assert!(policy.allows(&HeaderValue::from_static("http://100.64.0.1:8765")));
    }

    #[tokio::test]
    async fn bind_bridges_refuses_a_busy_slot() {
        // Whether this test or an already-running Core holds the slot, a
        // second Core must not drift to another port.
        let _occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, CORE_PORT)).await.ok();
        let error = bind_bridges(None).await.err().expect("busy slot refused");
        assert!(error.contains(&CORE_PORT.to_string()), "{error}");
    }

    #[test]
    fn each_build_has_its_own_fixed_slot() {
        assert_eq!(PROD_CORE_PORT, 8765);
        assert_eq!(DEV_CORE_PORT, 8764);
        assert_eq!(session_folder(PROD_CORE_PORT), "sessions");
        assert_ne!(session_folder(DEV_CORE_PORT), session_folder(PROD_CORE_PORT));
        assert_eq!(CORE_PORT, if cfg!(debug_assertions) { DEV_CORE_PORT } else { PROD_CORE_PORT });
    }

    #[test]
    fn default_origins_are_restricted() {
        let origins = allowed_origins(Some("https://cubo.example.com"));
        assert!(origins
            .iter()
            .any(|origin| origin == "https://cubo.example.com"));
        assert!(!origins.iter().any(|origin| origin == "*"));
    }

    #[test]
    fn release_hash_follows_the_opensubtitles_spec() {
        // 128 KiB file of 0xFF bytes: size + 2 chunks * 8192 words * u64::MAX.
        let chunk = vec![0xFF_u8; RELEASE_HASH_CHUNK as usize];
        let size = (RELEASE_HASH_CHUNK * 2) as u64;
        let hash = combine_release_hash(size, &chunk, &chunk).expect("hash");
        assert_eq!(hash, size.wrapping_add(16_384u64.wrapping_mul(u64::MAX)));

        // Distinct head/tail content must both contribute.
        let mut other = chunk.clone();
        other[0] = 0x01;
        let mixed = combine_release_hash(size, &chunk, &other).expect("hash");
        assert_ne!(mixed, hash);

        // Short reads are rejected rather than hashed incorrectly.
        assert!(combine_release_hash(size, &chunk[..8], &chunk).is_err());

        // Hex form is the fixed-width lowercase OpenSubtitles expects.
        let hex = format!("{hash:016x}");
        assert_eq!(hex.len(), 16);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[tokio::test]
    async fn bridge_is_discoverable_and_requires_its_session_token() {
        let web_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind test web app");
        let web_port = web_listener.local_addr().expect("test web address").port();
        tokio::spawn(async move {
            axum::serve(
                web_listener,
                Router::new().route(
                    "/",
                    get(|| async { "<html><body>shared Cubo frontend</body></html>" }),
                ),
            )
            .await
            .expect("serve test web app");
        });
        let bridge_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind test Cubo bridge");
        let port = bridge_listener
            .local_addr()
            .expect("test bridge address")
            .port();
        let test_dir = std::env::temp_dir().join(format!("cubo-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&test_dir).expect("create test directory");
        let store = CoreStore::load(test_dir.join("state.json"))
            .await
            .expect("load test store");
        let pairing = Arc::new(PairingManager::load(&test_dir).expect("load test pairing manager"));
        let pairing_dir = test_dir.clone();
        let sessions_dir = pairing_dir.join("sessions");
        let transcode = Arc::new(TranscodeManager::new());
        let sessions = crate::session::SessionManager::for_tests(
            &pairing_dir,
            transcode.clone(),
            store.clone(),
        )
        .await;
        let state = BridgeState {
            rqbit_port: 1,
            token: "test-session-token".into(),
            client: reqwest::Client::new(),
            web_origin: Some(format!("http://127.0.0.1:{web_port}").into()),
            allowed_hosts: Arc::new(StdRwLock::new(vec!["kenobi.test".into()])),
            bridge_port: port,
            download_dir: Arc::new(RwLock::new(test_dir.clone())),
            default_download_dir: test_dir,
            cache_swap: Arc::new(RwLock::new(())),
            disk_pressure: Arc::new(AtomicBool::new(false)),
            store,
            transcode,
            subtitle_matches: Arc::new(Mutex::new(HashMap::new())),
            pairing,
            updater: Arc::new(UpdateManager::new()),
            sessions,
            previews: Arc::new(crate::preview::PreviewManager::new(
                sessions_dir.with_file_name("preview-clips"),
            )),
            catalog: CatalogCache::new(sessions_dir.with_file_name("catalog-cache")),
            other_core: None,
        };
        tokio::spawn(async move {
            let service = bridge_router(state).into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(bridge_listener, service)
                .await
                .expect("serve test Cubo bridge");
        });

        let client = reqwest::Client::new();
        let base_url = format!("http://127.0.0.1:{port}");

        let web_app = client
            .get(&base_url)
            .send()
            .await
            .expect("proxied web response");
        assert_eq!(web_app.status(), StatusCode::OK);
        assert!(web_app
            .text()
            .await
            .expect("proxied web body")
            .contains("shared Cubo frontend"));

        let preflight = client
            .request(Method::OPTIONS, format!("{base_url}/v1/sessions"))
            .header(ORIGIN, "http://localhost:4200")
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "authorization,content-type",
            )
            .header("access-control-request-private-network", "true")
            .send()
            .await
            .expect("preflight response");
        assert_eq!(preflight.status(), StatusCode::OK);
        assert_eq!(
            preflight.headers().get("access-control-allow-origin"),
            Some(&HeaderValue::from_static("http://localhost:4200"))
        );
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-private-network"),
            Some(&HeaderValue::from_static("true"))
        );

        let health = client
            .get(format!("{base_url}/v1/health"))
            .header(ORIGIN, "http://localhost:4200")
            .send()
            .await
            .expect("health response");
        assert_eq!(health.status(), StatusCode::OK);
        // Loopback origins on unrelated ports (some other local app) are NOT
        // trusted — "it runs on my machine" is not an identity.
        let stranger_local = client
            .get(format!("{base_url}/v1/health"))
            .header(ORIGIN, "http://localhost:5500")
            .send()
            .await
            .expect("unrelated local origin response");
        assert!(stranger_local
            .headers()
            .get("access-control-allow-origin")
            .is_none());
        let health: serde_json::Value = health.json().await.expect("health JSON");
        assert_eq!(health["name"], "cubo-core");
        // The test client connects over loopback, so it is trusted with the
        // session token either way; pairingRequired only ever turns true for
        // remote callers, and only while the pairing flow is enabled.
        assert_eq!(health["pairingRequired"], false);
        assert!(health["sessionToken"]
            .as_str()
            .is_some_and(|token| !token.is_empty()));

        if crate::pairing::PAIRING_ENABLED {
            // Pairing: a wrong code is rejected, a current authenticator code
            // mints a device token that authorizes API calls.
            let bad_pair = client
                .post(format!("{base_url}/v1/pair"))
                .json(&json!({ "code": "000000" }))
                .send()
                .await
                .expect("pair response");
            assert!(
                bad_pair.status() == StatusCode::UNAUTHORIZED
                    || bad_pair.status() == StatusCode::TOO_MANY_REQUESTS
            );

            let (code, _) =
                crate::pairing::current_code_for_dir(&pairing_dir).expect("pairing code");
            let paired = client
                .post(format!("{base_url}/v1/pair"))
                .json(&json!({ "code": code, "deviceName": "test laptop" }))
                .send()
                .await
                .expect("pair response");
            assert_eq!(paired.status(), StatusCode::OK);
            let paired: serde_json::Value = paired.json().await.expect("pair JSON");
            let device_token = paired["token"].as_str().expect("device token");
            let library = client
                .get(format!("{base_url}/v1/library"))
                .header(AUTHORIZATION, format!("Bearer {device_token}"))
                .send()
                .await
                .expect("library via device token");
            assert_eq!(library.status(), StatusCode::OK);
        } else {
            // While disabled, the pair endpoint must not exist as far as
            // callers can tell — even a valid code is turned away.
            let (code, _) =
                crate::pairing::current_code_for_dir(&pairing_dir).expect("pairing code");
            let refused = client
                .post(format!("{base_url}/v1/pair"))
                .json(&json!({ "code": code }))
                .send()
                .await
                .expect("pair response");
            assert_eq!(refused.status(), StatusCode::NOT_FOUND);
        }

        let unauthorized = client
            .post(format!("{base_url}/v1/sessions"))
            .header(ORIGIN, "http://localhost:4200")
            .json(&json!({"magnet": "magnet:?xt=urn:btih:test", "hevc": false}))
            .send()
            .await
            .expect("unauthorized response");
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let subtitles_url =
            format!("{base_url}/v1/sessions/missing/subtitles/2?positionSeconds=12");
        let response = client.get(subtitles_url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let sync_body = json!({ "positionSeconds": 12.0, "candidates": [] });
        for request in [
            client
                .post(format!("{base_url}/v1/sessions/missing/subtitle-sync"))
                .json(&sync_body),
            client
                .post(format!("{base_url}/v1/sessions/missing/subtitle-sync"))
                .header(AUTHORIZATION, "Bearer wrong-token")
                .json(&sync_body),
        ] {
            let response = request.send().await.expect("subtitle sync auth response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }

        let preview_body = json!({ "cacheKey": "auth-test", "sources": [] });
        for request in [
            client
                .post(format!("{base_url}/v1/preview"))
                .json(&preview_body),
            client
                .post(format!("{base_url}/v1/preview"))
                .header(AUTHORIZATION, "Bearer wrong-token")
                .json(&preview_body),
        ] {
            let response = request.send().await.expect("preview auth response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }

        for url in [
            format!("{base_url}/v1/preview/clips/auth-test"),
            format!("{base_url}/v1/preview/clips/auth-test?token=wrong-token"),
        ] {
            let response = client.get(url).send().await.expect("preview clip auth response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }

        let untrusted_origin = client
            .get(format!("{base_url}/v1/health"))
            .header(ORIGIN, "https://example.com")
            .send()
            .await
            .expect("untrusted origin response");
        assert!(untrusted_origin
            .headers()
            .get("access-control-allow-origin")
            .is_none());
    }

    #[test]
    fn preview_range_parser_handles_single_byte_ranges() {
        assert_eq!(parse_bytes_range("bytes=0-99", 1000), Ok((0, 99)));
        assert_eq!(parse_bytes_range("bytes=100-", 1000), Ok((100, 999)));
        assert_eq!(parse_bytes_range("bytes=-100", 1000), Ok((900, 999)));
        assert_eq!(parse_bytes_range("bytes=800-2000", 1000), Ok((800, 999)));
        assert!(parse_bytes_range("bytes=1000-", 1000).is_err());
        assert!(parse_bytes_range("bytes=20-10", 1000).is_err());
        assert!(parse_bytes_range("bytes=0-1,5-6", 1000).is_err());
        assert!(parse_bytes_range("items=0-1", 1000).is_err());
    }

    #[tokio::test]
    async fn preview_clips_support_full_and_partial_reads() {
        let root = std::env::temp_dir().join(format!("cubo-preview-http-{}", Uuid::new_v4()));
        let clip_dir = root.join("preview-clips");
        std::fs::create_dir_all(&clip_dir).expect("create preview clips");
        let bytes: Vec<u8> = (0..20_480).map(|index| (index % 251) as u8).collect();
        std::fs::write(clip_dir.join("clip.mp4"), &bytes).expect("write preview clip");
        let core = spawn_test_core(&root, 10 * 1024 * 1024).await;
        let client = reqwest::Client::new();
        let url = format!("{}/v1/preview/clips/clip?token={}", core.base_url, core.token);

        let full = client.get(&url).send().await.expect("full clip response");
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(
            full.headers().get(ACCEPT_RANGES),
            Some(&HeaderValue::from_static("bytes"))
        );
        let full_bytes = full.bytes().await.expect("full clip body");
        assert_eq!(full_bytes.as_ref(), bytes.as_slice());

        let partial = client
            .get(&url)
            .header(RANGE, "bytes=100-199")
            .send()
            .await
            .expect("partial clip response");
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            partial.headers().get(CONTENT_RANGE),
            Some(&HeaderValue::from_static("bytes 100-199/20480"))
        );
        let partial_bytes = partial.bytes().await.expect("partial clip body");
        assert_eq!(partial_bytes.as_ref(), &bytes[100..200]);

        let unsatisfiable = client
            .get(&url)
            .header(RANGE, "bytes=20480-")
            .send()
            .await
            .expect("unsatisfiable clip response");
        assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        std::fs::remove_dir_all(&root).expect("remove preview test root");
    }

    #[test]
    fn cache_paths_expand_home_and_reject_roots() {
        if let Some(home) = super::home_dir() {
            assert_eq!(
                super::expand_user_path("~/cubo-cache"),
                home.join("cubo-cache")
            );
        }
        assert!(super::is_too_shallow(std::path::Path::new("/")));
        assert!(super::is_system_path(std::path::Path::new("/usr/bin")));
        assert!(!super::is_system_path(std::path::Path::new(
            "/Users/someone/Movies/cubo"
        )));
    }

    #[test]
    fn cache_directory_refuses_a_subfolder_of_the_current_cache() {
        let root = std::env::temp_dir().join(format!("cubo-cache-test-{}", Uuid::new_v4()));
        let current = root.join("current");
        let nested = current.join("nested");
        let store = root.join("cubo-state.json");
        std::fs::create_dir_all(&nested).expect("create nested cache");
        std::fs::write(&store, "{}").expect("write store");
        let error =
            super::prepare_cache_directory(nested.to_str().expect("utf8 path"), &store, &current)
                .expect_err("nested cache must be refused");
        assert!(error.contains("subfolder"));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod cache_tests;

/// A complete Core (rqbit session + HTTP API, remux, sessions, maintenance
/// loop, bridge router) on ephemeral loopback ports with DHT and trackers
/// off — what the soak harness drives. Mirrors `start()` minus Tailscale,
/// the global engine slot and the persisted DHT socket.
#[cfg(test)]
pub(crate) struct TestCore {
    pub base_url: String,
    pub token: String,
}

#[cfg(test)]
pub(crate) async fn spawn_test_core(root: &std::path::Path, cache_max_bytes: u64) -> TestCore {
    let download_dir = root.join("downloads");
    std::fs::create_dir_all(&download_dir).unwrap();
    let store = CoreStore::load(root.join("cubo-state.json")).await.unwrap();
    store.set_cache_limit_unclamped(cache_max_bytes).await;
    let rqbit = Session::new_with_opts(
        download_dir.clone(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: None,
            listen: Some(librqbit::ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ..Default::default()
            }),
            bitv_folder: Some(root.join("piece-state")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let http_api = HttpApi::new(
        Api::new(rqbit.clone(), None, None),
        Some(HttpApiOptions {
            read_only: false,
            allow_create: true,
            ..Default::default()
        }),
    );
    let rqbit_listener = RqbitListener::bind_tcp(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        Default::default(),
    )
    .unwrap();
    let rqbit_port = rqbit_listener.bind_addr().port();
    tokio::spawn(async move {
        let _ = http_api.make_http_api_and_run(rqbit_listener, None).await;
    });
    let transcode = Arc::new(TranscodeManager::new());
    let download_lock = Arc::new(RwLock::new(download_dir.clone()));
    let sessions_dir = root.join("sessions");
    let sessions = SessionManager::new(
        rqbit.clone(),
        rqbit_port,
        transcode.clone(),
        store.clone(),
        download_lock.clone(),
        sessions_dir.clone(),
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let bridge_port = listener.local_addr().unwrap().port();
    let token = "soak-token".to_string();
    let state = BridgeState {
        rqbit_port,
        token: token.clone().into(),
        client: reqwest::Client::new(),
        web_origin: None,
        allowed_hosts: Arc::new(StdRwLock::new(vec![])),
        bridge_port,
        download_dir: download_lock,
        default_download_dir: download_dir,
        cache_swap: Arc::new(RwLock::new(())),
        disk_pressure: Arc::new(AtomicBool::new(false)),
        store: store.clone(),
        transcode,
        subtitle_matches: Arc::new(Mutex::new(HashMap::new())),
        pairing: Arc::new(PairingManager::load(root).unwrap()),
        updater: Arc::new(UpdateManager::new()),
        sessions,
        previews: Arc::new(crate::preview::PreviewManager::new(
            sessions_dir.with_file_name("preview-clips"),
        )),
        catalog: CatalogCache::new(sessions_dir.with_file_name("catalog-cache")),
        other_core: None,
    };
    let maintenance = state.clone();
    tokio::spawn(async move { cache_maintenance_loop(maintenance).await });
    let router = bridge_router(state);
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    TestCore {
        base_url: format!("http://127.0.0.1:{bridge_port}"),
        token,
    }
}
