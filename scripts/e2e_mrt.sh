#!/usr/bin/env bash
# "MRT export" load scenario (the case that took Nextcloud down on 2026-12-16/17): one client uploads a removable-media
# export (about 1.4 GB in thousands of small files, deeply nested, mixed types, a few files > 100 MB, upper-case folders
# and an umlaut) with 5 parallel PUTs while two other clients (bob, two devices) keep working. Expect: no 5xx, the other clients stay fast,
# an aborted run resumes, index == disk, no temp leftovers, no stuck request.
#
# LOCAL ONLY: it needs several GB of disk and starts its own throw-away container on 127.0.0.1. It refuses to run against
# a remote docker (a remote host) and never talks to any other server.
#
#   scripts/e2e_mrt.sh [--keep] [--no-build]
# Env: MB=1400 (size of the export)  PORT=18481  IMAGE=rustbucket:e2e
set -uo pipefail

MB="${MB:-1400}"
PORT="${PORT:-18481}"
IMAGE="${IMAGE:-rustbucket:e2e}"
KEEP=0; BUILD=1
for a in "$@"; do case "$a" in --keep) KEEP=1 ;; --no-build) BUILD=0 ;; *) echo "unknown $a" >&2; exit 2 ;; esac; done

# --- local only ---
case "${DOCKER_HOST:-}" in ""|unix://*) ;; *) echo "refusing: DOCKER_HOST=$DOCKER_HOST is not a local docker (this test is local only)"; exit 2 ;; esac
ctx="$(docker context show 2>/dev/null || echo default)"
[[ "$ctx" == default || "$ctx" == desktop-linux ]] || { echo "refusing: docker context '$ctx' (this test is local only)"; exit 2; }
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMPBASE="${TMPDIR:-/tmp}"
need_mb=$((MB * 4 + 500))
free_mb=$(df -Pm "$TMPBASE" | awk 'NR==2{print $4}')
[[ "$free_mb" -ge "$need_mb" ]] || { echo "need about $need_mb MB free in $TMPBASE, have $free_mb MB (lower MB=...)"; exit 2; }

W="$(mktemp -d "$TMPBASE/rb-mrt.XXXXXX")"
C="rb-mrt-$$"
URL="http://127.0.0.1:$PORT"
TOKEN="mrt-$(head -c6 /dev/urandom | base64 | tr -dc 'a-z0-9')"
USERNAME=alice; PW="e2e-$(head -c6 /dev/urandom | base64 | tr -dc 'a-z0-9')"
BOBPW="e2e-$(head -c6 /dev/urandom | base64 | tr -dc 'a-z0-9')"
SRV="$W/data/$USERNAME/files"
fail=0; FAILS=()
cleanup() {
  jobs -p | xargs -r kill 2>/dev/null
  if [[ "$KEEP" == 1 ]]; then echo "kept: $W (container $C)"; return; fi
  docker rm -f "$C" >/dev/null 2>&1; rm -rf -- "$W"
}
trap cleanup EXIT
ok()   { echo "  ok   $*"; }
bad()  { echo "  FAIL $*"; fail=1; FAILS+=("$*"); }
step() { echo; echo "== $(date +%T) $*"; }
check() { local d="$1"; shift; if "$@"; then ok "$d"; else bad "$d"; fi; }
listing() { ( cd "$1" && find . -type f ! -name '.sync_*.db*' ! -name '._sync_*' ! -name '.csync_journal*' ! -name '*(conflicted copy*' -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum | sed 's/  \.\//  /' ; find . -mindepth 1 -type d -empty | LC_ALL=C sort | sed 's/^\.\//D /' ); }
same() { diff <(listing "$1") <(listing "$2") >/dev/null; }
sync() {  # sync <localdir> <confdir> [user password] [seconds before kill] [remote folder]
  mkdir -p "$1" "$2"
  local u="${3:-$USERNAME}" pw="${4:-$PW}" lim="${5:-3600}" rp=()
  [[ -n "${6:-}" ]] && rp=(--path "$6")
  timeout -s KILL "$lim" nextcloudcmd --silent --non-interactive "${rp[@]}" --confdir "$2" -u "$u" -p "$pw" "$1" "$URL" >"$2/out.log" 2>&1
  return 0
}
rb() { docker exec -i "$C" rustbucket "$@"; }
metric() { curl -s -H "Authorization: Bearer $TOKEN" "$URL/metrics" | awk -v n="$1" '$1==n{print $2}'; }

