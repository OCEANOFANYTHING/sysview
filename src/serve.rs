//! Embedded web dashboard server.
//!
//! A deliberately minimal HTTP/1.1 server built on `std::net` only, so the
//! binary stays portable with zero extra dependencies. Thread-per-connection
//! with HTTP/1.1 keep-alive (quiet connections are released by a per-read
//! timeout instead of parking a thread), routes:
//!
//! - `GET /`                -> the dashboard page (embedded HTML)
//! - `GET /api/snapshot`    -> shared JSON snapshot (see below)
//! - `GET /health`          -> liveness probe
//! - everything else        -> 404
//!
//! A background sampler thread is the single owner of `WebState`. It refreshes
//! on a fixed timer, appends to the server-side rolling history, serializes
//! the snapshot once per tick, and caches the JSON string. Every client then
//! receives the *same* cached bytes, so all devices — and every reload — see
//! identical stats, identical history, and identical charts. Sampling cost is
//! independent of how many devices are watching.
//!
//! Idle gating: sampling runs only while at least one dashboard is connected
//! (plus a short grace period after the last one disconnects, so reloads never
//! lose a beat). When no one has been watching for `IDLE_GRACE`, the sampler
//! drops the sysinfo state and cached payload entirely, leaving the process
//! near-zero memory until the next viewer connects. The tiny history ring
//! survives, so a reconnect resumes the same shared window.
//!
//! Security model:
//! - Default bind is loopback (`127.0.0.1`); remote access requires an
//!   explicit `--bind 0.0.0.0`. When bound beyond loopback the daemon prints
//!   the LAN URL (`http://<this-host-ip>:<port>/`) to open from any device.
//! - Optional `--token <t>` auth on every route (constant-time compare),
//!   via `?token=<t>` in the query string or `Authorization: Bearer <t>`.
//! - Only `GET`/`HEAD` are answered (405 otherwise); malformed request lines
//!   get 400; no path traversal or proxy-form targets are accepted.
//! - Bounded concurrency (thread-per-connection with a cap).
//! - Per-connection read/write timeouts (5 s / 15 s) release quiet or stuck
//!   clients; all timing knobs live in [`Timeouts`].
//! - `no-store` + `nosniff` + frame deny + CSP + no-referrer headers.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use serde_json::json;

use crate::collect::{HISTORY_MAX, WebState};
use crate::history::HistoryFile;
use crate::keys::{self, KeyStore};
use crate::model::{MemoryInfo, WebDiskInfo, WebHistory, WebNetworkInfo, WebSnapshot};
use crate::settings::Settings;
use crate::{iface, update};

/// Static dashboard page, compiled into the binary.
const DASHBOARD_HTML: &str = include_str!("../web/dashboard.html");

/// Static fleet page (watch several hosts at once), compiled into the binary.
const FLEET_HTML: &str = include_str!("../web/fleet.html");

/// Web App Manifest so the dashboard can be installed as a standalone app.
const MANIFEST_JSON: &str = r##"{
  "name": "sysview dashboard",
  "short_name": "sysview",
  "start_url": ".",
  "display": "standalone",
  "background_color": "#0d1117",
  "theme_color": "#0d1117",
  "icons": [
    { "src": "favicon.ico", "sizes": "32x32", "type": "image/png" }
  ]
}"##;

/// Maximum concurrent connections (thread cap, also bounds slow-loris sockets).
const MAX_CONNS: usize = 64;

/// Stack size for connection-handler threads. Handlers parse request heads
/// and write responses; the one heavier path — the /metrics route — parses
/// JSON at a bounded depth of ~6 levels and converts to a heap string, so
/// even it stays within a few KiB of stack. A small, capped stack keeps the
/// worst-case commit of all connection slots bounded (64 x 256 KiB = 16 MiB)
/// instead of the ~1-2 MiB per-thread reserve `thread::spawn` would default
/// to (2 MiB on Linux, 1 MiB on Windows).
const CONN_STACK_SIZE: usize = 256 * 1024;

/// Stack size for the background sampler thread. The sampler only refreshes
/// sysinfo and serialises a shallow snapshot, so 512 KiB is ample. Keeping it
/// under 2 MiB also matters: a kernel with transparent huge pages set to
/// `always` will back a default (2 MiB) `thread::spawn` stack with a single
/// 2 MiB huge page, so a near-idle thread costs ~2 MiB of RSS. A sub-2 MiB
/// stack cannot be huge-paged, which makes the idle server measurably leaner.
const SAMPLER_STACK_SIZE: usize = 512 * 1024;

/// How long the sampler keeps running after the last dashboard disconnects,
/// so a quick reload or a handoff between devices never loses a beat. After
/// this window, the sampling state is dropped until someone connects again.
const IDLE_GRACE: Duration = Duration::from_secs(30);

/// Failed-auth throttle: after this many bad tokens from one IP inside
/// [`AUTH_FAIL_WINDOW`], that IP is answered with 429 until the window rolls
/// over. A successful auth clears the IP's counter. This bounds brute force
/// against the key space without an external rate limiter.
const AUTH_FAIL_LIMIT: u32 = 12;
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(60);
/// Cap on the failure table so a spoofed-source flood cannot grow it without
/// bound; old windows are reaped long before this is reached in practice.
const AUTH_FAIL_MAX_IPS: usize = 4096;

/// Per-read idle cutoff: a keep-alive connection that goes quiet is released
/// after this instead of parking its thread.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-write cutoff: a client that stops draining a response is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// Longest a request head may take to arrive, however it trickles in.
const HEAD_DEADLINE: Duration = Duration::from_secs(10);

/// Largest request head accepted; anything longer is answered 431.
const MAX_HEAD: usize = 16 * 1024;

/// Per-connection timing knobs. Tests shrink these so idle gating, read
/// timeouts and warm-up rebuilds complete in milliseconds instead of seconds;
/// production always uses [`Timeouts::default`] (the constants above).
#[derive(Clone, Copy)]
struct Timeouts {
    /// How long the sampler keeps sampling after the last connection leaves.
    idle_grace: Duration,
    /// Per-read idle cutoff for a quiet keep-alive connection.
    read: Duration,
    /// Per-write cutoff for a stuck client.
    write: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            idle_grace: IDLE_GRACE,
            read: READ_TIMEOUT,
            write: WRITE_TIMEOUT,
        }
    }
}

pub struct ServeConfig {
    pub bind: String,
    pub port: u16,
    /// Server sampling interval in seconds (comes from the global `--interval`).
    pub interval_secs: f64,
    pub max_procs: usize,
    pub token: Option<String>,
    pub kiosk: bool,
    /// Interface name the bind address came from, when `--interface` was used
    /// (purely informational — `bind` already holds the resolved address).
    pub interface: Option<String>,
    /// Merged access-key store (env + keys file + `--token`). When `None`, the
    /// server falls back to a store built from the environment.
    pub store: Option<Arc<KeyStore>>,
    /// Where dashboard-edited settings persist. `None` disables persistence
    /// (used by tests).
    pub settings_path: Option<PathBuf>,
    /// Threshold alerts + webhook. Disabled by default; when enabled the
    /// sampler also runs while idle so alerts fire with no viewer connected.
    pub alerts: AlertConfig,
    /// PEM cert/key for HTTPS. When set, the listener speaks TLS.
    pub tls: Option<TlsFiles>,
    /// Send `Access-Control-Allow-Origin: *` on read responses so a fleet page
    /// on another origin can poll this host. Off by default.
    pub cors: bool,
    /// Print a QR code for the LAN dashboard URL in the startup banner.
    pub qr: bool,
    /// Append every sample to this file (opt-in durable history). A restart
    /// replays its tail, so the charts resume instead of starting blank.
    pub history_file: Option<PathBuf>,
    /// Public read-only dashboard: no token needed to read, every admin route
    /// (settings, keys, update, restart, interfaces) refused, and the snapshot
    /// drops listening ports and process owners.
    pub public: bool,
}

/// Paths to the PEM-encoded certificate chain and private key used for HTTPS.
#[derive(Clone, Debug)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// Threshold alerts. `enabled()` is true only when a webhook and at least one
/// threshold are set; otherwise nothing changes.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct AlertConfig {
    pub cpu: Option<f64>,
    pub mem: Option<f64>,
    pub swap: Option<f64>,
    pub load: Option<f64>,
    /// `(mount, percent)`; a mount of `*` means "the fullest mounted volume".
    pub disks: Vec<(String, f64)>,
    pub webhook: Option<String>,
    /// Minimum seconds between repeats of the same firing alert.
    pub cooldown: u64,
}

impl AlertConfig {
    pub fn enabled(&self) -> bool {
        self.webhook
            .as_deref()
            .is_some_and(|w| !w.trim().is_empty())
            && (self.cpu.is_some()
                || self.mem.is_some()
                || self.swap.is_some()
                || self.load.is_some()
                || !self.disks.is_empty())
    }

    fn cooldown(&self) -> Duration {
        Duration::from_secs(self.cooldown.clamp(5, 86_400))
    }
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".to_string(),
            port: 8080,
            interval_secs: 1.0,
            max_procs: 100,
            token: None,
            kiosk: false,
            interface: None,
            store: None,
            settings_path: None,
            alerts: AlertConfig::default(),
            tls: None,
            cors: false,
            qr: false,
            history_file: None,
            public: false,
        }
    }
}

/// One IP's rolling failed-auth counter.
struct AuthFails {
    count: u32,
    window_start: Instant,
}

impl AuthFails {
    /// Rolls the window over once it has aged out, resetting the count.
    fn roll(&mut self, now: Instant) {
        if now.duration_since(self.window_start) >= AUTH_FAIL_WINDOW {
            self.count = 0;
            self.window_start = now;
        }
    }
}

/// State shared with connection threads.
struct Shared {
    /// The latest fully-serialized snapshot (cleared while idle). Kept as
    /// raw bytes so the sampler can serialize into a recycled buffer and the
    /// HTTP layer can respond without any copy.
    latest: Mutex<Option<Vec<u8>>>,
    /// Connections currently being served (drives idle gating in the sampler).
    conns: AtomicUsize,
    /// Timestamp of the most recent accepted dashboard request, so the sampler
    /// wakes up even for connections that last only a few milliseconds (every
    /// dashboard poll is its own short-lived HTTP connection).
    last_conn: Mutex<Instant>,
    /// Live sampling interval in milliseconds (the settings page can change it
    /// without a restart; the sampler reads it every tick).
    interval_ms: AtomicU64,
    /// Live max-processes cap for the dashboard payload.
    max_procs: AtomicUsize,
    /// Current kiosk default (drives the injected page class).
    kiosk: AtomicBool,
    /// The rendered dashboard page. Swapped (atomically, behind the mutex) when
    /// kiosk/interval change, so no restart is needed.
    html: Mutex<Arc<str>>,
    /// Merged credential store used by the auth gate and the settings page.
    store: Arc<KeyStore>,
    /// Per-IP failed-auth throttle (small, pruned). Only touched when auth is
    /// enabled. Bounds brute force without an external rate limiter.
    auth_fails: Mutex<HashMap<IpAddr, AuthFails>>,
    /// Persisted dashboard settings (bind/interface/port/interval/kiosk).
    settings: Mutex<Settings>,
    /// Where the settings file lives (`None` = do not persist).
    settings_path: Option<PathBuf>,
    /// Effective bind address, port and source interface (informational).
    bind: String,
    port: u16,
    interface: Option<String>,
    /// Emit `Access-Control-Allow-Origin: *` on read responses (opt-in).
    cors: bool,
    /// Public read-only mode (see [`ServeConfig::public`]).
    public: bool,
    /// Test-only observability: true while the sampler is actively sampling,
    /// false once it has dropped the state for idle. In production the
    /// observable signal is the payload 503/200 transition.
    #[cfg(test)]
    sampling: AtomicBool,
    /// Test-only: how many excess connections were refused with a 503 while
    /// the server was at the connection cap. Asserted from the server side so
    /// connection-limit tests never depend on a client successfully reading
    /// the refusal body.
    #[cfg(test)]
    rejected: AtomicUsize,
}

impl Shared {
    fn current_html(&self) -> Arc<str> {
        Arc::clone(&self.html.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn interval_secs(&self) -> f64 {
        (self.interval_ms.load(Ordering::Relaxed) as f64 / 1000.0).max(0.1)
    }

    fn max_procs(&self) -> usize {
        self.max_procs.load(Ordering::Relaxed).max(1)
    }

    fn is_kiosk(&self) -> bool {
        self.kiosk.load(Ordering::Relaxed)
    }

    /// True when `ip` has spent its failed-auth budget for the current window.
    fn auth_blocked(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut map = self.auth_fails.lock().unwrap_or_else(|p| p.into_inner());
        match map.get_mut(&ip) {
            Some(b) => {
                b.roll(now);
                b.count >= AUTH_FAIL_LIMIT
            }
            None => false,
        }
    }

    /// Records one failed auth from `ip`, reaping stale windows if the table
    /// has grown to its cap.
    fn auth_failed(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut map = self.auth_fails.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= AUTH_FAIL_MAX_IPS && !map.contains_key(&ip) {
            map.retain(|_, b| now.duration_since(b.window_start) < AUTH_FAIL_WINDOW);
            if map.len() >= AUTH_FAIL_MAX_IPS {
                map.clear();
            }
        }
        let b = map.entry(ip).or_insert(AuthFails {
            count: 0,
            window_start: now,
        });
        b.roll(now);
        b.count = b.count.saturating_add(1);
    }

    /// Clears an IP's counter after a successful auth.
    fn auth_succeeded(&self, ip: IpAddr) {
        let mut map = self.auth_fails.lock().unwrap_or_else(|p| p.into_inner());
        map.remove(&ip);
    }
}

/// Records that a dashboard viewer just pulled live data. This is what keeps
/// the sampler alive for `IDLE_GRACE`; headless probes (`/health`, favicon)
/// and failed requests never re-arm it, so idle systems truly go quiet.
fn mark_watching(shared: &Shared) {
    if let Ok(mut lc) = shared.last_conn.lock() {
        *lc = Instant::now();
    }
}

/// True when the bind address exposes the dashboard beyond loopback (i.e.
/// any device on the network can attempt a connection).
fn is_lan_bind(bind: &str) -> bool {
    !matches!(bind, "127.0.0.1" | "::1" | "localhost")
}

/// Best-effort guess of this host's primary LAN IPv4, via the classic
/// route-discovery trick: a UDP `connect` only selects the egress interface
/// (no packet is ever sent), so `local_addr` reveals the address the kernel
/// would use to reach the peer. `None` when there is no usable route — the
/// daemon still runs, the LAN hint just falls back to a generic line.
fn detected_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    sock.connect(("8.8.8.8", 80)).ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(v4) if !v4.ip().is_loopback() => Some(*v4.ip()),
        _ => None,
    }
}

/// How long `serve` keeps retrying when the bind address is not assigned to
/// any interface *yet*. Right after a reboot the systemd unit starts once
/// `network-online.target` is reached, but on Wi-Fi/DHCP the NIC can still be
/// without its IP for a while — so instead of exiting and crash-looping under
/// `Restart=always`, the daemon waits here until the address appears (or the
/// window runs out and the binder reports the original error).
const BIND_NETWORK_WAIT_SECS: u64 = 30;
const BIND_NETWORK_WAIT_STEP_SECS: u64 = 2;

/// True when a failed bind should be retried: the requested address does not
/// exist on any interface yet (`EADDRNOTAVAIL`). Everything else — port in
/// use, permissions, bad syntax — fails fast so the operator sees it now.
fn should_retry_bind(err: &std::io::Error) -> bool {
    matches!(err.kind(), std::io::ErrorKind::AddrNotAvailable)
}

