# Security

## Threat model

| Boundary | Controls |
| --- | --- |
| Disk or image tampering | The loader mounts a dm-verity-verified SquashFS root. Signed installer manifests bind boot assets and payload hashes to the configured release before install or upgrade. |
| Offline access to storage | LUKS2 protects encrypted STATE and workload volumes. Key protection depends on the node's configured TPM, disk and recovery policy. |
| Untrusted workloads | Kata uses a separate guest kernel per micro-VM. Tenant namespaces and VXLAN separate networks, and the eBPF L4 gateway applies configured tenant ingress and egress policy, including published ports. |
| Unauthorized administration | Operators use authenticated, role-authorized gRPC over mTLS. Production rootfs audits enforce the API-only host surface. |

The trusted components include the host kernel, hypervisor, firmware, release signing keys, and authorized operators. A guest vTPM relies on the security of the hypervisor and its backing key storage. The workload and tenant boundaries assume those components remain trusted.

## Boot and storage integrity

On bare metal, Katana can use a hardware TPM 2.0. On supported virtualized nodes, it uses the TPM 2.0 device exposed by the hypervisor. TPM-backed policies can seal secrets to selected PCRs and keep unsealing tied to measured boot state. Workload volumes use dm-crypt/LUKS2 with Katana's volume key derivation. See [volume fields and key derivation](STACK_SPEC.md#volumes).

- **Installer parity:** install and upgrade payloads are rejected unless the
  signed installer manifest matches the MachineConfig factory/install contract:
  schematic ID, version, architecture, platform, and installer image reference.
- **Factory lock:** `machine.factory.lock` pins boot-assets, installer manifest,
  extension catalog, and per-artifact digests. Installer verification rejects a
  payload when the signed manifest digest diverges from the lock.

To require cosign verification on a node, set `machine.install.image_cosign_public_key` in MachineConfig to a PEM public key. The Katana installer manifest signature remains required.

### STATE provisioning and recovery

Before installing or booting persistent production STATE, enroll a dedicated
persistent TPM2 handle on the target with a random 32-byte STATE key. Use a
policy-only SHA-256 keyed-hash object bound to PCR 7 with fixedTPM and
fixedParent set and userWithAuth clear. Retain the operator recovery material
offline. The installer and the installed image need the same enrollment.

Supply three public inputs to both rootfs builds through
`KATANA_TPM_SEAL_HANDLE` (hexadecimal persistent handle),
`KATANA_TPM_SEAL_POLICY_FILE` (binary 32-byte policy digest), and
`KATANA_TPM_AK_REGISTRY` (the public JSON from `hack/provision-tpm-ak.sh`).
The builder embeds them under `/usr/share/katana/fde/` for pre-mount access.
Keep the STATE handle separate from workload and NAS objects.

