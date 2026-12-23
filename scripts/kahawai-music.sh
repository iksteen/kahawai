#!/usr/bin/env bash
# Check whole-file music delivery (HUB-19) against a running hub: every quality
# of one track, with the time to its first byte, the time to the last bytes of
# the file (a seek past everything encoded so far), and a full decode.
#
#   kahawai-music.sh [-a host:port] [-q "original 192"] <username> <password> [library track]
#
#   -a host:port  API address (default: $KAHAWAI_API or localhost:8420)
#   -q qualities  default "original 320 256 192 128 96"
#   library track mediadb IDs; default: the first track of the newest album
#   password "-"  prompt for it instead of passing on the command line
#
# Then the music index (HUB-19a), read page by page as a player syncs it and
# once more to see it revalidate, and the account's rows. All of it is read.
#
# Exits non-zero when a length, a range or a decode is wrong. Starts no play
# session and marks nothing played; the encodes are scratch the hub deletes.
# A second run within 15 minutes finds them rendered, so it times the ranges
# and not the encoder.
set -euo pipefail

API="${KAHAWAI_API:-localhost:8420}"
QUALITIES="original 320 256 192 128 96"
while getopts "a:q:h" opt; do
    case $opt in
        a) API="$OPTARG" ;;
        q) QUALITIES="$OPTARG" ;;
        h|*) grep '^#' "$0" | sed 's/^# \{0,1\}//' | sed 1d; exit 0 ;;
    esac
done
shift $((OPTIND - 1))
[ $# -eq 2 ] || [ $# -eq 4 ] || { echo "usage: $(basename "$0") [-a host:port] [-q qualities] <username> <password> [library track]" >&2; exit 2; }
USERNAME=$1 PASSWORD=$2 LIBRARY=${3:-} TRACK=${4:-}
if [ "$PASSWORD" = "-" ]; then
    read -rsp "Password for $USERNAME: " PASSWORD; echo >&2
fi

TOKEN=$(python3 -c 'import json,sys;print(json.dumps({"client":"api","username":sys.argv[1],"password":sys.argv[2]}))' "$USERNAME" "$PASSWORD" \
    | curl -sf -X POST "http://$API/api/v1/auth/token" -H content-type:application/json -d @- \
    | python3 -c 'import json,sys;print(json.load(sys.stdin)["access_token"])') \
    || { echo "login failed" >&2; exit 1; }
get() { curl -sf -H "Authorization: Bearer $TOKEN" "http://$API/api/v1/$1"; }
field() { python3 -c 'import json,sys;v=json.load(sys.stdin)
for k in sys.argv[1:]: v=v[int(k)] if k.isdigit() else v[k]
print(v)' "$@"; }

if [ -z "$TRACK" ]; then
    LIBRARY=$(get catalogue/libraries | python3 -c 'import json,sys
v=json.load(sys.stdin); v=v.get("libraries",v) if isinstance(v,dict) else v
print(next(l["id"] for l in v if l["media_type"]=="music"))')
    ALBUM=$(get "catalogue/search?libraries=$LIBRARY&kinds=items&sort=-added&limit=1" | field libraries 0 items items 0 id)
    TRACK=$(get "catalogue/libraries/$LIBRARY/items/$ALBUM/children?limit=1" | field children 0 id)
fi
echo "track $TRACK"
WORK=$(mktemp -d); trap 'rm -rf "$WORK"' EXIT
URL="http://$API/api/v1/catalogue/libraries/$LIBRARY/items/$TRACK/audio"
auth=(-H "Authorization: Bearer $TOKEN")
failed=0
printf '%-9s %-10s %11s %9s %9s %9s  %s\n' asked delivered bytes first_ms tail_ms whole_ms decode
for q in $QUALITIES; do
    first=$(curl -sf "${auth[@]}" -r 0-0 -o /dev/null -w '%{time_starttransfer}' "$URL?quality=$q") \
        || { echo "$q: refused"; failed=1; continue; }
    tail=$(curl -sf "${auth[@]}" -r -4096 -o "$WORK/tail" -w '%{time_total}' "$URL?quality=$q")
    whole=$(curl -sf "${auth[@]}" -D "$WORK/head" -o "$WORK/audio" -w '%{time_total}' "$URL?quality=$q")
    header() { tr -d '\r' < "$WORK/head" | awk -F': ' -v n="$1" 'tolower($1)==n{print $2}'; }
    size=$(stat -c %s "$WORK/audio")
    verdict=ok
    [ "$size" = "$(header content-length)" ] || verdict="LENGTH"
    cmp -s <(command tail -c 4096 "$WORK/audio") "$WORK/tail" || verdict="RANGE"
    ffmpeg -v error -xerror -i "$WORK/audio" -map 0:a -f null - 2> "$WORK/err" || verdict="DECODE $(head -1 "$WORK/err")"
    [ "$verdict" = ok ] || failed=1
    python3 -c 'import sys
q,d,s,*t,v=sys.argv[1:]
print(f"{q:<9} {d:<10} {s:>11}",*(f"{float(x)*1000:9.0f}" for x in t),"",v)' \
        "$q" "$(header x-kahawai-audio)" "$size" "$first" "$tail" "$whole" "$verdict"
done
python3 - "http://$API/api/v1/catalogue" "$TOKEN" "$LIBRARY" <<'PY' || failed=1
import json, sys, time, urllib.error, urllib.request
base, token, library = sys.argv[1:]
def get(path, held=None):
    r = urllib.request.Request(f'{base}/{path}', headers={'Authorization': f'Bearer {token}'})
    if held: r.add_header('If-None-Match', held)
    try:
        with urllib.request.urlopen(r) as a: return a.status, a.headers['ETag'], a.read()
    except urllib.error.HTTPError as e: return e.code, None, b''
def sync(held):
    after, albums, size, fresh, tags, start = '', [], 0, 0, [], time.time()
    while after is not None:
        path = (f'search?libraries={library}&kinds=items&include=tracks&sort=id&limit=100'
                + (f'&after={after}' if after else ''))
        known = held.get(path)
        status, tag, body = get(path, known and known[0])
        if status == 304: body = known[1]
        elif status == 200: fresh += 1; size += len(body)
        else: sys.exit(f'{path}: {status}')
        held[path] = (tag or known[0], body)
        page = json.loads(body)['libraries'][0]['albums']; albums += page['albums']; after = page['next']
    tracks = sum(len(a['tracks']) for a in albums)
    print(f'index     {len(albums)} albums, {tracks} tracks, {fresh} of {len(held)} pages sent, '
          f'{size / 1e6:.1f} MB, {(time.time() - start) * 1000:.0f} ms')
    return albums, fresh
held = {}
albums, _ = sync(held)
if len({a['id'] for a in albums}) != len(albums): sys.exit('an album was listed twice')
if sync(held)[1]: sys.exit('an unchanged page was sent again')
for row in ('continue-listening', 'recently-played', 'rediscover'):
    start = time.time(); status, _, body = get(f'feeds?kind={row}&limit=12')
    if status != 200: sys.exit(f'{row}: {status}')
    feed = json.loads(body); titles = [a['album']['title'] for a in feed['albums']]
    print(f'{row:<19}{len(titles):>3} of {feed["total"]} albums {(time.time() - start) * 1000:5.0f} ms  {", ".join(titles[:4])}')
PY
exit $failed
