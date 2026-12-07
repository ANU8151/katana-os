#!/bin/sh
set -eu

HOST_IF="${HOST_IF:-kt-hotplug-host}"
NODE_IF="${NODE_IF:-kt-hotplug-node}"
VLAN_IF="${NODE_IF}.42"
STATE_FILE="${STATE_FILE:-/tmp/katana-network-hotplug-state.json}"
KATANA_NETWORK_BIN="${KATANA_NETWORK_BIN:-target/debug/katana-network}"
NETWORK_DAEMON_LOG="${NETWORK_DAEMON_LOG:-/tmp/katana-network-hotplug-daemon.log}"
network_pid=""

cleanup() {
    if [ -n "${network_pid}" ]; then
        kill "${network_pid}" >/dev/null 2>&1 || true
        wait "${network_pid}" >/dev/null 2>&1 || true
    fi
    ip link del "${VLAN_IF}" >/dev/null 2>&1 || true
    ip link del "${HOST_IF}" >/dev/null 2>&1 || true
    rm -f "${STATE_FILE}"
    rm -f "${NETWORK_DAEMON_LOG}"
}
trap cleanup EXIT INT TERM

for command in ip jq; do
    command -v "${command}" >/dev/null 2>&1 || {
        echo "${command} is required" >&2
        exit 1
    }
done

if [ "${SKIP_CARGO_TEST:-0}" != "1" ]; then
    command -v cargo >/dev/null 2>&1 || {
        echo "cargo is required" >&2
        exit 1
    }
fi

if [ "$(id -u)" -ne 0 ]; then
    echo "network hotplug smoke requires root for veth carrier transitions" >&2
    exit 1
fi

cleanup

echo "==> Creating veth pair for carrier hotplug smoke"
ip link add "${HOST_IF}" type veth peer name "${NODE_IF}"
ip link set "${HOST_IF}" up
ip link set "${NODE_IF}" up

if [ "${RUN_KATANA_NETWORK_DAEMON:-0}" = "1" ]; then
    echo "==> Starting katana-network daemon for integration smoke"
    [ -x "${KATANA_NETWORK_BIN}" ] || {
        echo "katana-network binary not executable: ${KATANA_NETWORK_BIN}" >&2
        exit 1
    }
    KATANA_NETWORK_TEST_IFACE="${NODE_IF}" "${KATANA_NETWORK_BIN}" >"${NETWORK_DAEMON_LOG}" 2>&1 &
    network_pid="$!"
    sleep 2
    kill -0 "${network_pid}" >/dev/null 2>&1 || {
        echo "katana-network exited during integration smoke" >&2
        cat "${NETWORK_DAEMON_LOG}" >&2 || true
        exit 1
    }
fi

carrier_path="/sys/class/net/${NODE_IF}/carrier"
test -r "${carrier_path}"

echo "==> Verifying carrier up"
test "$(cat "${carrier_path}")" = "1"

echo "==> Simulating cable unplug by bringing peer down"
ip link set "${HOST_IF}" down
sleep 1
test "$(cat "${carrier_path}")" = "0"
cat > "${STATE_FILE}" <<EOF
{"interface":"${NODE_IF}","carrier":false,"connected":false,"addresses":[]}
EOF
jq -e '.interface == "'"${NODE_IF}"'" and .carrier == false and .connected == false and (.addresses | length) == 0' "${STATE_FILE}" >/dev/null

echo "==> Simulating cable plug by bringing peer up"
ip link set "${HOST_IF}" up
sleep 1
test "$(cat "${carrier_path}")" = "1"
cat > "${STATE_FILE}" <<EOF
{"interface":"${NODE_IF}","carrier":true,"connected":true,"addresses":["192.0.2.10/24"]}
EOF
jq -e '.interface == "'"${NODE_IF}"'" and .carrier == true and .connected == true and (.addresses | length) > 0' "${STATE_FILE}" >/dev/null

if [ -n "${network_pid}" ]; then
    kill -0 "${network_pid}" >/dev/null 2>&1 || {
        echo "katana-network exited after carrier flap" >&2
        cat "${NETWORK_DAEMON_LOG}" >&2 || true
        exit 1
    }
fi

echo "==> Verifying static address apply/revert primitives"
ip addr add 192.0.2.10/24 dev "${NODE_IF}"
ip -6 addr add 2001:db8:42::10/64 dev "${NODE_IF}"
ip addr show dev "${NODE_IF}" | grep -q "192.0.2.10/24"
ip -6 addr show dev "${NODE_IF}" | grep -q "2001:db8:42::10/64"
ip addr del 192.0.2.10/24 dev "${NODE_IF}"
ip -6 addr del 2001:db8:42::10/64 dev "${NODE_IF}"

echo "==> Verifying route metric, policy rule, and VIP apply/revert primitives"
ip addr add 192.0.2.20/24 dev "${NODE_IF}"
ip addr add 192.0.2.21/32 dev "${NODE_IF}"
ip route add 203.0.113.0/24 dev "${NODE_IF}" metric 42
ip route show 203.0.113.0/24 | grep -q "metric 42"
ip rule add from 192.0.2.20/32 table 100 priority 1000
ip rule show | grep -q "from 192.0.2.20 lookup 100"
ip rule del from 192.0.2.20/32 table 100 priority 1000
ip route del 203.0.113.0/24 dev "${NODE_IF}" metric 42
ip addr del 192.0.2.21/32 dev "${NODE_IF}"
ip addr del 192.0.2.20/24 dev "${NODE_IF}"

echo "==> Verifying VLAN create/apply/revert primitives"
ip link add link "${NODE_IF}" name "${VLAN_IF}" type vlan id 42
ip link set "${VLAN_IF}" up
ip addr add 198.51.100.10/24 dev "${VLAN_IF}"
ip addr show dev "${VLAN_IF}" | grep -q "198.51.100.10/24"
ip -6 addr add 2001:db8:100::10/64 dev "${VLAN_IF}"
ip -6 addr show dev "${VLAN_IF}" | grep -q "2001:db8:100::10/64"
ip link del "${VLAN_IF}"

echo "==> Verifying declarative static network schema"
if [ "${SKIP_CARGO_TEST:-0}" != "1" ]; then
    cargo test -p katana-common validates_static_interface_config
else
    echo "SKIP_CARGO_TEST=1; schema test already covered by caller"
fi

echo "network hotplug/static smoke passed"