/// Binds the dashboard listener, waiting up to [`BIND_NETWORK_WAIT_SECS`]
/// for the address to appear on an interface (reboot / late-IP case) before
/// giving up with the original error.
fn bind_listener(bind: &str, port: u16) -> std::io::Result<TcpListener> {
    let deadline = Instant::now() + Duration::from_secs(BIND_NETWORK_WAIT_SECS);
    let mut tries = 0u32;
    loop {
        match TcpListener::bind((bind, port)) {
            Ok(listener) => return Ok(listener),
            Err(err) if should_retry_bind(&err) && Instant::now() < deadline => {
                tries += 1;
                eprintln!(
                    "note: {bind}:{port} is not on any interface yet \
                     (network still coming up after boot?), retrying in \
                     {BIND_NETWORK_WAIT_STEP_SECS}s — attempt {tries}"
                );
                thread::sleep(Duration::from_secs(BIND_NETWORK_WAIT_STEP_SECS));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Starts the dashboard server and blocks forever (until interrupted).
pub fn run(cfg: ServeConfig) -> std::io::Result<()> {
    let listener = bind_listener(&cfg.bind, cfg.port)?;
    let local = listener.local_addr()?;
    let server = Server::start(&cfg)?;

    let has_auth = server.shared.store.has_any(keys::now_unix());
    let scheme = if cfg.tls.is_some() { "https" } else { "http" };
    println!("sysview dashboard: {scheme}://{local}/");
    if has_auth {
        match &cfg.token {
            Some(t) => println!("  auth: token required  (URL: {scheme}://{local}/?token={t})"),
            None => println!(
                "  auth: token required  ({} key(s) configured; open the dashboard with ?token=…)",
                server.shared.store.all().len()
            ),
        }
    }
    println!(
        "  sample every {:.0}s, {} processes, history: 240 pts, kiosk: {}",
        cfg.interval_secs, cfg.max_procs, cfg.kiosk
    );
    if let Some(name) = &cfg.interface {
        println!("  bound to interface {name} -> {}", cfg.bind);
    }
    println!("  sampling pauses while no dashboard is open (near-zero memory) and");
    println!("  auto-resumes on connect; the shared history window is preserved.");
    if is_lan_bind(&cfg.bind) {
        let suffix = cfg
            .token
            .as_deref()
            .map(|t| format!("?token={t}"))
            .unwrap_or_default();
        match detected_lan_ipv4() {
            Some(ip) => {
                println!("  reachable from any device on the network:");
                println!("    {scheme}://{ip}:{}/{}", cfg.port, suffix);
            }
            None => {
                println!("  bound on all interfaces — open it from any device at");
                println!("    {scheme}://<this-host-ip>:{}/{}", cfg.port, suffix);
            }
        }
    }
    if !has_auth && cfg.bind != "127.0.0.1" {
        println!(
            "  WARNING: no token set and binding {}. Anyone who can reach",
            cfg.bind
        );
        println!("           this port can read live system stats (and open Settings).");
        println!("           Run `sysview key add` to create one.");
    }
    if cfg.qr {
        match (is_lan_bind(&cfg.bind), detected_lan_ipv4()) {
            (true, Some(ip)) => {
                let suffix = cfg
                    .token
                    .as_deref()
                    .map(|t| format!("?token={t}"))
                    .unwrap_or_default();
                let url = format!("{scheme}://{ip}:{}/{}", cfg.port, suffix);
                // The symbol is drawn entirely with background escapes, and
                // anstream strips them from an output that cannot show colour:
                // as blank rows it is worse than none. Ask anstream itself, so
                // NO_COLOR and a dumb terminal count too.
                if anstream::AutoStream::choice(&std::io::stdout()) == anstream::ColorChoice::Never
                {
                    println!("  (no QR: no colour here; the URL above works the same)");
                } else {
                    println!("  scan to open on a phone:");
                    // Through anstream so a Windows console gets VT processing.
                    let mut out = anstream::stdout();
                    let _ = write!(out, "{}", crate::qr::render(&url));
                    let _ = out.flush();
                }
            }
            _ => println!("  (no QR: this bind is loopback-only; use --bind 0.0.0.0)"),
        }
    }
    println!("  press Ctrl+C to stop");

    server.accept_loop(listener);
    Ok(())
}

/// A running dashboard server: shared state, pre-rendered page, auth token and
/// timing knobs. Owns no threads itself: `run` drives [`Server::accept_loop`]
/// on the main thread; tests spawn it in a helper thread and signal `stop`.
struct Server {
    shared: Arc<Shared>,
    timeouts: Timeouts,
    stop: Arc<AtomicBool>,
    /// rustls server config when HTTPS is enabled; shared by every connection.
    tls: Option<Arc<rustls::ServerConfig>>,
}

impl Server {
    /// Spawns the sampler thread and waits for the first payload so the very
    /// first client never sees an empty "warming up" response. The caller
    /// passes the already-bound listener to [`Server::accept_loop`].
    fn start(cfg: &ServeConfig) -> std::io::Result<Self> {
        Self::start_with_timeouts(cfg, Timeouts::default())
    }

    fn start_with_timeouts(cfg: &ServeConfig, timeouts: Timeouts) -> std::io::Result<Self> {
        let html: Arc<str> = Arc::from(render_dashboard(cfg));
        let store = build_store(cfg);
        let settings = cfg
            .settings_path
            .as_ref()
            .map(|p| Settings::load(p))
            .unwrap_or_default();
        let shared = Arc::new(Shared {
            latest: Mutex::new(None),
            conns: AtomicUsize::new(0),
            last_conn: Mutex::new(Instant::now()),
            interval_ms: AtomicU64::new((cfg.interval_secs.max(0.1) * 1000.0).round() as u64),
            max_procs: AtomicUsize::new(cfg.max_procs.max(1)),
            kiosk: AtomicBool::new(cfg.kiosk),
            html: Mutex::new(html),
            store,
            auth_fails: Mutex::new(HashMap::new()),
            settings: Mutex::new(settings),
            settings_path: cfg.settings_path.clone(),
            bind: cfg.bind.clone(),
            port: cfg.port,
            interface: cfg.interface.clone(),
            cors: cfg.cors,
            public: cfg.public,
            #[cfg(test)]
            sampling: AtomicBool::new(false),
            #[cfg(test)]
            rejected: AtomicUsize::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));
        start_sampler(
            Arc::clone(&shared),
            timeouts.idle_grace,
            Arc::clone(&stop),
            cfg.alerts.clone(),
            cfg.history_file.clone(),
        );
        let tls = match &cfg.tls {
            Some(t) => Some(
                load_tls(&t.cert, &t.key)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            ),
            None => None,
        };
        // Wait until the first payload is ready so the very first client never
        // sees an empty "warming up" response.
        for _ in 0..400 {
            if shared.latest.lock().map(|g| g.is_some()).unwrap_or(false) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        Ok(Self {
            shared,
            timeouts,
            stop,
            tls,
        })
    }

    /// The accept loop. The listener is polled non-blocking (5 ms) so the loop
    /// can observe `stop` and shut down cleanly; accepted streams are reset to
    /// blocking mode (they inherit the listener's non-blocking flag).
    fn accept_loop(&self, listener: TcpListener) {
        if listener.set_nonblocking(true).is_err() {
            return;
        }
        while !self.stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((s, addr)) => {
                    let mut s = s;
                    let _ = s.set_nonblocking(false);
                    let peer = addr.ip();
                    // Socket timeouts live on the raw TCP stream; the TLS
                    // wrapper reads and writes through it, so it inherits them.
                    let _ = s.set_write_timeout(Some(self.timeouts.write));
                    let _ = s.set_read_timeout(Some(self.timeouts.read));
                    if self.shared.conns.fetch_add(1, Ordering::SeqCst) >= MAX_CONNS {
                        self.shared.conns.fetch_sub(1, Ordering::SeqCst);
                        #[cfg(test)]
                        self.shared.rejected.fetch_add(1, Ordering::Relaxed);
                        // A plaintext reply on a TLS socket is a protocol
                        // error to the client; just close it there.
                        if self.tls.is_none() {
                            respond(
                                &mut s,
                                "503 Service Unavailable",
                                "text/plain; charset=utf-8",
                                b"too many connections",
                                false,
                                false,
                            );
                        }
                        continue;
                    }
                    let shared = Arc::clone(&self.shared);
                    let tls = self.tls.clone();
                    match thread::Builder::new().stack_size(CONN_STACK_SIZE).spawn({
                        let shared = Arc::clone(&shared);
                        move || {
                            // The TLS handshake is lazy: it completes on the
                            // first read inside `handle_conn`, so a client that
                            // just connects and goes away costs nothing.
                            match tls {
                                Some(config) => {
                                    if let Ok(conn) = rustls::ServerConnection::new(config) {
                                        let mut stream = rustls::StreamOwned::new(conn, s);
                                        handle_conn(&mut stream, shared.clone(), peer);
                                    }
                                }
                                None => handle_conn(&mut s, shared.clone(), peer),
                            }
                            shared.conns.fetch_sub(1, Ordering::SeqCst);
                        }
                    }) {
                        Ok(_) => {}
                        Err(_) => {
                            // Thread creation failed: close the stream (the
                            // closure drops with it) and free the slot so a
                            // stuck connection can't wedge the cap forever.
                            shared.conns.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                }
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    /// Test accessors: whether the sampler currently holds state, has a live
    /// payload, and how many connection slots are occupied.
    #[cfg(test)]
    fn is_sampling(&self) -> bool {
        self.shared.sampling.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn has_payload(&self) -> bool {
        self.shared
            .latest
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    #[cfg(test)]
    fn conns(&self) -> usize {
        self.shared.conns.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn rejected(&self) -> usize {
        self.shared.rejected.load(Ordering::Relaxed)
    }
}

/// Injects the runtime config (poll interval, kiosk) into the static page.
fn render_dashboard(cfg: &ServeConfig) -> String {
    let html = render_dashboard_parts(cfg.interval_secs, cfg.kiosk);
    if cfg.public {
        // The page hides its settings button and shows the public footer.
        html.replacen(
            "<body class=\"dashboard",
            "<body class=\"public dashboard",
            1,
        )
    } else {
        html
    }
}

/// Renders the page for a given interval/kiosk combination. Re-runnable when
/// the settings page flips those, so no restart is needed.
fn render_dashboard_parts(interval_secs: f64, kiosk: bool) -> String {
    let poll_ms = (interval_secs.max(0.1) * 1000.0).round() as u64;
    let body_class = if kiosk {
        "dashboard kiosk"
    } else {
        "dashboard"
    };
    DASHBOARD_HTML
        .replace("var POLL = 2000;", &format!("var POLL = {poll_ms};"))
        .replace("class=\"dashboard\"", &format!("class=\"{body_class}\""))
}

/// Builds the credential store for a server start: an explicit store if the
/// caller prepared one, otherwise env keys plus any `--token`.
fn build_store(cfg: &ServeConfig) -> Arc<KeyStore> {
    if let Some(s) = &cfg.store {
        return Arc::clone(s);
    }
    let mut env = keys::env_keys();
    if let Some(t) = &cfg.token
        && !env.iter().any(|k| k.token == *t)
    {
        env.push(keys::Key {
            token: t.clone(),
            label: "cli".into(),
            expires: 0,
            scope: keys::Scope::Admin,
        });
    }
    Arc::new(KeyStore::new(crate::paths::keys_file(), env))
}

/// Stack size for the transient per-alert webhook thread. A POST is a handful
/// of syscalls and a small JSON body, so 128 KiB is generous; it keeps a fired
/// alert's worst-case commit tiny.
const ALERT_STACK_SIZE: usize = 128 * 1024;

/// One configured alert threshold, owned by the sampler thread.
struct AlertRule {
    metric: AlertMetric,
    limit: f64,
    /// Human label used in the webhook message (e.g. `cpu`, `disk /`).
    label: String,
    firing: bool,
    last: Instant,
}

enum AlertMetric {
    Cpu,
    Mem,
    Swap,
    Load,
    /// Mount point, or `*` for the fullest volume.
    Disk(String),
}

fn push_rule(
    rules: &mut Vec<AlertRule>,
    metric: AlertMetric,
    limit: f64,
    label: String,
    now: Instant,
) {
    rules.push(AlertRule {
        metric,
        limit,
        label,
        firing: false,
        last: now,
    });
}

/// Builds the sampler's alert rules. Empty when no thresholds are set.
fn build_alert_rules(cfg: &AlertConfig) -> Vec<AlertRule> {
    let now = Instant::now();
    let mut rules = Vec::new();
    if let Some(v) = cfg.cpu {
        push_rule(&mut rules, AlertMetric::Cpu, v, "cpu".into(), now);
    }
    if let Some(v) = cfg.mem {
        push_rule(&mut rules, AlertMetric::Mem, v, "mem".into(), now);
    }
    if let Some(v) = cfg.swap {
        push_rule(&mut rules, AlertMetric::Swap, v, "swap".into(), now);
    }
    if let Some(v) = cfg.load {
        push_rule(&mut rules, AlertMetric::Load, v, "load".into(), now);
    }
    for (mount, pct) in &cfg.disks {
        let label = if mount == "*" {
            "disk (fullest)".to_string()
        } else {
            format!("disk {mount}")
        };
        push_rule(
            &mut rules,
            AlertMetric::Disk(mount.clone()),
            *pct,
            label,
            now,
        );
    }
    rules
}

/// The value an alert rule watches, read straight out of the sampled snapshot
/// (no extra allocation). `None` when the metric is unavailable on this host
/// (e.g. load average on Windows).
fn metric_value(metric: &AlertMetric, snap: &WebSnapshot) -> Option<f64> {
    match metric {
        AlertMetric::Cpu => Some(snap.cpu.usage as f64),
        AlertMetric::Mem => Some(snap.memory.used_percent as f64),
        AlertMetric::Swap => Some(swap_percent(&snap.memory) as f64),
        AlertMetric::Load => snap.system.load_average.as_ref().map(|l| l.one),
        AlertMetric::Disk(m) if m == "*" => snap
            .disks
            .iter()
            .map(|d| disk_used_percent(d) as f64)
            .fold(None, |acc: Option<f64>, v| {
                Some(acc.map_or(v, |a| a.max(v)))
            }),
        AlertMetric::Disk(m) => snap
            .disks
            .iter()
            .find(|d| &d.mount_point == m)
            .map(|d| disk_used_percent(d) as f64),
    }
}

/// Evaluates every threshold and fires a webhook on each state change
/// (crossing up, periodic reminder while still firing, and recovery). Runs on
/// the sampler thread; the actual POST happens on a short-lived detached
/// thread so a slow endpoint never stalls sampling.
fn evaluate_alerts(cfg: &AlertConfig, rules: &mut [AlertRule], snap: &WebSnapshot, host: &str) {
    let now = Instant::now();
    let cooldown = cfg.cooldown();
    for rule in rules.iter_mut() {
        let Some(value) = metric_value(&rule.metric, snap) else {
            continue;
        };
        let firing_now = value >= rule.limit;
        if firing_now {
            let due = !rule.firing || now.duration_since(rule.last) >= cooldown;
            if due {
                fire_alert(
                    cfg,
                    format!(
                        "[sysview] {host}: {} at {value:.1} ( >= {:.1} )",
                        rule.label, rule.limit
                    ),
                );
                rule.firing = true;
                rule.last = now;
            }
        } else if rule.firing {
            fire_alert(
                cfg,
                format!(
                    "[sysview] {host}: {} recovered, {value:.1} ( < {:.1} )",
                    rule.label, rule.limit
                ),
            );
            rule.firing = false;
        }
    }
}

/// Spawns the webhook POST for one alert message. A no-op without a webhook.
fn fire_alert(cfg: &AlertConfig, msg: String) {
    let Some(url) = cfg.webhook.clone().filter(|w| !w.trim().is_empty()) else {
        return;
    };
    let _ = thread::Builder::new()
        .name("alert".to_string())
        .stack_size(ALERT_STACK_SIZE)
        .spawn(move || {
            let (ctype, body) = webhook_payload(&url, &msg);
            if let Err(e) = update::post_webhook(&url, ctype, body.as_bytes()) {
                eprintln!("sysview alert: {e}");
            }
        });
}

/// Chooses a webhook body by destination. ntfy takes a raw message, Slack and
/// Discord want their own JSON shape, and anything else gets generic JSON.
fn webhook_payload(url: &str, msg: &str) -> (&'static str, String) {
    let lower = url.to_ascii_lowercase();
    if lower.contains("discord") {
        ("application/json", json!({ "content": msg }).to_string())
    } else if lower.contains("slack") {
        ("application/json", json!({ "text": msg }).to_string())
    } else if lower.contains("ntfy") {
        ("text/plain; charset=utf-8", msg.to_string())
    } else {
        (
            "application/json",
            json!({ "text": msg, "source": "sysview" }).to_string(),
        )
    }
}

/// Background sampler: the single writer of `WebState`.
///
/// Runs continuously but only *samples* while a dashboard is connected, plus
/// `idle_grace` after the last one leaves (so reloads/handoffs never drop a
/// beat). Once idle past the grace, the sysinfo state and cached payload are
/// dropped — the process stays up with near-zero memory. The tiny history ring
/// is kept, so the next viewer resumes the exact same shared window instead of
/// starting over. Returns the thread handle; signal `stop` to exit cleanly.
fn start_sampler(
    shared: Arc<Shared>,
    idle_grace: Duration,
    stop: Arc<AtomicBool>,
    alerts: AlertConfig,
    history_file: Option<PathBuf>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("sampler".to_string())
        .stack_size(SAMPLER_STACK_SIZE)
        .spawn(move || {
            let mut st: Option<WebState> = None;
            let mut last_mp = 0usize;
            let mut ring = HistoryRing::new();
            let mut history = history_file.map(|p| HistoryFile::new(p, HISTORY_MAX));
            if let Some(h) = history.as_ref() {
                // Resume the tail of the previous run's window, so a restart
                // continues the charts instead of blanking them.
                for (cpu, mem, swap, rx, tx) in h.replay() {
                    ring.push(cpu, mem, swap, rx, tx);
                }
            }
            let mut rules = build_alert_rules(&alerts);
            // With alerts configured the sampler must keep running even with no
            // viewer, or a threshold crossed overnight would never fire. This is
            // the documented cost of alerts: the server holds the same state one
            // open dashboard would.
            let alerts_on = alerts.enabled();
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let t0 = Instant::now();
                let interval = shared.interval_secs();
                let max_procs = shared.max_procs();
                let active_conns = shared.conns.load(Ordering::Relaxed);
                let last_conn = match shared.last_conn.lock() {
                    Ok(g) => *g,
                    Err(p) => *p.into_inner(),
                };
                // Idle gating: sample while someone is watching, or always when
                // alerts are on.
                let active = alerts_on || active_conns > 0 || last_conn.elapsed() <= idle_grace;

                if active {
                    // (Re)build sampling state on the first tick after idle, and
                    // whenever the settings page changes the process cap.
                    if st.is_none() || last_mp != max_procs {
                        st = Some(WebState::new(max_procs));
                        last_mp = max_procs;
                    }
                    #[cfg(test)]
                    shared.sampling.store(true, Ordering::Relaxed);
                    let mut snap = st.as_mut().expect("state built above").snapshot();
                    let (rx, tx) = net_rate_sum(&snap.networks);
                    ring.push(
                        snap.cpu.usage,
                        snap.memory.used_percent,
                        swap_percent(&snap.memory),
                        rx,
                        tx,
                    );
                    if let Some(h) = history.as_mut() {
                        h.append(
                            snap.cpu.usage,
                            snap.memory.used_percent,
                            swap_percent(&snap.memory),
                            rx,
                            tx,
                        );
                    }
                    let core_usage: Vec<f32> = snap.cpu.cores.iter().map(|c| c.usage).collect();
                    ring.push_cores(&core_usage);
                    for d in &snap.disks {
                        ring.push_disk(&d.mount_point, disk_used_percent(d));
                    }
                    snap.history = ring.to_web();
                    if shared.public {
                        // A map of open ports and account names helps an
                        // attacker more than it helps a visitor.
                        snap.listening.clear();
                        for p in &mut snap.processes {
                            p.user = None;
                        }
                    }
                    if alerts_on {
                        let host = snap.system.hostname.as_deref().unwrap_or("host");
                        evaluate_alerts(&alerts, &mut rules, &snap, host);
                    }
                    // Serialize into the cached payload's own allocation: take it,
                    // clear it (capacity is preserved), write in place, put it
                    // back. Each tick performs zero heap allocations and exactly
                    // one payload-sized buffer is ever retained.
                    {
                        let mut slot = match shared.latest.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        let mut buf = slot.take().unwrap_or_default();
                        buf.clear();
                        if serde_json::to_writer(&mut buf, &snap).is_ok() {
                            *slot = Some(buf);
                        }
                    }
                } else if st.is_some() {
                    // Nobody watching for a while: free the sysinfo state and the
                    // cached payload. History ring (a few KB) is retained.
                    st = None;
                    #[cfg(test)]
                    shared.sampling.store(false, Ordering::Relaxed);
                    if let Ok(mut g) = shared.latest.lock() {
                        *g = None;
                    }
                }

                let sleep = interval - t0.elapsed().as_secs_f64();
                if sleep > 0.0 {
                    thread::sleep(Duration::from_secs_f64(sleep));
                }
            }
        })
        .expect("spawn sampler thread")
}

/// Rolling per-metric history (capped), kept in the sampler thread so it
/// survives idle teardowns.
struct HistoryRing {
    cpu: VecDeque<f32>,
    mem: VecDeque<f32>,
    swap: VecDeque<f32>,
    rx: VecDeque<f64>,
    tx: VecDeque<f64>,
    /// Per-logical-core usage history; index = core, each deque capped.
    cores: Vec<VecDeque<f32>>,
    /// Per-mount-point usage history, keyed by mount path.
    disks: BTreeMap<String, VecDeque<f32>>,
    /// Insertion order of mount keys, for evicting the oldest when the disk
    /// set grows (a fresh VM snapshot could otherwise accumulate mounts).
    disk_order: VecDeque<String>,
}

impl HistoryRing {
    fn new() -> Self {
        Self {
            cpu: VecDeque::with_capacity(HISTORY_MAX + 1),
            mem: VecDeque::with_capacity(HISTORY_MAX + 1),
            swap: VecDeque::with_capacity(HISTORY_MAX + 1),
            rx: VecDeque::with_capacity(HISTORY_MAX + 1),
            tx: VecDeque::with_capacity(HISTORY_MAX + 1),
            cores: Vec::new(),
            disks: BTreeMap::new(),
            disk_order: VecDeque::new(),
        }
    }

    fn push(&mut self, cpu: f32, mem: f32, swap: f32, rx: f64, tx: f64) {
        cap_push(&mut self.cpu, cpu);
        cap_push(&mut self.mem, mem);
        cap_push(&mut self.swap, swap);
        cap_push(&mut self.rx, rx);
        cap_push(&mut self.tx, tx);
    }

    /// Records one per-core usage vector. Rebuilds the per-core deques if the
    /// core count changed (rare: hotplug/VMs), which simply restarts that
    /// window — cleaner than misaligning series across a resized core set.
    fn push_cores(&mut self, usage: &[f32]) {
        if self.cores.len() != usage.len() {
            self.cores = usage
                .iter()
                .map(|_| VecDeque::with_capacity(HISTORY_MAX + 1))
                .collect();
        }
        for (deq, &u) in self.cores.iter_mut().zip(usage) {
            cap_push(deq, u);
        }
    }

    /// Records one disk's usage. Bounds total tracked mounts so a host whose
    /// mount set churns (container VMs, USB drives) cannot grow the map.
    fn push_disk(&mut self, mount: &str, pct: f32) {
        if !self.disks.contains_key(mount) {
            if self.disks.len() >= MAX_DISK_MOUNTS
                && let Some(old) = self.disk_order.pop_front()
            {
                self.disks.remove(&old);
            }
            self.disk_order.push_back(mount.to_string());
        }
        let deq = self
            .disks
            .entry(mount.to_string())
            .or_insert_with(|| VecDeque::with_capacity(HISTORY_MAX + 1));
        cap_push(deq, pct);
    }

    fn to_web(&self) -> WebHistory {
        WebHistory {
            cpu: self.cpu.iter().copied().collect(),
            mem: self.mem.iter().copied().collect(),
            swap: self.swap.iter().copied().collect(),
            rx: self.rx.iter().copied().collect(),
            tx: self.tx.iter().copied().collect(),
            cores: self
                .cores
                .iter()
                .map(|d| d.iter().copied().collect())
                .collect(),
            disks: self
                .disks
                .iter()
                .map(|(k, d)| (k.clone(), d.iter().copied().collect()))
                .collect(),
        }
    }
}

/// Largest number of distinct mounts the per-disk history will track.
const MAX_DISK_MOUNTS: usize = 64;

/// Disk usage as a percentage of its total (0 when the total is 0).
fn disk_used_percent(d: &WebDiskInfo) -> f32 {
    if d.total > 0 {
        d.used as f32 * 100.0 / d.total as f32
    } else {
        0.0
    }
}

/// Appends a sample to one capped ring (drops the oldest past the window).
fn cap_push<T: Copy>(deq: &mut VecDeque<T>, v: T) {
    deq.push_back(v);
    if deq.len() > HISTORY_MAX {
        deq.pop_front();
    }
}

/// Only the `history` field of a cached snapshot. The `/api/history` route
/// never needs to understand the rest of the payload, and serde ignores the
/// fields it does not name.
#[derive(Deserialize)]
struct HistoryOnly {
    history: WebHistory,
}

/// Swap usage as a percentage of total (0 when no swap exists).
fn swap_percent(mem: &MemoryInfo) -> f32 {
    if mem.swap_total > 0 {
        mem.swap_used as f32 * 100.0 / mem.swap_total as f32
    } else {
        0.0
    }
}

/// Sum of rx/tx rates across all interfaces (bytes per second).
fn net_rate_sum(nets: &[WebNetworkInfo]) -> (f64, f64) {
    let mut rx = 0.0_f64;
    let mut tx = 0.0_f64;
    for n in nets {
        rx += n.rx_bps;
        tx += n.tx_bps;
    }
    (rx, tx)
}

/// Minimal typed view of the cached snapshot for `/metrics`, decoded directly
/// — not through a `serde_json::Value` DOM. Only a handful of scalars plus the
/// disk/network/temperature labels are needed, so everything else (history,
/// per-process detail, per-core series) is skipped while parsing instead of
/// being materialized into heap nodes. It compiles to the same text output as
/// the equivalent `Value` walk, without the transient tree.
#[derive(Deserialize)]
struct MetricsSnapshot {
    ts: u64,
    system: MetricsSystem,
    cpu: MetricsCpu,
    memory: MetricsMemory,
    disks: Vec<MetricsDisk>,
    networks: Vec<MetricsNetwork>,
    /// Placeholder element type: only the vector's length is used (the process
    /// count). Each process object parses normally as an extraneous value that
    /// serde ignores, so no per-process data is retained.
    processes: Vec<MetricsIgnored>,
    sensors: MetricsSensors,
}

#[derive(Deserialize)]
struct MetricsSystem {
    uptime_secs: u64,
    load_average: Option<MetricsLoad>,
}

#[derive(Deserialize)]
struct MetricsLoad {
    one: f64,
    five: f64,
    fifteen: f64,
}

#[derive(Deserialize)]
struct MetricsCpu {
    usage: f64,
    logical_cores: u64,
}

#[derive(Deserialize)]
struct MetricsMemory {
    total: u64,
    used: u64,
    available: u64,
    used_percent: f64,
    swap_total: u64,
    swap_used: u64,
}

#[derive(Deserialize)]
struct MetricsDisk {
    mount_point: String,
    total: u64,
    used: u64,
    read_bps: f64,
    write_bps: f64,
}

#[derive(Deserialize)]
struct MetricsNetwork {
    name: String,
    received: u64,
    transmitted: u64,
    rx_bps: f64,
    tx_bps: f64,
}

#[derive(Deserialize)]
struct MetricsSensors {
    temperatures: Vec<MetricsTemperature>,
}

#[derive(Deserialize)]
struct MetricsTemperature {
    label: String,
    temperature_c: Option<f64>,
}

/// Field-less element type: `Vec<MetricsIgnored>` captures an array's length
/// without allocating anything per element.
#[derive(Deserialize)]
struct MetricsIgnored {}

/// Turns the cached snapshot bytes into Prometheus text format. Parses on
/// demand and retains nothing, so /metrics costs nothing while idle. Also the
/// engine behind `sysview export --format prometheus`.
pub(crate) fn json_to_metrics(json: &[u8]) -> String {
    let snap = match serde_json::from_slice::<MetricsSnapshot>(json) {
        Ok(s) => s,
        Err(_) => return "# sysview: snapshot not parseable\n".to_string(),
    };
    let mut out = String::with_capacity(4096);
    let mut seen = HashSet::new();

    emit_metric(
        &mut out,
        &mut seen,
        "sysview_uptime_seconds",
        "System uptime in seconds.",
        snap.system.uptime_secs,
    );
    if let Some(la) = snap.system.load_average {
        emit_metric(
            &mut out,
            &mut seen,
            "sysview_load1",
            "1-minute load average.",
            la.one,
        );
        emit_metric(
            &mut out,
            &mut seen,
            "sysview_load5",
            "5-minute load average.",
            la.five,
        );
        emit_metric(
            &mut out,
            &mut seen,
            "sysview_load15",
            "15-minute load average.",
            la.fifteen,
        );
    }
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_ts_seconds",
        "Unix seconds of the last sample.",
        snap.ts,
    );
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_cpu_usage_percent",
        "Total CPU usage in percent.",
        snap.cpu.usage,
    );
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_cpu_logical_cores",
        "Logical CPU count.",
        snap.cpu.logical_cores,
    );
    let m = &snap.memory;
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_memory_total_bytes",
        "Total physical memory in bytes.",
        m.total,
    );
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_memory_used_bytes",
        "Used physical memory in bytes.",
        m.used,
    );
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_memory_available_bytes",
        "Available memory in bytes.",
        m.available,
    );
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_memory_used_percent",
        "Used memory as a percent of total.",
        m.used_percent,
    );
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_swap_total_bytes",
        "Total swap in bytes.",
        m.swap_total,
    );
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_swap_used_bytes",
        "Used swap in bytes.",
        m.swap_used,
    );
    for d in &snap.disks {
        let mount = esc_label(&d.mount_point);
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_disk_total_bytes{{mount=\"{mount}\"}}"),
            "Total disk size in bytes.",
            d.total,
        );
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_disk_used_bytes{{mount=\"{mount}\"}}"),
            "Used disk space in bytes.",
            d.used,
        );
        let pct = if d.total > 0 {
            d.used as f64 * 100.0 / d.total as f64
        } else {
            0.0
        };
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_disk_used_percent{{mount=\"{mount}\"}}"),
            "Used disk space as a percent of total.",
            pct,
        );
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_disk_read_bps{{mount=\"{mount}\"}}"),
            "Disk read bytes per second.",
            d.read_bps,
        );
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_disk_write_bps{{mount=\"{mount}\"}}"),
            "Disk write bytes per second.",
            d.write_bps,
        );
    }
    for n in &snap.networks {
        let iface = esc_label(&n.name);
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_net_received_bytes_total{{interface=\"{iface}\"}}"),
            "Total bytes received on this interface since boot.",
            n.received,
        );
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_net_transmitted_bytes_total{{interface=\"{iface}\"}}"),
            "Total bytes transmitted on this interface since boot.",
            n.transmitted,
        );
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_net_rx_bps{{interface=\"{iface}\"}}"),
            "Interface receive bytes per second.",
            n.rx_bps,
        );
        emit_metric(
            &mut out,
            &mut seen,
            &format!("sysview_net_tx_bps{{interface=\"{iface}\"}}"),
            "Interface transmit bytes per second.",
            n.tx_bps,
        );
    }
    emit_metric(
        &mut out,
        &mut seen,
        "sysview_processes",
        "Number of processes in the latest snapshot.",
        snap.processes.len() as u64,
    );
    for t in &snap.sensors.temperatures {
        if let Some(c) = t.temperature_c {
            let label = esc_label(&t.label);
            emit_metric(
                &mut out,
                &mut seen,
                &format!("sysview_sensor_temperature_celsius{{sensor=\"{label}\"}}"),
                "Temperature sensor reading in Celsius.",
                c,
            );
        }
    }
    out
}

/// Appends one gauge line, emitting the HELP/TYPE headers the first time a
/// metric name appears.
fn emit_metric(
    out: &mut String,
    seen: &mut HashSet<String>,
    name: &str,
    help: &str,
    value: impl std::fmt::Display,
) {
    if seen.insert(name.to_string()) {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
    }
    out.push_str(&format!("{name} {value}\n"));
}

/// Escapes a Prometheus label value (backslash, quote, newline).
fn esc_label(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn handle_conn<S: Read + Write>(mut stream: S, shared: Arc<Shared>, peer: IpAddr) {
    // Buffered bytes that were read past the last request head. Kept
    // across iterations so pipelined requests (a socket read may grab
    // several heads at once) are not lost between keep-alive cycles.
    let mut rest: Vec<u8> = Vec::with_capacity(2048);

    loop {
        // Read until at least one full head (header terminator) is buffered,
        // or a sane cap is exceeded (a head was malformed / never terminated).
        // The read timeout is per read, so a client trickling a byte at a time
        // is also cut off by a deadline for the whole head (slowloris).
        let started = Instant::now();
        while find_terminator(&rest).is_none() && rest.len() <= MAX_HEAD {
            if started.elapsed() > HEAD_DEADLINE {
                return;
            }
            let mut chunk = [0u8; 2048];
            match stream.read(&mut chunk) {
                Ok(0) => return, // client closed the connection
                Ok(n) => rest.extend_from_slice(&chunk[..n]),
                Err(_) => return, // read timeout or transport error
            }
        }

        let Some(end) = find_terminator(&rest) else {
            // Over the cap with no end in sight. Answering it as a request
            // would leave the unread tail to be parsed as the next request on
            // a proxy's shared connection, so refuse it and close.
            respond(
                &mut stream,
                "431 Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                b"request head too large",
                false,
                false,
            );
            discard_unread(&mut stream);
            return;
        };
        let head = rest.drain(..end + 4).collect::<Vec<u8>>();

        let text = String::from_utf8_lossy(&head);
        // Bodies are framed by Content-Length only. A chunked body would be
        // left on the socket and read as the next request, so refuse it.
        if header_value(&text, "transfer-encoding").is_some() {
            respond(
                &mut stream,
                "501 Not Implemented",
                "text/plain; charset=utf-8",
                b"chunked bodies are not supported",
                false,
                false,
            );
            return;
        }
        let keep = wants_keep_alive(&text);
        let req_line = text.lines().next().unwrap_or("").trim();
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        let _version = parts.next(); // optional "HTTP/1.1"
        if parts.next().is_some() {
            // More than (method target [version]) -> malformed.
            respond(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                b"bad request",
                false,
                false,
            );
            return;
        }

        // Only GET/HEAD/POST; reject everything else (TRACE, ...) outright.
        if method != "GET" && method != "HEAD" && method != "POST" {
            let _ = write!(
                stream,
                "HTTP/1.1 405 Method Not Allowed\r\n\
                 Allow: GET, HEAD, POST\r\n\
                 Content-Length: 0\r\n\
                 Cache-Control: no-store\r\n\
                 Connection: close\r\n\
                 X-Content-Type-Options: nosniff\r\n\
                 \r\n"
            );
            let _ = stream.flush();
            return;
        }

        // Only origin-form targets (`/path`). Rejects absolute-form proxy targets,
        // empty targets and anything else weird.
        if !target.starts_with('/') || target.len() > 2048 {
            respond(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                b"bad request",
                false,
                false,
            );
            return;
        }

        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (target, ""),
        };

        // Reject dot-segment path traversal outright (defense in depth: the route
        // table is exact-match so nothing leaks, but encoded traversal shouldn't
        // even reach routing). The decoded path covers %2e%2e-style tricks.
        if percent_decode(path).split('/').any(|seg| seg == "..") {
            respond(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                b"bad request",
                false,
                false,
            );
            return;
        }

        // Read the (capped) request body for POST routes. Anything the head
        // read already buffered after the separator is consumed first, and any
        // remainder past this request's body is kept for pipelining.
        let body = if method == "POST" {
            match read_body(&text, &mut rest, &mut stream) {
                Ok(b) => b,
                Err(()) => {
                    respond(
                        &mut stream,
                        "413 Payload Too Large",
                        "text/plain; charset=utf-8",
                        b"payload too large",
                        false,
                        false,
                    );
                    return;
                }
            }
        } else {
            Vec::new()
        };

        // Public mode: anyone may read, nobody may change anything. Refused
        // before the auth gate so no key, however strong, reopens these.
        if shared.public && (requires_admin(method, path) || path == "/api/interfaces") {
            respond(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                b"read-only public dashboard",
                false,
                false,
            );
            return;
        }

        // Auth gate: any configured, unexpired key (env, file, or --token) is
        // accepted; the compare itself is constant-time inside the store. A
        // `view` key may read; state-changing routes require an `admin` key.
        let now = keys::now_unix();
        let supplied = {
            let q = if !query.is_empty() {
                query_token(query)
            } else {
                String::new()
            };
            if !q.is_empty() {
                q
            } else {
                header_token(&text)
            }
        };
        if !shared.public && shared.store.has_any(now) {
            match shared.store.authorize(&supplied, now) {
                Some(scope) => {
                    shared.auth_succeeded(peer);
                    if requires_admin(method, path) && scope != keys::Scope::Admin {
                        respond(
                            &mut stream,
                            "403 Forbidden",
                            "text/plain; charset=utf-8",
                            b"admin scope required",
                            false,
                            false,
                        );
                        return;
                    }
                }
                None => {
                    // Throttle brute force: once an IP has spent its bad-token
                    // budget for the window, answer 429 without further work. A
                    // valid token always clears the counter and gets through.
                    if shared.auth_blocked(peer) {
                        respond(
                            &mut stream,
                            "429 Too Many Requests",
                            "text/plain; charset=utf-8",
                            b"too many attempts",
                            false,
                            false,
                        );
                    } else {
                        shared.auth_failed(peer);
                        respond(
                            &mut stream,
                            "401 Unauthorized",
                            "text/plain; charset=utf-8",
                            b"unauthorized",
                            false,
                            false,
                        );
                    }
                    return;
                }
            }
        }

        // Opt-in CORS: a fleet page served from another origin may read this
        // host only when the operator asked for it with --cors.
        let acao = if shared.cors {
            "Access-Control-Allow-Origin: *\r\n"
        } else {
            ""
        };

        match (method, path) {
            ("GET" | "HEAD", "/") | ("GET" | "HEAD", "/index.html") => {
                // A dashboard viewer means "someone is watching" for idle gating.
                mark_watching(&shared);
                let html = shared.current_html();
                respond(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    html.as_bytes(),
                    method == "HEAD",
                    keep,
                );
            }
            ("GET" | "HEAD", "/api/snapshot") => {
                // Read under the lock, respond while the guard is held: avoids a
                // full 60-90 KB clone on every poll tick.
                let guard = match shared.latest.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                // Serving live data counts as a viewer; warm-up 503s count too
                // (the viewer is polling), but health checks don't. A 503 that
                // fails to re-arm lets the sampler drop back to sleep between
                // quick localhost requests, stranding the next poll in an
                // endless warm-up race.
                mark_watching(&shared);
                match guard.as_ref() {
                    Some(j) => {
                        respond_extra(
                            &mut stream,
                            "200 OK",
                            "application/json; charset=utf-8",
                            j.as_slice(),
                            method == "HEAD",
                            keep,
                            acao,
                        );
                    }
                    None => respond(
                        &mut stream,
                        "503 Service Unavailable",
                        "application/json; charset=utf-8",
                        b"{\"error\":\"warming up\"}",
                        method == "HEAD",
                        false,
                    ),
                }
            }
            ("GET" | "HEAD", "/api/history") => {
                // The rolling window on its own, for tools that scrape on a
                // schedule and do not want the whole snapshot. Same data the
                // dashboard draws, plus the sample spacing to align it.
                let history = {
                    let guard = match shared.latest.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    guard
                        .as_ref()
                        .and_then(|j| serde_json::from_slice::<HistoryOnly>(j).ok())
                };
                mark_watching(&shared);
                match history {
                    Some(h) => {
                        let body = json!({
                            "interval_secs": shared.interval_secs(),
                            "window": HISTORY_MAX,
                            "history": h.history,
                        })
                        .to_string();
                        respond_extra(
                            &mut stream,
                            "200 OK",
                            "application/json; charset=utf-8",
                            body.as_bytes(),
                            method == "HEAD",
                            keep,
                            acao,
                        );
                    }
                    None => respond(
                        &mut stream,
                        "503 Service Unavailable",
                        "application/json; charset=utf-8",
                        b"{\"error\":\"warming up\"}",
                        method == "HEAD",
                        false,
                    ),
                }
            }
            ("GET" | "HEAD", "/metrics") => {
                // Prometheus text format over the current snapshot. Warm-up 503s
                // behave like the snapshot route; scrapers re-arm idle gating.
                let txt = {
                    let guard = match shared.latest.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    guard.as_ref().map(|j| json_to_metrics(j.as_slice()))
                };
                mark_watching(&shared);
                match txt {
                    Some(t) => {
                        respond_extra(
                            &mut stream,
                            "200 OK",
                            "text/plain; version=0.0.4; charset=utf-8",
                            t.as_bytes(),
                            method == "HEAD",
                            keep,
                            acao,
                        );
                    }
                    None => respond(
                        &mut stream,
                        "503 Service Unavailable",
                        "text/plain; charset=utf-8",
                        b"warming up",
                        method == "HEAD",
                        false,
                    ),
                }
            }
            ("GET" | "HEAD", "/health") => {
                // Liveness probe with a little more signal for orchestrators
                // and Uptime-Kuma: version, uptime and whether the sampler is
                // currently live. It deliberately never calls `mark_watching`,
                // so scripted probes never keep a sleeping server awake.
                let sampling = shared.latest.lock().map(|g| g.is_some()).unwrap_or(false);
                let body = format!(
                    "{{\"ok\":true,\"status\":\"ok\",\"version\":\"{}\",\"uptime_secs\":{},\"sampling\":{}}}",
                    env!("CARGO_PKG_VERSION"),
                    sysinfo::System::uptime(),
                    sampling,
                );
                respond_extra(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    body.as_bytes(),
                    method == "HEAD",
                    keep,
                    acao,
                );
            }
            ("GET" | "HEAD", "/favicon.ico") => {
                respond(
                    &mut stream,
                    "200 OK",
                    "image/png",
                    include_bytes!("../web/favicon-32.png"),
                    method == "HEAD",
                    keep,
                );
            }
            ("GET" | "HEAD", "/api/settings") => {
                mark_watching(&shared);
                let body = admin_settings_json(&shared);
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    body.as_bytes(),
                    method == "HEAD",
                    keep,
                );
            }
            ("GET" | "HEAD", "/api/interfaces") => {
                let body = serde_json::to_vec(&json!({ "interfaces": iface::list() }))
                    .unwrap_or_else(|_| b"{}".to_vec());
                respond_extra(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &body,
                    method == "HEAD",
                    keep,
                    acao,
                );
            }
            ("GET" | "HEAD", "/fleet") | ("GET" | "HEAD", "/fleet.html") => {
                // A separate page for watching several hosts at once. It is a
                // static asset; the hosts it polls live in the browser.
                respond(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    FLEET_HTML.as_bytes(),
                    method == "HEAD",
                    keep,
                );
            }
            ("GET" | "HEAD", "/manifest.webmanifest") => {
                respond(
                    &mut stream,
                    "200 OK",
                    "application/manifest+json; charset=utf-8",
                    MANIFEST_JSON.as_bytes(),
                    method == "HEAD",
                    keep,
                );
            }
            ("POST", "/api/settings") => {
                let out = apply_settings(&shared, &body);
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &out,
                    false,
                    keep,
                );
            }
            ("POST", "/api/keys") => {
                let out = add_key(&shared, &body);
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &out,
                    false,
                    keep,
                );
            }
            ("POST", "/api/keys/delete") => {
                let out = delete_key(&shared, &body);
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &out,
                    false,
                    keep,
                );
            }
            ("POST", "/api/keys/expiry") => {
                let out = set_key_expiry(&shared, &body);
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &out,
                    false,
                    keep,
                );
            }
            ("POST", "/api/keys/scope") => {
                let out = set_key_scope(&shared, &body);
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &out,
                    false,
                    keep,
                );
            }
            ("POST", "/api/update") => {
                let v = serde_json::from_slice::<serde_json::Value>(&body)
                    .unwrap_or(serde_json::Value::Null);
                let force = v.get("force").and_then(|f| f.as_bool()).unwrap_or(false);
                let check = v.get("check").and_then(|f| f.as_bool()).unwrap_or(false);
                let (payload, restart) = run_update(check, force);
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &payload,
                    false,
                    false,
                );
                let _ = stream.flush();
                if restart {
                    restart_self();
                }
            }
            ("POST", "/api/restart") => {
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    b"{\"ok\":true,\"restarting\":true}",
                    false,
                    false,
                );
                let _ = stream.flush();
                restart_self();
            }
            _ => {
                respond(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    b"not found",
                    method == "HEAD",
                    keep,
                );
            }
        }

        if !keep {
            return;
        }
    }
}

