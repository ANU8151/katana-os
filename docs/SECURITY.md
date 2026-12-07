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

## Runtime access and PKI

**Security model:** mTLS is mandatory — `build_tls_config()` hard-fails if certs are absent. Client identity is verified via DNS/URI SAN entries (not Subject CN). Installation and upgrades verify signed OCI payloads before disk writes; disk boot mounts a dm-verity-verified rootfs. Dev mode (`katana.dev=1` on kernel cmdline or `KATANA_DEV=1` env) is the only API bypass and emits a `WARN` per request. PKI bootstrap failure halts boot.

**CA rotation:** 4-phase zero-downtime rotation (AddNewCA → ReissueLeaf → SwapPrimary → RemoveOld). State persisted to `/var/lib/katana/pki/ca-rotation.json` for crash recovery.

- **No-shell production rootfs:** build scripts reject `/bin/sh`, `/bin/ash`,
  and `/bin/bash` in production images. `machine.factory.variant=debug` is a
  distinct contract and must not be signed or published as production.

## Measured boot and attestation

Machine-level measured boot uses `machine quote`: the node signs a caller nonce
over selected SHA-256 PCRs with its configured AK context
(`KATANA_TPM_AK_CONTEXT`, default `/var/lib/katana/tpm/ak.ctx`). The JSON bundle
contains quote, signature, PCR digest, PCR values, and verifier metadata. Pass
`--ak-public` to have `katanactl` run `tpm2_checkquote` locally. Workload-level
attestation remains under the `attestation` command group and issues short-lived
tokens after policy verification.

Bind verification to the expected factory lock and boot measurements as well as the quote signature and enrolled AK. The machine quote workflow can replay supported SHA-256 event logs and check the PCR policy. See the [attestation commands](CLI.md#attestation--tpm2-attestation).

```bash
# On a TPM2 node, provision a machine AK for measured-boot quotes.
sudo hack/provision-tpm-ak.sh

# From an operator machine, request a signed TPM quote and verify with the AK public key
# plus the AK enrollment registry digest.
KATANACTL=build/dist/katanactl \
KATANACTL_NODE_ARGS="--context katana-prod" \
AK_PUBLIC=/var/lib/katana/tpm/ak.pub \
AK_REGISTRY=/var/lib/katana/tpm/ak-registry.json \
hack/smoke-tpm-quote.sh
```