On first boot only a completely zero-filled STATE device is eligible for
automatic LUKS2 initialization. Explicit fresh installs use the same policy
before repartitioning. Existing plaintext ext4 needs an offline backup and
migration before upgrading. Missing enrollment, failed unseal, and damaged
headers stop activation. Recovery of an existing LUKS2 volume requires
`katana.state.recovery=1` and a valid lifecycle policy. Prefer the legacy EFI
recovery variable. Kernel command-line keys are visible in boot diagnostics.
Plaintext STATE requires a development ISO plus both `katana.dev=1` and
`katana.state.encrypt=0`. The live installer and slot updater carry those
two flags only between development images marked for plaintext STATE. They
reject a production/development mode change, missing or mismatched public
enrollment, and absent target unlock commands before writing the destination.
A policy change or a plaintext-to-LUKS migration needs a separate recovery
plan. For isolated tests, see the [enrolled QEMU example](OPERATIONS.md#production-testing-qemu-uefi-talos-style-mtls).

## Runtime access and PKI

The installed API requires mTLS and checks client identity using DNS or URI
subject alternative names. `katanactl gen config` generates the runtime CA and
operator identity and embeds them in the installation files. The node uses the
configured CA to issue its server certificate. The CLI reads the CA and client
identity from `kataconfig`. Protect both generated files as credentials.
For local development, `katana.dev=1` on the kernel command line or
`KATANA_DEV=1` enables plaintext gRPC. Production API startup requires valid
TLS material.

CA rotation adds the new CA, reissues the leaf certificate, swaps the primary
CA and removes the old one. Katana persists rotation state in
`/var/lib/katana/pki/ca-rotation.json` for crash recovery. An administrator starts
rotation with `katanactl machine rotate-ca --ca-cert new-ca.pem --ca-key new-ca-key.pem`.

- **No-shell production rootfs:** build scripts reject `/bin/sh`, `/bin/ash`,
  and `/bin/bash` in production images. `machine.factory.variant=debug` is a
  distinct contract and must not be signed or published as production.

## Maintenance trust

The temporary CA used during installation is separate from the runtime PKI.
The standard `apply-config --insecure` flow trusts the discovered CA for the
maintenance request. For out-of-band verification, fetch the temporary CA and
compare its SHA-256 fingerprint with the node console before sending the
configuration. The following example uses the file created in
[Quick Start](QUICKSTART.md#install-and-connect).

```bash
NODE=192.0.2.10
katanactl machine bootstrap --node "$NODE"
# Verify the printed fingerprint on the node console before proceeding.
katanactl --ca node-ca.crt apply-config --node "$NODE" \
  --file katana-demo/machineconfig.yaml
```

`machine bootstrap` writes `node-ca.crt` and leaves `kataconfig` alone. If CA
discovery and maintenance TLS use separately forwarded host ports, use the
discovery `host:port` for bootstrap and the TLS `host:port` for apply. The CLI
verifies the temporary TLS server name as `localhost`.

For maintenance certificate issuance, use the verified temporary CA and the
token shown on the node console. Set `BOOTSTRAP_TOKEN` in your shell before
running the command.

```bash
katanactl --ca node-ca.crt machine issue-cert --node "$NODE" \
  --client-id ops-laptop --role os:operator --bootstrap-token "$BOOTSTRAP_TOKEN"
```

To import an existing runtime identity into a context, use `ctx add` with
`--crt`, `--key` and `--ca`. To override identity for one runtime invocation,
pair the global `--cert` and `--key` flags and use `--ca` for the runtime CA.

## Factory TLS

For a direct TLS listener, set `KATANA_FACTORY_TLS_CERT` and
`KATANA_FACTORY_TLS_KEY` to the factory server's PEM files. Behind a
TLS-terminating ingress, leave the direct listener settings unset, set
`KATANA_FACTORY_TRUST_FORWARDED_PROTO=1` and have the ingress set
`X-Forwarded-Proto: https`. Keep the backend reachable only through trusted
infrastructure. See [installer OCI and factory flow](FACTORY.md#installer-oci-and-factory-flow).

## Measured boot and attestation

Machine-level measured boot uses `machine quote`: the node signs a caller nonce
over selected SHA-256 PCRs with its configured AK context
(`KATANA_TPM_AK_CONTEXT`, default `/var/lib/katana/tpm/ak.ctx`). The JSON bundle
contains quote, signature, PCR digest, PCR values, and verifier metadata. Pass
`--ak-public` to have `katanactl` run `tpm2_checkquote` locally. Workload-level
attestation remains under the `attestation` command group and issues short-lived
tokens after policy verification.

Bind verification to the expected factory lock and boot measurements as well as the quote signature and enrolled AK. The machine quote workflow can replay supported SHA-256 event logs and check the PCR policy. See the [attestation commands](cli/trust.md#katanactl-attestation).

```bash
# In a TPM2 test environment with a shell, provision a machine AK.
sudo hack/provision-tpm-ak.sh

# On the workstation, use public AK and enrollment files from the node.
KATANACTL=build/dist/katanactl \
KATANACTL_NODE_ARGS="--config katana-demo/kataconfig" \
AK_PUBLIC=./ak.pub \
AK_REGISTRY=./ak-registry.json \
hack/smoke-tpm-quote.sh
```