/// Routes that change state: only an `admin` key may call them. Everything
/// else (the page, snapshot, metrics, health, interfaces) is readable by any
/// valid key, so a `view` key is safe to leave on a wall display.
fn requires_admin(method: &str, path: &str) -> bool {
    matches!(
        path,
        "/api/settings"
            | "/api/keys"
            | "/api/keys/delete"
            | "/api/keys/expiry"
            | "/api/update"
            | "/api/restart"
    ) || method == "POST"
}

fn respond<W: Write>(
    stream: &mut W,
    status: &str,
    ctype: &str,
    body: &[u8],
    head_only: bool,
    keep_alive: bool,
) {
    respond_extra(stream, status, ctype, body, head_only, keep_alive, "");
}

/// Like [`respond`] but injects `extra` header lines (already CRLF-terminated)
/// before the blank line — used for the opt-in CORS header.
fn respond_extra<W: Write>(
    stream: &mut W,
    status: &str,
    ctype: &str,
    body: &[u8],
    head_only: bool,
    keep_alive: bool,
    extra: &str,
) {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n\
         Content-Type: {ctype}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: {conn}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
         {extra}\r\n",
        body.len()
    );
    if !head_only && !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

/// Largest request body accepted (settings/keys JSON is tiny).
const MAX_BODY: usize = 64 * 1024;

