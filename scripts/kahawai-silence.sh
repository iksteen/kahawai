#!/usr/bin/env bash
# Deploy the satellite binaries to silence (the NAS): build
# kahawai-mediahost and kahawai-transcoder on THIS box (both are Arch
# x86_64 — no cross toolchain, no build load on a J5005), copy them over,
# and wait until the new processes are connected.
#
# On silence each satellite runs in its own container, which holds the
# libraries but not the program: that is mounted from
# /srv/docker/kahawai/bin. Replacing the file there makes systemd restart
# that container (kahawai-<name>.path), so a deploy needs neither root nor
# Docker rights. The containers, their image and their config are described
# in docs/kahawai-deployment.md, "silence".
#
# No feature flags: each satellite is its own package and has no hub in
# its dependency graph, so it cannot pick up SQLite, axum or Tesseract
# however it is built.
#
# Usage: kahawai-silence.sh [user@host] [--mediahost-only] [--stage|--activate|--rollback]
#   --stage      build and copy, but leave the running programs alone
#   --activate   switch to what --stage copied
#   --rollback   switch back to the programs from before the last activation
set -euo pipefail

HOST=ingmar@192.168.0.109
mediahost_only=false
mode=deploy
for arg in "$@"; do
    case "$arg" in
        --mediahost-only) mediahost_only=true ;;
        --stage) mode=stage ;;
        --activate) mode=activate ;;
        --rollback) mode=rollback ;;
        -*) echo "usage: $0 [user@host] [--mediahost-only] [--stage|--activate|--rollback]" >&2; exit 2 ;;
        *) HOST=$arg ;;
    esac
done
repo=$(cd "$(dirname "$0")/.." && pwd)
root="${KAHAWAI_SILENCE_ROOT:-/srv/docker/kahawai}"
names=(mediahost)
$mediahost_only || names+=(transcoder)

if [[ "$mode" == deploy || "$mode" == stage ]]; then
    # The binaries are built here against the kahawai-gstreamer package in
    # /opt and run there against the one in the containers' image, so the
    # two must be the same GStreamer. The image is built from the package
    # file beside its Dockerfile.
    . "$repo/scripts/kahawai-gst-env.sh"
    gst=/opt/kahawai-gstreamer
    [[ -d "$gst/lib/pkgconfig" ]] || { echo "error: no kahawai-gstreamer at $gst on this box" >&2; exit 1; }
    here=$("$gst/bin/gst-inspect-1.0" --version | sed -n 's/^GStreamer //p' | head -1)
    there=$(ssh "$HOST" "ls $root" | sed -n 's/^kahawai-gstreamer-\([0-9.]*\)-.*\.pkg\.tar\.zst$/\1/p')
    [[ -n "$there" ]] || { echo "error: no kahawai-gstreamer package in $root on $HOST" >&2; exit 1; }
    [[ "$here" == "$there" ]] || {
        echo "error: kahawai-gstreamer $here here, $there on $HOST — build and run must match" >&2
        exit 1
    }
    for name in "${names[@]}"; do
        echo "==> building kahawai-$name against GStreamer $here" >&2
        (cd "$repo" && cargo build --locked --release -p "kahawai-${name}d")
    done
    echo "==> copying to $HOST" >&2
    for name in "${names[@]}"; do
        scp -q "$repo/target/release/kahawai-$name" "$HOST:$root/bin/kahawai-$name.next"
    done
    if [[ "$mode" == stage ]]; then echo "staged; nothing restarted"; exit 0; fi
fi

# Switch the files and wait for the restarts. A rename, never a copy over
# the running program: the container must not see half a file. If a new
# program does not come up, the previous one is put back.
echo "==> switching on $HOST" >&2
ssh "$HOST" bash -s -- "$root" "$mode" "${names[@]}" <<'REMOTE'
set -euo pipefail
cd "$1/bin"; mode=$2; shift 2
if [[ $mode == rollback ]]; then from=previous; else from=next; fi
for name in "$@"; do
    [[ -s kahawai-$name.$from ]] || { echo "no kahawai-$name.$from in $PWD" >&2; exit 1; }
    [[ "$(systemctl is-active "kahawai-$name.path")" == active ]] || {
        echo "kahawai-$name.path is not active, so nothing would restart" >&2; exit 1; }
done
# comm is cut off at 15 characters.
pid() { pgrep -o -u srv -x "$(cut -c1-15 <<<"kahawai-$1")" || true; }
switch() { # <name> <from>: afterwards .previous is what ran until now
    local name=$1
    cp -p "kahawai-$name" "kahawai-$name.old"
    chmod 755 "kahawai-$name.$2"
    mv -f "kahawai-$name.$2" "kahawai-$name"
    mv -f "kahawai-$name.old" "kahawai-$name.previous"
}
undo() { # <name>: the one that failed is kept as .failed, never as .previous
    cp -p "kahawai-$1" "kahawai-$1.failed"
    cp -p "kahawai-$1.previous" "kahawai-$1.old"
    mv -f "kahawai-$1.old" "kahawai-$1"
}
up() { # <name> <old pid>: a new process, still the same one 5 s later
    local new
    for _ in $(seq 45); do
        new=$(pid "$1")
        if [[ -n "$new" && "$new" != "$2" ]]; then
            sleep 5
            if [[ "$(pid "$1")" == "$new" ]]; then echo "kahawai-$1: running, PID $new"; return 0; fi
        fi
        sleep 1
    done
    return 1
}
for name in "$@"; do
    old=$(pid "$name")
    switch "$name" "$from"
    if ! up "$name" "$old"; then
        journalctl "CONTAINER_NAME=kahawai-$name" -n 15 --no-pager -o cat >&2 || true
        echo "kahawai-$name did not come up; putting the previous one back" >&2
        old=$(pid "$name")
        undo "$name"
        up "$name" "$old" >&2 || echo "the previous kahawai-$name did not come up either" >&2
        exit 1
    fi
done
REMOTE

# The multi-hub mediahost does not log a successful Hello, so ask the hub
# which build it is talking to.
[[ "$mode" != rollback ]] || { echo "rolled back"; exit 0; }
api="${KAHAWAI_API:-http://127.0.0.1:8420}"
[[ "$api" == http*://* ]] || api="http://$api"
python3 - "$api" "${KAHAWAI_MEDIAHOST_NAME:-silence}" "$(git -C "$repo" rev-parse --short HEAD)" <<'PYVERIFY'
import json, sys, time, urllib.request
base, name, build = sys.argv[1:]
for attempt in range(60):
    try:
        with urllib.request.urlopen(base.rstrip('/') + '/health', timeout=2) as response:
            modules = json.load(response)['modules']
        if any(m['kind'] == 'mediahost' and m['name'] == name and m['status'] == 'ok'
               and build in (m.get('build') or '') for m in modules):
            print(f'mediahost {name}: connected to hub on build {build}')
            break
    except (OSError, ValueError):
        pass
    time.sleep(1)
else:
    sys.exit(f'mediahost {name} did not connect to {base} on build {build}')
PYVERIFY
