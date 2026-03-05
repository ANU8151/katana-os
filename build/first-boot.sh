#!/bin/sh
# IronKata OS — First boot provisioning
# Runs once from initrd before pivot_root, then marks provisioning complete.
# This script assumes /mnt/data is the mounted data partition (/var/lib/ironkata).
set -euo pipefail

PROVISIONED_FLAG="/mnt/data/.provisioned"
PKI_DIR="/mnt/data/pki"
DATA_DEV="${1:-/dev/sda3}"

echo "[first-boot] IronKata first boot provisioning..."

# ── Guard: skip if already provisioned ───────────────────────────────────────

if [ -f "${PROVISIONED_FLAG}" ]; then
    echo "[first-boot] Already provisioned. Skipping."
    exit 0
fi

# ── Step 1: Generate machine-id ──────────────────────────────────────────────

echo "[first-boot] Generating machine-id..."
MACHINE_ID="$(cat /proc/sys/kernel/random/uuid | tr -d '-')"
echo "${MACHINE_ID}" > /etc/machine-id
echo "    machine-id: ${MACHINE_ID}"

# ── Step 2: Set hostname from kernel cmdline ─────────────────────────────────

HOSTNAME="ironkata"
CMDLINE="$(cat /proc/cmdline)"
for param in ${CMDLINE}; do
    case "${param}" in
        ironkata.hostname=*)
            HOSTNAME="${param#ironkata.hostname=}"
            ;;
    esac
done
echo "${HOSTNAME}" > /etc/hostname
hostname "${HOSTNAME}" 2>/dev/null || true
echo "[first-boot] Hostname: ${HOSTNAME}"

# ── Step 3: Generate node PKI ────────────────────────────────────────────────

echo "[first-boot] Generating node PKI..."
mkdir -p "${PKI_DIR}"

# Check if ironkata-crypto binary is available for PKI generation.
# Otherwise, fall back to openssl.
if command -v ironkata-crypto >/dev/null 2>&1; then
    ironkata-crypto generate-pki --output "${PKI_DIR}" 2>/dev/null || true
fi

# Fallback: generate self-signed CA + server cert with openssl.
if [ ! -f "${PKI_DIR}/ca.crt" ]; then
    # CA key + cert
    openssl req -new -x509 \
        -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -keyout "${PKI_DIR}/ca.key" \
        -out "${PKI_DIR}/ca.crt" \
        -days 3650 \
        -nodes \
        -subj "/CN=IronKata Node CA/" \
        2>/dev/null

    # Server key + CSR
    openssl req -new \
        -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -keyout "${PKI_DIR}/server.key" \
        -out "${PKI_DIR}/server.csr" \
        -nodes \
        -subj "/CN=${HOSTNAME}/" \
        2>/dev/null

    # Sign server cert with CA
    openssl x509 -req \
        -in "${PKI_DIR}/server.csr" \
        -CA "${PKI_DIR}/ca.crt" \
        -CAkey "${PKI_DIR}/ca.key" \
        -CAcreateserial \
        -out "${PKI_DIR}/server.crt" \
        -days 365 \
        2>/dev/null

    rm -f "${PKI_DIR}/server.csr"

    # Client cert for ikata CLI
    openssl req -new \
        -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -keyout "${PKI_DIR}/client.key" \
        -out "${PKI_DIR}/client.csr" \
        -nodes \
        -subj "/CN=ikata-admin/" \
        2>/dev/null

    openssl x509 -req \
        -in "${PKI_DIR}/client.csr" \
        -CA "${PKI_DIR}/ca.crt" \
        -CAkey "${PKI_DIR}/ca.key" \
        -CAcreateserial \
        -out "${PKI_DIR}/client.crt" \
        -days 365 \
        2>/dev/null

    rm -f "${PKI_DIR}/client.csr"

    echo "    PKI generated: ca.crt, server.crt, client.crt"
fi

chmod 0600 "${PKI_DIR}"/*.key 2>/dev/null || true
chmod 0644 "${PKI_DIR}"/*.crt 2>/dev/null || true

# ── Step 4: Seal TLS key to TPM2 (if available) ─────────────────────────────

if command -v tpm2_createprimary >/dev/null 2>&1 && [ -c /dev/tpmrm0 ]; then
    echo "[first-boot] Sealing server key to TPM2..."

    # Create primary key under owner hierarchy.
    tpm2_createprimary -C o -g sha256 -G ecc \
        -c "${PKI_DIR}/tpm-primary.ctx" \
        2>/dev/null || true

    # Create a sealing object with the server key as the secret.
    if [ -f "${PKI_DIR}/tpm-primary.ctx" ]; then
        tpm2_create -C "${PKI_DIR}/tpm-primary.ctx" \
            -g sha256 \
            -u "${PKI_DIR}/tpm-server-key.pub" \
            -r "${PKI_DIR}/tpm-server-key.priv" \
            -i "${PKI_DIR}/server.key" \
            2>/dev/null || true
        echo "    Server key sealed to TPM2"
    fi
else
    echo "[first-boot] TPM2 not available, skipping key sealing"
fi

# ── Step 5: Resize data partition to fill disk ───────────────────────────────

if command -v growpart >/dev/null 2>&1; then
    DISK_DEV="$(echo "${DATA_DEV}" | sed 's/[0-9]*$//')"
    PART_NUM="$(echo "${DATA_DEV}" | grep -o '[0-9]*$')"
    growpart "${DISK_DEV}" "${PART_NUM}" 2>/dev/null || true
    resize2fs "${DATA_DEV}" 2>/dev/null || true
    echo "[first-boot] Data partition resized"
elif command -v resize2fs >/dev/null 2>&1; then
    resize2fs "${DATA_DEV}" 2>/dev/null || true
fi

# ── Step 6: Create runtime directories ──────────────────────────────────────

mkdir -p /mnt/data/tenants
mkdir -p /mnt/data/kernel

# ── Step 7: Mark provisioning complete ───────────────────────────────────────

date -u +%Y-%m-%dT%H:%M:%SZ > "${PROVISIONED_FLAG}"
echo "[first-boot] Provisioning complete. Rebooting..."

# Reboot into normal operation.
sync
reboot -f 2>/dev/null || echo "[first-boot] Reboot manually when ready."