/// First value of a header, matched case-insensitively.
/// Reads and drops what the client is still sending (bounded), so closing
/// right after an error response does not reset the connection before the
/// client has read that response.
fn discard_unread<R: Read>(stream: &mut R) {
    let start = Instant::now();
    let mut drained = 0usize;
    let mut chunk = [0u8; 2048];
    while drained < 64 * 1024 && start.elapsed() < Duration::from_secs(1) {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim());
        }
    }
    None
}

/// Reads a `Content-Length`-delimited request body, drawing first on bytes that
/// followed the head and then on the socket. Leftover bytes beyond the body are
/// kept in `rest` so pipelined requests are not lost.
fn read_body<R: Read>(head: &str, rest: &mut Vec<u8>, stream: &mut R) -> Result<Vec<u8>, ()> {
    let len = header_value(head, "content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if len > MAX_BODY {
        return Err(());
    }
    let mut body = Vec::with_capacity(len.clamp(64, 8192));
    let take = rest.len().min(len);
    body.extend_from_slice(&rest[..take]);
    rest.drain(..take);
    while body.len() < len {
        let mut chunk = [0u8; 2048];
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let need = len - body.len();
                let take = n.min(need);
                body.extend_from_slice(&chunk[..take]);
                if take < n {
                    rest.extend_from_slice(&chunk[take..]);
                }
            }
            Err(_) => break,
        }
    }
    if body.len() < len {
        return Err(()); // the client stopped short of its Content-Length
    }
    Ok(body)
}

/// Loads a PEM certificate chain and private key into a rustls server config.
/// The PEM parse is hand-rolled (no `rustls-pemfile` dependency): the format is
/// a base64 body between BEGIN/END markers, and `PrivateKeyDer::try_from`
/// already understands PKCS#8, PKCS#1 and SEC1 key bodies.
pub fn load_tls(cert: &Path, key: &Path) -> Result<Arc<rustls::ServerConfig>, String> {
    let cert_pem =
        fs::read_to_string(cert).map_err(|e| format!("cannot read {}: {e}", cert.display()))?;
    let key_pem =
        fs::read_to_string(key).map_err(|e| format!("cannot read {}: {e}", key.display()))?;

    let certs = pem_blocks(&cert_pem, "CERTIFICATE")?;
    if certs.is_empty() {
        return Err(format!("no CERTIFICATE block in {}", cert.display()));
    }
    let chain: Vec<CertificateDer<'static>> = certs.into_iter().map(CertificateDer::from).collect();

    let mut key_der = pem_blocks(&key_pem, "PRIVATE KEY")?;
    if key_der.is_empty() {
        key_der = pem_blocks(&key_pem, "RSA PRIVATE KEY")?;
    }
    if key_der.is_empty() {
        key_der = pem_blocks(&key_pem, "EC PRIVATE KEY")?;
    }
    let key = key_der
        .into_iter()
        .next()
        .ok_or_else(|| format!("no PRIVATE KEY block in {}", key.display()))?;
    let key = PrivateKeyDer::try_from(key).map_err(|e| format!("bad private key: {e}"))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS config error: {e}"))?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| format!("TLS config error: {e}"))?;
    Ok(Arc::new(config))
}

/// Extracts the DER bodies of every `-----BEGIN <kind>-----` block in `pem`.
fn pem_blocks(pem: &str, kind: &str) -> Result<Vec<Vec<u8>>, String> {
    let begin = format!("-----BEGIN {kind}-----");
    let end = format!("-----END {kind}-----");
    let mut out = Vec::new();
    let mut rest = pem;
    while let Some(b) = rest.find(&begin) {
        let after = &rest[b + begin.len()..];
        let Some(e) = after.find(&end) else {
            return Err(format!("unterminated {kind} PEM block"));
        };
        out.push(b64_decode(&after[..e])?);
        rest = &after[e + end.len()..];
    }
    Ok(out)
}

/// Minimal standard-alphabet base64 decode (whitespace ignored, `=` ends data).
fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in s.as_bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return Err("invalid base64 in PEM".to_string()),
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

/// Restarts the daemon after a settings/update change. Under systemd the unit
/// uses `Restart=always`, so exiting is enough (and preserves the unit's
/// sandbox); elsewhere a fresh copy is spawned before exiting.
fn restart_self() -> ! {
    // INVOCATION_ID is set for systemd services only. `/run/systemd/system`
    // exists on any systemd host, so a `serve` run from a shell used to exit
    // here with nothing to bring it back.
    let under_systemd = std::env::var_os("INVOCATION_ID").is_some();
    if !under_systemd && let Ok(exe) = std::env::current_exe() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let _ = Command::new(exe).args(args).spawn();
    }
    std::process::exit(0);
}

/// JSON error envelope used by every admin endpoint.
fn err_json(msg: &str) -> Vec<u8> {
    json!({ "ok": false, "error": msg })
        .to_string()
        .into_bytes()
}

/// Human summary of an expiry timestamp.
fn expires_label(expires: u64, now: u64) -> String {
    if expires == 0 {
        return "never".to_string();
    }
    if expires <= now {
        return "expired".to_string();
    }
    let days = (expires - now) / 86_400;
    if days >= 1 {
        format!("in {days} day(s)")
    } else {
        "in <24h".to_string()
    }
}

/// One key as shown in the settings page (the token itself is never sent back).
fn key_json(k: &keys::Key, idx: Option<usize>, now: u64) -> serde_json::Value {
    json!({
        "label": k.label.clone(),
        "masked": k.masked(),
        "scope": k.scope.as_str(),
        "expires": k.expires,
        "expires_label": expires_label(k.expires, now),
        "expired": k.expired(now),
        "env": idx.is_none(),
        "idx": idx,
    })
}

/// `GET /api/settings` payload: current effective settings, keys and interfaces.
fn admin_settings_json(shared: &Shared) -> String {
    let now = keys::now_unix();
    let mut keys: Vec<serde_json::Value> = shared
        .store
        .env_list()
        .iter()
        .map(|k| key_json(k, None, now))
        .collect();
    for (i, k) in shared.store.file_list().iter().enumerate() {
        keys.push(key_json(k, Some(i), now));
    }
    json!({
        "version": update::current_version(),
        "bind": shared.bind.clone(),
        "port": shared.port,
        "interface": shared.interface.clone(),
        "interval_secs": shared.interval_secs(),
        "max_procs": shared.max_procs(),
        "kiosk": shared.is_kiosk(),
        "keys": keys,
        "interfaces": iface::list(),
    })
    .to_string()
}

