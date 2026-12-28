# Deployment notes (OPS-8)

The hub serves the client API and the embedded web UI on `[hub] bind`
(default `127.0.0.1:8420`). Most real deployments put a reverse proxy
in front. Everything below is opt-in config; the defaults are
same-origin only, no proxy trust.

First-run setup is intentionally outside the reverse proxy. `setup_bind`
(default `127.0.0.1:8422`) must remain loopback-only and use a port distinct
from the public and satellite listeners; open it locally or
forward it over SSH. Headless operators can instead run
`kahawai hub init-admin`, which uses `control/bootstrap.sock` under the hub data
directory. The control directory is mode `0700` before the mode-`0600` socket is
bound, so no permissive create-then-chmod interval exists. With the container
image, run that command inside the already-running
hub container and allocate a TTY; the hidden password prompt reads from the
terminal rather than piped stdin:

```sh
docker exec -it <container-name> kahawai hub init-admin
```

Neither first-admin path exists after setup succeeds.

## Packaging after a release

When a Kahawai release updates GStreamer, update the packaging scripts and
recipes to use the same GStreamer version.

The AUR repositories are separate checkouts under `arch/`; publishing a GitHub
release does not update them. After the source archive and checksums are public:

```sh
scripts/kahawai-packaging-check.py                 # newest release, including RCs
scripts/kahawai-packaging-check.py --tag v0.0.24-rc.1
```

This read-only check compares both AUR recipes and their generated `.SRCINFO`
with the published source checksum and stamped commit, and compares GStreamer
versions across AUR, Docker, Homebrew and Mac deployment. Use `--arch-dir` for
checkouts outside the usual workspace layout.

Update `_tag` / `_commit` in `arch/kahawai/PKGBUILD` and `_kahawai` in
`arch/kahawai-gstreamer/PKGBUILD`, using the release's source asset and release
notes, rather than the unstamped tag commit. Reset Kahawai's `pkgrel` for a new
version. `_kahawai` always follows the release, so that a new install needs one
Kahawai archive for both packages, but increment GStreamer's `pkgrel` only when
`patches/` or the `scripts/kahawai-gst-*` it runs changed since the last one:
raising it makes every user rebuild GStreamer. Regenerate `.SRCINFO` with
`makepkg --printsrcinfo` and run `makepkg` in each package checkout before
publishing; without a `pkgrel` change, `makepkg --nobuild` is enough for
GStreamer. The metadata check does not replace package builds, patch reproducers
or platform-specific tests.

Homebrew's Kahawai formula follows `master`; its patched GStreamer recipe and
Docker must use matching upstream core and Rust plugin releases. Keep the
fallback version in `kahawai-site/index.html` current too: installation commands
must work when the browser cannot fetch the latest release from GitHub.

## Staged fleet deployment

Stage every binary before activating the fleet. For a protocol-major upgrade,
both hubs (Linux AIO and Mac AIO) and every NAS/Mac satellite must switch in the
same maintenance window; temporary version refusals during that window are
expected. Staging and activation are also available separately for compatible
updates.

```sh
scripts/kahawai-mac.sh stage
scripts/kahawai-silence.sh --stage
scripts/kahawai-restart.sh all-in-one --build
scripts/kahawai-mac.sh activate
scripts/kahawai-silence.sh --activate
```

Mac staging builds in `target/staged` and requires the patched
`/opt/homebrew/Cellar/kahawai-gstreamer/1.28.10` keg, checks dynamic links and signs
both binaries. Activation saves `.previous` binaries, replaces both executable
paths and kills the old daemon PIDs so launchd respawns them; it verifies changed
PIDs and fresh startup/link log entries. For silence see the next section.
Back up the local AIO binary before rebuilding as well. If verification fails,
restore the saved binaries on **all** hosts and restart the fleet together
(`scripts/kahawai-silence.sh --rollback` on silence). Check the release's
database migration requirements before planning a rollback.

Verify hub health/build, new satellite link logs, patched GStreamer linkage and
actual direct/remux/transcode playback after activation. A build alone is not a
successful rollout.

## silence: satellites in containers

