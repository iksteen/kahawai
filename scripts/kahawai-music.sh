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
exit $failed