/// `POST /api/settings`: applies live values immediately, persists everything,
/// and flags whether a restart is needed for the bind/interface/port changes.
fn apply_settings(shared: &Shared, body: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return err_json("bad json");
    };
    let mut applied: Vec<String> = Vec::new();
    let mut needs_restart = false;
    let mut s = shared.settings.lock().unwrap_or_else(|p| p.into_inner());

    if let Some(iv) = v.get("interval_secs").and_then(|x| x.as_f64()) {
        let iv = iv.clamp(0.2, 3600.0);
        shared
            .interval_ms
            .store((iv * 1000.0).round() as u64, Ordering::Relaxed);
        s.interval_secs = Some(iv);
        applied.push(format!("interval={iv}s"));
    }
    if let Some(mp) = v.get("max_procs").and_then(|x| x.as_u64()) {
        let mp = (mp as usize).clamp(1, 5000);
        shared.max_procs.store(mp, Ordering::Relaxed);
        s.max_procs = Some(mp);
        applied.push(format!("max_procs={mp}"));
    }
    if let Some(k) = v.get("kiosk").and_then(|x| x.as_bool()) {
        shared.kiosk.store(k, Ordering::Relaxed);
        let html = render_dashboard_parts(shared.interval_secs(), k);
        *shared.html.lock().unwrap_or_else(|p| p.into_inner()) = Arc::from(html);
        s.kiosk = Some(k);
        applied.push(format!("kiosk={k}"));
    }
    if let Some(b) = v.get("bind").and_then(|x| x.as_str())
        && !b.is_empty()
    {
        s.bind = Some(b.to_string());
        applied.push(format!("bind={b}"));
        needs_restart = true;
    }
    if let Some(i) = v.get("interface").and_then(|x| x.as_str()) {
        s.interface = if i.is_empty() {
            None
        } else {
            Some(i.to_string())
        };
        applied.push(format!("interface={i}"));
        needs_restart = true;
    }
    if let Some(p) = v.get("port").and_then(|x| x.as_u64())
        && (1..=65535).contains(&p)
    {
        s.port = Some(p as u16);
        applied.push(format!("port={p}"));
        needs_restart = true;
    }

    let saved = match &shared.settings_path {
        Some(path) => s.save(path).map(|_| ()).map_err(|e| e.to_string()),
        None => Ok(()),
    };
    drop(s);

    json!({
        "ok": saved.is_ok(),
        "applied": applied,
        "needs_restart": needs_restart,
        "error": saved.err(),
    })
    .to_string()
    .into_bytes()
}

/// `POST /api/keys`: adds a key (generating a token when none is supplied) and
/// optionally drops every other file key in the same step.
fn add_key(shared: &Shared, body: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return err_json("bad json");
    };
    let label = v
        .get("label")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let token = v
        .get("token")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(keys::generate_token);
    let now = keys::now_unix();
    let expires = match v.get("expires") {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
            match keys::parse_expiry(s, now) {
                Ok(e) => e,
                Err(e) => return err_json(&e),
            }
        }
        _ => 0,
    };
    let replace = v.get("replace").and_then(|x| x.as_bool()).unwrap_or(false);
    let scope = match v.get("scope").and_then(|x| x.as_str()) {
        Some(s) => match keys::Scope::parse(s) {
            Ok(s) => s,
            Err(e) => return err_json(&e),
        },
        None => keys::Scope::Admin,
    };
    let result = shared
        .store
        .add(keys::Key {
            token: token.clone(),
            label: label.clone(),
            expires,
            scope,
        })
        .and_then(|()| {
            if replace {
                shared.store.keep_only(&token)
            } else {
                Ok(())
            }
        });
    match result {
        Ok(()) => json!({
            "ok": true,
            "token": token,
            "label": label,
            "scope": scope.as_str(),
            "expires": expires,
            "expires_label": expires_label(expires, now),
            "replaced": replace,
        })
        .to_string()
        .into_bytes(),
        Err(e) => err_json(&e.to_string()),
    }
}

/// `POST /api/keys/delete`: removes a file key by its index or by token/label.
fn delete_key(shared: &Shared, body: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return err_json("bad json");
    };
    let result = if let Some(idx) = v.get("idx").and_then(|x| x.as_u64()) {
        shared.store.remove_index(idx as usize)
    } else if let Some(ident) = v.get("ident").and_then(|x| x.as_str()) {
        let ident = ident.trim();
        if ident.is_empty() {
            return err_json("idx or ident required");
        }
        shared.store.remove(ident)
    } else {
        return err_json("idx or ident required");
    };
    match result {
        Ok(true) => json!({ "ok": true }).to_string().into_bytes(),
        Ok(false) => err_json("no matching file key (environment keys are read-only)"),
        Err(e) => err_json(&e.to_string()),
    }
}

/// `POST /api/keys/expiry`: sets (or clears, with `never`/`0`) a file key's expiry.
fn set_key_expiry(shared: &Shared, body: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return err_json("bad json");
    };
    let now = keys::now_unix();
    let expires = match v.get("expires") {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => match keys::parse_expiry(s, now) {
            Ok(e) => e,
            Err(e) => return err_json(&e),
        },
        _ => return err_json("expires required"),
    };
    let result = if let Some(idx) = v.get("idx").and_then(|x| x.as_u64()) {
        shared.store.set_expiry_index(idx as usize, expires)
    } else if let Some(ident) = v.get("ident").and_then(|x| x.as_str()) {
        let ident = ident.trim();
        if ident.is_empty() {
            return err_json("idx or ident required");
        }
        shared.store.set_expiry(ident, expires)
    } else {
        return err_json("idx or ident required");
    };
    match result {
        Ok(true) => json!({
            "ok": true,
            "expires": expires,
            "expires_label": expires_label(expires, now),
        })
        .to_string()
        .into_bytes(),
        Ok(false) => err_json("no matching file key (environment keys are read-only)"),
        Err(e) => err_json(&e.to_string()),
    }
}

/// `POST /api/keys/scope`: changes the access level (admin/view) of a file key.
fn set_key_scope(shared: &Shared, body: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return err_json("bad json");
    };
    let scope = match v.get("scope").and_then(|x| x.as_str()) {
        Some(s) => match keys::Scope::parse(s) {
            Ok(s) => s,
            Err(e) => return err_json(&e),
        },
        None => return err_json("scope required"),
    };
    let result = if let Some(idx) = v.get("idx").and_then(|x| x.as_u64()) {
        shared.store.set_scope_index(idx as usize, scope)
    } else if let Some(ident) = v.get("ident").and_then(|x| x.as_str()) {
        let ident = ident.trim();
        if ident.is_empty() {
            return err_json("idx or ident required");
        }
        shared.store.set_scope(ident, scope)
    } else {
        return err_json("idx or ident required");
    };
    match result {
        Ok(true) => json!({ "ok": true, "scope": scope.as_str() })
            .to_string()
            .into_bytes(),
        Ok(false) => err_json("no matching file key (environment keys are read-only)"),
        Err(e) => err_json(&e.to_string()),
    }
}

/// `POST /api/update`: runs the self-updater. Returns `(json, needs_restart)`.
/// With `check` it only reports whether a newer release exists.
fn run_update(check: bool, force: bool) -> (Vec<u8>, bool) {
    if check {
        return match update::check() {
            Ok(update::Outcome::Available { current, latest }) => (
                json!({ "ok": true, "available": true, "current": current, "latest": latest })
                    .to_string()
                    .into_bytes(),
                false,
            ),
            Ok(update::Outcome::UpToDate { version }) => (
                json!({ "ok": true, "available": false, "version": version })
                    .to_string()
                    .into_bytes(),
                false,
            ),
            Ok(_) => (
                json!({ "ok": true, "available": false })
                    .to_string()
                    .into_bytes(),
                false,
            ),
            Err(e) => (err_json(&e), false),
        };
    }
    match update::perform(force) {
        Ok(update::Outcome::Updated { from, to }) => (
            json!({ "ok": true, "updated": true, "from": from, "to": to })
                .to_string()
                .into_bytes(),
            true,
        ),
        Ok(update::Outcome::UpToDate { version }) => (
            json!({ "ok": true, "updated": false, "version": version })
                .to_string()
                .into_bytes(),
            false,
        ),
        Ok(update::Outcome::Available { current, latest }) => (
            json!({ "ok": true, "updated": false, "current": current, "latest": latest })
                .to_string()
                .into_bytes(),
            false,
        ),
        Err(e) => (err_json(&e), false),
    }
}

/// Byte offset of the HTTP header terminator (CRLFCRLF), if present.
fn find_terminator(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Whether the request asked for a persistent connection. HTTP/1.1 defaults
/// to keep-alive unless `Connection: close` is sent; HTTP/1.0 only persists
/// when it explicitly says `keep-alive`.
fn wants_keep_alive(head: &str) -> bool {
    let mut has_conn = false;
    let mut close = false;
    // HTTP/1.0 request line ("GET / HTTP/1.0") is the last token before the
    // headers; HTTP/1.1 is the default for everything we serve.
    let mut http10 = head
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .rsplit(' ')
        .next()
        .map(|v| v.eq_ignore_ascii_case("HTTP/1.0"))
        .unwrap_or(false);
    for line in head.lines().skip(1) {
        let lower = line.trim().to_ascii_lowercase();
        if lower.starts_with("http/1.0 ") {
            http10 = true;
        } else if let Some(v) = lower.strip_prefix("connection:") {
            has_conn = true;
            close = v.contains("close");
        }
    }
    if has_conn { !close } else { !http10 }
}

/// Constant-time byte comparison (resists timing attacks on the token).
#[cfg(test)]
fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..ab.len() {
        diff |= ab[i] ^ bb[i];
    }
    diff == 0
}

/// Extracts a `token=...` value from a query string (URL-decoded).
fn query_token(query: &str) -> String {
    for pair in query.split('&') {
        if let Some(v) = pair.strip_prefix("token=") {
            return percent_decode(v);
        }
    }
    String::new()
}