step "build + start (local container on $URL, free disk ${free_mb} MB)"
if [[ "$BUILD" == 1 ]]; then docker build -q --target server -t "$IMAGE" "$ROOT" >/dev/null || { echo "build failed"; exit 1; }; fi
mkdir -p "$W/db" "$W/data" "$W/A" "$W/B" "$W/C" "$W/D"
docker run -d --name "$C" --user "$(id -u):$(id -g)" -p "127.0.0.1:$PORT:8080" \
  -v "$W/db:/db" -v "$W/data:/data" -e RUSTBUCKET_METRICS_TOKEN="$TOKEN" -e RUSTBUCKET_MAX_FILE_SIZE=0 "$IMAGE" >/dev/null || exit 1
for i in $(seq 1 50); do curl -sf "$URL/status.php" >/dev/null && break; sleep 0.3; done
curl -sf "$URL/status.php" >/dev/null || { docker logs "$C" | tail; echo "server did not start"; exit 1; }
printf '%s\n' "$PW" | rb user create "$USERNAME" >/dev/null || exit 1
printf '%s\n' "$BOBPW" | rb user create bob >/dev/null || exit 1

step "generate the export: about $MB MB"
python3 - "$W/A" "$MB" <<'PY'
import os, random, sys
root, mb = sys.argv[1], int(sys.argv[2])
rnd = random.Random(7)
total = mb * 1024 * 1024
used = 0
def put(path, size):
    global used
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(rnd.randbytes(size))
    used += size
