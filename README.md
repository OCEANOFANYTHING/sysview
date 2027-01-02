# sysview

![sysview — system stats at a glance](site/assets/Sysview.png)

[![Release](https://img.shields.io/github/v/release/OCEANOFANYTHING/sysview?sort=semver)](https://github.com/OCEANOFANYTHING/sysview/releases)
[![CI](https://github.com/OCEANOFANYTHING/sysview/actions/workflows/ci.yml/badge.svg)](https://github.com/OCEANOFANYTHING/sysview/actions/workflows/ci.yml)
[![Release build](https://github.com/OCEANOFANYTHING/sysview/actions/workflows/release.yml/badge.svg)](https://github.com/OCEANOFANYTHING/sysview/actions/workflows/release.yml)
[![Site deploy](https://github.com/OCEANOFANYTHING/sysview/actions/workflows/pages.yml/badge.svg)](https://github.com/OCEANOFANYTHING/sysview/actions/workflows/pages.yml)
[![License: MIT](https://img.shields.io/github/license/OCEANOFANYTHING/sysview)](LICENSE)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20macOS-informational)](#install)
[![Downloads](https://img.shields.io/github/downloads/OCEANOFANYTHING/sysview/total)](https://github.com/OCEANOFANYTHING/sysview/releases)

Portable one-shot system stats viewer for Windows, Linux and macOS.

Docs: usage below · site: <https://oceanofanything.github.io/sysview> ·
maintainers/integrators: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
(sampling model, idle lifecycle, HTTP protocol, `/metrics` pipeline).

Sponsored & developed by [N&D Co — Brand & Growth Agency](https://ndcompany.in).

## Contents

- [Project layout](#project-layout)
- [Install](#install)
- [Usage](#usage)
- [Embedded web dashboard](#embedded-web-dashboard) (features, `/metrics`, 24×7 security model)
- [Debian / headless server setup (SSH)](#debian--headless-server-setup-ssh)
- [Options](#options)
- [Notes](#notes)
- [Development](#development)
- [Contributing](#contributing)
- [Contributors](#contributors)
- [Release history](#release-history)
- [Changelog](CHANGELOG.md)

## Project layout

```
src/                Rust source
  main.rs           CLI parsing (clap) + section dispatch
  collect.rs        sampling: WebState, lean warmup, HostFacts cache
  model.rs          serialized snapshot types
  render.rs         terminal output (human + JSON)
  serve.rs          HTTP server, sampler thread, history ring, /metrics
web/dashboard.html  embedded ES5 dashboard (include_str!, no build step)
scripts/            build-linux.sh · setup-debian.sh (Debian/systemd)
dist/               build-linux.sh output goes here; prebuilt binaries ship
                    via GitHub Releases (Windows / Linux / macOS)
docs/               architecture & design notes
```

## Install

sysview ships as **one self-contained binary**. Nothing else needs to be
installed to run it — no runtime, no libraries, no Node, no Python. On Linux
the prebuilt binary is fully static (musl), so the exact same file runs on any
distro — Debian, Ubuntu, RHEL, Alpine — headless servers included. Rust is
required **only** if you build from source, and can be uninstalled afterwards;
the compiled binary never needs it again.

**Option 1 — precompiled binary (recommended, no Rust needed).** Download your
platform's file from the [Releases] page and run it directly:

| Platform | File |
|---|---|
| Windows | `sysview-windows-x86_64.exe` |
| Linux (any distro, incl. servers) | `sysview-linux-x86_64-musl` (fully static) |
| Linux on ARM (Graviton, Ampere, Raspberry Pi on a 64-bit OS) | `sysview-linux-aarch64-musl` (fully static) |
| macOS (Intel + Apple Silicon) | `sysview-mac-universal` |

```bash
# Linux / macOS
chmod +x sysview-linux-x86_64-musl
./sysview-linux-x86_64-musl
```

Verify the checksums in `SHA256SUMS` on the Release page before running.

**Option 2 — Homebrew or Scoop.**

```bash
brew install oceanofanything/tap/sysview        # macOS and Linux
```

```powershell
scoop bucket add ndco https://github.com/OCEANOFANYTHING/homebrew-tap   # Windows
scoop install ndco/sysview
```

**Option 3 — build from source (Rust is build-time only).** The produced
binary is identical in kind to the prebuilt one and needs no Rust to run:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
git clone https://github.com/OCEANOFANYTHING/sysview.git && cd sysview
cargo build --release          # Windows: same command, target\release\sysview.exe
./target/release/sysview       # runs on its own — no Rust needed at runtime
# optional: rustup self uninstall -y     # remove the toolchain; the binary keeps working
```

Only the build needs Rust; the deployed artifact is just `sysview`. There is no
second install step, no shared library to keep in sync, and nothing to leave
behind when you uninstall the toolchain — on a lean server, build, copy the
binary, remove Rust.

[Releases]: https://github.com/OCEANOFANYTHING/sysview/releases

## Usage

```text
sysview                                  Full overview
sysview cpu --json                       CPU info as JSON
sysview mem --units si                   Memory in decimal units
sysview disks                            Disks/partitions + I/O since start
sysview net                              Network totals
sysview procs --top 20                   Top 20 processes by CPU
sysview procs --sort mem -r              Top 20 by memory (mem is already
                                         descending, -r gives ascending)
sysview procs --filter-name code         Only processes matching "code"
sysview vmstat                           vmstat-style summary
sysview sensors                          Temperature sensors (if reported)
sysview ports                            Listening TCP ports (Linux)
sysview battery                          Battery charge / state (Linux)
sysview check --cpu 90 --mem 90          Exit non-zero on a threshold breach
sysview --watch --interval 1             Live refresh every second
sysview serve                            Embedded web dashboard on :8080
sysview serve --port 9090 --bind 0.0.0.0 Remote dashboard on all interfaces
sysview serve --interface wlan0          Bind to a named interface's IPv4
sysview serve --kiosk                    Start in kiosk mode (fullscreen)
sysview serve --token s3cret             Require ?token=s3cret access
sysview serve --tls-cert c.pem --tls-key k.pem
                                         Terminate HTTPS in the binary itself
sysview serve --alert-cpu 90 --alert-webhook https://ntfy.sh/mytopic
                                         POST when CPU crosses 90%
sysview key add --expires 30d            Generate an expiring access key
sysview key add --scope view             Read-only key (403 on changes)
sysview key list                         List keys (label / masked / expiry)
sysview top                               Live process monitor (q to quit)
sysview export --format prometheus        The /metrics body, from the CLI
sysview export --format csv --section disks
                                         CSV for one section
sysview diff before.json                  Compare a snapshot with the live host
sysview cgroup                            cgroup v2 limits for this process (Linux)
sysview gpu                               Graphics cards: usage, memory, temperature
sysview service install                   Run the dashboard as an OS service
sysview update                           Update to the latest release
```

## Embedded web dashboard

`sysview serve` starts a small HTTP server built into the binary (no node, no
separate process) that serves a live monitoring page (dark modern theme by
default, with a one-click retro legacy theme):

- Auto-refreshing gauges, charts/sparklines, and full stats (CPU, memory,
  disks, networks, sensors, processes), with per-core CPU bars and usage bars
  that heat up (green → amber → red) as load climbs.
- **Peak markers:** every chart and sparkline draws a dashed high-water line
  and label at the window max — no hovering needed.
- **Anomaly dots:** the CPU chart marks samples that stand out far above a
  robust window baseline (median + 3·MAD, floored) with small yellow dots —
  a hidden spike jumps out even when the chart is otherwise calm.
- **Session stats:** the CPU header and the memory panel show window
  avg / peak from the same shared ring that feeds the charts.
- **Disk-full forecast:** under each mount's trend, a "full ~Nd" / "~Nw" text
  from a linear fit on the server-side usage history — shown only while the
  disk is genuinely trending upward (amber < 60 d, red < 14 d).
- **Health score:** a badge in the header (0–100) weights CPU, memory, swap
  and the fullest disk; green ≥ 80, amber ≥ 60, red pulses below that.
- **Timeline markers:** press `M` to drop a dashed purple vertical line on the
  chart (persisted in localStorage, capped at 20); `Shift+M` clears them all.
- **Staleness readout:** the status bar shows "· Xs ago" and the whole bar
  fades out when the feed goes quiet (paused, server idle warm-up, or offline)
  for more than 15 s or three missed polls.
- **Alert flags:** gauge cards flash a pulsing border when CPU/memory/swap pass
  70% (amber) or 90% (red); disk rows light up the same way by usage.
- **Per-core history:** each logical core gets its own mini sparkline fed by a
  server-side per-core ring (~15 KB for 16 cores).
- **Crisp at any size:** every chart canvas is buffer-sized to what it actually
  renders (CSS size × devicePixelRatio, capped at 3×), so lines stay sharp on
  HiDPI displays and wide windows instead of being up-scaled and blurry.
- **Disk donuts + trends:** each mount gets a donut gauge and a usage-trend
  sparkline from a per-mount server-side ring (a few KB).
- **Mini trends:** per-interface RX/TX and per-sensor temperature sparklines,
  accumulated entirely client-side (zero server memory).
- **Wired or wireless?** Each interface name carries a `[lan?]` / `[wifi?]`
  hint in the network table and in the settings picker, guessed from the OS
  name (`eth0`, `enp3s0`, `Ethernet` vs `wlan0`, `Wi-Fi`). Names that cannot be
  told apart — macOS `en0`, bridges, tunnels, virtual switches — are left
  unmarked rather than labelled wrongly, and the hint never hides an interface.
- **Header load line:** load average (Unix only) with a tiny sparkline plus
  uptime, shown for every platform; Windows falls back to uptime alone. The
  **Load** card now also shows a gauge of the 1-minute load relative to the core
  count.
- **CPU temperature card:** a dedicated card picks the most CPU-representative
  temperature sensor (a label naming the CPU/package/core wins, otherwise the
  hottest reading) and shows it as a gauge plus a client-side trend spark. It
  hides itself on machines that report no temperatures.
- **Settings panel:** a gear button in the header opens a live panel for the
  refresh interval, process cap and kiosk default (applied instantly), the
  network bind / interface / port (with a **restart** button), access-key
  management, and version / self-update. Everything persists across restarts.
- **Persisted prefs:** refresh interval, process sort and the name/user filter
  are remembered in localStorage across reloads.
- **Download:** the "↓" button saves the current snapshot as a JSON file,
  built entirely in the browser.
- **Listening ports & power:** a panel appears on Linux when the host reports
  TCP listeners (`/proc/net`) or a battery (`/sys/class/power_supply`), listing
  the listening sockets and the charge / state / time-left. Bounded and
  allocation-light, so it does not change the idle footprint.
- **Installable app:** a web app manifest lets the dashboard be added to a
  phone home screen and open standalone, without browser chrome.
- **Shared history:** the server samples continuously and keeps the rolling
  240-sample window itself. Every device — and every reload — fetches the same
  server-side history, so all screens show identical charts from the moment
  they connect (nothing "starts over" on refresh).
- **Idle-friendly:** sampling runs only while at least one dashboard is open
  (plus a short grace period for reloads). With zero viewers the server drops
  its sampling state and sits at near-zero memory (≈2 MB private, measured on a
  headless Debian 13 server — the exact figure varies by platform) until
  someone connects again; the shared history
  window — including the per-core and per-mount rings — is preserved across
  idle periods. Even while active it stays lean: process sampling deliberately
  never fetches command lines, environments or executables (sysinfo otherwise
  retains those per-process strings for the whole session), so a live dashboard
  tops out at well under 1 MB over idle. Memory stays bounded in the remaining
  dimensions too: each connection handler runs on a small 256 KiB stack (head
  parsing and response writes are shallow; even the /metrics JSON decode is
  bounded-depth), so all 64 slots commit at most ~16 MiB of thread stacks, and
  the sampler reuses its serialized-payload buffer across ticks instead of
  reallocating per sample.
- Sortable/filterable process table (click a header, or type in the filter).
- Kiosk / full-screen mode for wall displays: add `&kiosk=1` to the token URL
  (e.g. `http://host:8080/?token=<secret>&kiosk=1`), or press `K` on the page.
  `--kiosk` starts every session in kiosk mode. In kiosk the status bar
  auto-dims after 8 s of inactivity, the clock is enlarged, and any
  touch/key/mouse wakes it.
- **Kiosk escape:** while in kiosk / full-screen an **Exit** button floats at
  the bottom-right — it is visible whenever the screen is awake, so it is easy
  to hit on a touchscreen and impossible to miss with a mouse; it leaves
  full-screen and kiosk together. Pressing `Esc` does the same. Wall displays
  no longer need a keyboard to get out.
- **Two themes:** the modern dark UI is the default; the header **legacy**
  button flips to a Windows-95 style retro theme (bevels, silver panels, navy
  title bar, MS Sans Serif) and turns into **modern** to switch back. The
  choice is remembered per browser and can be forced with `?legacy=1`
  (e.g. `http://host:8080/?token=<secret>&kiosk=1&legacy=1`). The theme is pure
  CSS — no extra requests, no extra timers — so it stays light and runs fine on
  old tablets used as kiosk displays.
- Keyboard shortcuts: `F` fullscreen, `K` kiosk, `P` pause/resume, `M` drop a
  chart marker, `Shift+M` clear markers.
- Works on old browsers (ES5, no CSS Grid — usable from Android 4 webviews).

### Prometheus metrics

`sysview serve` also exposes a Prometheus endpoint at **`/metrics`** (text
format 0.0.4). It covers uptime, load average, CPU, memory, swap, per-mount
disk usage and I/O rates, per-interface network totals/rates and per-sensor
temperature with proper label escaping:

```promql
sysview_cpu_usage_percent
sysview_memory_used_percent{mount="C:\"}
sysview_disk_used_percent{mount="C:\\"}
sysview_net_rx_bps{interface="eth0"}
sysview_sensor_temperature_celsius{sensor="cpu 0"}
```

The endpoint decodes the cached snapshot into a minimal typed view (only the
fields the metrics use; the process array is counted, not materialized) — no
intermediate JSON tree — and the sampler serializes each tick into a recycled
buffer instead of allocating a fresh payload, so `/metrics` parses on demand
and retains nothing, and costs nothing while idle. While the server is sleeping
(no viewers) it answers `503` "warming up" and wakes the sampler, exactly like
a new dashboard connection; a Prometheus scrape interval therefore keeps a
machine being scraped sampling.

### HTTP keep-alive

Responses use HTTP/1.1 keep-alive so a dashboard's polls ride a single
connection (pipelined requests included — leftover bytes from a socket read are
kept for the next request). The server applies a 5-second per-read idle cutoff
so quiet connections release their thread, and error pages (`400`/`401`/`404`/
`405`/too-many-connections warm-up `503`s) always close. Verified by hand with a
raw pipelined `GET /health` + `GET /metrics` over one TCP connection.

### Linux / 24×7 operation

The serve path is tuned to run continuously on Linux servers:

- **No per-tick static reads.** Host facts that cannot change while the sampler
  is up — hostname, OS/distro name, OS version, kernel version, arch, CPU
  model, physical-core count, and the uid→name map — are captured once per
  sampling session. sysinfo's Linux getters would otherwise re-parse
  `/etc/passwd` and `/etc/os-release`, open `/proc` files and call
  `gethostname` on *every* poll. Only genuinely live values (uptime, load
  average, CPU, memory, disks, network, sensors) are re-read each tick.
- **No per-process `/proc/{pid}/io` reads.** The dashboard shows disk I/O per
  *disk*, never per process, so per-process disk usage is deliberately not
  sampled on the serve path — that saves an extra `/proc/{pid}/io` open per
  process per poll.
- **Live thread counts.** The process table's Threads column is refreshed
  every tick (the same lean refresh kind that warms the session up), so on
  Linux it always shows current counts instead of going stale one frame after
  connect.
- **Sensors reuse one component list.** Temperature probes are re-read on the
  same cadence as everything else, but into a single reused `Components`
  object — no fresh sysfs walk + label allocations per poll.
- **Pauses itself.** With no viewer for 30 s the sampler is dropped and the
  process returns to near-idle (≈2 MB private RSS, measured on a headless
  Debian 13 server — idle figures on other platforms are in the same low-MB
  range); command lines/environments are never held, so active-session
  overhead stays at or under ~1 MB regardless of how long it runs (≈0.2 MB on
  the Debian test box). On a headless server use
  `--interval 3` to cut per-second `/proc` walks by two thirds.

```bash
# on the headless server (exposing 0.0.0.0 requires a token + firewall rule)
sysview serve --bind 0.0.0.0 --port 8080 --token "$TOKEN"

# on the wall display / laptop
open "http://server-ip:8080/?token=$TOKEN&kiosk=1"
```

The server samples at the global `--interval` (default 1s); the on-page
selector controls how often a given device fetches. Use `--interval 3` for a
slower, lighter load on big servers. Sampling happens once per interval on the
server regardless of how many devices are connected, and pauses entirely
(released to near-zero memory) when no dashboard has connected for 30 seconds —
it resumes automatically on the next connect, with the history window intact.
Each snapshot now also carries the per-core and per-disk rings, so a full
payload is around 60–85 KB on an average 16-core host — still fine over LAN
or Wi-Fi at 1–2 s refresh.

> **Security — two ways to expose the dashboard.** The server binds to
> **loopback only** by default, so by itself it is not reachable from the
> network:
>
> | Access model | How | Remote reach |
> |---|---|---|
> | **Loopback + SSH tunnel** (default) | `sysview serve` (binds `127.0.0.1`); on the laptop keep `ssh -N -L 8080:127.0.0.1:8080 user@server` running | Only inside the encrypted tunnel — no port is open on the server at all. Best when you are the only viewer. |
> | **All interfaces + firewall + token** | `sysview serve --bind 0.0.0.0 --token <secret>`; allow the chosen port through a host firewall (`ufw allow 8080/tcp`). On startup the daemon prints the ready-to-open LAN URL with the access token, e.g. `http://<lan-ip>:8080/?token=<secret>` | Anyone allowed by the firewall can reach the port, but only with the token via `?token=<secret>` or an `Authorization: Bearer` header. Use when wall displays / several machines need direct access. |
>
> The `--token` gate applies to **every** endpoint (`/`, `/api/snapshot`,
> `/metrics`, `/health`, favicon included) with a constant-time compare, and
> applies equally in both models. Without a token on a non-loopback bind,
> anyone who can reach the port can read live system stats — process names,
> owners, CPU/RAM/disk usage, network traffic — so loopback is the safe
> default and `0.0.0.0` is the explicit, documented choice.

### Access keys

Beyond `--token`, credentials can live in a keys file, in the environment, or
both, and each can carry a label and an expiry:

```bash
sysview key add --label phone --expires 30d       # generate a 32-char token
sysview key add --label tv --expires 1y --replace # also drop the previous keys
sysview key add --label wall --scope view         # read-only key
sysview key list                                  # label / masked token / scope / expiry
sysview key rm phone
sysview key expire tv --expires never
sysview key scope wall --scope admin              # promote a key
```

Expiry accepts `7d`, `30d`, `90d`, `6mo`, `1y`, `never`, a bare day count, or an
explicit `YYYY-MM-DD` date. Environment keys never expire and are read-only in
the UI:

- `SYSVIEW_TOKEN` — a single token.
- `SYSVIEW_KEYS` — `label:token[:expires]` entries, comma- or semicolon-separated.

**Scopes.** Each key is `admin` (the default) or `view`. A `view` key can read
the page, snapshot, metrics, health, fleet and interfaces, but every
state-changing route (settings, keys, update, restart) answers `403` — safe to
leave on a shared wall display. **Throttling.** Repeated bad tokens from one IP
are answered `429` after a small budget; a successful auth clears the counter, so
an attacker cannot lock out a valid token holder.

The keys file and the settings file live in a per-user state directory
(`$XDG_STATE_HOME/sysview`, `%LOCALAPPDATA%\sysview`, or `~/.local/state/sysview`),
overridable with `SYSVIEW_STATE`, `SYSVIEW_KEYS_FILE` and `SYSVIEW_SETTINGS_FILE`.
The keys file is re-read only when its size or mtime changes, comparisons are
constant-time, and the dashboard only ever sees masked tokens.

### Threshold alerts & webhooks

`serve` can watch live values and POST when one crosses a threshold — handy for
ntfy, Slack, Discord or a generic endpoint:

```bash
sysview serve --bind 0.0.0.0 --token "$TOKEN" \
  --alert-cpu 90 --alert-mem 90 --alert-disk '*:85' \
  --alert-webhook https://ntfy.sh/my-topic --alert-cooldown 300
```

Thresholds: `--alert-cpu/--alert-mem/--alert-swap` (percent), `--alert-load`
(1-minute load average), and repeatable `--alert-disk MOUNT:PCT` (`*` matches the
fullest mounted volume). The webhook body is chosen from the URL host: ntfy gets
raw text, Slack `{"text": …}`, Discord `{"content": …}`, anything else generic
JSON. Alerts fire on the crossing, repeat (respecting `--alert-cooldown`) while
the value stays over the line, and fire once more on recovery. POSTs run on a
short-lived detached thread, so a slow endpoint never stalls sampling.

> With alerts configured the sampler keeps running even with no dashboard open —
> otherwise an overnight crossing would never fire. That costs the same as one
> open dashboard (a fraction of a MB).

`sysview check` is the one-shot equivalent for cron/CI: it evaluates the same
thresholds against a live sample and exits non-zero on a breach.

```bash
sysview check --cpu 90 --mem 90 --disk 90 --quiet
sysview check --cpu 90 --json
```

`GET /health` returns a small JSON body
(`{ok, status, version, uptime_secs, sampling}`) for uptime monitors.

### HTTPS in the binary

No reverse proxy needed — point `serve` at a PEM certificate chain and key:

```bash
sysview serve --bind 0.0.0.0 --port 8443 \
  --tls-cert /etc/ssl/sysview/fullchain.pem --tls-key /etc/ssl/sysview/privkey.pem
```

Reuses the rustls already linked for `sysview update` (no new dependency); the
key may be PKCS#8, PKCS#1 or SEC1. The TLS handshake is lazy, so a client that
connects and leaves costs nothing.

### Fleet page

`/fleet` is a small page for watching several hosts at once: add each host (name,
URL and optional token) in the browser and it polls their `/api/snapshot`,
showing CPU/memory/swap/disk, uptime and up/down per host. The host list lives in
the browser's `localStorage` — nothing is stored on the server. To let a fleet
page on another origin poll a host, start that host with the opt-in flag:

```bash
sysview serve --bind 0.0.0.0 --token "$TOKEN" --cors
```

`--cors` adds `Access-Control-Allow-Origin: *` to read responses only; tokens
ride the query string so the browser sends no preflight. Leave it off unless you
need it.

### Public read-only dashboard

`--public` turns the dashboard into something you can put on the open internet
(a status page, a live demo):

```bash
sysview serve --public --port 8097 --history-file /var/lib/sysview/history.jsonl
```

- Reading needs no token: the page, `/api/snapshot`, `/api/history`,
  `/metrics` and `/health` are open to anyone.
- Nothing can be changed. `/api/settings`, `/api/interfaces`, the key routes,
  `/api/update`, `/api/restart` and every `POST` answer `403`, and no token
  reopens them. Administer the host from its shell instead.
- The snapshot leaves out listening ports and process owners, and the page
  hides the settings button and the User column.

Process names, mounts, interfaces and the hostname stay visible, because that
is what the dashboard is for. Keep the server on loopback and publish it through
a reverse proxy or tunnel that adds TLS and rate limits. To keep it to
yourself, put a login in front at the proxy (Cloudflare Access with an emailed
one-time code works well) rather than handing out access keys.

### Self-update

```bash
sysview update --check   # is a newer release available?
sysview update           # download, verify and swap the binary in place
sysview update --force   # reinstall even when the version already matches
```

`update` fetches the release over HTTPS with a bundled client (no `git`, `curl`
or package manager needed), verifies it against the release's `SHA256SUMS`, and
replaces the running binary atomically. Your token and settings are untouched,
so existing dashboard URLs keep working. The same flow is a button in the
dashboard's Settings panel. On Linux under `systemd`, set `Restart=always` so the
process comes back after the swap.

## Debian / headless server setup (SSH)

Prebuilt binaries are published on the [Releases] page; the Linux build is
fully static (musl — no glibc dependency, runs on any distro), so that exact
file is what you deploy on a server. The repo also ships two scripts: build
(`scripts/build-linux.sh`) and install (`scripts/setup-debian.sh`). A complete
headless install over SSH is three commands:

```bash
# from any workstation (download sysview-linux-x86_64-musl + setup-debian.sh first)
scp sysview-linux-x86_64-musl scripts/setup-debian.sh root@server:/tmp/
ssh root@server 'bash /tmp/setup-debian.sh /tmp/sysview-linux-x86_64-musl'
```

The installer puts `sysview` in `/usr/local/bin`, generates an access token
(persisted in `/etc/sysview/env`), and installs a hardened systemd service that
is **enabled at boot**: after a reboot or power outage the dashboard comes back
by itself with the same token/port — nothing to configure. It also restarts on
any crash and enforces a 256 MB memory ceiling. Like the CLI, it defaults to
loopback (`BIND=127.0.0.1`), so the printed URL is local: reach it over an SSH
tunnel, or rerun with `BIND=0.0.0.0` to expose it on the LAN (the token is
always required). The service's writable state (`SYSVIEW_STATE=/var/lib/sysview`,
created via systemd `StateDirectory=sysview`) holds dashboard-managed keys and
settings; the `SYSVIEW_TOKEN` from `/etc/sysview/env` is the always-valid admin
token and shows as read-only in the UI.

### SSH tunnel instead of an open port

Loopback binding is the installer's default; to keep the port closed to the
network entirely, confirm that or pass `BIND=127.0.0.1` explicitly, then
forward it:

```bash
BIND=127.0.0.1 bash /tmp/setup-debian.sh /tmp/sysview-linux-x86_64-musl
# on the workstation, keep this running:
ssh -N -L 8080:127.0.0.1:8080 user@server
# then open http://localhost:8080/?token=<secret>
```

### Building on the server

```bash
sudo apt install -y git curl build-essential
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
git clone <this-repo> && cd $(basename <this-repo>)
sudo bash scripts/build-linux.sh --static
sudo bash scripts/setup-debian.sh dist/sysview-linux-x86_64-musl
```

`--static` links musl for a self-contained binary (default builds glibc).
Either needs a recent toolchain: the locked `sysinfo` requires rustc ≥ 1.95,
which Debian's stock compiler is behind (bookworm ships 1.63, trixie 1.85) —
use rustup as shown.

Rust is **build-time only**. Once `setup-debian.sh` has installed and started
the service from the built binary, neither the service nor reboots ever touch
Rust again — `rustup self uninstall -y` (and, if you like, removing the distro
`rustc`/`cargo` packages afterwards) is safe; the dashboard keeps running from
`/usr/local/bin/sysview`. This is the intended lean-server flow: install Rust,
compile, hand the binary to the service, uninstall Rust.

### Manual background run (no systemd)

`serve` needs no terminal (it never reads stdin), so a plain SSH background
job works — but detach it or it dies on logout:

```bash
nohup sysview serve --bind 0.0.0.0 --port 8080 --token "$TOKEN" \
  </dev/null >>/var/log/sysview.log 2>&1 &
disown
pgrep -a sysview      # verify
tail -f /var/log/sysview.log
```

The systemd service is still preferable on a server: it is enabled at boot (so
it comes back on its own after a reboot or power loss), restarts on any crash,
enforces the 256 MB memory ceiling and logs to the journal for free.

### Installer overrides

Env vars read by `setup-debian.sh`:

| Var | Default | Meaning |
|---|---|---|
| `BIND` | `127.0.0.1` | listen address (`0.0.0.0` = expose on the LAN; keep the token + firewall) |
| `PORT` | `8080` | listen port (keep ≥ 1024; the service runs unprivileged) |
| `INTERVAL` | `1` | server sampling seconds (`3` = lighter 24/7 load) |
| `MAX_PROCS` | `100` | dashboard process rows |
| `TOKEN` | auto | access token; always present, persists across reinstalls |
| `KIOSK` | `0` | `1` = start every session in kiosk mode |

### Day-2 operations

```bash
systemctl status sysview      # runtime state
journalctl -u sysview -f      # live logs (startup banner prints the URL)
systemctl restart sysview
sudo bash /tmp/setup-debian.sh --uninstall   # stop + remove everything
```

The unit runs as a throwaway unprivileged user (`DynamicUser`), with
`NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`,
`ProtectKernel{Tunables,Modules,Logs}`, `ProtectControlGroups`,
`ProtectHostname`, `RestrictSUIDSGID`, `LockPersonality`,
`RestrictNamespaces`, `RestrictRealtime` and `Restart=always`
(`systemd-analyze security sysview` will confirm). Two hardening keys are
deliberately **not** set (see the comments in `scripts/setup-debian.sh`):
`ProcSubset=pid` would hide `/proc/meminfo`, `/proc/stat`, `/proc/net/dev`
and `/proc/diskstats` from the sampler, which they are needed for, and
`MemoryDenyWriteExecute` could not be demonstrated compatible on a real host
in this project's testing, so it is left for operators to enable if they can
verify it. On the non-loopback model, allow the chosen port through a host
firewall: `ufw allow 8080/tcp`. Always verify a downloaded binary against the
`SHA256SUMS` file attached to that release — hashes change with every release,
so they are never pinned in this doc.

## Options

| Flag | Meaning |
|---|---|
| `-w, --watch` | Continuous refresh mode (clears screen each tick) |
| `--interval <secs>` | Refresh interval for watch mode / dashboard (default 1.0, min 0.1) |
| `--sort <key>` | Process sort: `cpu` (default), `mem`, `pid`, `name`, `uptime`, `starttime` |
| `-r, --reverse` | Reverse the sort order |
| `--filter-name <text>` | Only processes whose name contains `<text>` (case-insensitive) |
| `--filter-user <name>` | Only processes owned by that user |
| `--top <n>` | Number of processes to show (default 10) |
| `--json` | Machine-readable output |
| `--no-header` | Omit `== Section ==` header lines |
| `--units <mode>` | Byte units: `iec` (KiB/MiB, default), `si` (kB/MB), `bytes` |
| `--color <mode>` | `auto` (default; TTY + no `NO_COLOR`), `always`, `never` |
| `--units <mode>` / `--sort` / `--top` | Also apply to `sysview top` (the live sort/resize keys override them at runtime) |

### `serve` subcommand options

| Flag | Meaning |
|---|---|
| `--port <n>` | HTTP port (default 8080) |
| `--bind <addr>` | Address to bind (default `127.0.0.1` loopback; use `0.0.0.0` for remote, or a specific LAN IP like `192.168.100.114`). If the address isn't on any interface yet — e.g. right after boot, before Wi-Fi/DHCP has an IP — `serve` waits up to 30 s for it and then binds, so a pinned address survives reboots |
| `--interface <name>` | Bind to a named interface's current IPv4 (e.g. `wlan0`, `en0`, `Wi-Fi`); conflicts with `--bind`. Handy when the address can change between boots |
| `--max-procs <n>` | Max processes sent to the dashboard (default 100) |
| `--history-file <file>` | Append every sample to this file as one JSON line (`{"t":…,"cpu":…,"mem":…,"swap":…,"rx":…,"tx":…}`) and replay its tail on start, so the charts resume after a restart. Trimmed to the newest window once it has grown to four of them |
| `--qr` | Print a scannable QR code for the dashboard URL (token included when set) after the banner |
| `--token <secret>` | Require `?token=<secret>` or `Authorization: Bearer`. Also accepted from `SYSVIEW_TOKEN` / `SYSVIEW_KEYS`, the keys file, or the dashboard Settings panel |
| `--kiosk` | Start in kiosk mode (fullscreen, minimal chrome) |
| `--public` | Public read-only dashboard: no token to read, every admin route refused, listening ports and process owners left out ([details](#public-read-only-dashboard)) |

## Notes

- CPU%/process CPU% is two-sample diff sampling for accuracy.
- Load average is reported on Linux/macOS; omitted on Windows.
- Process owner, cmdline, and thread counts are populated where the OS
  provides them (Linux/macOS best; Windows shows `-` for owner and `null`
  for thread count in JSON).
- `--sort mem` sorts high→low; add `-r` for low→high. Other keys sort
  low→high and `-r` inverts.

## Development

The dashboard is a single embedded HTML file — `web/dashboard.html` is compiled
into the binary with `include_str!` (no separate build step, no node). The
client is deliberately ES5 (no framework, no CSS Grid/flexbox) so it renders on
old browsers. After editing it, rebuild the release binary before deploying:

```bash
# Full quality gate (fmt, check, test, clippy native + Linux, release build).
# Installs the rustfmt component / Linux target on demand when cargo came from
# rustup, so it passes on a fresh toolchain:
bash scripts/check-gate.sh

# ...or run the steps directly:
cargo fmt -- --check              # rustfmt gate (needs: rustup component add rustfmt)
cargo test                        # unit + integration tests (67: sampling, HTTP, auth,
                                  #   scopes + throttling, alerts/webhooks, TLS parse,
                                  #   LAN binding, lifecycle/idle gating, limits/timeouts,
                                  #   ring, /metrics, CORS, fleet/manifest)
cargo clippy -- -D warnings       # zero-warning lint gate
cargo check --target x86_64-unknown-linux-gnu   # compile-check the Linux branch on any host
cargo clippy --target x86_64-unknown-linux-gnu -- -D warnings   # lint the Linux branch too
cargo build --release             # production binary (single file)
bash scripts/build-linux.sh --static            # fully static musl release (see README, Debian section)
```

> Publishing a release: push a tag and the [release workflow](.github/workflows/release.yml)
> builds and attaches the precompiled binaries (Windows, Linux musl-static, macOS
> universal) plus checksums to the GitHub Release:

```bash
git tag v0.3.1 && git push origin v0.3.1
```

Run the dashboard and verify it live on the default port (`http://127.0.0.1:8080/`),
or use `--port` for an ad-hoc check. The startup banner prints the URL, sample
interval and any token - useful in the systemd journal.

## Contributing

Bug reports, testing on hardware we don't have, design and code are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) shows how to start, and the [good first issues](https://github.com/OCEANOFANYTHING/sysview/contribute) say which file to open and how to test.

## Contributors

People who have helped, listed with their permission. The list starts empty: [be the first](CONTRIBUTING.md).

## Release history

| Release | Highlights |
|---|---|
| **v0.4.0** | **LAN adapters are told apart from Wi-Fi.** Interfaces now carry a kind, guessed from the OS name (`eth0`, `enp3s0`, `Ethernet` -> `lan`; `wlan0`, `Wi-Fi` -> `wifi`), shown as a `[lan?]` / `[wifi?]` hint next to the name in `sysview net`, the `--interface` error list, the dashboard's network table and its settings picker. Names that cannot be told apart - macOS `en0`, bridges, tunnels, virtual switches - stay unmarked instead of being guessed wrong, and the hint never hides an interface. |
| **v0.3.1** | **Two rough edges filed off.** `serve --qr` no longer fills a redirected log with blank rows - it prints one line pointing at the URL when the output cannot show colour (a pipe, a dumb `TERM`, `NO_COLOR`), and a real terminal still gets the code. `sysview service install --system` now writes the documented `MemoryMax=256M`, matching `scripts/setup-debian.sh`. |
| **v0.3.0** | **Everything a server operator was missing.** `sysview top` - a full-screen process monitor (sort/resize live, `q` quits, dependency-free). `sysview service install\|uninstall\|status` - run the dashboard under systemd, launchd or the Windows Task Scheduler, with the token kept where the platform keeps secrets. `sysview export` (Prometheus or CSV, rendered by the same code as `/metrics`, so the two cannot drift) and `sysview diff` (host-level comparison between snapshots or against the live host, UTF-16 tolerant, with `(new)`/`(gone)` mounts). `sysview cgroup` and `sysview gpu` on Linux - the container's real limits and the kernel's GPU figures, never an invented one. `serve --history-file` keeps the charts across a restart; `/api/history` serves the rolling window alone; `serve --qr` prints a scannable code for the LAN URL. |
| **v0.2.4** | **Windows output cleaned up.** `sysview sys` no longer prints a `Kernel` row that only restates the OS build, `mem` drops `Free` when it equals `Available`, and `vmstat` omits `Run/Block` (Windows has no run queue; `--json` reports `null`). **Honest `check` exit codes:** `0` pass, `1` breach, `2` nothing evaluated - a probe with nothing to compare no longer exits `0` silently. Release notes now always come from `CHANGELOG.md` (the publish job fails on a missing section), and the `v0.1.0`-`v0.1.3` releases were republished. |
| **v0.2.3** | **Leaner polling.** The dashboard's per-tick snapshot ranks raw process handles and only materializes the top rows it actually shows, and resolves process owners by uid instead of a per-process string key — fewer allocations on the hottest loop, with identical output. Dependency refresh. |
| **v0.2.2** | **Monitoring, hardened.** Threshold **alerts + webhooks** (`--alert-cpu/--alert-mem/--alert-swap/--alert-load/--alert-disk`, ntfy/Slack/Discord/generic `--alert-webhook`) evaluated inside the existing sampler. **Per-key scopes** (`admin`/`view`, `view` gets `403` on every change) and **per-IP brute-force throttling** (`429`). JSON **`/health`** and a scriptable **`sysview check`** that exits non-zero on a breach. Built-in **HTTPS** (`--tls-cert/--tls-key`, no proxy, no new deps). A browser **fleet page** (`/fleet`, opt-in `--cors`) and installable **web app manifest**. **`sysview ports`/`battery`** plus a dashboard panel, all RAM-neutral. |
| **v0.2.1** | **About half the size, leaner idle.** `sysview update` now builds its bundled HTTPS client on rustls with the compact **`ring`** provider (was `aws-lc-rs`) plus a size-optimised release profile — the static Linux binary drops from 5.1 MB to 2.2 MB (Windows 3.3 MB → 1.8 MB). The background sampler runs on a small capped stack, so it no longer costs a 2 MB huge page on `transparent_hugepage=always` hosts — idle RSS on a 4-core server fell from 4.9 MB to 2.2 MB. No behaviour change to `sysview update`. Website screenshots regenerated as viewport-sized captures. |
| **v0.2.0** | **Self-update** (`sysview update` + a dashboard button) over a bundled HTTPS client, checksum-verified, no `git`/`curl` needed — token and settings preserved so URLs never change. **Multiple access keys** with labels and expiry (keys file + `SYSVIEW_TOKEN`/`SYSVIEW_KEYS`, `sysview key add/list/rm/expire`), plus a dashboard **Settings** panel for keys, live interval/process-cap/kiosk, network bind/interface/port and updates. **`--interface <name>`** binds to a named adapter's current IPv4. New **CPU-temperature card** and a **load gauge**. |
| **v0.1.6** | Reboot-proof binds: when a specific bind address isn't on any interface yet (Wi-Fi/DHCP still coming up right after boot), `serve` waits up to 30 s for it instead of crash-looping — so a pinned `--bind <lan-ip>` URL survives reboots cleanly. The live dashboard now binds to one stable address on the server. |
| **v0.1.5** | Real sysview logo everywhere: site favicon + apple-touch icon + nav mark + hero masthead, and the dashboard serves the icon at `/favicon.ico` from a ~1.7 KB embedded PNG (the binary stays light). New demo-data legacy-theme screenshot on the site so you can see the retro look before downloading. |
| **v0.1.4** | Kiosk escape button (and `Esc`) so wall displays don't need a keyboard; **legacy** retro theme with one-click switch back to **modern** (persisted, `?legacy=1`); full per-version changelog ([CHANGELOG.md](CHANGELOG.md)) now mirrored on the site's Releases section; docs language cleaned up (neutral operator wording, no private example addresses). |
| **v0.1.3** | Dashboard status bar credits N&D Co — Brand & Growth Agency (single do-follow link to ndcompany.in); same credit on the project site. |
| **v0.1.2** | Boot autostart for the systemd installer (`Restart=always`, verified `enabled` at boot, 256 MB memory ceiling). Per-core CPU charts rendered at device-pixel resolution — the "bottom blue graphs" are no longer blurry — and DPR-aware canvas sizing for every chart. |
| **v0.1.1** | On `--bind 0.0.0.0` the startup banner prints the ready-to-open LAN URL with the access token (`http://<lan-ip>:<port>/?token=…`); LAN-bind test coverage. |
| **v0.1.0** | First release: terminal CLI + embedded dashboard, token auth on every route, `/metrics`, hardened Debian/systemd installer. |

Full per-release notes and assets: [Releases](https://github.com/OCEANOFANYTHING/sysview/releases) ·
chronological change log: [CHANGELOG.md](CHANGELOG.md).