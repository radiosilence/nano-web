#!/usr/bin/env bash
# nano-web's kernel server against its AF_XDP server, across the veth pair
# that bench/xdp/veth.sh makes. Needs root, wrk and curl.
#
#   bench/xdp/run.sh kernel|xdp
#   BIN=path/to/nano-web DUR=10 ONLY='ka_|close' bench/xdp/run.sh xdp
#
# BIN must be built with `--features xdp`. Everything the server side does
# runs on CPU 0 and everything the client side does on CPUs 1-3, so the busy
# time of CPU 0 is the server's whole cost:
# - the server process is pinned to CPU 0;
# - RPS sends the kernel server's receive processing to CPU 0 and the
#   client's to CPUs 1-3, since veth would otherwise run each packet's
#   receive on the CPU that sent it;
# - with XDP attached, vsrv receives through NAPI, run as a thread pinned to
#   CPU 0.
# Busy time per CPU is read from /proc/stat around each run, and the server's
# is split into user time and kernel time (system, irq and softirq).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
MODE="${1:?usage: $0 kernel|xdp}"
BIN="${BIN:-$ROOT/target/release/nano-web}"
DUR="${DUR:-10}"
NS="ip netns exec nwsrv"
C="ip netns exec nwcli"

FX="$(mktemp -d)"
trap 'rm -rf "$FX"' EXIT
mkdir -p "$FX/assets"
printf 'Hello, World!' >"$FX/plaintext.txt"
{
  printf '<!doctype html><html><head><meta charset="utf-8"><title>bench</title>\n'
  printf '<link rel="stylesheet" href="/assets/style.css"></head><body>\n'
  for i in $(seq 40); do printf '<p>%d</p>\n' "$i"; done
  printf '<script src="/assets/app.js"></script></body></html>\n'
} >"$FX/index.html"
for _ in $(seq 1200); do echo 'function f(){return Math.random()*42;} // padding padding padding'; done >"$FX/assets/app.js"
head -c 1048576 /dev/urandom >"$FX/assets/blob.bin"
cat >"$FX/pipeline.lua" <<'LUA'
init = function(args)
  local r = {}
  for i = 1, 16 do r[i] = wrk.format(nil, "/plaintext.txt") end
  req = table.concat(r)
end
request = function() return req end
LUA

# Threaded NAPI can only be set while the device has NAPI instances, which
# veth has only with XDP attached; once set, it sticks.
$NS sh -c 'echo 1 > /sys/class/net/vsrv/threaded' 2>/dev/null || true
$NS sh -c 'echo 1 > /sys/class/net/vsrv/queues/rx-0/rps_cpus'
$C sh -c 'echo e > /sys/class/net/vcli/queues/rx-0/rps_cpus'

if [[ $MODE == xdp ]]; then
  PORT=80
  $NS taskset -c 0 "$BIN" --log-level warn serve-xdp "$FX" --iface vsrv --port $PORT &
else
  PORT=8080
  $NS taskset -c 0 "$BIN" serve "$FX" --port $PORT --log-level error >/dev/null 2>&1 &
fi
PID=$!
trap 'kill $PID 2>/dev/null || true; wait $PID 2>/dev/null || true; rm -rf "$FX"' EXIT
B="http://10.77.0.1:$PORT"
until $C curl -fsS -m 1 "$B/_health" >/dev/null 2>&1; do sleep 0.1; done
$NS sh -c 'echo 1 > /sys/class/net/vsrv/threaded' 2>/dev/null || true
for p in $(pgrep '^napi/vsrv' || true); do taskset -pc 0 "$p" >/dev/null; done
for _ in $(seq 20); do $C curl -fsS "$B/" >/dev/null; done

# cpu0's user, kernel and total jiffies, then cpu1-3's busy and total.
cpu() {
  awk '/^cpu[0-9]/ { u = $2 + $3; k = $4 + $7 + $8 + $9; t = u + k + $5 + $6;
    if ($1 == "cpu0") { su += u; sk += k; st += t } else { cb += u + k; ct += t } }
    END { print su, sk, st, cb, ct }' /proc/stat
}

# Per request: the server's user and kernel time, and the client's, in µs.
printf '%-13s %9s %8s %8s %8s %8s %8s\n' scenario req/s srv_busy cli_busy srv_user srv_kern client
run() {
  local name=$1 conn=$2
  shift 2
  [[ -z "${ONLY:-}" || "$name" =~ $ONLY ]] || return 0
  local a b out rps
  a=$(cpu)
  out=$($C taskset -c 1-3 wrk -t3 -c"$conn" -d"${DUR}s" "$@" 2>&1)
  b=$(cpu)
  rps=$(awk '/Requests\/sec/ {print $2}' <<<"$out")
  awk -v n="$name" -v r="$rps" -v d="$DUR" -v a="$a" -v b="$b" 'BEGIN {
    split(a, x, " "); split(b, y, " ");
    su = y[1] - x[1]; sk = y[2] - x[2]; st = y[3] - x[3]; cb = y[4] - x[4]; ct = y[5] - x[5];
    req = r * d;
    printf "%-13s %9.0f %7.0f%% %7.0f%% %8.2f %8.2f %8.2f\n", n, r, 100 * (su + sk) / st,
      100 * cb / ct, 1e6 * su / 100 / req, 1e6 * sk / 100 / req, 1e6 * cb / 100 / req
  }'
  grep -E "Non-2xx|Socket errors" <<<"$out" | sed "s/^/    [$name] /" || true
}

run ka_plain 100 "$B/plaintext.txt"
run ka_index_br 100 -H "Accept-Encoding: br" "$B/"
run ka_js_br 100 -H "Accept-Encoding: br" "$B/assets/app.js"
run pipe16_plain 100 -s "$FX/pipeline.lua" "$B/plaintext.txt"
run close_plain 100 -H "Connection: close" "$B/plaintext.txt"
run blob_1mb 20 "$B/assets/blob.bin"