silence (the NAS) runs the mediahost and the transcoder in a container each,
from `/srv/docker/kahawai`. The image holds what rarely changes: Arch, the
patched `kahawai-gstreamer` package and Intel's video driver. The programs are
not in it; both containers mount `bin/`. A deploy is therefore a file copy:

```sh
scripts/kahawai-silence.sh                    # build here, copy, switch, verify
scripts/kahawai-silence.sh --mediahost-only   # leave the transcoder alone
scripts/kahawai-silence.sh --stage            # build and copy only
scripts/kahawai-silence.sh --activate         # switch to the staged programs
scripts/kahawai-silence.sh --rollback         # back to the ones before that
```

| Path in `/srv/docker/kahawai` | What it is |
|---|---|
| `bin/kahawai-{mediahost,transcoder}` | the running programs; `.next`, `.previous` and `.failed` beside them belong to the script |
| `config/kahawai.toml` | both satellites' config |
| `mediahost/`, `transcoder/` | their `state_dir`s: identity and catalogue |
| `compose.yml`, `Dockerfile`, `kahawai-gstreamer-*.pkg.tar.zst` | the containers and their image |

systemd watches the files. A program that is replaced restarts its own container
(`kahawai-mediahost.path`, `kahawai-transcoder.path`), and `touch` on it is a
plain restart. Saving `kahawai.toml` first runs `doctor` with the new config and
restarts both only if that passes (`kahawai-config.path`); otherwise the old
config stays in use and `systemctl status kahawai-config` says why. The deploying
user owns `bin/` and `config/` and needs neither root nor Docker rights. Replace
a program with a rename, never by copying over the running one; the script does.

The containers run without privileges and with a read-only root. The mediahost
sees the media read-only; the transcoder sees none, only `/dev/dri/renderD128`.
Logs go to the journal: `journalctl CONTAINER_NAME=kahawai-mediahost`.

The programs must be built against the GStreamer version in the image. The
script compares the local package with the package file on silence and refuses
to deploy on a difference. A new GStreamer needs root on silence: put the new
package file in `/srv/docker/kahawai` (and remove the old one), rebuild with
`sudo silence-update kahawai`, then deploy the satellites built against it.

`silence-update` is that machine's own command for updating everything it runs
in Docker. For Kahawai it rebuilds the image with current packages and refuses
it if `doctor` would lose a capability it has now. It never touches the programs.

## Reverse proxy

```toml
[hub]
bind = "127.0.0.1:8420"
public_url = "https://kahawai.example.com"  # enables strict browser Origin checks
# Peers allowed to speak for clients via X-Forwarded-For. Exact IPs
# and/or CIDR ranges. REQUIRED for login throttling (OPS-2) to see
# real client addresses — without it, every client behind the proxy
# shares the proxy's own per-IP bucket (per-account throttling still
# works). Never list a network clients can occupy.
trusted_proxies = ["127.0.0.1"]          # proxy on the same host
# trusted_proxies = ["172.16.0.0/12"]    # docker/traefik bridge (the
#                                        # proxy's address changes per
#                                        # restart; trust the subnet)
# trusted_proxies = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"]
#                                        # all RFC1918 — covers any pool
#                                        # docker might assign
# trusted_proxies = ["0.0.0.0/0"]        # trust EVERYTHING: X-Forwarded-For
#                                        # is taken at face value (leftmost
#                                        # entry). Only safe when the bind
#                                        # address is unreachable except
#                                        # through the proxy — any peer that
#                                        # CAN connect directly can spoof
#                                        # its address and dodge or frame
#                                        # per-IP throttling.
```

`public_url` is optional and must be an absolute HTTP(S) origin with no
credentials, non-root path, query or fragment. When configured, browser login,
refresh and logout require that exact Origin. HTTPS makes browser authentication
cookies `Secure`; configured HTTP is permitted but logs that browser
authentication cookies and tokens cross the network in cleartext. When
`public_url` is absent, browser Origin headers are not validated. For a trusted
socket peer only, the rightmost valid `X-Forwarded-Proto` and
`X-Forwarded-Host` may still identify HTTPS and mark the cookies `Secure`.
Untrusted or missing peers cannot influence cookie security. X-Forwarded-For is
resolved right-to-left:
the first address that is not itself a trusted proxy wins, so clients cannot
spoof their way into someone else's throttle bucket.

