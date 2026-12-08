# katanactl command reference

Use `--config <kataconfig>` to load your saved endpoint and mTLS credentials.
`--node <endpoint>` overrides the runtime endpoint, while `--nodes n1,n2`
selects multiple targets for commands that support fan-out. Structured output
uses `--format table|json|yaml` where supported. Use a subcommand's `--help`
for its full option list.

## Primary installation commands

| Command | Description |
|---|---|
| `gen config <cluster> <endpoint> --install-disk <disk>` | Generate MachineConfig and `kataconfig` locally. The node can use the signed installer on the ISO or [pull from a factory registry](QUICKSTART.md#install-from-a-factory-registry). |
| `apply-config --insecure --node <IP> --file <machineconfig>` | Apply MachineConfig over maintenance TLS with first-use CA trust. With an install disk configured, the node installs and reboots. |
| `machine apply-config --insecure --node <IP> --token <token> --file <provisioning.yaml> [--dry-run]` | Token-based maintenance RPC for a `v1alpha1` provisioning document. `--dry-run` validates without queuing installation. |

Both `apply-config` forms accept `--nodes` and `-f` for `--file`. See
[maintenance trust](SECURITY.md#maintenance-trust) for certificate verification.

## `machine` — Node management

| Command | Description |
|---|---|
| `machine version` | Show node Katana version and build hash |
| `machine phase` | Show current boot phase |
| `get machinestatus` | Show the current boot phase in the selected output format |
| `machine platform` | Show the detected platform and hardware details |
| `machine stats` | Live CPU/RAM/disk utilisation |
| `machine logs [--service <name>] [--tail N] [--follow]` | Stream supervised node service logs |
| `machine dmesg [--tail N] [--follow]` | Stream kernel ring buffer |
| `machine mounts` | List active mounts |
| `machine df [<path>...]` | Show disk usage for the supplied paths or the node defaults |
| `machine net-stats` | Network interface statistics |
| `machine service-list` (alias `machine services`) | List supervised services and their state |
| `machine service-start <svc>` | Start a supervised service for this boot only |
| `machine service-stop <svc>` | Stop a supervised service for this boot only |
| `machine service-restart <svc>` | Restart a supervised service for this boot only |
| `machine security` | Show security status (TPM, SecureBoot, mTLS) |
| `machine quote --nonce-hex HEX [--pcrs 0,2,4,7,9,10] [--output katana-tpm-quote.json] [--ak-public ak.pub] [--ak-registry ak-registry.json] [--eventlog binary_bios_measurements]` | Request a machine TPM2 quote, verify it locally with `tpm2_checkquote`, bind it to an enrolled AK registry, and replay supported SHA256 TPM eventlogs into PCR policy metadata |
| `machine diagnostics` | Run system diagnostics |
| `machine boot-status` | Show A/B slot boot status |
| `machine sbom` | Show software bill of materials and installed system extensions |
| `machine members` | Show cluster members |
| `machine audit-log [--lines N]` | Show recent audit log entries |
| `machine events [--follow]` | Replay system events |
| `machine reboot [--force]` | Reboot the node. Use `--force` to skip the prompt. |
| `machine shutdown` | Shutdown the node |
| `machine upgrade <installer-oci-ref> [--stage]` | Verify and apply a signed installer OCI payload to the inactive A/B slot. See [OTA upgrades](OPERATIONS.md#ab-ota-upgrades). |
| `machine reset [--wipe-data]` | Factory reset |
| `machine maintenance [--enter\|--exit]` | Enter/exit maintenance mode |
| `machine gen-config <cluster> <endpoint> [--install-disk D] [--installer-image REF --installer-public-key HEX --schematic-id ID --factory-version V --factory-url URL --factory-variant production\|debug --extension EXT] [--out DIR]` | Generate MachineConfig v1 and `kataconfig` locally. Set `--factory-version v1.0.0` when pinning a v1.0.0 installer. |
| `machine config --file <f>` | Apply MachineConfig via authenticated mTLS API |
| `machine support-bundle [-o file]` | Write a redacted API-only support bundle |
| `machine recover [-o file]` | Write a redacted disaster recovery report from META/resources |

See [Security](SECURITY.md#runtime-access-and-pki) for CA rotation and
[maintenance trust](SECURITY.md#maintenance-trust) for certificate issuance.

## `tenant` — Tenant lifecycle

| Command | Description |
|---|---|
| `tenant create --file <f>` | Create a tenant from YAML spec |
| `tenant list` | List all tenants |
| `tenant status <name>` | Show tenant status and resource usage |
| `tenant delete <name> [--force]` | Delete a tenant |
| `tenant rotate-key <name>` | Rotate the tenant's network encryption key |

## `workload` — MicroVM lifecycle

| Command | Description |
|---|---|
| `workload create --tenant <t> --file <f>` | Create a Kata/Dragonball microVM workload |
| `workload list [--tenant <t>]` | List workloads and their IDs |
| `workload delete [--tenant <t>] <name-or-id>` | Delete a workload |
| `workload stats [--tenant <t>] <name-or-id> [--format table\|json\|yaml]` | Stream workload CPU, memory, disk, and network counters |
| `workload logs --tenant <t> <name-or-id> [--tail N] [--follow] [--timestamps]` | Show captured stdout and stderr, including after a workload fails. Defaults to the last 100 lines. `-f` is short for `--follow`. |
| `workload exec [--tenant <t>] <name-or-id> -- <cmd…>` | Execute a command in a workload |

`workload list` shows the VM ID in the `ID` column and as `id` in JSON and YAML.
For running workloads, `AGE` is elapsed time since the current task started.
`VSOCK CID` shows the Kata guest CID when it is available.
Use that ID with `exec`, `stats`, or `delete` to target a specific workload.
UUIDs go directly to the API. For other inputs, the CLI checks for an exact ID
match before looking up the workload name. `--tenant` scopes the lookup. If a
name matches multiple workloads, specify a tenant or use the VM ID.

With an active `kataconfig`, list workloads in `demo` and run `id` inside `app`.

```bash
katanactl workload list --tenant demo
katanactl --format json workload list --tenant demo
katanactl workload exec app --tenant demo -- id
```

## `network` — Network management

| Command | Description |
|---|---|
| `network list` | List network interfaces with CIDR addresses |
| `network set-dns <server>...` | Set DNS resolvers |
| `network flight-recorder` | Snapshot the network flight recorder |
| `network wireguard status` | Show WireGuard interface status |
| `network wireguard add-peer <pubkey> <allowed-ips>` | Add a WireGuard peer |
| `network wireguard remove-peer <pubkey>` | Remove a WireGuard peer |

## `storage` — Volume, snapshot, and NAS

| Command | Description |
|---|---|
| `storage volume create --name N --tenant T --type block --size G [--encrypted]` | Create a LUKS2 block volume |
| `storage volume list [--tenant T]` | List volumes |
| `storage volume delete --tenant T <volume-id>` | Delete a volume |
| `storage volume attach --tenant T --workload W <volume-id> [--mount-path P]` | Attach a volume to a workload |
| `storage snapshot create --tenant T <volume-id> [--name N]` | Create a snapshot |
| `storage snapshot list [--tenant T]` | List snapshots |
| `storage snapshot restore --tenant T <snapshot-id> [--name N]` | Restore a snapshot as a new volume |
| `storage nas attach --tenant T --file <f>` | Attach NAS (NFS/SMB/iSCSI) |
| `storage nas detach --tenant T <nas-id>` | Detach NAS |
| `storage nas list [--tenant T]` | List NAS attachments |
| `storage secret add --tenant T --secret N --username U` | Add NAS credentials |
| `storage secret list --tenant T` | List NAS credential entries |
| `storage secret delete --tenant T <secret>` | Delete a NAS credential |

## `gateway` — eBPF firewall

| Command | Description |
|---|---|
| `gateway status` | Show gateway health and BPF map pin status |
| `gateway rules list [--tenant T]` | List firewall rules |
| `gateway rules add --file <f>` | Add a firewall rule from YAML |
| `gateway rules remove <rule-id>` | Remove a firewall rule |
| `gateway bpf maps --inspect <map>` | Inspect a pinned BPF map |

## `resources` — Resource usage and quotas

| Command | Description |
|---|---|
| `resources node` | Node CPU/RAM/disk utilisation |
| `resources tenant <name>` | Tenant resource consumption |
| `resources workload --tenant T <name>` | Workload resource consumption |
| `resources quota set <tenant> --cpu N --memory G` | Set tenant vCPU and memory GiB quotas |

## `logs` — Log streaming

| Command | Description |
|---|---|
| `logs node [--tail N] [--severity LEVEL] [--follow]` | Stream supervised node logs |

## `attestation` — TPM2 attestation

See [measured boot and attestation](SECURITY.md#measured-boot-and-attestation) for quote verification and AK enrollment.

| Command | Description |
|---|---|
| `attestation status --tenant T --workload W` | Show attestation status |
| `attestation revoke --token TOKEN` | Revoke an attestation token |
| `attestation policy set --tenant T --workload W [--pcr INDEX=HEX]` | Set an attestation policy |
| `attestation policy get --tenant T --workload W` | Get an attestation policy |
| `attestation policy list --tenant T` | List attestation policies |
| `attestation policy delete --tenant T --workload W` | Delete an attestation policy |

## `secret` — TPM2-sealed secrets

| Command | Description |
|---|---|
| `secret create --tenant T --name N` | Prompt for a secret value and create a TPM2-sealed secret |
| `secret list --tenant T` | List secrets |
| `secret delete --tenant T --name N` | Delete a secret |
| `secret rotate --tenant T --name N` | Rotate a secret value |
| `secret show --tenant T --name N --token TOKEN` | Show a secret using a valid attestation token |

## `config` — Local config generation

| Command | Description |
|---|---|
| `config generate <cluster> <endpoint> [--output-dir DIR]` | Generate MachineConfig and `kataconfig` locally. The output directory defaults to the current directory. |
| `config migrate --file <config.yaml> [--output <path>] [--report]` | Normalize older MachineConfig to the current schema. Without `--output`, write the result to stdout. |

## `factory` — Image Factory discovery

Factory commands are local REST calls and do not require a node gRPC
connection. Pass `--factory <url>` or use the default `http://localhost:8080`.
Bearer auth is accepted through `--token` or `KATANA_FACTORY_AUTH_TOKEN`.

| Command | Description |
|---|---|
| `factory catalog` | Show supported formats, platforms, architectures, and boot models |
| `factory versions` | List factory versions |
| `factory boot-assets <schematic-id> <version>` | Show the Talos-style boot-assets manifest for one schematic/version |
| `factory artifact <schematic-id> <version> <format>` | Show artifact metadata, cache verification state, and sibling artifact matrix |
| `factory create-schematic --file <schematic.json>` | Register a schematic and print its content-addressed contract |
| `factory submit-job <schematic-id> <version> <format>` | Submit an asynchronous factory build job |
| `factory job <job-id>` | Show an asynchronous factory build job |
| `factory wait-job <job-id> [--timeout-secs N] [--interval-secs N]` | Poll an asynchronous factory build job until it reaches a terminal state |
| `factory download <schematic-id> <version> <format> [--output PATH]` | Download a generated artifact to disk |
| `factory schematic-template --version v1.0.0 [--platform P] [--extension E] [--kernel-arg A]` | Generate a schematic document locally for the specified release. |

## `ctx` — Context management (local)

| Command | Description |
|---|---|
| `ctx add <name> <endpoint>... [--node IP]...` | Add a named context. The first endpoint is primary. `--node` here saves a default target in the context. Use `--config C` to select the file and see [maintenance trust](SECURITY.md#maintenance-trust) to import an existing runtime identity. |
| `ctx use <name>` | Switch active context |
| `ctx list` | List all contexts |
| `ctx remove <name>` | Remove a context |

## `compose` — Declarative stack reconciliation

| Command | Description |
|---|---|
| `compose up --file <stack.yaml>` | Reconcile a Stack (`[+]` created, `[=]` unchanged) |
| `compose down --file <stack.yaml>` | Force-delete the Stack's tenant, declared volumes and associated workloads and gateway rules |

Workloads get an IPv4 address on their tenant's bridge. To expose services on
the node's IPv4 addresses, set `ports` on a Stack workload or in the
`workload create` manifest. For example, `ports: ["8080:80", "5353:53/udp"]`
publishes TCP port 80 and UDP port 53. Host bindings are unique per protocol
and are removed with the workload.

## `template` — Manifest generation

| Command | Description |
|---|---|
| `template stack [-o <file>]` | *local* — Generate a Stack manifest template |

## `get` / `watch` — ResourceStore and machine resource graph

| Command | Description |
|---|---|
| `get <Kind>` | Get resources from the controller ResourceStore or PID1 machine graph (`MachineResource`, `Service`, `NetworkAddress`, `StateDisk`, …) |
| `watch <Kind>` | Watch live resource changes via streaming RPC |
| `history <Kind> [name] [--since-sequence N] [--limit N]` | Replay retained resource events from the node journal and print the next resume sequence |

## `inspect` — Internal structure

| Command | Description |
|---|---|
| `inspect dependencies` | Show the service/controller dependency graph |

## `completion` — Shell completions

```bash
katanactl completion bash   # or zsh or fish
```

## `tui` / `dashboard` — Interactive terminal UI

```bash
katanactl dashboard
```

Use `1`–`5` or `Tab` to switch views, `j`/`k` to move, `r` to refresh,
and `q` or `Esc` to quit.
