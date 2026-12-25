# Machine

Use the [installation guide](../QUICKSTART.md) for the CA discovery → installation → runtime sequence. MachineConfig files contain sensitive key material. Check disk identity and boot media on the console before applying one.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [machine.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/machine.rs), [simple.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/simple.rs).

## `katanactl machine`

Machine management (version, config, reboot, shutdown, logs, stats, events).

```text
katanactl machine [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`machine version`](machine.md#katanactl-machine-version) | Show node version information |
| [`machine config`](machine.md#katanactl-machine-config) | Apply machine configuration |
| [`machine reboot`](machine.md#katanactl-machine-reboot) | Reboot the node |
| [`machine shutdown`](machine.md#katanactl-machine-shutdown) | Shut down the node |
| [`machine logs`](machine.md#katanactl-machine-logs) | Stream node logs |
| [`machine stats`](machine.md#katanactl-machine-stats) | Stream live machine stats |
| [`machine phase`](machine.md#katanactl-machine-phase) | Show current boot phase |
| [`machine maintenance`](machine.md#katanactl-machine-maintenance) | Enter / exit / show maintenance mode |
| [`machine upgrade`](machine.md#katanactl-machine-upgrade) | Upgrade to a new OS image |
| [`machine events`](machine.md#katanactl-machine-events) | Stream typed machine events (boot phases, service state, tasks) |
| [`machine rotate-ca`](machine.md#katanactl-machine-rotate-ca) | Rotate the API CA certificate (zero-downtime dual-trust-store protocol) |
| [`machine bootstrap`](machine.md#katanactl-machine-bootstrap) | Bootstrap trust with a new node: fetch and verify its temporary CA |
| [`machine apply-config`](machine.md#katanactl-machine-apply-config) | Apply MachineConfig through the maintenance TLS endpoint |
| [`machine issue-cert`](machine.md#katanactl-machine-issue-cert) | Issue a client certificate through internal access or pinned maintenance TLS |
| [`machine platform`](machine.md#katanactl-machine-platform) | Show detected platform, IMDS metadata, and node labels |
| [`machine reset`](machine.md#katanactl-machine-reset) | Factory reset — wipe node state and reboot fresh |
| [`machine dmesg`](machine.md#katanactl-machine-dmesg) | Show kernel ring buffer (dmesg) |
| [`machine mounts`](machine.md#katanactl-machine-mounts) | Show mounted filesystems |
| [`machine df`](machine.md#katanactl-machine-df) | Show disk usage for key paths |
| [`machine net-stats`](machine.md#katanactl-machine-net-stats) | Show per-interface network statistics |
| [`machine service-list`](machine.md#katanactl-machine-service-list) | List managed services and their current state |
| [`machine service-start`](machine.md#katanactl-machine-service-start) | Start a stopped/failed service for this boot only |
| [`machine service-stop`](machine.md#katanactl-machine-service-stop) | Stop a running service for this boot only (sends SIGTERM) |
| [`machine service-restart`](machine.md#katanactl-machine-service-restart) | Restart a running service for this boot only |
| [`machine security`](machine.md#katanactl-machine-security) | Show node security state (SecureBoot, TPM, FIPS, PCR values) |
| [`machine quote`](machine.md#katanactl-machine-quote) | Request a machine-level TPM2 quote for remote measured-boot verification |
| [`machine diagnostics`](machine.md#katanactl-machine-diagnostics) | Run health diagnostics checks |
| [`machine boot-status`](machine.md#katanactl-machine-boot-status) | Show A/B boot slot status and confirmation state |
| [`machine sbom`](machine.md#katanactl-machine-sbom) | Show SBOM (Software Bill of Materials) |
| [`machine members`](machine.md#katanactl-machine-members) | List cluster members discovered via the rendezvous service |
| [`machine audit-log`](machine.md#katanactl-machine-audit-log) | Stream or tail the audit log |
| [`machine support-bundle`](machine.md#katanactl-machine-support-bundle) | Collect an API-only JSON support bundle |
| [`machine recover`](machine.md#katanactl-machine-recover) | Produce a recovery report, or apply one API-only recovery mutation |
| [`machine gen-config`](machine.md#katanactl-machine-gen-config) | Generate node config locally (like talosctl gen config) |

```bash
katanactl machine --help
katanactl machine help version
```

**Check:** The help screen lists the children and their usage. Start with [version](#katanactl-machine-version) and [phase](#katanactl-machine-phase). Use the console to follow actions that interrupt the API. The install, runtime and recovery handlers require different credentials.

## `katanactl machine version`

Show node version information.

```text
katanactl machine version [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine version --nodes 192.0.2.50,192.0.2.51
```

**Check:** Compare version, Git SHA, build date, kernel and architecture across endpoints. A failed endpoint gets its own result during fan-out. Check the selected context if only one node appears.

## `katanactl machine config`

Apply machine configuration.

```text
katanactl machine config [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | Path to config YAML file. |
| `--dry-run` | — | bool | no | `false` | Validate only. Cannot be supplied together with an explicit mode. |
| `--mode <MODE>` | — | enum | no | `no-reboot` | One of `reboot`, `no-reboot`, `staged`. Incompatible with an explicit dry run. |
| `--warnings-as-errors` | — | bool | no | `false` | Reject an otherwise valid configuration if validation produces warnings. |

```bash
katanactl machine config --file lab/machineconfig.yaml --dry-run --warnings-as-errors
```

**Check:** Review the response message, generation, changes and warnings. `--dry-run` conflicts with explicit `--mode`. An API rejection can print on stderr; check the acceptance message. Requires an admin identity. The insecure single-node default-mode shortcut uses maintenance apply when dry-run and warning escalation are both off.

## `katanactl machine reboot`

Reboot the node.

```text
katanactl machine reboot [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--force` | — | bool | no | `false` | Bypass the interactive confirmation. |

!!! warning "Changes state"
    After confirming, expect `Reboot initiated.` and a temporary API disconnect. Operator access is required. Wait for the node to return and check the boot slot before changing another node.

```bash
katanactl machine reboot
```

## `katanactl machine shutdown`

Shut down the node.

```text
katanactl machine shutdown [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--force` | — | bool | no | `false` | Bypass the interactive confirmation. |

!!! warning "Changes state"
    Confirm the prompt and expect `Shutdown initiated.`. Operator access is required. Wait for the hypervisor to report Off before starting the VM again.

```bash
katanactl machine shutdown
```

## `katanactl machine logs`

Stream node logs.

```text
katanactl machine logs [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--service <SERVICE>` | — | string | no | unset | Restrict output to this service. |
| `--follow` | — | bool | no | `false` | Continue reading new events until interrupted. |
| `--tail <TAIL>` | — | i32 | no | `100` | How many recent records to request. |

```bash
katanactl machine logs --service katana-api --tail 80
```

**Check:** Read timestamp, level, service and message. Omit `--service` for the whole node. Use `--follow` to stream until Ctrl+C. If the service is silent, check its exact name and state first.

## `katanactl machine stats`

Stream live machine stats.

```text
katanactl machine stats [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--interval <INTERVAL>` | — | u32 | no | `2` | Seconds between samples. |

```bash
katanactl machine stats --interval 5
```

**Check:** Watch CPU, used/total RAM, process count and uptime on the live status line. The CLI converts seconds to milliseconds. Use Ctrl+C to leave the stream.

## `katanactl machine phase`

Show current boot phase.

```text
katanactl machine phase [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine phase
```

**Check:** Look for `Boot phase: Running` after installation. A maintenance or installation phase calls for checking the console and boot disk before deploying workloads.

## `katanactl machine maintenance`

Enter / exit / show maintenance mode.

```text
katanactl machine maintenance [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--enter` | — | bool | no | `false` | Enter maintenance mode. Conflicts with exit. |
| `--exit` | — | bool | no | `false` | Leave maintenance mode. Conflicts with enter. |
| `--reason <REASON>` | — | string | no | `requested via CLI` | Reason sent to the node. |

```bash
katanactl machine maintenance
```

**Check:** With neither switch, expect the current maintenance state and optional reason. `--enter` and `--exit` conflict. Entering or leaving maintenance requires operator access. Check status again after the change.

## `katanactl machine upgrade`

Upgrade to a new OS image.

```text
katanactl machine upgrade [OPTIONS] <IMAGE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<IMAGE>` | — | string · positional | yes | — | Signed installer OCI reference (registry/repository:tag or registry/repository@sha256:digest) |
| `--preserve` | — | bool | no | `false` | Preserve existing state across upgrade. |
| `--stage` | — | bool | no | `false` | Stage upgrade: write record to STATE and execute on next boot. |

!!! warning "Changes state"
    Read the progress percentage, phase and message. Use a signed installer reference from the factory and admin credentials. Staging defers activation. Check boot status after the upgrade reboot before declaring success.

```bash
katanactl machine upgrade "${SIGNED_INSTALLER:?set the verified installer OCI reference}" \
  --stage
```

## `katanactl machine events`

Stream typed machine events (boot phases, service state, tasks).

```text
katanactl machine events [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--follow` | `-f` | bool | no | `false` | Keep streaming after history replay (follow mode) |

```bash
katanactl machine events --follow
```

**Check:** Look for the time, event type and detail. Expect phase, task or service transitions. Without `--follow` the historical replay ends. Use Ctrl+C to stop following.

## `katanactl machine rotate-ca`

Rotate the API CA certificate (zero-downtime dual-trust-store protocol).

```text
katanactl machine rotate-ca [OPTIONS] --ca-cert <CA_CERT> --ca-key <CA_KEY>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--ca-cert <CA_CERT>` | — | string | yes | — | Path to the new CA certificate PEM file. |
| `--ca-key <CA_KEY>` | — | string | yes | — | Path to the new CA private key PEM file. |

!!! warning "Changes state"
    Admin operation. The CLI reads both PEM files locally and submits them to the machine API. Follow the rotation messages and test a fresh authenticated connection. Keep a recovery path for clients that still trust the old CA.

```bash
katanactl machine rotate-ca --ca-cert ./pki/next-ca.crt --ca-key ./pki/next-ca.key
```

## `katanactl machine bootstrap`

Bootstrap trust with a new node: fetch and verify its temporary CA.

```text
katanactl machine bootstrap [OPTIONS] --node <NODE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--node <NODE>` | — | string | yes | — | Node IP or hostname (connects to the CA discovery endpoint on port 50000) |
| `--out <OUT>` | — | string | no | `./node-ca.crt` | Where to save the CA cert PEM (default: ./node-ca.crt) |

```bash
katanactl machine bootstrap --node 192.0.2.50 --out ./node-ca.crt
```

**Check:** Compare the SHA-256 fingerprint and console fingerprint before trusting the saved PEM. Supply a host or IP. Discovery uses port 50000 by default. This local flag is the discovery target.

## `katanactl machine apply-config`

Apply MachineConfig through the maintenance TLS endpoint.

```text
katanactl machine apply-config [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | MachineConfig YAML. |
| `--token <TOKEN>` | — | string | no | unset | Bootstrap token for a v1alpha1 provisioning document. |
| `--dry-run` | — | bool | no | `false` | Validate token provisioning without queuing installation. Requires the token option. |

!!! warning "Changes state"
    This spelling shares the top-level maintenance handler. `--dry-run` requires `--token`. An accepted install queues work and can reboot the node. Wait for the console to finish writing the disk before detaching media.

```bash
katanactl machine apply-config --ca node-ca.crt --file lab/machineconfig.yaml --node 192.0.2.50
```

## `katanactl machine issue-cert`

Issue a client certificate through internal access or pinned maintenance TLS.

```text
katanactl machine issue-cert [OPTIONS] --client-id <CLIENT_ID>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--client-id <CLIENT_ID>` | — | string | yes | — | Certificate subject identifier (e.g., "alice", "ops-laptop") |
| `--role <ROLE>` | — | string | no | `os:operator` | Certificate role. The server accepts os:admin, os:operator and os:reader. |
| `--days <DAYS>` | — | u32 | no | `365` | Requested validity in days. The runtime maps zero to 365. |
| `--bootstrap-token <BOOTSTRAP_TOKEN>` | — | string | no | unset | Bootstrap token printed on the node serial console during maintenance boot. |
| `--out-dir <OUT_DIR>` | — | string | no | `~/.katana/<client-id>/` | Directory to write client.crt, client.key, ca.crt (default: ~/.katana/<client-id>/) |

```bash
katanactl machine issue-cert --node 192.0.2.50 --ca node-ca.crt --client-id ops-laptop \
  --out-dir ./ops-laptop
```

**Check:** Expect `client.crt`, `client.key` and `ca.crt`. Maintenance issuance requires the pinned CA and a bootstrap token via `--bootstrap-token` or `KATANA_BOOTSTRAP_TOKEN`. Unix internal issuance uses the local API. Protect the output directory like a password.

## `katanactl machine platform`

Show detected platform, IMDS metadata, and node labels.

```text
katanactl machine platform [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine platform
```

**Check:** Inspect detected platform, instance and network metadata. DMI classification alone cannot prove the availability of nested KVM.

## `katanactl machine reset`

Factory reset — wipe node state and reboot fresh.

```text
katanactl machine reset [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--wipe-data` | — | bool | no | `false` | Wipe all data volumes in addition to state (irreversible!) |
| `--reason <REASON>` | — | string | no | `""` | Reason for reset (logged and audited) |

!!! warning "Changes state"
    Destructive admin operation. Read the returned message and watch the console. State reset can invalidate access to state-bound keys. `--wipe-data` additionally requests a data wipe with only a short abort window.

```bash
katanactl machine reset --reason "retire disposable lab node"
```

## `katanactl machine dmesg`

Show kernel ring buffer (dmesg).

```text
katanactl machine dmesg [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tail <TAIL>` | — | i32 | no | `100` | How many recent records to request. |
| `--follow` | `-f` | bool | no | `false` | Follow new kernel messages. |

```bash
katanactl machine dmesg --tail 300
```

**Check:** Look for kernel timestamps and device initialization errors. `--follow` streams new entries. Access to the kernel ring buffer depends on node support.

## `katanactl machine mounts`

Show mounted filesystems.

```text
katanactl machine mounts [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine mounts
```

**Check:** Find the device, destination, filesystem and mount options for STATE and runtime data. A writable root or missing state mount merits a boot diagnostics check.

## `katanactl machine df`

Show disk usage for key paths.

```text
katanactl machine df [OPTIONS] [PATHS]...
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `[PATHS]...` | — | string list · positional | no | `/, /var/lib/katana, /run, /tmp` | Paths to check (default: /, /var/lib/katana, /run, /tmp) |

```bash
katanactl machine df / /run /var/lib/katana
```

**Check:** Verify total, used and available space per path. Paths refer to the node. A full tmpfs and a full persistent partition require different cleanup.

## `katanactl machine net-stats`

Show per-interface network statistics.

```text
katanactl machine net-stats [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine net-stats
```

**Check:** Compare RX/TX bytes, packets and errors by interface. Counters accumulate over time. Take a second reading while reproducing the issue.

## `katanactl machine service-list`

List managed services and their current state.

**Alias:** `katanactl machine services` accepts the same arguments.

```text
katanactl machine service-list [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine service-list
```

**Check:** Look at service name, state, PID, restart count and health. Record the exact service name before invoking a service action. A service can be started while its health probe still fails.

## `katanactl machine service-start`

Start a stopped/failed service for this boot only.

```text
katanactl machine service-start [OPTIONS] <SERVICE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SERVICE>` | — | string · positional | yes | — | Exact supervised service name. |

```bash
katanactl machine service-start katana-gateway
```

**Check:** Use operator credentials. Read the service response and confirm the state in the service list. This affects the current boot only.

## `katanactl machine service-stop`

Stop a running service for this boot only (sends SIGTERM).

```text
katanactl machine service-stop [OPTIONS] <SERVICE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SERVICE>` | — | string · positional | yes | — | Exact supervised service name. |

!!! warning "Changes state"
    Operator access required. Check for the stopped state. Stopping a networking component can interrupt traffic. Keep console access available and avoid stopping the API serving your session.

```bash
katanactl machine service-stop katana-gateway
```

## `katanactl machine service-restart`

Restart a running service for this boot only.

```text
katanactl machine service-restart [OPTIONS] <SERVICE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SERVICE>` | — | string · positional | yes | — | Exact supervised service name. |

```bash
katanactl machine service-restart katana-gateway
```

**Check:** Verify the response, then verify health and PID in the service list. This operation affects the current boot. Repeated failures call for inspecting service logs.

## `katanactl machine security`

Show node security state (SecureBoot, TPM, FIPS, PCR values).

```text
katanactl machine security [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine security
```

**Check:** Verify TPM detection, Secure Boot and reported security properties. TPM presence alone cannot establish a fresh attestation. Use a quote for evidence.

## `katanactl machine quote`

Request a machine-level TPM2 quote for remote measured-boot verification.

```text
katanactl machine quote [OPTIONS] --nonce-hex <NONCE_HEX>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--nonce-hex <NONCE_HEX>` | — | string | yes | — | Hex nonce/challenge. Generate fresh random bytes for every verification. |
| `--pcrs <PCRS>` | — | u32 CSV or repeat | no | `0,2,4,7,9,10` | Indices in the SHA-256 bank. Server sorts and deduplicates them. |
| `--output <OUTPUT>` | `-o` | string | no | `./katana-tpm-quote.json` | Write the quote evidence JSON here. |
| `--ak-public <AK_PUBLIC>` | — | string | no | unset | Optional local AK public key path for immediate tpm2_checkquote verification. |
| `--ak-registry <AK_REGISTRY>` | — | string | no | unset | Optional AK enrollment registry JSON produced by provision-tpm-ak.sh. |
| `--policy <POLICY>` | — | string | no | unset | Optional measured-boot policy JSON with expected PCR SHA-256 values. |
| `--policy-output <POLICY_OUTPUT>` | — | string | no | unset | Write a measured-boot PCR policy baseline derived from this quote. |
| `--policy-machine-config <POLICY_MACHINE_CONFIG>` | — | string | no | unset | MachineConfig used to enrich --policy-output with factory lock metadata. |
| `--eventlog <EVENTLOG>` | — | string | no | unset | Optional TPM eventlog path to bind into generated policy metadata. |

```bash
katanactl machine quote --nonce-hex "$(openssl rand -hex 32)" --output ./quote.json
```

**Check:** Verify the nonce, SHA-256 PCRs and verification results in the saved bundle. The CLI writes the bundle before optional checks finish. Use a fresh challenge, an enrolled AK and an independently approved policy. Local signature checking needs `tpm2_checkquote`.

## `katanactl machine diagnostics`

Run health diagnostics checks.

```text
katanactl machine diagnostics [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine diagnostics
```

**Check:** Read the check, status and message columns. Follow any failed check with service logs and the matching node inventory command.

## `katanactl machine boot-status`

Show A/B boot slot status and confirmation state.

```text
katanactl machine boot-status [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine boot-status
```

**Check:** Verify the active slot, next slot when set, boot attempts and confirmation. Wait for health confirmation before another upgrade. A staged slot alone does not prove a successful boot.

## `katanactl machine sbom`

Show SBOM (Software Bill of Materials).

```text
katanactl machine sbom [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine sbom
```

**Check:** Inspect component names, versions, licenses and suppliers. An empty result means the node found no SBOM entries. Check the artifact set for the installed image.

## `katanactl machine members`

List cluster members discovered via the rendezvous service.

```text
katanactl machine members [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl machine members
```

**Check:** Expect node IDs plus gRPC and VXLAN endpoints. An empty result can mean machine discovery is unconfigured.

## `katanactl machine audit-log`

Stream or tail the audit log.

```text
katanactl machine audit-log [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--lines <LINES>` | — | u32 | no | `50` | Number of most-recent lines to show (0 = all) |

```bash
katanactl machine audit-log --lines 25
```

**Check:** Admin access is required. Inspect the returned records for action, actor and time. Zero requests the full log, which can be large.

## `katanactl machine support-bundle`

Collect an API-only JSON support bundle.

```text
katanactl machine support-bundle [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--output <OUTPUT>` | `-o` | string | no | `./katana-support-bundle.json` | Output file path (default: ./katana-support-bundle.json) |

```bash
katanactl machine support-bundle --output ./lab-support.json
```

**Check:** Confirm the saved JSON path. Inspect the redacted bundle before sharing it. Restrict access to local diagnostics, even when redaction succeeds.

## `katanactl machine recover`

Produce a recovery report, or apply one API-only recovery mutation.

```text
katanactl machine recover [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--output <OUTPUT>` | `-o` | string | no | `./katana-recovery-report.json` | Output file path (default: ./katana-recovery-report.json) |
| `--force-slot <FORCE_SLOT>` | — | enum | no | unset | Select `a` or `b` for the next boot. |
| `--clear-staged-upgrade` | — | bool | no | `false` | Clear a staged upgrade request from STATE. |
| `--reset-state` | — | bool | no | `false` | Request a STATE reset marker for the next reboot. |
| `--reboot` | — | bool | no | `false` | Reboot after applying the recovery mutation. |
| `--reason <REASON>` | — | string | no | `requested via katanactl recover` | Human-readable recovery reason written to node logs/markers. |

```bash
katanactl machine recover --output ./before-repair.json
```

**Check:** With no mutation, inspect the recovery JSON. Admin recovery accepts at most one of `--force-slot`, `--clear-staged-upgrade` and `--reset-state`. The mutation branch returns an API message instead of writing a report. `--reboot` applies to that branch. Resetting STATE can make protected data inaccessible.

## `katanactl machine gen-config`

Generate node config locally (like talosctl gen config).

```text
katanactl machine gen-config [OPTIONS] <CLUSTER_NAME> <ENDPOINT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<CLUSTER_NAME>` | — | string · positional | yes | — | Cluster name (used in config and kataconfig context) |
| `<ENDPOINT>` | — | string · positional | yes | — | Node endpoint (e.g. https://192.168.1.10:50051) |
| `--out <OUT_DIR>` | `-o` | string | no | `cluster name` | Output directory for generated files (default: ./<cluster-name>) |
| `--install-disk <INSTALL_DISK>` | — | string | no | unset | Install disk device (e.g. /dev/sda). Use `katanactl get disks --insecure` to discover. If omitted, no install is triggered — node just reboots to pick up the operator CA. |
| `--installer-image <INSTALLER_IMAGE>` | — | string | no | unset | Signed installer OCI image for immediate OCI-backed install. |
| `--installer-public-key <INSTALLER_PUBLIC_KEY>` | — | string | no | unset | Trusted Ed25519 installer public key as 32-byte hex; required when --installer-image is set. |
| `--schematic-id <SCHEMATIC_ID>` | — | string | no | unset | Factory schematic ID shared by live boot, installer, and upgrades. |
| `--factory-version <FACTORY_VERSION>` | — | string | no | `v0.1.0` | Factory version used to resolve ISO/PXE/UKI/raw/installer artifacts. |
| `--factory-url <FACTORY_URL>` | — | string | no | unset | Factory base URL for artifact discovery. |
| `--factory-variant <FACTORY_VARIANT>` | — | enum | no | `production` | Factory image variant: production \| debug. Choices: `production`, `debug`. |
| `--extension <EXTENSIONS>` | — | string (repeat) | no | empty list | Desired system extension name, optionally name=image@digest. |
| `--hostname <HOSTNAME>` | — | string | no | `cluster name` | Override hostname in generated config. |

```bash
katanactl machine gen-config lab https://192.0.2.50:50051 --out ./lab-alt --hostname node-01
```

**Check:** Look for `machineconfig.yaml` and `kataconfig`. The hostname defaults to the cluster name. `--installer-image` requires `--install-disk` and a trusted `--installer-public-key`. Generating files is local. Applying a disk-targeted file authorizes installation.