### nginx

```nginx
location / {
    proxy_pass http://127.0.0.1:8420;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header X-Forwarded-Host $http_host;
    proxy_http_version 1.1;
    # Media: range requests pass through untouched; raise the body
    # timeout if clients pause long direct-play streams.
}
```

Notes:
- **`QUERY` needs no configuration.** The item resource answers it
  (RFC 10008, see §4.4 of the implementation doc) and nginx forwards an
  extension method unchanged — verified on 1.30.4 with exactly the
  `proxy_pass` above: the method reaches the hub, the request BODY
  arrives (a dropped body would silently degrade every client to the
  conservative capability fallback, and the answer would still look
  plausible), and `Accept-Query` plus `405`/`Allow` come back intact.
  A proxy that whitelists methods must add `QUERY`, or item pages load
  without their negotiated half.
- `/api/v1/events` is SSE. The hub sends `X-Accel-Buffering: no`,
  which nginx honors — no extra config needed. Other proxies must not
  buffer `text/event-stream` responses (traefik and caddy don't).
- The web player's ASS renderer is WASM: whatever serves or caches the
  UI assets must use the `application/wasm` MIME type for `.wasm`
  files (the hub itself does).

### traefik (docker)

The hub usually runs on the host (GStreamer, disks) with traefik in a
container; trust the docker bridge network:

```toml
[hub]
trusted_proxies = ["172.16.0.0/12"]
```

and in traefik, plain forwarding — X-Forwarded-For is added by
default. If traefik itself sits behind another proxy, configure its
`forwardedHeaders.trustedIPs` and add that hop here too.

## CORS (third-party web clients)

```toml
[hub]
cors_origins = ["https://app.example.com"]   # exact origins
# cors_origins = ["*"]                       # any origin
```

Absent (default): no CORS headers — the embedded web UI is same-origin and
unaffected. Third-party browser clients use explicit API mode and bearer
tokens (`Authorization` is an allowed header). Authentication cookies are
`SameSite=Strict` and never become a cross-origin credential; native media,
artwork and EventSource therefore remain same-origin-only.

## Subtitles (OpenSubtitles)

Always on, with no configuration: the binary ships kahawai's
registered application key, and anonymous use is entitled to 5
requests/second and **5 downloads per 24 hours shared across the whole
deployment**.

Each user may attach their own opensubtitles.com account under
Settings → OpenSubtitles, which spends that user's own download
entitlement instead of the shared one. Subtitles they download are
shared with everyone on the server (HUB-23) — the account governs who
pays for the download, not who may use the result.

A deployment that wants its own application key — rate-limit
isolation, or if the embedded one is ever revoked — sets it in config;
this is the only way to override it:

```toml
[hub.subtitles.opensubtitles]
api_key = "${KAHAWAI_OS_KEY}"     # optional: your own registered application key
```

It honours the usual env override
(`KAHAWAI_HUB__SUBTITLES__OPENSUBTITLES__API_KEY=…`).

## Checklist for exposing a hub

1. `trusted_proxies` set to exactly the proxy hops (OPS-2 needs it).
2. TLS terminates at the proxy; the hub's client API is plain HTTP —
   never expose `bind` directly to the internet.
3. The satellite port (`satellite_bind`, mTLS) does not go through
   the reverse proxy; expose it directly or via TCP passthrough.
4. Login throttling is on by default; watch `login failed` /
   `login throttled` log lines.


## GStreamer decoder policy

Decoder ranks are process-global, so their configuration is too:

```toml
[gstreamer]
demote_decoders = ["vah264dec", "vah265dec", "dtsdec"]
```

An explicit global section is authoritative, including an empty list. For
existing deployments with no `[gstreamer]`, Kahawai merges the old
`[mediahost]` and `[transcoder]` lists in stable order. `doctor --fix` creates
the global section by seeding that union before adding newly measured failures,
so the compatibility cutover cannot discard an operator's old policy.

The dev box and the containers on silence both run the `kahawai-gstreamer`
package (AUR) in `/opt/kahawai-gstreamer`. `scripts/kahawai-gst-env.sh` points a
script's builds and processes at it. The silence deploy script builds the
satellites here against that tree's headers and refuses to deploy unless the
containers' package is the same GStreamer version. There is no other GStreamer
in their image, and its library path points at `/opt`.
This matters for segment analysis: it now runs inside the mediahost process and
must see the same patched demuxers as scans and playback workers.

Source-local loudness measurement is built into Kahawai; mediahosts need their
ordinary audio decoders and `audioconvert`, not the optional `rsaudiofx`
`ebur128level` plugin. The first backfill decodes every non-music audio track in
full. One decode feeds capped appsinks for the untouched channel layout and
every smaller canonical layout playback can emit; each streaming histogram
meter has constant history. This costs more meter CPU during the one-time
backfill and makes every later gain an exact indexed lookup. The job is the
lowest fixed scheduler class and yields at decoder checkpoints whenever higher
conflicting work needs its CPU slot or storage domain. Music collections are not queued because their
ReplayGain path remains authoritative.

### Protocol 4 mediahost cutover

Protocol 4 reverses catalogue and extended-discovery ownership. Protocol 4.1
adds optional playback/up-next priority hints; a 4.0 peer remains usable but
cannot raise matching local segment work to demand. Upgrade hubs
and mediahosts together: the major-version handshake rejects protocol-3 peers.
No catalogue migration from a hub is attempted. Preserve the mediahost
`state_dir`, start the new mediahost, and let its initial scan populate
`catalog.db`; each connected hub then reconciles its physical projection
from that live snapshot. Within a mediadb deployment, persisted library/child IDs
retain current watch state across reconnects. The legacy hub-to-mediadb upgrade
does not convert old catalogue identities or their history; follow the procedure below. Named multi-hub
credentials live under `state_dir/hubs/<id>`;
the legacy `[mediahost].hub` identity remains at the old state-directory root.
Move `detect_segments` from `[hub]` to `[mediahost]`; the old hub key is rejected
so an expensive local-analysis policy cannot silently change during upgrade.

## Upgrading to mediadb

The hub now keeps users, enrollment, credentials and current watch state in
`hub.db`, and catalogue/library/metadata data in `mediadb.db`. Both live under
`[hub] data_dir` and migrate independently at startup. Hub migration 0089 drops
the retired catalogue and historical watch tables. It does not import legacy
libraries, manual matches or watch history. Recreate library composition and
restricted-user library access after the mediahosts import their collections;
legacy grant rows do not grant access to new library IDs. Existing mediadb
installations retain their libraries, assignments, downloads and current history.

1. Stop the hub/AIO and keep its existing binary and configuration. **Use that
   old binary** to create the pre-upgrade backup:
   `OLD_KAHAWAI --config /path/kahawai.toml hub backup /path/pre-mediadb-backup`.
   The new binary's backup command opens and migrates the hub database, so it
   must not be used to obtain the pre-upgrade recovery snapshot. Also preserve
   each mediahost's `state_dir` and configuration, including enrollment keys and
   its local `catalog.db`, while that mediahost is stopped. Hub backups do not
   include satellite state directories.
2. Install the matching hub and mediahost builds. Protocol-3 peers cannot connect
   to protocol 4. Within protocol 4, priority hints need 4.1, deep rescans need
   4.2, and revision-tagged subtitle extraction needs 4.3. Update mediahosts to
   4.3 for image extraction/OCR; older peers retain lease-based text extraction.
   For silence: `scripts/kahawai-silence.sh --mediahost-only`.
3. Start the mediahosts with their preserved state directories, then the hub.
   Verify both database migration histories, satellite connections, collection
   inventory and library access. On the first legacy conversion, create libraries
   from the imported collections and allow enrichment to populate metadata.
   Test playback and subtitle delivery from a remote source as well as local media.
4. Create a post-upgrade backup. Its format-4 manifest must include both `hub.db`
   and `mediadb.db`. Restore it into an isolated data directory and start a test
   hub with separate listener addresses before relying on it for recovery.

Backups include PKI, secret files, configuration and the subtitle file tree, plus
provider metadata and downloaded subtitle payloads held in mediadb. Filesystem
artwork/provider caches are excluded. Online backups are supported, but the two
database snapshots are sequential; stop the hub first for a quiescent snapshot.
Restore always requires a stopped hub. The CLI validates both databases and
artifact checksums before replacing either; `--force` only permits overwriting
an existing destination. A legacy hub-only snapshot cannot overwrite an existing
mediadb, even with `--force`.

To roll back the legacy conversion, stop the new hub, keep its data directory
intact, and use the **old binary** to restore the pre-upgrade snapshot into a
fresh directory. Point the old configuration at that directory before starting
it. Do not run the old binary against the upgraded database or mix its hub-only
snapshot with the new mediadb. If rolling back satellite builds, restore their
saved state/configuration as a set. Changes made after the recovery snapshot
are not present in the rollback.

Runnable checks: `scripts/kahawai-backup-cycle.sh` exercises format-4 backup,
restore and corruption refusal; `scripts/kahawai-mediadb.sh check-live` checks
real-process ingestion, playback, source edits and restart/replay. For the legacy
cutover, run `python3 scripts/kahawai-upgrade-check.py OLD_BINARY NEW_BINARY`;
it creates disposable profiles and checks upgrade, two-database restore, and
rollback using the old binary. With a host that has `~/kahawai-mediahost` and the
`kahawai-gstreamer` package installed directly, run
`KAHAWAI_BIN=NEW_BINARY python3 scripts/kahawai-remote-subtitles-check.py HOST`
(silence no longer qualifies: its GStreamer exists only inside the containers).
That check uses `~/.ssh/id_rsa_agent` by default (an optional second argument
overrides it), creates its own remote mediahost and generated media, and checks
embedded text, OCR and ASS overlays across a replacement at the same path.
It requires local ffmpeg, Tesseract's English model, and an OCR-enabled hub.

## Capping what a transcode costs the box (TC-6)

Each session's pipeline is a separate `remux-worker` process, and two
knobs bound what one costs. Both live in `[transcoder]`, both default to
0 = off, and both are read by the worker itself — so on `all-in-one` they
also govern the workers the *hub* spawns for its own remuxes, which is
the deployment where this matters at all. On a dedicated transcoder box,
transcoding is the job and there is nothing to yield to.

```toml
[transcoder]
# Yield to the hub that has to serve the stream being produced.
worker_nice = 10
# Thread ceiling for SOFTWARE encoders (x264enc, x265enc, svtav1enc,
# av1enc, rav1enc, openh264enc). Hardware encoders are untouched: their
# concurrency lives in the driver.
worker_threads = 4
```

Which encoder a session got — and therefore whether `worker_threads`
applied — is in that session's `worker.log` as `video encoder selected`,
with a `hardware` flag. The preference list resolves per worker process,
so two sessions on one box can legitimately differ.

A **share** of a CPU is not something a process can grant itself; that is
a cgroup, and it belongs to whatever supervises the process. Under
systemd:

```ini
# /etc/systemd/system/kahawai-transcoder.service.d/cpu.conf
[Service]
CPUWeight=50           # relative to other services (default 100)
CPUQuota=600%          # never more than six cores' worth
IOWeight=50
```

Under Docker/Podman the equivalents are `--cpu-shares` and `--cpus`.
Neither replaces `worker_nice`: the cgroup bounds the whole service, the
niceness orders the worker *against the hub inside it*.

## Scraping metrics (NFR-6)

`/metrics` is off until `metrics.secret` exists in the data directory, and
it takes the token in that file — not a login token. Access tokens expire
after 15 minutes and Prometheus has no refresh flow, so a static credential
scoped to this one read-only route is the only thing that actually scrapes.
It sits beside `jwt.secret` and `credentials.secret` rather than in the config
file, so a config you can paste into an issue carries no credential:

```console
$ (umask 077; openssl rand -hex 32 > ~/.local/share/kahawai/metrics.secret)
```

Trailing whitespace is ignored, so `$(cat metrics.secret)` in the scraper's
configuration matches. The hub restricts the file to 0600 on startup and
says so if it had to.

```yaml
scrape_configs:
  - job_name: kahawai
    authorization:
      credentials_file: /etc/prometheus/kahawai.token
    static_configs:
      - targets: ["hub.example:8420"]
```

Unset means the endpoint 404s for everyone, including admins; a wrong
token is 401. `/health` needs no credential and is what an uptime check
should poll — it reports every module, and a satellite being away is
`degraded` rather than a failure (AR-6).

Metric labels describe the fleet and its measured encoder paths: module
identity/name/build, codec, element, hardware and the fixed benchmark heights.
Catalogue and activity counts are unlabelled gauges; user, item, session,
file, request and provider-response identities must not become dimensions.
Every metric family and label set has an independent regression policy, so new
dimensions require explicit review. Run `scripts/kahawai-metrics-check.sh` for
the fixture and HTTP endpoint checks, or pass
`--scrape-file /path/to/scrape.prom` to also validate a captured `/metrics`
response. The file contains only the response body, without the bearer header.

## macOS satellites

The mac mini runs two launchd daemons from one checkout: an
**all-in-one** (its own hub, VideoToolbox transcoder in process, no
local collections) and the **transcoder** it always ran, which still
dials the dev box's hub. A hub's in-process transcoder serves that hub
only, so a box that must encode for two hubs runs two processes. The
all-in-one's media comes from silence's mediahost over the LAN, which
is the whole reason the box sits beside the NAS.

Two things the all-in-one needs that a transcoder does not: Homebrew's
`tesseract` (leptess links it, and the `ocr` feature is on by default)
and a prebuilt `web/dist`. Neither `node_modules` nor the bundle is a
tracked file, so `build.rs` on the mac skips npm and would embed an
empty UI; `deploy` rsyncs the dev box's bundle and sets
`KAHAWAI_REQUIRE_WEB=1` so a missing one fails the build instead.

A macOS transcoder dials the hub over the LAN, so macOS 15+ gates it
behind **Local Network** privacy: `No route to host` in a reconnect
loop until someone clicks the dialog. Corrected 2026-07-31, against
TN3179 and measured on the mini — the earlier claim that a stable
self-signed identity would hold the grant was wrong:

- The grant is tracked by code signature **only for Apple-issued
  identities** (a real Team ID). A self-signed identity is treated
  like ad-hoc, and the state then keys on the executable's `LC_UUID` —
  which changes on **every rebuild**. No local identity can fix that.
- launchd **daemons** are auto-allowed; launchd **agents** (ours) are
  not. Command-line tools run over ssh are auto-allowed too — which is
  why the problem never reproduces in an ssh session, only under the
  agent.

The durable fix is the administrative allowlist — per interface, so a
wired satellite uses the Ethernet key (run ON the mac, once):

```sh
sudo defaults write /Library/Preferences/com.apple.network.local-network \
    AllowedEthernetLocalNetworkAddresses -array "192.168.0.0/24"
```

That bypasses per-app grants for the listed CIDRs and survives every
rebuild, rename and re-sign — belt. The braces, live since 2026-07-31:
the transcoder is a launchd **daemon** (system domain, `UserName` the
deploy user), which is auto-allowed by design and starts at boot with
no login session. VideoToolbox hw encode and the GL tone-map segment
use the same dry runs in workers and daemons. Tone mapping creates an
offline CGL share context and an explicit offscreen GL thread/window,
so it requires neither a desktop login nor an AppKit event loop.
`scripts/kahawai-tonemap-check.py` verifies the real worker, depth ceiling
and SDR output against a short PQ clip. `kahawai-mac.sh setup` installs
it (the one sudo step), and deploys stay sudo-free — they kill the
process and `KeepAlive` respawns it. The self-signed identity stays:
it keeps the signature itself stable, which macOS wants for everything
else.

`scripts/kahawai-mac.sh` owns both halves:

```sh
# ON the mac, once. Creates a self-signed code-signing identity in its
# own keychain (never the login one, so a build script can unlock it
# without touching your login password) and grants it code-signing
# trust. That last step prompts for your password — trust settings are
# deliberately not scriptable, which is why setup is separate.
scripts/kahawai-mac.sh setup

# Per-module binaries: each satellite is its own package, so the lean
# build is the only build —
#   cargo build --release -p kahawai-mediahostd    # kahawai-mediahost
#   cargo build --release -p kahawai-transcoderd   # kahawai-transcoder
#   cargo build --release -p kahawai --bin kahawai-hub
# No feature flags: kahawai-hub is not in a satellite's dependency graph,
# so no build can give one SQLite, axum or Tesseract.
# (the `kahawai` binary keeps everything, incl. all-in-one, for the dev
# box). silence: scripts/kahawai-silence.sh builds both satellite
# binaries here (same arch) and copies them into its containers' bin/.
#
# from the dev box, per deploy: sync tracked files and web/dist, delete
# satellite files the repo has dropped, build both binaries, sign both,
# restart both daemons, wait for "hub up" and for the transcoder's link.
scripts/kahawai-mac.sh deploy [user@host]

# just that deletion pass, without building or restarting anything
scripts/kahawai-mac.sh prune [user@host]
```

rsync copies but never deletes, so before this existed a file the repo
removed stayed on the satellite for ever. That is not cosmetic: Cargo
picks up stray files in a bin directory, and two binaries that had moved
into packages of their own sat in `crates/kahawai/src/bin` for months,
breaking any check of the whole package.

The all-in-one's hub is independent: its own database, users, watch
state and enrollments. Create its first administrator once, on the mac:

```sh
kahawai-src/target/release/kahawai \
    --config ~/.config/kahawai/kahawai.toml hub init-admin
```

A daemon has no terminal, so it approves satellites through the admin
API rather than by typing an enrollment code — it says so at startup.

Deploy without an identity still works; it says plainly that the
binary stays ad-hoc signed and the Local Network grant will need
re-approving, rather than leaving a silent reconnect loop to diagnose.

### GStreamer on the mac: a patched keg

The mac does not stage patched plugins beside Homebrew's GStreamer. It
replaces the whole stack with a patched build of it, shipped as a
keg-only Homebrew formula: Homebrew's own `gstreamer` recipe, plus every
patch in `patches/` applied at build time, installed under its own prefix
so nothing else on the box sees it. Kahawai is then built with
`PKG_CONFIG_PATH` pointing there, and links it directly. No plugin search
path, no `EnvironmentVariables` key in the plist, nothing for a
`brew upgrade` to delete.

The repo is itself a Homebrew tap. Homebrew reads formulae from a tap's
`HomebrewFormula/`, which is where both recipes live, and tapping clones
`patches/` along with them, so a recipe can never apply patches from a
different checkout than its own.

```sh
brew tap iksteen/kahawai https://github.com/iksteen/kahawai
brew install --build-from-source iksteen/kahawai/kahawai-gstreamer
```

There is a `kahawai` formula beside it for people who only want to run
the thing. It is HEAD-only, since the supported artifact is the container
image and macOS is a build-from-source platform:

```sh
brew install --HEAD iksteen/kahawai/kahawai
```

It installs all four binaries and sets `PKG_CONFIG_PATH` to the keg
itself, and its test asserts the result links no GStreamer from outside
that keg.

It also writes a starting config to `$(brew --prefix)/etc/kahawai/kahawai.toml`
and declares a `brew services` entry for all-in-one. Kahawai's own default
config path is XDG, which resolves inside whoever's home the process has;
a service must not depend on that, so the installed config names its data
directories outright and every generated plist passes `--config`.

All-in-one is the only service, because Homebrew builds one
`Homebrew::Service` per formula and `brew services` enumerates formulae
rather than services: a satellite role managed the same way would have to
be its own formula. Nothing ships beside it as an unmanaged plist, so
`brew services` is the whole of what the formula offers.

`brew services start kahawai` without `sudo` installs a **user agent**,
which starts at login rather than at boot and is asked for Local Network
permission. `sudo brew services start kahawai` installs a system daemon,
auto-approved under TN3179 and started at boot.

Either way the binary is signed by the build, so a `brew upgrade`
re-signs it and the Local Network grant is asked for again.
`scripts/kahawai-mac.sh` signs with a stable keychain identity, which is
what keeps that grant across rebuilds, and is still the right tool for
the satellite roles.

For a working tree rather than a clone, point the tap at the tree and set
`HOMEBREW_KAHAWAI_PATCHES` to its `patches/`.

`scripts/kahawai-mac.sh provision` (ON the mac) checks the keg is there,
then writes the plist and bootstraps the daemon; `deploy` builds against
the keg and restarts.

**Why the whole stack rather than a few plugins.** Patch 0004 changes the
size of a public struct in `libgstcodecparsers`, so every binary holding
one must come from the same build. On Linux that is containable: a `.so`
is identified by its soname, so a staged copy shadows the system's and
there is one of it in the process. A macOS dylib is identified by its
**path**, so a patched copy staged beside Homebrew's means both are
mapped, both register the same GObject types, and the loser dies on a
null vtable. That was measured — an episode crashed the worker with
`EXC_BAD_ACCESS` the moment our `mpegtsdemux` and Homebrew's `mpegtsmux`
were loaded together. Patching the prefix removes the second copy
instead of trying to arrange which one wins.

**Upgrading the keg requires `cargo clean`.** Cargo caches build-script
output containing the version-stamped Cellar path, which an upgrade
deletes. The next build fails in the linker pointing at a directory that
is not there, with nothing to connect it to the upgrade. Note the side
effect: the clean removes the binary for half a minute, and `KeepAlive`
spends that time failing to spawn a program that does not exist —
`last exit code = 78: EX_CONFIG` and a wedged job needing
`sudo launchctl bootout` and `bootstrap`.

Two macOS-only behaviours are already handled in code and worth knowing
about: `vtdec`/`vtdec_hw` are demoted at startup (they build a GL
texture cache and SIGSEGV without an AppKit main loop, which a headless
worker never has — `vtenc` is safe and stays preferred), and App Nap is
switched off with an NSProcessInfo activity assertion, because macOS
otherwise defers a session-less process's timers *and* socket wakeups
until the link heartbeat dies.

That assertion lives in `kahawai_core::power` and is taken from
`kahawai_runtime::startup_checks`, which is the one thing every service
passes through on its way up and nothing else calls: hub, mediahost,
transcoder and all-in-one, without a per-service call to remember. It is
a no-op off macOS and idempotent.

## Release build reuse

Release image builds run alongside the stamped Linux and WebKit source gates.
They may push an untagged digest before those gates finish; publication depends
on every source gate, both architecture smoke tests, draft creation and the
release environment approval. A failed gate cannot publish a release.

Docker caches use `buildcache-amd64` and `buildcache-arm64` in the existing image
repository. GitHub's tag-scoped caches cannot carry work between RC tags. The
registry cache retains intermediate layers, including a cargo-chef dependency
recipe whose local package versions are normalized. Compiled Cargo dependencies
are ordinary layer contents, not ephemeral BuildKit cache mounts. Real workspace
source and release versions replace the recipe skeleton before building or
running any tests. GStreamer patch families are copied separately.

The cost model is rebuild time versus restore/export latency at release time:
rc.1 spent 11m21s rebuilding AMD64 dependencies/GStreamer and 6m34s exporting its
Actions cache. Retain reusable dependency work; assess changes using consecutive
cold/warm RC runs, including cache transfer time and the unchanged media tests.
Source gates restore compatible master CI Cargo caches without uploading another
tag-scoped copy that the next RC cannot read. Master CI also seeds
the pinned cargo-edit binary used during release stamping.

`scripts/kahawai-release-cache-check.py /path/to/cargo-chef` verifies that source
edits and RC version changes retain the dependency recipe while dependency
changes invalidate it. Use cargo-chef 0.1.74, matching the Dockerfile.
