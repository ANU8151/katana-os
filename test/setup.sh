#!/usr/bin/env bash
# Run once as root to prepare the environment before test-all.sh
set -e

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

echo "==> Creating system directories..."
mkdir -p /sys/fs/cgroup/katana
mkdir -p /run/katana
mkdir -p /tmp/katana-test/data
mkdir -p /tmp/katana-run

echo "==> Setting permissions (current user: $SUDO_USER)..."
USER_ID=$(id -u "$SUDO_USER")
GROUP_ID=$(id -g "$SUDO_USER")
chown "$USER_ID:$GROUP_ID" /sys/fs/cgroup/katana
chown "$USER_ID:$GROUP_ID" /run/katana
chown -R "$USER_ID:$GROUP_ID" /tmp/katana-test
chown "$USER_ID:$GROUP_ID" /tmp/katana-run

echo "==> Building binaries (as $SUDO_USER)..."
cd "$ROOT"
USER_HOME=$(getent passwd "$SUDO_USER" | cut -d: -f6)
CARGO="$USER_HOME/.cargo/bin/cargo"
sudo -u "$SUDO_USER" env PATH="$USER_HOME/.cargo/bin:$PATH" PROTOC=/usr/bin/protoc "$CARGO" build -p katana-api -p katana 2>&1

echo ""
echo "Done. Now run:  bash test/test-all.sh"
