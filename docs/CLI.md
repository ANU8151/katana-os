# katanactl command reference

Use this page to find a command by task. The reference covers **116 executable paths** and **28 command selectors including the root**. The tables come from the [Rust command definitions](https://github.com/ANU8151/katana-os/tree/main/crates/katanactl/src) and the debug binary built from this checkout. Each entry includes its own inputs, an example and a check you can perform without assuming a particular node response.

## Start a session

After [installation](QUICKSTART.md), use the client file generated for the installed node. Pick the block for your shell.

=== "Bash"

    ```bash
    export IKATA_CONFIG="$PWD/lab/kataconfig"
    katanactl machine version
    katanactl machine phase
    katanactl workload list --tenant demo
    ```

=== "PowerShell"

    ```powershell
    $Ctl = 'C:\Katana\katanactl.exe'
    $KatanaConfig = 'C:\Katana\lab\kataconfig'
    & $Ctl --config $KatanaConfig machine version
    & $Ctl --config $KatanaConfig machine phase
    & $Ctl --config $KatanaConfig workload list --tenant demo
    ```

Examples on the command pages use Bash, the active context and a lab tenant called `demo` unless specified. Replace documentation addresses, names, IDs, paths and release versions with your own. Guarded shell values such as `${VOL_ID:?set the volume ID}` stop Bash before it can send a command with a missing identifier. Select the tenant explicitly when names can repeat.

!!! warning "Read mutation examples individually"
    A command can erase storage, reset a node, rotate trust or break the connection. Use a disposable lab for destructive examples. Check the endpoint and make backups before executing them. Keep generated keys, bearer tokens and diagnostics out of history, logs and version control.

## Global options

Each [command entry](#find-a-command) lists its own flags. Combine those rows with this table for a complete invocation. Command groups require one child. The root requires one of the 23 entries listed below. Enter `katanactl --help` for the list or `katanactl -V` to identify the client build before choosing a command.

| Argument | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- |
| `<COMMAND>` | one command name | yes | — | Select a top-level operation or group. Use [the command table](#find-a-command) for the available names. |


```text
katanactl [OPTIONS] <COMMAND>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--format <FORMAT>` | — | enum | no | `table` | Listing format. Choices: `table`, `json`, `yaml`. Applies to handlers that honor it. |
| `--context <CONTEXT>` | — | string | no | `active context` | Override active context. |
| `--config <CONFIG>` | — | path | no | `config lookup` | Path to katanactl config file. |
| `--node <NODE>` | — | string | no | `primary endpoint` | Runtime override. Place it at the root or after an eligible group. Exceptions below. |
| `--internal` | — | bool | no | `false` | Use the internal Unix socket (no TLS, local only) [Unix only]. |
| `--nodes <NODES>` | — | string CSV | no | `no fan-out` | Comma-separated targets. Overrides a single target. Only `machine version` fans out through the general runtime client. |
| `--insecure` | — | bool | no | `false` | Explicit first-use CA trust for maintenance apply. Other HTTPS connections skip server verification. Use a pinned CA. |
| `--ca <CA>` | — | string | no | `context or TLS defaults` | Server CA PEM path. Context creation has a local option of the same spelling. |
| `--cert <CERT>` | — | string | no | `context or unset` | Client certificate PEM path. Supply the matching private key. |
| `--key <KEY>` | — | string | no | `context or unset` | Client private key PEM path. Pair with the certificate. |
| `--help` | `-h` | switch | no | off | Print help here and exit. Each ordinary command also accepts this switch. |
| `--version` | `-V` | switch | no | off | Print CLI package version, build commit and date. Root only. |

**Scope.** `-h` and `--help` work at every regular level. Use `-V` or `--version` at the root for the **client** build. The version options on configuration and factory commands select an **image** version. `[OPTIONS]` in a synopsis includes shared options even when only the local rows are shown. A switch takes no value. `unset` means the handler receives no explicit value. `—` means no default or short spelling. A required flag still needs its value. A repeatable option takes one value per occurrence unless the table also marks it CSV. Use `--flag=-value` for a leading dash in a value.

### Read the argument tables

- `bool` and switches are presence flags. For a default of `false`, omitting the switch keeps it off.
- `u32` and `u64` accept nonnegative integers up to 4,294,967,295 and 18,446,744,073,709,551,615 respectively. `i32` accepts a signed 32-bit integer. A service can enforce a smaller range.
- A positional list consumes consecutive arguments. In `workload exec`, place the literal `--` before the guest command, including when it has flags of its own. CSV means comma-separated values, e.g. `--nodes 192.0.2.50,192.0.2.51`.
- Put global flags before the command when a local flag has the same spelling. `ctx` uses its own saved-node options. When adding a context, its local `--node` and the inherited multi-target override share an internal argument ID. Supply any one-shot overrides in a separate invocation.
- The parser enforces cross-option conditions as well as individual types. For example, supplying both an explicit mode and a dry run to `machine config` is a usage error.

### Select an endpoint

- The local file lookup order is `--config`, `IKATA_CONFIG`, then `~/.katana/config.yaml`. Use `--context` for one invocation. Context commands edit the file directly. The generated `kataconfig` can be selected with `--config`.
- For runtime RPCs a nonempty `--nodes` list wins over `--node`. Explicit endpoints alone bypass local config loading. Include `--config` or `--context` to reuse credentials with an override. A bare runtime host uses HTTPS on port 50051. The active context contributes its first endpoint. The regular runtime client fans out only for `machine version`. Other ordinary RPCs use the first target.
- `--node` is injected into most command branches. In `machine bootstrap` it is the required discovery target. In `ctx add` it is repeatable saved metadata. Local credential options there shadow transport flags. Put the local values after `ctx add`.
- Both maintenance apply spellings use explicit targets on port 50001, with a separate CA discovery service on 50000. They loop through every requested target. Compare the fingerprint against the VM console. Maintenance client issuance uses a single explicit node or `localhost`. The installed API normally uses mTLS on 50051.
- Unix-only `--internal` selects `/run/katana/internal.sock` (override `KATANA_INTERNAL_SOCK`). This is a node-local service socket. Windows rejects this option. Pair `--cert` and `--key` for HTTPS. Treat `--insecure` as a trust decision.
- `--format` applies to handlers that implement structured output. Streams, prompts, acknowledgements, generated files and the TUI have their own renderers. A success response can mean the controller accepted a request. Inspect resource state to verify completion.

### Check the connection and output format

```bash
katanactl --config ./lab/kataconfig --context lab machine version
katanactl --config ./lab/kataconfig --node 192.0.2.50 machine phase
katanactl --config ./lab/kataconfig --nodes 192.0.2.50,192.0.2.51 machine version
katanactl --format json workload list --tenant demo
katanactl --format yaml secret list --tenant demo
```

Expect the configured node version, installation phase, one result per multi-node target and structured workload and secret metadata. Check that every override appears in the node certificate. For an internal Unix client on the node use `katanactl --internal machine version`. The internal path requires access to the node socket.

## Help, aliases and version

| Syntax | Argument or flag | Type | Required | Default | What to expect |
| --- | --- | --- | --- | --- | --- |
| `katanactl help [COMMAND]...` | `COMMAND` | command path | no | root | Follow nested command names to the desired screen. |
| `katanactl <GROUP> help [COMMAND]...` | `GROUP`, then child names | selector, command path | group yes, children optional | group help | Lists child commands or prints the requested usage. |
| `katanactl <PATH> --help` | `-h`, `--help` | bool | no | false | Show short or long help for any real path, including a group. |
| `katanactl --version` | `-V`, `--version` | bool | no | false | Print package version and build metadata, then exit. |

```bash
katanactl --version
katanactl help workload exec
katanactl machine help config
katanactl storage secret --help
```

The built-in `help` entry appears on every command selector. Use `katanactl help help` to see how a path is parsed. A bad name is a parser error before any API call. The visible aliases also accept the canonical command's arguments.

| Alias | Canonical entry |
| --- | --- |
| `katanactl machine services` | [`machine service-list`](cli/machine.md#katanactl-machine-service-list) |
| `katanactl dashboard` | [`tui`](cli/terminal.md#katanactl-tui) |


### Use aliases

```bash
katanactl machine services --help
katanactl dashboard --help
```

Both help screens use the corresponding canonical path. The terminal alias starts an interactive dashboard when invoked without help.

## Find a command

Each row opens a full reference. Group entries link to the next level of the tree. The following pages also include [Compose file examples](STACK_SPEC.md), [secrets](secrets.md) and [persistent storage](volumes.md) as companion guides.

| Command | Use it to |
| --- | --- |
| [`gen`](cli/configuration.md#katanactl-gen) | Talos-style local configuration generation |
| [`apply-config`](cli/configuration.md#katanactl-apply-config) | Apply MachineConfig to a maintenance-mode node |
| [`machine`](cli/machine.md#katanactl-machine) | Machine management (version, config, reboot, shutdown, logs, stats, events) |
| [`tenant`](cli/workloads.md#katanactl-tenant) | Tenant lifecycle management |
| [`workload`](cli/workloads.md#katanactl-workload) | Workload (microVM) management |
| [`network`](cli/network.md#katanactl-network) | Network interface and WireGuard management |
| [`storage`](cli/storage.md#katanactl-storage) | Storage volume, snapshot, and NAS management |
| [`gateway`](cli/network.md#katanactl-gateway) | Gateway / eBPF firewall management |
| [`resources`](cli/observability.md#katanactl-resources) | Resource usage and quota management |
| [`logs`](cli/observability.md#katanactl-logs) | Log streaming |
| [`attestation`](cli/trust.md#katanactl-attestation) | TPM2 attestation and policy management |
| [`secret`](cli/trust.md#katanactl-secret) | Secret management (TPM2-sealed, attestation-gated) |
| [`config`](cli/configuration.md#katanactl-config) | Generate MachineConfig YAML files (local, no node connection required) |
| [`ctx`](cli/configuration.md#katanactl-ctx) | Context management (local config, no gRPC) |
| [`factory`](cli/factory.md#katanactl-factory) | Image Factory discovery and artifact metadata |
| [`completion`](cli/terminal.md#katanactl-completion) | Generate shell completions |
| [`template`](cli/workloads.md#katanactl-template) | Generate declarative manifests |
| [`compose`](cli/workloads.md#katanactl-compose) | Reconcile declarative Katana stacks |
| [`get`](cli/resources.md#katanactl-get) | Get resources by type (Workload, Tenant, Volume) |
| [`watch`](cli/resources.md#katanactl-watch) | Watch resources of a kind for live changes (COSI-style streaming) |
| [`history`](cli/resources.md#katanactl-history) | Replay retained resource history from the node event journal |
| [`inspect`](cli/resources.md#katanactl-inspect) | Inspect internal system structure (controller dependency graph, etc.) |
| [`tui`](cli/terminal.md#katanactl-tui) | Open the interactive Katana terminal UI |

## By task

### [Machine](cli/machine.md)

[`machine version`](cli/machine.md#katanactl-machine-version) · [`machine config`](cli/machine.md#katanactl-machine-config) · [`machine reboot`](cli/machine.md#katanactl-machine-reboot) · [`machine shutdown`](cli/machine.md#katanactl-machine-shutdown) · [`machine logs`](cli/machine.md#katanactl-machine-logs) · [`machine stats`](cli/machine.md#katanactl-machine-stats) · [`machine phase`](cli/machine.md#katanactl-machine-phase) · [`machine maintenance`](cli/machine.md#katanactl-machine-maintenance) · [`machine upgrade`](cli/machine.md#katanactl-machine-upgrade) · [`machine events`](cli/machine.md#katanactl-machine-events) · [`machine rotate-ca`](cli/machine.md#katanactl-machine-rotate-ca) · [`machine bootstrap`](cli/machine.md#katanactl-machine-bootstrap) · [`machine apply-config`](cli/machine.md#katanactl-machine-apply-config) · [`machine issue-cert`](cli/machine.md#katanactl-machine-issue-cert) · [`machine platform`](cli/machine.md#katanactl-machine-platform) · [`machine reset`](cli/machine.md#katanactl-machine-reset) · [`machine dmesg`](cli/machine.md#katanactl-machine-dmesg) · [`machine mounts`](cli/machine.md#katanactl-machine-mounts) · [`machine df`](cli/machine.md#katanactl-machine-df) · [`machine net-stats`](cli/machine.md#katanactl-machine-net-stats) · [`machine service-list`](cli/machine.md#katanactl-machine-service-list) · [`machine service-start`](cli/machine.md#katanactl-machine-service-start) · [`machine service-stop`](cli/machine.md#katanactl-machine-service-stop) · [`machine service-restart`](cli/machine.md#katanactl-machine-service-restart) · [`machine security`](cli/machine.md#katanactl-machine-security) · [`machine quote`](cli/machine.md#katanactl-machine-quote) · [`machine diagnostics`](cli/machine.md#katanactl-machine-diagnostics) · [`machine boot-status`](cli/machine.md#katanactl-machine-boot-status) · [`machine sbom`](cli/machine.md#katanactl-machine-sbom) · [`machine members`](cli/machine.md#katanactl-machine-members) · [`machine audit-log`](cli/machine.md#katanactl-machine-audit-log) · [`machine support-bundle`](cli/machine.md#katanactl-machine-support-bundle) · [`machine recover`](cli/machine.md#katanactl-machine-recover) · [`machine gen-config`](cli/machine.md#katanactl-machine-gen-config)

### [Configuration and contexts](cli/configuration.md)

[`gen config`](cli/configuration.md#katanactl-gen-config) · [`apply-config`](cli/configuration.md#katanactl-apply-config) · [`config generate`](cli/configuration.md#katanactl-config-generate) · [`config migrate`](cli/configuration.md#katanactl-config-migrate) · [`config schema`](cli/configuration.md#katanactl-config-schema) · [`ctx add`](cli/configuration.md#katanactl-ctx-add) · [`ctx use`](cli/configuration.md#katanactl-ctx-use) · [`ctx list`](cli/configuration.md#katanactl-ctx-list) · [`ctx remove`](cli/configuration.md#katanactl-ctx-remove)

### [Compose, tenants and workloads](cli/workloads.md)

[`template stack`](cli/workloads.md#katanactl-template-stack) · [`compose up`](cli/workloads.md#katanactl-compose-up) · [`compose down`](cli/workloads.md#katanactl-compose-down) · [`tenant create`](cli/workloads.md#katanactl-tenant-create) · [`tenant list`](cli/workloads.md#katanactl-tenant-list) · [`tenant delete`](cli/workloads.md#katanactl-tenant-delete) · [`tenant status`](cli/workloads.md#katanactl-tenant-status) · [`tenant rotate-key`](cli/workloads.md#katanactl-tenant-rotate-key) · [`workload create`](cli/workloads.md#katanactl-workload-create) · [`workload list`](cli/workloads.md#katanactl-workload-list) · [`workload delete`](cli/workloads.md#katanactl-workload-delete) · [`workload stats`](cli/workloads.md#katanactl-workload-stats) · [`workload logs`](cli/workloads.md#katanactl-workload-logs) · [`workload exec`](cli/workloads.md#katanactl-workload-exec)

### [Storage and snapshots](cli/storage.md)

[`storage volume create`](cli/storage.md#katanactl-storage-volume-create) · [`storage volume list`](cli/storage.md#katanactl-storage-volume-list) · [`storage volume delete`](cli/storage.md#katanactl-storage-volume-delete) · [`storage volume attach`](cli/storage.md#katanactl-storage-volume-attach) · [`storage snapshot create`](cli/storage.md#katanactl-storage-snapshot-create) · [`storage snapshot list`](cli/storage.md#katanactl-storage-snapshot-list) · [`storage snapshot restore`](cli/storage.md#katanactl-storage-snapshot-restore) · [`storage nas attach`](cli/storage.md#katanactl-storage-nas-attach) · [`storage nas detach`](cli/storage.md#katanactl-storage-nas-detach) · [`storage nas list`](cli/storage.md#katanactl-storage-nas-list) · [`storage secret add`](cli/storage.md#katanactl-storage-secret-add) · [`storage secret list`](cli/storage.md#katanactl-storage-secret-list) · [`storage secret delete`](cli/storage.md#katanactl-storage-secret-delete)

### [Networking and gateway](cli/network.md)

[`network list`](cli/network.md#katanactl-network-list) · [`network flight-recorder`](cli/network.md#katanactl-network-flight-recorder) · [`network set-dns`](cli/network.md#katanactl-network-set-dns) · [`network wireguard status`](cli/network.md#katanactl-network-wireguard-status) · [`network wireguard add-peer`](cli/network.md#katanactl-network-wireguard-add-peer) · [`network wireguard remove-peer`](cli/network.md#katanactl-network-wireguard-remove-peer) · [`gateway rules list`](cli/network.md#katanactl-gateway-rules-list) · [`gateway rules add`](cli/network.md#katanactl-gateway-rules-add) · [`gateway rules remove`](cli/network.md#katanactl-gateway-rules-remove) · [`gateway bpf maps`](cli/network.md#katanactl-gateway-bpf-maps) · [`gateway status`](cli/network.md#katanactl-gateway-status)

### [Resources and logs](cli/observability.md)

[`resources node`](cli/observability.md#katanactl-resources-node) · [`resources tenant`](cli/observability.md#katanactl-resources-tenant) · [`resources workload`](cli/observability.md#katanactl-resources-workload) · [`resources quota set`](cli/observability.md#katanactl-resources-quota-set) · [`logs node`](cli/observability.md#katanactl-logs-node) · [`logs tenant`](cli/observability.md#katanactl-logs-tenant)

### [Attestation and secrets](cli/trust.md)

[`attestation policy set`](cli/trust.md#katanactl-attestation-policy-set) · [`attestation policy get`](cli/trust.md#katanactl-attestation-policy-get) · [`attestation policy list`](cli/trust.md#katanactl-attestation-policy-list) · [`attestation policy delete`](cli/trust.md#katanactl-attestation-policy-delete) · [`attestation status`](cli/trust.md#katanactl-attestation-status) · [`attestation revoke`](cli/trust.md#katanactl-attestation-revoke) · [`secret create`](cli/trust.md#katanactl-secret-create) · [`secret list`](cli/trust.md#katanactl-secret-list) · [`secret delete`](cli/trust.md#katanactl-secret-delete) · [`secret rotate`](cli/trust.md#katanactl-secret-rotate) · [`secret show`](cli/trust.md#katanactl-secret-show)

### [Image factory](cli/factory.md)

[`factory catalog`](cli/factory.md#katanactl-factory-catalog) · [`factory versions`](cli/factory.md#katanactl-factory-versions) · [`factory boot-assets`](cli/factory.md#katanactl-factory-boot-assets) · [`factory artifact`](cli/factory.md#katanactl-factory-artifact) · [`factory create-schematic`](cli/factory.md#katanactl-factory-create-schematic) · [`factory submit-job`](cli/factory.md#katanactl-factory-submit-job) · [`factory job`](cli/factory.md#katanactl-factory-job) · [`factory wait-job`](cli/factory.md#katanactl-factory-wait-job) · [`factory download`](cli/factory.md#katanactl-factory-download) · [`factory schematic-template`](cli/factory.md#katanactl-factory-schematic-template)

### [Resource graph and events](cli/resources.md)

[`get`](cli/resources.md#katanactl-get) · [`watch`](cli/resources.md#katanactl-watch) · [`history`](cli/resources.md#katanactl-history) · [`inspect dependencies`](cli/resources.md#katanactl-inspect-dependencies)

### [Completion and terminal UI](cli/terminal.md)

[`completion bash`](cli/terminal.md#katanactl-completion-bash) · [`completion zsh`](cli/terminal.md#katanactl-completion-zsh) · [`completion fish`](cli/terminal.md#katanactl-completion-fish) · [`tui`](cli/terminal.md#katanactl-tui)

## Diagnose a failed command

| Symptom | What to check |
| --- | --- |
| Unexpected argument | Compare the exact path with `--help`. A command-specific short spelling belongs after its owning command. |
| Empty response from a list | Confirm the selected endpoint and tenant, then repeat with JSON for a structured view when supported. |
| Unknown certificate authority or name mismatch | Compare the context CA, host, certificate SANs and node time. Check the [maintenance trust sequence](SECURITY.md#maintenance-trust) on a new install. |
| Permission denied | Inspect the selected operator identity and role. A tenant flag scopes a request where supported. It grants no privileges. |
| Workload accepted but unavailable | Inspect state, guest logs, node services, KVM and image registry access. Use the [troubleshooting guide](TROUBLESHOOTING.md). |
| API disconnects on an OS change | Watch the console during the reboot, reconnect to the installed API, then check phase and boot status. |

### Read a workload incident

```bash
katanactl workload list --tenant demo
katanactl get Workload pg-secret-test
katanactl secret list --tenant demo
```

| Result | Interpretation |
| --- | --- |
| Workload `STATE` is `Running`, readiness fails | The guest launched. Inspect application logs, probe the service and check the mounted files. |
| Secret references a workload during startup | The desired binding exists. Check the image pull and guest launch before testing access. |
| `get` returns multiple resources | Match the tenant and use the ID. The general resource endpoint can resolve a name across tenants. |

## Check your installed build

The code paths start in [main.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/main.rs) and [commands/mod.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/mod.rs). The release you installed can predate this checkout. Compare `katanactl --version` and the leaf command's `--help` before automating. In particular, `machine` owns node operations, `gateway` owns packet rules, and `machine upgrade` handles OS upgrades.