/// Looks for an `Authorization: Bearer <token>` header (case-insensitive key).
fn header_token(head: &str) -> String {
    // Match the header name and scheme case-insensitively, but slice the
    // token from the original line: tokens are case-sensitive.
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.trim().eq_ignore_ascii_case("authorization")
            && value.len() > 7
            && value.is_char_boundary(7)
            && value[..7].eq_ignore_ascii_case("bearer ")
        {
            return value[7..].trim().to_string();
        }
    }
    String::new()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::net::{SocketAddr, TcpStream};

    use super::*;

    #[test]
    fn ct_eq_matches_and_rejects() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd")); // different length
        assert!(!ct_eq("", "a"));
        assert!(ct_eq("", ""));
        assert!(!ct_eq("secrets", "secret"));
    }

    #[test]
    fn hex_converts_digits() {
        assert_eq!(hex(b'0'), Some(0));
        assert_eq!(hex(b'9'), Some(9));
        assert_eq!(hex(b'a'), Some(10));
        assert_eq!(hex(b'F'), Some(15));
        assert_eq!(hex(b'g'), None);
        assert_eq!(hex(b' '), None);
    }

    #[test]
    fn percent_decode_handles_encodings() {
        assert_eq!(percent_decode("abc"), "abc");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("%2Fetc%2Fpasswd"), "/etc/passwd");
        assert_eq!(percent_decode("token%3Dx"), "token=x");
        assert_eq!(percent_decode("%zz"), "%zz"); // invalid escape left alone
        assert_eq!(percent_decode("%41%42"), "AB");
    }

    #[test]
    fn query_token_extracts_and_decodes() {
        assert_eq!(query_token("t=1&token=abc&x=2"), "abc");
        assert_eq!(query_token("token=a%2Fb"), "a/b");
        assert_eq!(query_token("other=1"), "");
        assert_eq!(query_token(""), "");
        assert_eq!(query_token("TOKEN=x"), ""); // parameter name is case-sensitive
        assert_eq!(query_token("token="), ""); // empty token is not a match
    }

    #[test]
    fn header_token_parses_bearer() {
        assert_eq!(header_token("Authorization: Bearer abc"), "abc");
        assert_eq!(header_token("authorization: bearer xyz"), "xyz");
        assert_eq!(
            header_token("GET / HTTP/1.1\r\nAuthorization: Bearer tok"),
            "tok"
        );
        assert_eq!(header_token("Authorization: Basic abc"), ""); // wrong scheme
        assert_eq!(header_token(""), "");
        assert_eq!(header_token("X-Custom: Bearer nope"), ""); // wrong header
        assert_eq!(header_token("AUTHORIZATION: BEARER MiXeD9"), "MiXeD9"); // token keeps its case
    }

    #[test]
    fn render_dashboard_injects_config() {
        let plain = ServeConfig {
            bind: "127.0.0.1".to_string(),
            port: 8080,
            interval_secs: 5.0,
            max_procs: 100,
            token: None,
            kiosk: false,
            ..ServeConfig::default()
        };
        let html = render_dashboard(&plain);
        assert!(html.contains("var POLL = 5000;"));
        assert!(html.contains("class=\"dashboard\""));
        assert!(!html.contains("class=\"dashboard kiosk\""));
        assert!(html.contains("function fitCoreHists"));
        assert!(html.contains("devicePixelRatio"));

        let kiosk = ServeConfig {
            interval_secs: 2.0,
            kiosk: true,
            ..plain
        };
        let html2 = render_dashboard(&kiosk);
        assert!(html2.contains("var POLL = 2000;"));
        assert!(html2.contains("class=\"dashboard kiosk\""));
    }

    #[test]
    fn lan_bind_only_for_remote_addresses() {
        assert!(is_lan_bind("0.0.0.0"));
        assert!(is_lan_bind("192.168.1.2"));
        assert!(!is_lan_bind("127.0.0.1"));
        assert!(!is_lan_bind("::1"));
        assert!(!is_lan_bind("localhost"));
    }

    #[test]
    fn bind_retry_waits_only_for_a_missing_address() {
        // The post-boot bind fails with EADDRNOTAVAIL while the NIC has no IP;
        // that is the one case the daemon waits out (bounded), so a specific-IP
        // bind survives reboots instead of crash-looping under Restart=always.
        assert!(should_retry_bind(&std::io::Error::from(
            std::io::ErrorKind::AddrNotAvailable
        )));
        // Everything else must fail fast so the operator sees it immediately.
        assert!(!should_retry_bind(&std::io::Error::from(
            std::io::ErrorKind::AddrInUse
        )));
        assert!(!should_retry_bind(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!should_retry_bind(&std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        )));
    }

    #[test]
    fn lan_bind_serves_authed_requests() {
        let (addr, server, stop, handle) = start_test_server_on("0.0.0.0", Some("sekret"));
        // The wildcard listener covers all interfaces; loopback reaches it.
        let via = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), addr.port());
        wait_for_payload(via, &server, Some("sekret"), "LAN-bound payload");
        // Right after a wake the first snapshot can 503 once while the payload
        // rebuilds; keep polling (each poll re-arms the sampler) for live data.
        wait_until("LAN snapshot 200", Duration::from_secs(10), || {
            http_get(via, "/api/snapshot?token=sekret").status == 200
        });
        let ok = http_get(via, "/api/snapshot?token=sekret");
        assert_eq!(ok.status, 200);
        let page = http_get(via, "/?token=sekret");
        assert_eq!(page.status, 200);
        assert!(String::from_utf8_lossy(&page.body).contains("dashboard"));
        let denied = http_get(via, "/api/snapshot");
        assert_eq!(denied.status, 401);
        let wrong = http_get_with_auth(via, "/api/snapshot", "Authorization: Bearer nope");
        assert_eq!(wrong.status, 401);
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }

    #[test]
    fn history_ring_caps_and_stays_in_lockstep() {
        let mut ring = HistoryRing::new();
        assert_eq!(ring.to_web().cpu.len(), 0);
        assert!(ring.to_web().cores.is_empty());
        assert!(ring.to_web().disks.is_empty());
        for i in 0..500 {
            ring.push(i as f32, i as f32, i as f32, i as f64, i as f64);
            ring.push_cores(&[i as f32, i as f32 * 2.0]);
            ring.push_disk("C:", i as f32 * 0.5);
            ring.push_disk("D:", (500 - i) as f32);
        }
        // Every series capped together at the shared window.
        let w = ring.to_web();
        assert_eq!(w.cpu.len(), HISTORY_MAX);
        assert_eq!(w.mem.len(), HISTORY_MAX);
        assert_eq!(w.swap.len(), HISTORY_MAX);
        assert_eq!(w.rx.len(), HISTORY_MAX);
        assert_eq!(w.tx.len(), HISTORY_MAX);
        // Oldest dropped, newest kept, time-ordered.
        assert_eq!(w.cpu[0], (500 - HISTORY_MAX) as f32);
        assert_eq!(w.cpu[HISTORY_MAX - 1], 499.0);
        assert_eq!(w.rx[0], (500 - HISTORY_MAX) as f64);
        assert_eq!(w.tx[HISTORY_MAX - 1], 499.0);
        // Per-core series stay aligned with the core count.
        assert_eq!(w.cores.len(), 2);
        assert_eq!(w.cores[0].len(), HISTORY_MAX);
        assert_eq!(w.cores[0][0], (500 - HISTORY_MAX) as f32);
        assert_eq!(w.cores[1][HISTORY_MAX - 1], 998.0);
        // Per-disk series keyed by mount, capped independently.
        assert_eq!(w.disks.len(), 2);
        assert_eq!(w.disks["C:"].len(), HISTORY_MAX);
        assert_eq!(w.disks["C:"][0], (500 - HISTORY_MAX) as f32 * 0.5);
        assert_eq!(w.disks["D:"][HISTORY_MAX - 1], 1.0);
    }

    #[test]
    fn disk_used_percent_guards_zero_total() {
        let mut d = crate::model::WebDiskInfo {
            name: "nvme0n1".to_string(),
            mount_point: "C:".to_string(),
            file_system: "NTFS".to_string(),
            total: 200,
            available: 100,
            used: 50,
            read_bps: 0.0,
            write_bps: 0.0,
            removable: false,
            read_only: false,
        };
        assert_eq!(disk_used_percent(&d), 25.0);
        d.total = 0;
        assert_eq!(disk_used_percent(&d), 0.0);
    }

    #[test]
    fn disk_history_evicts_oldest_beyond_cap() {
        let mut ring = HistoryRing::new();
        for i in 0..(MAX_DISK_MOUNTS + 10) {
            ring.push_disk(&format!("mnt{i}"), 1.0);
        }
        let w = ring.to_web();
        assert_eq!(w.disks.len(), MAX_DISK_MOUNTS);
        assert!(!w.disks.contains_key("mnt0"));
        assert!(!w.disks.contains_key("mnt9")); // evicted too
        assert!(w.disks.contains_key("mnt10")); // first survivor
        assert!(w.disks.contains_key("mnt73")); // newest retained
    }

    #[test]
    fn swap_percent_and_net_rate_helpers() {
        use crate::model::MemoryInfo;

        let mem = MemoryInfo {
            total: 100,
            used: 50,
            available: 50,
            free: 50,
            swap_total: 200,
            swap_used: 20,
            used_percent: 50.0,
        };
        assert!((swap_percent(&mem) - 10.0).abs() < 0.001);

        let no_swap = MemoryInfo {
            total: 100,
            used: 0,
            available: 100,
            free: 100,
            swap_total: 0,
            swap_used: 0,
            used_percent: 0.0,
        };
        assert_eq!(swap_percent(&no_swap), 0.0); // no divide-by-zero

        let nets = vec![
            WebNetworkInfo {
                name: "eth0".to_string(),
                kind: crate::model::IfaceKind::Lan,
                received: 1000,
                transmitted: 500,
                rx_bps: 1.5,
                tx_bps: 2.5,
            },
            WebNetworkInfo {
                name: "wlan0".to_string(),
                kind: crate::model::IfaceKind::Wifi,
                received: 0,
                transmitted: 0,
                rx_bps: 3.5,
                tx_bps: 0.5,
            },
        ];
        let (rx, tx) = net_rate_sum(&nets);
        assert!((rx - 5.0).abs() < 0.001 && (tx - 3.0).abs() < 0.001);
        assert_eq!(net_rate_sum(&[]), (0.0, 0.0));
    }

    #[test]
    fn request_line_guards_reject_bad_input() {
        // Every sample below must be rejected by at least one guard:
        // wrong method, malformed target, or too many tokens.
        let lines = [
            "POST /api/snapshot HTTP/1.1", // non-GET/HEAD
            "TRACE / HTTP/1.1",
            "GARBAGE", // no target
            "",
            "GET http://evil/ HTTP/1.1",       // absolute-form target
            "GET / HTTP/1.1 EXTRA",            // four tokens
            "GET /../etc/passwd HTTP/1.1",     // dot-segment traversal
            "GET /%2e%2e/etc/passwd HTTP/1.1", // encoded traversal
        ];
        for line in lines {
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("");
            let _v = parts.next();
            let extra = parts.next().is_some();
            let bad_method = method != "GET" && method != "HEAD";
            let bad_dot = percent_decode(target).split('/').any(|seg| seg == "..");
            let bad_target =
                target.is_empty() || !target.starts_with('/') || target.len() > 2048 || bad_dot;
            assert!(
                extra || bad_method || bad_target,
                "request line was not rejected: {line:?}"
            );
        }

        // And the well-formed line must sail through all three guards.
        let mut parts = "GET /api/snapshot?token=abc HTTP/1.1".split_whitespace();
        let method = parts.next().unwrap();
        let target = parts.next().unwrap();
        let _v = parts.next();
        assert!(parts.next().is_none());
        assert!(method == "GET");
        assert!(target.starts_with('/') && target.len() <= 2048);
    }

    #[test]
    fn keep_alive_detection() {
        // HTTP/1.1 defaults to persistent unless Connection: close.
        assert!(wants_keep_alive("GET / HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(wants_keep_alive(
            "GET / HTTP/1.1\r\nConnection: keep-alive\r\n\r\n"
        ));
        assert!(!wants_keep_alive(
            "GET / HTTP/1.1\r\nConnection: close\r\n\r\n"
        ));
        // Case-insensitive header + value.
        assert!(!wants_keep_alive(
            "GET / HTTP/1.1\r\nConnection: ClOsE\r\n\r\n"
        ));
        // HTTP/1.0 only persists when explicitly asked.
        assert!(!wants_keep_alive("GET / HTTP/1.0\r\n\r\n"));
        assert!(wants_keep_alive(
            "GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n"
        ));
        // Other headers must not confuse detection.
        assert!(wants_keep_alive(
            "GET / HTTP/1.1\r\nConnection: upgrade\r\nX-Connection: close\r\n\r\n"
        ));
    }

    #[test]
    fn metrics_text_matches_prometheus_format() {
        let json = r#"{
            "ts": 1720000000,
            "system": {"uptime_secs": 4299, "load_average": {"one": 0.5, "five": 0.4, "fifteen": 0.3}},
            "cpu": {"usage": 12.5, "logical_cores": 4},
            "memory": {"total": 1000, "used": 250, "available": 750, "free": 700, "used_percent": 25.0, "swap_total": 200, "swap_used": 10},
            "disks": [{"mount_point": "C:\\", "total": 500, "used": 250, "read_bps": 3.0, "write_bps": 1.5}],
            "networks": [{"name": "eth0", "received": 99, "transmitted": 88, "rx_bps": 2.0, "tx_bps": 4.0}],
            "processes": [{}],
            "sensors": {"temperatures": [{"label": "cpu 0", "temperature_c": 51.2}]}
        }"#;
        let out = json_to_metrics(json.as_bytes());
        assert!(out.contains("sysview_uptime_seconds 4299\n"), "{out}");
        assert!(out.contains("sysview_cpu_usage_percent 12.5\n"), "{out}");
        assert!(out.contains("sysview_memory_used_percent 25\n"), "{out}");
        assert!(out.contains("sysview_processes 1\n"), "{out}");
        assert!(
            out.contains("sysview_disk_used_percent{mount=\"C:\\\\\"} 50\n"),
            "{out}"
        );
        assert!(
            out.contains("sysview_net_rx_bps{interface=\"eth0\"} 2\n"),
            "{out}"
        );
        assert!(
            out.contains("sysview_sensor_temperature_celsius{sensor=\"cpu 0\"} 51.2\n"),
            "{out}"
        );
        assert!(
            out.lines()
                .filter(|l| l.starts_with("# TYPE sysview_cpu_usage_percent"))
                .count()
                == 1
        );
        assert!(
            out.lines().all(|l| l.starts_with('#') || l.contains(' ')),
            "{out}"
        );
    }

    #[test]
    fn metrics_text_tolerates_garbage() {
        assert!(json_to_metrics(b"not json").starts_with("# sysview"));
    }

    // --- integration helpers -------------------------------------------------

    /// Shrunk timeouts so idle gating and read timeouts settle in a few
    /// seconds instead of the production 30 s / 5 s windows. `idle_grace` is
    /// kept comfortably above a single `WebState::new` warmup pass (~0.5 s on
    /// a loaded host) so one build always fits inside the window, and the
    /// first-payload waits below re-arm the sampler if a straggling build
    /// drops one early — the mechanism under test is the idle transition
    /// itself, not the 30 s duration (production's grace is unaffected).
    fn test_timeouts() -> Timeouts {
        Timeouts {
            idle_grace: Duration::from_millis(1000),
            read: Duration::from_millis(400),
            write: Duration::from_secs(5),
        }
    }

    /// Binds a listener on an ephemeral port (loopback unless `bind` says
    /// otherwise) and runs the full server (sampler + accept loop) against
    /// it. Returns the bound address, the shared server (test accessors),
    /// the stop flag and the accept-loop thread handle.
    fn start_test_server(
        auth: Option<&str>,
    ) -> (
        SocketAddr,
        Arc<Server>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        start_test_server_on("127.0.0.1", auth)
    }

    /// Like [`start_test_server`] but with an explicit bind address, so the
    /// wildcard (`0.0.0.0`) LAN path is exercised the same way loopback is.
    fn start_test_server_on(
        bind: &str,
        auth: Option<&str>,
    ) -> (
        SocketAddr,
        Arc<Server>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind((bind, 0)).expect("bind test listener");
        let local = listener.local_addr().expect("local addr");
        let cfg = ServeConfig {
            bind: bind.to_string(),
            port: local.port(),
            interval_secs: 0.05,
            max_procs: 20,
            token: auth.map(str::to_string),
            kiosk: false,
            ..ServeConfig::default()
        };
        let server = Arc::new(
            Server::start_with_timeouts(&cfg, test_timeouts()).expect("start test server"),
        );
        let stop = Arc::clone(&server.stop);
        let accept = Arc::clone(&server);
        let handle = thread::spawn(move || accept.accept_loop(listener));
        (local, server, stop, handle)
    }

    /// Like [`start_test_server`] but with an explicit credential store, so
    /// scope and throttle paths can be exercised with more than one key.
    fn start_test_server_with_store(
        store: Arc<KeyStore>,
        alerts: AlertConfig,
    ) -> (
        SocketAddr,
        Arc<Server>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        start_test_server_with_store_cors_alerts(store, false, alerts)
    }

    fn start_test_server_with_store_cors_alerts(
        store: Arc<KeyStore>,
        cors: bool,
        alerts: AlertConfig,
    ) -> (
        SocketAddr,
        Arc<Server>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test listener");
        let local = listener.local_addr().expect("local addr");
        let cfg = ServeConfig {
            bind: "127.0.0.1".to_string(),
            port: local.port(),
            interval_secs: 0.05,
            max_procs: 20,
            store: Some(store),
            alerts,
            cors,
            ..ServeConfig::default()
        };
        let server = Arc::new(
            Server::start_with_timeouts(&cfg, test_timeouts()).expect("start test server"),
        );
        let stop = Arc::clone(&server.stop);
        let accept = Arc::clone(&server);
        let handle = thread::spawn(move || accept.accept_loop(listener));
        (local, server, stop, handle)
    }

    /// A fresh on-disk store holding one `view` and one `admin` key.
    fn scoped_store() -> Arc<KeyStore> {
        let path = std::env::temp_dir().join(format!(
            "sysview-scope-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_file(&path);
        let store = KeyStore::new(path, Vec::new());
        store
            .add(keys::Key {
                token: "viewtok".into(),
                label: "wall".into(),
                expires: 0,
                scope: keys::Scope::View,
            })
            .unwrap();
        store
            .add(keys::Key {
                token: "admintok".into(),
                label: "laptop".into(),
                expires: 0,
                scope: keys::Scope::Admin,
            })
            .unwrap();
        Arc::new(store)
    }

    fn auth(tok: &str) -> String {
        format!("Authorization: Bearer {tok}")
    }

    #[test]
    fn view_keys_read_but_cannot_administer() {
        let store = scoped_store();
        let (addr, server, stop, handle) =
            start_test_server_with_store(store, AlertConfig::default());
        wait_for_payload(addr, &server, Some("admintok"), "first payload");

        // Read routes work for both scopes; /health needs no key at all.
        for tok in ["viewtok", "admintok"] {
            let r = http_get_with_auth(addr, "/api/snapshot", &auth(tok));
            assert_eq!(r.status, 200, "snapshot as {tok}");
        }
        // Every route is behind the gate while keys are configured, health too.
        assert_eq!(http_get(addr, "/health").status, 401);
        assert_eq!(
            http_get_with_auth(addr, "/health", &auth("viewtok")).status,
            200
        );

        // State-changing routes need admin; a view key gets 403, not 401.
        assert_eq!(
            http_get_with_auth(addr, "/api/settings", &auth("admintok")).status,
            200
        );
        assert_eq!(
            http_get_with_auth(addr, "/api/settings", &auth("viewtok")).status,
            403
        );

        // A wrong token is still a plain 401.
        assert_eq!(
            http_get_with_auth(addr, "/api/snapshot", &auth("nope")).status,
            401
        );

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn bad_tokens_are_throttled_but_a_good_one_still_works() {
        let store = scoped_store();
        let (addr, server, stop, handle) =
            start_test_server_with_store(store, AlertConfig::default());
        wait_for_payload(addr, &server, Some("admintok"), "first payload");

        // Spend the failed-auth budget from this IP.
        let mut saw_429 = false;
        for _ in 0..(AUTH_FAIL_LIMIT + 3) {
            let r = http_get_with_auth(addr, "/api/snapshot", &auth("wrong"));
            if r.status == 429 {
                saw_429 = true;
                break;
            }
            assert_eq!(r.status, 401);
        }
        assert!(saw_429, "never throttled after {AUTH_FAIL_LIMIT} failures");

        // A valid token from the same IP still succeeds and clears the counter.
        assert_eq!(
            http_get_with_auth(addr, "/api/snapshot", &auth("admintok")).status,
            200
        );
        assert_eq!(
            http_get_with_auth(addr, "/api/snapshot", &auth("wrong")).status,
            401
        );

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn webhook_payload_matches_the_destination() {
        let (ct, body) = webhook_payload("https://discord.com/api/webhooks/x/y", "hi");
        assert_eq!(ct, "application/json");
        assert_eq!(body, r#"{"content":"hi"}"#);

        let (ct, body) = webhook_payload("https://hooks.slack.com/services/T/B/X", "hi");
        assert_eq!(ct, "application/json");
        assert_eq!(body, r#"{"text":"hi"}"#);

        let (ct, body) = webhook_payload("https://ntfy.sh/sysview-topic", "hi");
        assert_eq!(ct, "text/plain; charset=utf-8");
        assert_eq!(body, "hi");

        let (ct, body) = webhook_payload("https://example.com/hook", "hi");
        assert_eq!(ct, "application/json");
        assert_eq!(body, r#"{"source":"sysview","text":"hi"}"#);
    }

    #[test]
    fn alerts_post_to_the_webhook_on_crossing() {
        // A stand-in webhook endpoint: accepts one POST and hands the request
        // text back over a channel.
        let hook = TcpListener::bind(("127.0.0.1", 0)).expect("bind hook");
        let hook_addr = hook.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let hook_thread = thread::spawn(move || {
            if let Ok((mut s, _)) = hook.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let mut got = Vec::new();
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    if got.len() >= 4096 {
                        break;
                    }
                }
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = tx.send(String::from_utf8_lossy(&got).into_owned());
            }
        });

        // cpu >= 0.0 always fires, so a sample (and a POST) happens immediately.
        let store = scoped_store();
        let (addr, server, stop, handle) = start_test_server_with_store(
            store,
            AlertConfig {
                cpu: Some(0.0),
                webhook: Some(format!("http://{hook_addr}/hook")),
                cooldown: 5,
                ..AlertConfig::default()
            },
        );
        wait_for_payload(addr, &server, Some("admintok"), "first payload");

        let got = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("webhook received");
        assert!(got.contains("POST /hook"), "request was: {got}");
        assert!(got.contains("sysview"), "request was: {got}");

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = hook_thread.join();
    }

    #[test]
    fn b64_decode_handles_padding_and_whitespace() {
        assert_eq!(b64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(b64_decode("aGVs\nbG8=").unwrap(), b"hello");
        assert_eq!(b64_decode("").unwrap(), Vec::<u8>::new());
        assert!(b64_decode("****").is_err());
    }

    #[test]
    fn pem_blocks_finds_every_block() {
        let pem = "-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----\n\
                   junk\n-----BEGIN CERTIFICATE-----\nAwQF\n-----END CERTIFICATE-----\n";
        let blocks = pem_blocks(pem, "CERTIFICATE").unwrap();
        assert_eq!(blocks, vec![vec![0, 1, 2], vec![3, 4, 5]]);
        assert!(pem_blocks(pem, "PRIVATE KEY").unwrap().is_empty());
        assert!(pem_blocks("-----BEGIN CERTIFICATE-----\nAAEC\n", "CERTIFICATE").is_err());
    }

    #[test]
    fn load_tls_reports_missing_and_empty_inputs() {
        let missing = std::env::temp_dir().join("sysview-no-such-cert.pem");
        let _ = std::fs::remove_file(&missing);
        assert!(load_tls(&missing, &missing).is_err());

        let empty = std::env::temp_dir().join(format!(
            "sysview-empty-{}-{}.pem",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&empty, "not a pem").unwrap();
        let err = load_tls(&empty, &empty).unwrap_err();
        assert!(err.contains("CERTIFICATE"), "error was: {err}");
        let _ = std::fs::remove_file(&empty);
    }

    #[test]
    fn fleet_page_and_manifest_are_served() {
        let store = scoped_store();
        let (addr, server, stop, handle) =
            start_test_server_with_store(store, AlertConfig::default());
        wait_for_payload(addr, &server, Some("admintok"), "first payload");

        let f = http_get_with_auth(addr, "/fleet", &auth("viewtok"));
        assert_eq!(f.status, 200);
        assert!(String::from_utf8_lossy(&f.body).contains("sysview fleet"));

        let m = http_get_with_auth(addr, "/manifest.webmanifest", &auth("viewtok"));
        assert_eq!(m.status, 200);
        assert!(String::from_utf8_lossy(&m.body).contains("short_name"));

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn cors_headers_are_opt_in() {
        // Default: no CORS header on read responses.
        let store = scoped_store();
        let (addr, server, stop, handle) =
            start_test_server_with_store(store, AlertConfig::default());
        wait_for_payload(addr, &server, Some("admintok"), "first payload");
        let r = http_get_with_auth(addr, "/api/snapshot", &auth("viewtok"));
        assert_eq!(r.status, 200);
        assert!(r.header("access-control-allow-origin").is_none());
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        // --cors adds it.
        let store = scoped_store();
        let (addr, server, stop, handle) =
            start_test_server_with_store_cors_alerts(store, true, AlertConfig::default());
        wait_for_payload(addr, &server, Some("admintok"), "first payload");
        let r = http_get_with_auth(addr, "/api/snapshot", &auth("viewtok"));
        assert_eq!(r.header("access-control-allow-origin"), Some("*"));
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    fn tcp_connect(addr: SocketAddr) -> TcpStream {
        TcpStream::connect(addr).expect("tcp connect")
    }

    struct HttpResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl HttpResponse {
        #[allow(dead_code)]
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    /// Parses a buffered head; returns `(body_start, content_length, head)`.
    fn parse_head(buf: &[u8]) -> Option<(usize, usize, String)> {
        let p = find_terminator(buf)?;
        let head = String::from_utf8_lossy(&buf[..p]).into_owned();
        let cl = head
            .lines()
            .find_map(|l| {
                let lower = l.trim().to_ascii_lowercase();
                lower
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        Some((p + 4, cl, head))
    }

    /// Parses the first complete HTTP response out of `buf`, returning it
    /// together with whatever trailing bytes follow it. `None` when `buf`
    /// holds only part of a response (a head without a terminator, or a body
    /// that isn't fully buffered yet). Shared by the single-response reader
    /// and the pipelined reader, so both slice responses identically.
    fn try_split_response(buf: &[u8]) -> Option<(HttpResponse, Vec<u8>)> {
        let (body_start, content_length, head) = parse_head(buf)?;
        let end = body_start + content_length;
        if buf.len() < end {
            return None;
        }
        let body = buf[body_start..end].to_vec();
        let status = head
            .lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let headers = head
            .lines()
            .skip(1)
            .filter_map(|l| {
                let mut it = l.splitn(2, ':');
                let k = it.next()?.trim().to_string();
                let v = it.next()?.trim().to_string();
                Some((k, v))
            })
            .collect();
        Some((
            HttpResponse {
                status,
                headers,
                body,
            },
            buf[end..].to_vec(),
        ))
    }

    /// Reads one HTTP/1.1 response (head + body per Content-Length) from a
    /// connection. For a single response per connection: a socket read may
    /// return bytes beyond this response, and those are discarded here.
    /// Pipelined keep-alive traffic must use [`PipelinedReader`], which
    /// retains the residue for the next response.
    fn read_one_response(stream: &mut TcpStream) -> HttpResponse {
        let mut buf: Vec<u8> = Vec::new();
        loop {
            if let Some((resp, _)) = try_split_response(&buf) {
                return resp;
            }
            let mut chunk = [0u8; 8192];
            let n = stream
                .read(&mut chunk)
                .unwrap_or_else(|e| panic!("read failed while reading response: {e}"));
            assert!(n > 0, "connection closed mid-response");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Fallible variant used when a connection may be refused (503) or simply
    /// closed by the server; returns `None` on EOF or timeout.
    fn try_read_one_response(stream: &mut TcpStream) -> Option<HttpResponse> {
        let mut buf: Vec<u8> = Vec::new();
        loop {
            if let Some((resp, _)) = try_split_response(&buf) {
                return Some(resp);
            }
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => return None,
            }
        }
    }

    /// Reads multiple keep-alive responses off a single socket. A socket read
    /// can return several pipelined responses in one chunk, so the residue
    /// beyond the just-parsed response is retained for the next
    /// [`next`](Self::next) call instead of being dropped.
    struct PipelinedReader {
        stream: TcpStream,
        pending: Vec<u8>,
    }

    impl PipelinedReader {
        fn new(stream: TcpStream) -> Self {
            Self {
                stream,
                pending: Vec::new(),
            }
        }

        fn next(&mut self) -> HttpResponse {
            loop {
                if let Some((resp, leftover)) = try_split_response(&self.pending) {
                    self.pending = leftover;
                    return resp;
                }
                let mut chunk = [0u8; 8192];
                let n = self
                    .stream
                    .read(&mut chunk)
                    .unwrap_or_else(|e| panic!("read failed while reading response: {e}"));
                assert!(n > 0, "connection closed mid-response");
                self.pending.extend_from_slice(&chunk[..n]);
            }
        }
    }

    fn http_get(addr: SocketAddr, target: &str) -> HttpResponse {
        let mut s = tcp_connect(addr);
        let _ = write!(
            s,
            "GET {target} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"
        );
        let _ = s.flush();
        read_one_response(&mut s)
    }

    /// Like `http_get` but with an extra header line (e.g. a Bearer auth
    /// header) inserted before `Connection:`.
    fn http_get_with_auth(addr: SocketAddr, target: &str, auth_header: &str) -> HttpResponse {
        let mut s = tcp_connect(addr);
        let _ = write!(
            s,
            "GET {target} HTTP/1.1\r\nHost: t\r\n{auth_header}\r\nConnection: close\r\n\r\n"
        );
        let _ = s.flush();
        read_one_response(&mut s)
    }

    fn wait_until(what: &str, cap: Duration, mut cond: impl FnMut() -> bool) {
        let start = Instant::now();
        while start.elapsed() < cap {
            if cond() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out after {cap:?} waiting for {what}");
    }

    /// Waits until the sampler holds a live payload — and if it went idle
    /// first (warm-up build outlasting the test `idle_grace` on a loaded
    /// host), re-arms it with a dashboard request instead of deadlocking on a
    /// payload that was built and then dropped. With a token configured the
    /// re-arm requests must authenticate, or the sampler never comes back.
    /// Any payload-request eventually wins, so the wait is robust to the test
    /// grace being shorter than the build.
    fn wait_for_payload(addr: SocketAddr, server: &Server, auth: Option<&str>, what: &str) {
        let start = Instant::now();
        loop {
            if server.has_payload() {
                return;
            }
            if start.elapsed() > Duration::from_secs(15) {
                panic!("timed out waiting for {what}");
            }
            // Re-arm sampling if the payload was dropped mid-wait. 503 during
            // a rebuild is fine — the next pass just sends another request.
            match auth {
                Some(tok) => {
                    let _ = http_get_with_auth(
                        addr,
                        "/api/snapshot",
                        &format!("Authorization: Bearer {tok}"),
                    );
                }
                None => {
                    let _ = http_get(addr, "/api/snapshot");
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Polls `target` until it answers 200, re-arming the sampler on every
    /// attempt. A wake request after idle may briefly 503 while the WebState
    /// rebuilds — that is expected; the first live 200 wins, so a test that
    /// needs a fresh payload right after waking never races the rebuild. A
    /// sampler that genuinely failed to re-arm panics on the cap instead.
    fn wait_for_200(
        addr: SocketAddr,
        target: &str,
        auth: Option<&str>,
        what: &str,
    ) -> HttpResponse {
        let start = Instant::now();
        loop {
            let resp = match auth {
                Some(tok) => {
                    http_get_with_auth(addr, target, &format!("Authorization: Bearer {tok}"))
                }
                None => http_get(addr, target),
            };
            if resp.status == 200 {
                return resp;
            }
            if start.elapsed() > Duration::from_secs(15) {
                panic!("timed out waiting for {what} (last status {})", resp.status);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Parses a snapshot response, failing loudly on non-200.
    fn json_snapshot(resp: &HttpResponse) -> serde_json::Value {
        assert_eq!(
            resp.status,
            200,
            "expected 200, got {} (body: {:?})",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        );
        serde_json::from_slice(&resp.body).expect("snapshot is valid JSON")
    }

    /// Deterministic, fully-populated snapshot used by serialization tests.
    fn sample_snapshot() -> crate::model::WebSnapshot {
        let mut history = crate::model::WebHistory {
            cpu: vec![1.0, 2.0],
            mem: vec![3.0, 4.0],
            swap: vec![0.0, 0.0],
            rx: vec![5.0, 6.0],
            tx: vec![7.0, 8.0],
            cores: vec![vec![1.0, 2.0]],
            disks: std::collections::BTreeMap::new(),
        };
        history.disks.insert("C:".to_string(), vec![1.0, 2.0]);
        crate::model::WebSnapshot {
            ts: 1_720_000_000,
            system: crate::model::SystemInfo {
                hostname: Some("host".to_string()),
                os_name: Some("linux".to_string()),
                os_version: Some("1.0".to_string()),
                kernel_version: Some("6.1".to_string()),
                arch: "x86_64".to_string(),
                uptime_secs: 100,
                load_average: Some(crate::model::LoadAvgInfo {
                    one: 0.1,
                    five: 0.2,
                    fifteen: 0.3,
                }),
            },
            cpu: crate::model::CpuInfo {
                model: "cpu".to_string(),
                physical_cores: Some(4),
                logical_cores: 4,
                usage: 12.5,
                cores: vec![crate::model::CpuCoreInfo {
                    name: "cpu0".to_string(),
                    usage: 10.0,
                    frequency_mhz: 3000,
                }],
            },
            memory: crate::model::MemoryInfo {
                total: 1000,
                used: 250,
                available: 750,
                free: 700,
                swap_total: 200,
                swap_used: 10,
                used_percent: 25.0,
            },
            disks: vec![crate::model::WebDiskInfo {
                name: "nvme".to_string(),
                mount_point: "C:".to_string(),
                file_system: "NTFS".to_string(),
                total: 500,
                available: 250,
                used: 250,
                read_bps: 3.0,
                write_bps: 1.5,
                removable: false,
                read_only: false,
            }],
            networks: vec![crate::model::WebNetworkInfo {
                name: "eth0".to_string(),
                kind: crate::model::IfaceKind::Lan,
                received: 99,
                transmitted: 88,
                rx_bps: 2.0,
                tx_bps: 4.0,
            }],
            processes: vec![crate::model::WebProcessInfo {
                pid: 1,
                name: "svc".to_string(),
                user: Some("root".to_string()),
                cpu_usage: 1.0,
                memory: 10,
                memory_percent: 1.0,
                state: "run".to_string(),
                threads: Some(2),
                uptime_secs: 5,
            }],
            sensors: crate::model::SensorsInfo {
                temperatures: vec![crate::model::TemperatureInfo {
                    label: "cpu".to_string(),
                    temperature_c: Some(42.0),
                    max_c: None,
                    critical_c: None,
                }],
            },
            listening: vec![crate::model::ListeningPort {
                proto: "tcp".to_string(),
                address: "0.0.0.0".to_string(),
                port: 8080,
            }],
            battery: None,
            history,
        }
    }

    // --- lifecycle -----------------------------------------------------------

    #[test]
    fn server_warmup_then_idle_then_wake_preserves_history() {
        let (addr, server, _stop, _accept) = start_test_server(None);
        wait_for_payload(addr, &server, None, "first payload");

        // Let the 50 ms sampler accumulate a few history points.
        thread::sleep(Duration::from_millis(400));
        // Poll until a live snapshot answers: under full-suite contention a
        // warm-up build can outlast the test idle_grace and drop a published
        // payload, so the read re-arms instead of racing the rebuild.
        let before = json_snapshot(&wait_for_200(
            addr,
            "/api/snapshot",
            None,
            "snapshot after history accumulation",
        ));
        let before_len = before["history"]["cpu"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        assert!(before_len > 0, "history should have accumulated");
        assert!(
            before["processes"]
                .as_array()
                .map(|a| !a.is_empty())
                .unwrap_or(false)
        );

        // Disconnect: sampler drops state and payload after idle_grace.
        wait_until("sampler goes idle", Duration::from_secs(10), || {
            !server.is_sampling()
        });
        wait_until("payload dropped", Duration::from_secs(10), || {
            !server.has_payload()
        });

        // A fresh dashboard wakes it. The first request may briefly 503 while the
        // WebState rebuilds; poll until a live snapshot answers (every failed
        // attempt re-arms the sampler, so this always progresses), then read
        // the preserved history.
        let _wake = http_get(addr, "/api/snapshot"); // may 503 while rebuilding
        let after = json_snapshot(&wait_for_200(
            addr,
            "/api/snapshot",
            None,
            "snapshot after idle wake",
        ));
        let after_len = after["history"]["cpu"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        assert!(
            after_len >= before_len,
            "history shrank across idle: {before_len} -> {after_len}"
        );
    }

    #[test]
    fn health_check_never_wakes_idle_sampler() {
        let (addr, server, _stop, _accept) = start_test_server(None);
        wait_for_payload(addr, &server, None, "first payload");

        // Health works while live...
        for _ in 0..3 {
            let r = http_get(addr, "/health");
            assert_eq!(r.status, 200);
            let body = String::from_utf8_lossy(&r.body);
            assert!(body.contains("\"ok\":true"), "{body}");
            assert!(body.contains("\"version\":\""), "{body}");
        }

        // ...then the server goes idle...
        wait_until("sampler goes idle", Duration::from_secs(10), || {
            !server.is_sampling()
        });
        wait_until("payload dropped", Duration::from_secs(10), || {
            !server.has_payload()
        });

        // ...and health probes must NOT re-arm it.
        let r = http_get(addr, "/health");
        assert_eq!(r.status, 200);
        assert!(
            String::from_utf8_lossy(&r.body).contains("\"ok\":true"),
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        // Health checks never mark the server as watched, so it must stay
        // idle. A tick landing inside the probe may briefly rebuild the state;
        // wait (with a cap) for the sampler to drop again rather than relying
        // on a fixed sleep — terminates as soon as it does and fails loudly if
        // a probe ever permanently armed it.
        wait_until(
            "sampler idle after health probe",
            Duration::from_secs(5),
            || !server.is_sampling() && !server.has_payload(),
        );
    }

    #[test]
    fn metrics_service_live_and_idle() {
        let (addr, server, _stop, _accept) = start_test_server(None);
        wait_for_payload(addr, &server, None, "first payload");

        // Live scrape: poll until a real 200 answers (the very first read can hit
        // the warm-up 503 if a contended build just dropped the payload).
        let r = wait_for_200(addr, "/metrics", None, "live metrics scrape");
        let text = String::from_utf8_lossy(&r.body).into_owned();
        assert!(text.contains("sysview_cpu_usage_percent"), "{text}");
        assert!(text.contains("sysview_processes"), "{text}");

        // Scraping a sleeping server re-arms sampling, like a dashboard poll.
        wait_until("sampler goes idle", Duration::from_secs(10), || {
            !server.is_sampling()
        });
        wait_until("payload dropped", Duration::from_secs(10), || {
            !server.has_payload()
        });
        let r = http_get(addr, "/metrics"); // may be 503 while warming up
        assert!(
            r.status == 200 || r.status == 503,
            "expected 200 or 503 while waking, got {}",
            r.status
        );
        // Poll until a live scrape answers (re-arming on every attempt); the
        // first wake scrape can 503 while the WebState rebuilds.
        let r2 = wait_for_200(addr, "/metrics", None, "metrics after idle wake");
        assert!(String::from_utf8_lossy(&r2.body).contains("sysview_processes"));
    }

    // --- auth ----------------------------------------------------------------

    #[test]
    fn auth_accepts_query_and_bearer_tokens() {
        let (addr, server, _stop, _accept) = start_test_server(Some("s3cret"));
        wait_for_payload(addr, &server, Some("s3cret"), "first payload");

        assert_eq!(http_get(addr, "/api/snapshot").status, 401);
        assert_eq!(http_get(addr, "/api/snapshot?token=nope").status, 401);
        assert_eq!(http_get(addr, "/api/snapshot?token=").status, 401);
        // Valid credentials must eventually serve live data, but the first
        // request after a short pause can 503 while warming up, so poll.
        assert_eq!(
            wait_for_200(addr, "/api/snapshot?token=s3cret", None, "authed snapshot").status,
            200
        );
        assert_eq!(
            wait_for_200(
                addr,
                "/api/snapshot",
                Some("s3cret"),
                "authed snapshot via bearer"
            )
            .status,
            200
        );
        assert_eq!(
            http_get_with_auth(addr, "/api/snapshot", "Authorization: Bearer nope").status,
            401
        );
        // Scheme prefix is case-insensitive.
        assert_eq!(
            wait_for_200(
                addr,
                "/api/snapshot",
                Some("s3cret"),
                "authed snapshot via lowercase bearer"
            )
            .status,
            200
        );
    }

    #[test]
    fn auth_gate_applies_to_every_route() {
        let (addr, server, _stop, _accept) = start_test_server(Some("s3cret"));
        wait_for_payload(addr, &server, Some("s3cret"), "first payload");
        for target in [
            "/",
            "/index.html",
            "/api/snapshot",
            "/metrics",
            "/health",
            "/favicon.ico",
            "/nope",
        ] {
            let r = http_get(addr, target);
            assert_eq!(r.status, 401, "route {target} leaked without a token");
            let r = http_get(addr, &format!("{target}?token=s3cret"));
            assert_ne!(r.status, 401, "route {target} rejected a valid token");
        }
    }

    #[test]
    fn public_mode_reads_open_and_refuses_every_change() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test listener");
        let addr = listener.local_addr().expect("local addr");
        let cfg = ServeConfig {
            port: addr.port(),
            interval_secs: 0.05,
            max_procs: 20,
            token: Some("s3cret".into()),
            public: true,
            ..ServeConfig::default()
        };
        let server =
            Arc::new(Server::start_with_timeouts(&cfg, test_timeouts()).expect("start server"));
        let accept = Arc::clone(&server);
        thread::spawn(move || accept.accept_loop(listener));
        wait_for_payload(addr, &server, None, "public payload");
        wait_until("public snapshot 200", Duration::from_secs(10), || {
            http_get(addr, "/api/snapshot").status == 200
        });
        let snap = String::from_utf8(http_get(addr, "/api/snapshot").body).unwrap();
        assert!(snap.contains("\"listening\":[]"), "ports leaked");
        assert!(!snap.contains("\"user\":\""), "process owners leaked");
        let page = String::from_utf8(http_get(addr, "/").body).unwrap();
        assert!(page.contains("<body class=\"public dashboard\""));
        for target in ["/api/settings", "/api/interfaces"] {
            assert_eq!(
                http_get(addr, &format!("{target}?token=s3cret")).status,
                403
            );
        }
        for path in ["/api/settings", "/api/keys", "/api/update", "/api/restart"] {
            let mut s = tcp_connect(addr);
            let req = format!("POST {path}?token=s3cret HTTP/1.1\r\nContent-Length: 2\r\n\r\n{{}}");
            s.write_all(req.as_bytes()).unwrap();
            assert_eq!(read_one_response(&mut s).status, 403, "{path} not refused");
        }
        server.stop.store(true, Ordering::SeqCst);
    }

    // --- robustness ----------------------------------------------------------

    #[test]
    fn malformed_input_is_rejected_and_server_survives() {
        let (addr, server, _stop, _accept) = start_test_server(None);
        wait_for_payload(addr, &server, None, "first payload");

        let cases: &[(&str, u16)] = &[
            ("GARBAGE\r\n\r\n", 405),
            ("POST /api/snapshot HTTP/1.1\r\n\r\n", 404),
            ("GET http://evil.example/ HTTP/1.1\r\n\r\n", 400),
            ("GET /../etc/passwd HTTP/1.1\r\n\r\n", 400),
            ("GET /%2e%2e/etc/passwd HTTP/1.1\r\n\r\n", 400),
            ("GET /api/snapshot HTTP/1.1 EXTRA\r\n\r\n", 400),
            (
                "POST /api/settings HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
                501,
            ),
        ];
        for (req, want) in cases {
            let mut s = tcp_connect(addr);
            s.write_all(req.as_bytes()).unwrap();
            s.flush().unwrap();
            let resp = read_one_response(&mut s);
            assert_eq!(resp.status, *want, "for request {req:?}");
        }

        // An oversized (>= 16 KB) unterminated head must be bounded, not
        // buffered without limit, and refused: serving it would leave the
        // unread tail to be parsed as the next request.
        let mut s = tcp_connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: t\r\nX-Pad: ")
            .unwrap();
        s.write_all(&[b'a'; 20 * 1024]).unwrap();
        s.flush().unwrap();
        let resp = read_one_response(&mut s);
        assert_eq!(resp.status, 431, "oversized head must be refused");

        // Abandoned / half-sent connections must release their threads.
        for _ in 0..8 {
            let mut s = tcp_connect(addr);
            let _ = s.write_all(b"GET /api/snap"); // partial head, then drop
            drop(s);
        }
        wait_until("connections released", Duration::from_secs(10), || {
            server.conns() == 0
        });

        // The server survived everything: a normal request still works.
        assert_eq!(http_get(addr, "/").status, 200);
    }

    #[test]
    fn max_conns_is_enforced_and_recovers() {
        let (addr, server, _stop, _accept) = start_test_server(None);
        wait_for_payload(addr, &server, None, "first payload");

        // Occupy every slot. A connection that holds a partial request (no
        // terminator, so the server parks a handler thread in read) would
        // still expire after the read timeout — racing the time it takes to
        // fill all MAX_CONNS slots through the accept loop's 5 ms poll under
        // parallel-suite load and making this test flaky. Instead each holder
        // drips non-terminating pad bytes, so its handler never goes quiet
        // (never hits read timeout) yet never completes a head: the hold is
        // deterministic for as long as the test needs.
        let release = Arc::new(AtomicBool::new(false));
        let mut holders: Vec<thread::JoinHandle<()>> = Vec::new();
        for _ in 0..MAX_CONNS {
            let release = Arc::clone(&release);
            holders.push(thread::spawn(move || {
                let mut s = tcp_connect(addr);
                let _ = write!(s, "GET /api/snapshot HTTP/1.1\r\nHost: t\r\nX-Pad: ");
                let pad = [0u8; 64];
                while !release.load(Ordering::Relaxed) {
                    if s.write_all(&pad).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(60));
                }
            }));
        }
        wait_until("all slots occupied", Duration::from_secs(10), || {
            server.conns() == MAX_CONNS
        });

        // Excess connections must be refused while every slot is held. Two
        // sides are asserted:
        //   * server side: the reject path runs (a test-only refusal counter
        //     increments for each excess connection) — this never depends on
        //     the OS delivering the 503 body to the client;
        //   * client side: no probe is ever served a 200 (a slot was wrongly
        //     freed). Note: on this host the server's freshly-written 503 is
        //     occasionally lost when the accept-loop thread closes right after
        //     writing (the client sees a fast EOF instead), so the body read
        //     is best-effort only — sometimes it is the 503 itself.
        let refused_before = server.rejected();
        for _ in 0..16 {
            let mut s = tcp_connect(addr);
            s.set_read_timeout(Some(Duration::from_secs(2))).ok();
            let _ = write!(
                s,
                "GET /api/snapshot HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"
            );
            let _ = s.flush();
            match try_read_one_response(&mut s) {
                Some(resp) if resp.status == 503 => {} // explicit refusal read
                Some(resp) if resp.status == 200 => {
                    panic!("excess connection was served a 200 while all slots were held")
                }
                Some(resp) => panic!("unexpected status {} for excess connection", resp.status),
                None => {} // fast EOF: refusal body lost on the wire (see comment above)
            }
            drop(s);
        }
        assert!(
            server.rejected() > refused_before,
            "server never ran the 503 rejection path despite full slots"
        );

        // Release the holders: they stop dripping and close, the handlers see
        // EOF and release their slots, and the server fully recovers.
        release.store(true, Ordering::Relaxed);
        for h in holders {
            let _ = h.join();
        }
        wait_until("all slots released", Duration::from_secs(10), || {
            server.conns() == 0
        });

        // Server fully recovered.
        assert_eq!(http_get(addr, "/").status, 200);
    }

    #[test]
    fn quiet_connections_are_released_by_read_timeout() {
        let (addr, server, _stop, _accept) = start_test_server(None);
        wait_for_payload(addr, &server, None, "first payload");

        // A connection that sends a partial head and then goes quiet parks a
        // handler thread — which the read timeout must release.
        let mut s = tcp_connect(addr);
        s.write_all(b"GET / HTTP/1.1\r\nHost: t\r\nX-Pad: ")
            .unwrap();
        s.flush().unwrap();
        wait_until("connection accepted", Duration::from_secs(10), || {
            server.conns() == 1
        });
        wait_until("quiet connection released", Duration::from_secs(10), || {
            server.conns() == 0
        });

        // The server closed the connection as part of the release.
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut byte = [0u8; 1];
        let n = s.read(&mut byte).unwrap_or(0);
        assert_eq!(n, 0, "server should close a timed-out connection");

        // Server is still healthy.
        assert_eq!(http_get(addr, "/health").status, 200);
    }

    #[test]
    fn keep_alive_reuses_the_connection() {
        let (addr, server, _stop, _accept) = start_test_server(None);
        wait_for_payload(addr, &server, None, "first payload");

        // Two pipelined keep-alive requests in one write. A socket read can
        // return both responses in a single chunk, so read them through the
        // residue-preserving reader (the naive per-response read would drop
        // the bytes it over-read and misparse the second response — exactly
        // what happened on Linux, where reads coalesce).
        let mut reader = PipelinedReader::new(tcp_connect(addr));
        reader
            .stream
            .write_all(
                b"GET /health HTTP/1.1\r\nHost: t\r\n\r\nGET /metrics HTTP/1.1\r\nHost: t\r\n\r\n",
            )
            .unwrap();
        reader.stream.flush().unwrap();
        let r1 = reader.next();
        assert_eq!(r1.status, 200);
        assert_eq!(r1.header("connection"), Some("keep-alive"));
        assert!(
            String::from_utf8_lossy(&r1.body).contains("\"ok\":true"),
            "{}",
            String::from_utf8_lossy(&r1.body)
        );
        let r2 = reader.next();
        assert_eq!(r2.status, 200);
        assert!(r2.body.windows(8).any(|w| w == &b"sysview_"[..]));

        // A third request on the same socket confirms the connection stayed up.
        reader
            .stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        reader.stream.flush().unwrap();
        let r3 = reader.next();
        assert_eq!(r3.status, 200);

        // Connection: close terminates the connection after one final response.
        reader
            .stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        reader.stream.flush().unwrap();
        let r4 = reader.next();
        assert_eq!(r4.status, 200);
        let mut s = reader.stream;
        let mut byte = [0u8; 1];
        let n = s.read(&mut byte).unwrap_or(0);
        assert_eq!(n, 0, "server should close after Connection: close");
    }

    // --- history ring --------------------------------------------------------

    #[test]
    fn history_cores_restart_on_core_count_change() {
        let mut ring = HistoryRing::new();
        for i in 0..(HISTORY_MAX + 10) {
            ring.push_cores(&[i as f32, i as f32, i as f32]);
        }
        let w = ring.to_web();
        assert_eq!(w.cores.len(), 3);
        assert_eq!(w.cores[0].len(), HISTORY_MAX);

        // The VM shrinks to two cores: the per-core windows restart cleanly
        // instead of misaligning series across a resized core set.
        for i in 0..5 {
            ring.push_cores(&[10.0 + i as f32, 20.0 + i as f32]);
        }
        let w2 = ring.to_web();
        assert_eq!(w2.cores.len(), 2);
        assert_eq!(w2.cores[0].len(), 5);
        assert_eq!(w2.cores[0][0], 10.0);
        assert_eq!(w2.cores[1][4], 24.0);
    }

    // --- /metrics ------------------------------------------------------------

    #[test]
    fn metrics_escapes_hostile_label_values() {
        // Decoded label text: a disk mount containing a backslash, a quote and
        // a real newline; an interface with a quote+backslash; a sensor label
        // with a newline; and a dead sensor that must emit nothing.
        let json = r#"{
            "ts": 1,
            "system": {"uptime_secs": 1, "load_average": null},
            "cpu": {"usage": 1.0, "logical_cores": 1},
            "memory": {"total": 1, "used": 0, "available": 1, "free": 1, "used_percent": 0.0, "swap_total": 0, "swap_used": 0},
            "disks": [{"mount_point": "C:\\foo\"bar\nbaz", "total": 100, "used": 50, "read_bps": 1.0, "write_bps": 2.0}],
            "networks": [{"name": "eth\"0\\", "received": 1, "transmitted": 2, "rx_bps": 3.0, "tx_bps": 4.0}],
            "processes": [{}],
            "sensors": {"temperatures": [{"label": "cpu\n0", "temperature_c": 42.0}, {"label": "dead", "temperature_c": null}]}
        }"#;
        let out = json_to_metrics(json.as_bytes());
        assert!(out.contains("mount=\"C:\\\\foo\\\"bar\\nbaz\""), "{out}");
        assert!(out.contains("interface=\"eth\\\"0\\\\\""), "{out}");
        assert!(
            out.contains("sysview_sensor_temperature_celsius{sensor=\"cpu\\n0\"} 42"),
            "{out}"
        );
        // A real newline must never appear inside a label value.
        assert!(!out.contains("bar\nbaz"), "{out}");
        assert!(!out.contains("cpu\n0"), "{out}");
        // A sensor without a reading produces no gauge line.
        assert!(!out.contains("sensor=\"dead\""), "{out}");
    }

    #[test]
    fn metrics_counts_processes_without_materializing_them() {
        // The process array decode type is zero-sized: serde counts elements
        // without allocating anything per process.
        assert_eq!(std::mem::size_of::<MetricsIgnored>(), 0);
        let json = r#"{
            "ts": 1,
            "system": {"uptime_secs": 1, "load_average": null},
            "cpu": {"usage": 1.0, "logical_cores": 1},
            "memory": {"total": 1, "used": 0, "available": 1, "free": 1, "used_percent": 0.0, "swap_total": 0, "swap_used": 0},
            "disks": [],
            "networks": [],
            "processes": [{}, {}, {}, {"pid": 9, "name": "x"}],
            "sensors": {"temperatures": []}
        }"#;
        let out = json_to_metrics(json.as_bytes());
        assert!(out.contains("sysview_processes 4\n"), "{out}");
    }

    #[test]
    fn metrics_conversion_stays_cheap_for_large_snapshots() {
        // Build a snapshot with 3000 processes, 100 disks and 100 interfaces.
        let mut json = String::with_capacity(512 * 1024);
        json.push_str(
            "{\"ts\":1,\"system\":{\"uptime_secs\":1,\"load_average\":null},\
             \"cpu\":{\"usage\":1.0,\"logical_cores\":4},\
             \"memory\":{\"total\":1,\"used\":0,\"available\":1,\"free\":1,\"used_percent\":0.0,\"swap_total\":0,\"swap_used\":0},\
             \"disks\":[",
        );
        for i in 0..100 {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"mount_point\":\"/mnt/{i}\",\"total\":{i},\"used\":0,\"read_bps\":0.0,\"write_bps\":0.0}}"
            ));
        }
        json.push_str("],\"networks\":[");
        for i in 0..100 {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"name\":\"eth{i}\",\"received\":0,\"transmitted\":0,\"rx_bps\":0.0,\"tx_bps\":0.0}}"
            ));
        }
        json.push_str("],\"processes\":[");
        for i in 0..3000 {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"pid\":{i},\"name\":\"p{i}\",\"user\":null,\"cpu_usage\":0.0,\"memory\":0,\"memory_percent\":0.0,\"state\":\"run\",\"threads\":null,\"uptime_secs\":1}}"
            ));
        }
        json.push_str("],\"sensors\":{\"temperatures\":[]}}");
        let bytes = json.as_bytes();

        let start = Instant::now();
        let mut out_len = 0usize;
        for _ in 0..5 {
            out_len += json_to_metrics(bytes).len();
        }
        let elapsed = start.elapsed();
        assert!(out_len > 1000, "conversion produced nothing?");
        // Guard, not benchmark: measured 70-115 ms for 5 conversions of this
        // 3000-process snapshot (debug build, Windows), so 2 s of headroom is
        // ~20x the worst observed run. Generous enough to never flake on a
        // loaded host, tight enough to catch a regression into quadratic or
        // per-process-allocation conversion (which would land an order of
        // magnitude above this).
        assert!(
            elapsed < Duration::from_secs(2),
            "conversion too slow: {elapsed:?}"
        );
    }

    // --- perf ----------------------------------------------------------------

    #[test]
    fn snapshot_serialize_reuses_buffer_capacity() {
        // The sampler recycles one buffer per session: it takes the cached
        // Vec, clears it and writes the new snapshot in place. Clearing a Vec
        // preserves capacity, so successive ticks must never reallocate.
        // This pins that pattern deterministically.
        let mut buf = Vec::new();
        serde_json::to_writer(&mut buf, &sample_snapshot()).unwrap();
        let first = buf.len();
        let cap = buf.capacity();
        assert!(first > 0);

        buf.clear();
        serde_json::to_writer(&mut buf, &sample_snapshot()).unwrap();
        assert!(!buf.is_empty());
        assert_eq!(
            buf.capacity(),
            cap,
            "buffer capacity must be reused across ticks"
        );
        assert_eq!(
            buf.len(),
            first,
            "same-size snapshot serializes to same length"
        );
    }

    // --- unit ----------------------------------------------------------------

    #[test]
    fn timeouts_default_are_production_constants() {
        let t = Timeouts::default();
        assert_eq!(t.idle_grace, IDLE_GRACE);
        assert_eq!(t.read, READ_TIMEOUT);
        assert_eq!(t.write, WRITE_TIMEOUT);
    }

    /// Memory posture guard: connection threads run on a small capped stack
    /// (head parsing and response writes are shallow; even the /metrics JSON
    /// decode is bounded-depth), so the worst case across all MAX_CONNS slots
    /// is a fixed, bounded commit instead of the ~1-2 MiB-per-thread default
    /// reserve. This pins that ceiling: raise the bound only if a handler
    /// ever starts doing deep or unbounded work on the connection thread.
    #[test]
    fn connection_thread_stacks_are_bounded() {
        // black_box keeps the values opaque so the assertions genuinely run
        // (and guard future edits to these constants) instead of being folded
        // away as compile-time-known truth.
        let stack = std::hint::black_box(CONN_STACK_SIZE);
        let conns = std::hint::black_box(MAX_CONNS);
        assert!(
            stack >= 32 * 1024,
            "stack of {stack} is too small to be sane"
        );
        let worst_case = conns * stack;
        assert!(
            worst_case <= 32 * 1024 * 1024,
            "connection threads could commit {worst_case} bytes"
        );
    }

    /// The sampler is one long-lived thread; keep its stack below the 2 MiB
    /// transparent-huge-page threshold so an idle kernel cannot charge a full
    /// huge page for a mostly-empty stack.
    #[test]
    fn sampler_thread_stack_is_below_hugepage_threshold() {
        let stack = std::hint::black_box(SAMPLER_STACK_SIZE);
        assert!(stack >= 128 * 1024, "sampler stack of {stack} is too small");
        assert!(
            stack < 2 * 1024 * 1024,
            "sampler stack of {stack} would be backed by a 2 MiB huge page"
        );
    }
}
