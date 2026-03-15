#!/usr/bin/env bash
# Run once as root to prepare the environment before test-all.sh
set -e

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

echo "==> Creating system directories..."
mkdir -p /sys/fs/cgroup/ironkata
mkdir -p /run/ironkata
mkdir -p /tmp/ironkata-test/data
mkdir -p /tmp/ironkata-run

echo "==> Setting permissions (current user: $SUDO_USER)..."
USER_ID=$(id -u "$SUDO_USER")
GROUP_ID=$(id -g "$SUDO_USER")
chown "$USER_ID:$GROUP_ID" /sys/fs/cgroup/ironkata
chown "$USER_ID:$GROUP_ID" /run/ironkata
chown -R "$USER_ID:$GROUP_ID" /tmp/ironkata-test
chown "$USER_ID:$GROUP_ID" /tmp/ironkata-run

echo "==> Building binaries (as $SUDO_USER)..."
cd "$ROOT"
USER_HOME=$(getent passwd "$SUDO_USER" | cut -d: -f6)
CARGO="$USER_HOME/.cargo/bin/cargo"
sudo -u "$SUDO_USER" env PATH="$USER_HOME/.cargo/bin:$PATH" PROTOC=/usr/bin/protoc "$CARGO" build -p ironkata-api -p ikata 2>&1

echo ""
echo "Done. Now run:  bash test/test-all.sh"
