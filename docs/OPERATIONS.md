# Operations guide

These commands apply to Katana `v1.0.0-rc.1`. Run them from the operator workstation. The examples use the `kataconfig` generated during [node installation](../README.md#quickstart). Set its path once for the commands in this guide.

```bash
KATANACONFIG=./katana-metal/kataconfig
```

## Inspect a node

```bash
katanactl --config "$KATANACONFIG" machine phase
katanactl --config "$KATANACONFIG" machine boot-status
katanactl --config "$KATANACONFIG" machine diagnostics
katanactl --config "$KATANACONFIG" machine services
katanactl --config "$KATANACONFIG" machine mounts
katanactl --config "$KATANACONFIG" machine logs --tail 100
```

| Command | What to check |
| --- | --- |
| `machine phase` | `Running` indicates that boot reached the installed runtime. `Maintenance` and `Installing` point to the bootstrap or installation path. |
| `machine boot-status` | Check the active, next and last boot slots, boot confirmation, attempt count, and availability of EFI and META. When available, the output includes the schematic ID, rootfs SHA-256 and verity root hash. After an upgrade, use the confirmation state and attempt count to track whether the pending slot passed its boot health gates. |
| `machine diagnostics` | Review `OK`, `WARN` and `FAIL` entries and their messages. The background checks cover server certificate age, disk usage, supervised services and, in normal runtime mode, gateway readiness. The cached checks run every 60 seconds and require two consecutive samples for a state change. The API runs fallback checks if the snapshot is empty. |
| `machine services` | Inspect service states, PIDs, health and restart counts. `machine service-list` is the canonical spelling. Check the service logs if a service repeatedly restarts or fails. |
| `machine mounts` | Inspect sources, mountpoints, filesystem types and mount options. On an installed node, look for the verified SquashFS root and check the writable STATE and operational data mounts when diagnosing storage or log failures. |
| `machine logs` | Read supervised service output. Without a service filter, the API merges entries across services. The CLI shows 100 recent lines by default. The server caps the initial tail at 10,000 lines. |

Use `--format json` with `machine boot-status` or `machine diagnostics` to save structured output. Filter logs by supervised service name and use `--follow` to continue streaming. Press Ctrl-C to stop.

```bash
katanactl --config "$KATANACONFIG" --format json machine boot-status
katanactl --config "$KATANACONFIG" machine logs --service katana-api --tail 200
katanactl --config "$KATANACONFIG" machine logs --service containerd --tail 100 --follow
```

## Workload output and logs

Katana Runtime starts draining stdout and stderr from the workload task's FIFOs before containerd starts the task. Both streams append to the same host-side file, `/var/log/katana/workloads/<id>.log`, where `<id>` is the workload UUID. Use the `ID` column in `workload list` to identify the file.

```bash
katanactl --config "$KATANACONFIG" workload list --tenant demo
```

The cap is **10 MiB per workload log**. When the next chunk would exceed it, the runtime truncates the file and then writes that chunk. There are no rotated copies. If the runtime cannot open or write the file, it warns in the service log and continues draining to a sink so a full pipe does not stall the workload.

On installed nodes with the operational data partition mounted, `/var/log/katana` is backed by that partition. `machine logs` reads supervised service files. The workload output files have no remote `katanactl` log command in this release. For application output that operators need remotely or need to retain past the cap, configure the application to send logs to an external collector. `workload exec` streams output from the command it launches inside a running workload.

## Troubleshooting

| Symptom | Checks |
| --- | --- |
| The ISO does not boot | Confirm UEFI mode, Secure Boot Off for the standard `katana-metal.iso`, and the USB or virtual media boot order. Use the node console for failures before the API starts. |
| Bootstrap or install cannot connect | Check the console for the node IP and the current phase. Maintenance CA discovery uses TCP 50000 and maintenance TLS uses TCP 50001. Keep the ISO accessible through installation for its signed offline payload. |
| Runtime connection or TLS fails after installation | Confirm the machine booted from the installed disk and the configured endpoint is reachable on TCP 50051. Use the generated `kataconfig` and the address used at generation time for server name verification. If overriding the node endpoint, keep the explicit `--config` so the CLI loads the mTLS credentials. |
| A slot is unconfirmed or the node rolled back | Compare active, next and last boot slots, then check attempt count, diagnostics and service states. Use the console for failures before gRPC is available. Keep the boot status, schematic and verification hashes with the incident report. |
| A workload stays pending or fails | `compose up` queues workloads. Check the workload list, `katana-api` logs and `containerd` logs for image pull, KVM, guest launch or storage errors. Verify node DNS and registry access, hardware virtualization or nested virtualization, and the workload's Kata memory budget. Fix the cause before deleting and recreating a failed workload. |
| A workload cannot open its data directory | Check the volume list for the workload's tenant. Verify the Stack uses an absolute guest mount path, the mount is writable where required and image startup has the expected permissions. A path under `/dev/` exposes a raw block device. Back up application data before changing volume parameters or running `compose down`. |
| A published port is unreachable | Confirm the workload is `Running`, the application listens on the guest port and its host binding is unique. Inspect gateway status and tenant rules. Rules with lower priority numbers run first, and published ingress rules can match the host or guest port. |
| The workload log is empty or stopped growing | Check the workload ID, application output settings, node mounts and disk pressure. Search `katana-api` logs for `discarding workload output`. Check the application's own retention or forwarding settings if the workload file reached the 10 MiB cap. |

The following example uses the tenant `nginx-prod` from the [Stack specification](STACK_SPEC.md#nginx). Substitute the affected workload name or ID and tenant for your deployment.

```bash
katanactl --config "$KATANACONFIG" machine platform
katanactl --config "$KATANACONFIG" network list
katanactl --config "$KATANACONFIG" storage volume list --tenant nginx-prod
katanactl --config "$KATANACONFIG" gateway status
katanactl --config "$KATANACONFIG" gateway rules list --tenant nginx-prod
katanactl --config "$KATANACONFIG" workload stats --tenant nginx-prod nginx --interval 2
```

For an escalation, collect the API-only support bundle. It includes machine diagnostics and service logs and redacts configuration secrets before writing the file.

```bash
katanactl --config "$KATANACONFIG" machine support-bundle --output katana-support-bundle.json
```