# a few big files (viewer installers, JRE archives)
big = min(3, max(1, mb // 400))
for i in range(big):
    put(f"{root}/Rücken2026/jre64/lib/modules{i}", 120 * 1024 * 1024)
# DICOM tree: upper-case, deeply nested, jpg-like images
ext = ["jpg", "htm", "dll", "jar", "class", "", "dcm", "xml"]
i = 0
while used < total:
    p, s, e = i // 400 % 50, i // 40 % 10, i % 40
    d = f"{root}/Rücken2026/ihe_pdi/PA{p:06d}/ST{s:06d}/SE{e:06d}"
    x = ext[i % len(ext)]
    name = f"IM{i:06d}" + ("." + x if x else "")
    put(f"{d}/{name}", rnd.choice([300, 4000, 20000, 60000, 150000, 400000]))
    if i % 7 == 0:
        put(f"{root}/Rücken2026/jre64/bin/{i:06d}.{x or 'dll'}", rnd.choice([200, 5000, 90000]))
    if i % 11 == 0:
        put(f"{root}/DICOM/PA{p:06d}/IM{i:06d}", rnd.choice([1000, 80000]))
    i += 1
print(f"  {i} image files, {used // 1024 // 1024} MB")
PY
echo "  $(find "$W/A" -type f | wc -l) files in $(find "$W/A" -type d | wc -l) folders"

step "baseline: how long do the other clients take while the server is idle?"
curl -s -u "bob:$BOBPW" -X MKCOL "$URL/remote.php/dav/files/bob/workB" >/dev/null; curl -s -u "bob:$BOBPW" -X MKCOL "$URL/remote.php/dav/files/bob/workC" >/dev/null
echo "bob start" > "$W/C/notes.txt"
t0=$SECONDS; sync "$W/C" "$W/confC" bob "$BOBPW" 120 /workC; BASE=$((SECONDS - t0)); echo "  bob sync: $BASE s"

step "A uploads the export (5 parallel PUTs) while two devices of bob keep working"
LOG="$W/others.log"; : > "$LOG"
(
  n=0
  while [[ ! -e "$W/A.done" ]]; do
    n=$((n + 1))
    echo "edit $n" >> "$W/C/notes.txt"; echo "b$n" > "$W/B/b-$n.txt"
    s0=$(date +%s.%N)
    sync "$W/C" "$W/confC" bob "$BOBPW" 300 /workC
    sync "$W/B" "$W/confB" bob "$BOBPW" 300 /workB
    s1=$(date +%s.%N)
    t=$(curl -s -o /dev/null -w '%{time_total}' "$URL/status.php")
    echo "$n $(echo "$s1 - $s0" | bc) $t" >> "$LOG"
    sleep 2
  done
) &
t0=$SECONDS; sync "$W/A" "$W/confA"; echo "  took $((SECONDS - t0)) s"; touch "$W/A.done"; wait
check "the export is on the server (A == server)" same "$W/A" "$SRV"
if [[ -s "$LOG" ]]; then
  read -r cycles maxsync maxstatus < <(awk '{c++; if($2>m)m=$2; if($3>s)s=$3} END{print c, m, s}' "$LOG")
  echo "  other clients: $cycles cycles, slowest sync round $maxsync s (idle baseline $BASE s), slowest /status.php $maxstatus s"
  check "other clients stay usable (slowest round < 120 s, /status.php < 5 s)" awk -v a="$maxsync" -v b="$maxstatus" 'BEGIN{exit !(a<120 && b<5)}'
else
  bad "the other clients did not run"
fi

step "no 5xx, nothing stuck"
five=$(docker logs "$C" 2>&1 | grep -c '"status":5\(00\|02\|04\)')
check "no 500/502/504 in the access log" test "$five" = 0
echo "  503 (write limits / deadlines): $(docker logs "$C" 2>&1 | grep -c '"status":503'), overloaded_total=$(metric rustbucket_http_overloaded_total)"
check "no request in flight longer than 30 s" awk -v a="$(metric rustbucket_http_oldest_request_seconds)" 'BEGIN{exit !(a<30)}'

step "abort in the middle (network gone) and resume"
python3 - "$W/A" <<'PY'
import os, random, sys
rnd = random.Random(99)
for i in range(3000):
    d = f"{sys.argv[1]}/Rücken2026/second/PA{i // 300:06d}/SE{i % 300 // 30:06d}"
    os.makedirs(d, exist_ok=True)
    open(f"{d}/IM{i:06d}.jpg", "wb").write(rnd.randbytes(rnd.choice([500, 20000, 80000])))
PY
sync "$W/A" "$W/confA" "$USERNAME" "$PW" 8     # killed after 8 s
sleep 1
check "no temp files left by the killed client" test -z "$(ls -A "$W/data/$USERNAME/tmp" 2>/dev/null)"
sync "$W/A" "$W/confA"
check "after the resume A == server" same "$W/A" "$SRV"

step "a fresh client downloads everything; consistency"
sync "$W/D" "$W/confD"
check "fresh client D == server" same "$W/D" "$SRV"
[[ "$(rb scan "$USERNAME" --dry-run 2>&1)" == *"added 0 updated 0 removed 0"* ]] && ok "index == disk" || bad "index differs from disk"
check "no temp files left" test -z "$(ls -A "$W/data/$USERNAME/tmp" 2>/dev/null)"
check "umlaut and upper-case names survived" test -d "$SRV/Rücken2026"
check "in flight: only this probe" test "$(metric rustbucket_http_requests_in_flight)" = 1
echo
if [[ "$fail" == 0 ]]; then echo "MRT E2E OK"; else echo "MRT E2E FAILED:"; printf '  - %s\n' "${FAILS[@]}"; fi
exit "$fail"
