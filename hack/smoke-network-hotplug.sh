#!/bin/sh
set -eu

HOST_IF="${HOST_IF:-kt-hotplug-host}"
NODE_IF="${NODE_IF:-kt-hotplug-node}"

cleanup() {
    ip link del "${HOST_IF}" >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

for command in ip; do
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

carrier_path="/sys/class/net/${NODE_IF}/carrier"
test -r "${carrier_path}"

echo "==> Verifying carrier up"
test "$(cat "${carrier_path}")" = "1"

echo "==> Simulating cable unplug by bringing peer down"
ip link set "${HOST_IF}" down
sleep 1
test "$(cat "${carrier_path}")" = "0"

echo "==> Simulating cable plug by bringing peer up"
ip link set "${HOST_IF}" up
sleep 1
test "$(cat "${carrier_path}")" = "1"

echo "==> Verifying declarative static network schema"
if [ "${SKIP_CARGO_TEST:-0}" != "1" ]; then
    cargo test -p katana-common validates_static_interface_config
else
    echo "SKIP_CARGO_TEST=1; schema test already covered by caller"
fi

echo "network hotplug/static smoke passed"
