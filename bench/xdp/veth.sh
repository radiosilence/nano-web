#!/usr/bin/env bash
# The test bed for `serve-xdp`: two network namespaces joined by a veth pair,
# nwsrv (vsrv, 10.77.0.1) and nwcli (vcli, 10.77.0.2). It touches no other
# interface, so the host's network is unaffected. Needs root.
#
#   bench/xdp/veth.sh up
#   bench/xdp/veth.sh down
set -euo pipefail

down() {
  ip netns del nwsrv 2>/dev/null || true
  ip netns del nwcli 2>/dev/null || true
}

case "${1:-}" in
  up)
    down
    ip netns add nwsrv
    ip netns add nwcli
    ip link add vsrv netns nwsrv type veth peer name vcli netns nwcli
    ip -n nwsrv addr add 10.77.0.1/24 dev vsrv
    ip -n nwcli addr add 10.77.0.2/24 dev vcli
    for ns in nwsrv nwcli; do ip -n "$ns" link set lo up; done
    ip -n nwsrv link set vsrv up
    ip -n nwcli link set vcli up
    # The client verifies the server's checksums and computes its own in
    # full, as a client on another host would. With offload on, veth would
    # mark every packet as already checked, and a wrong checksum from the
    # AF_XDP server would go unnoticed.
    ip netns exec nwcli ethtool -K vcli rx off tx off >/dev/null
    # wrk connects from one address, so with a connection per request its
    # ports run out: each waits a minute in TIME_WAIT, and connect() then
    # costs more than serving the request does. Reuse a port after a second,
    # from a wider range.
    ip netns exec nwcli sysctl -qw net.ipv4.tcp_tw_reuse=1 net.ipv4.ip_local_port_range="1024 65000"
    ;;
  down) down ;;
  *)
    echo "usage: $0 up|down" >&2
    exit 2
    ;;
esac
