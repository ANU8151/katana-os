# Configuration and contexts

These commands run on the operator workstation. The maintenance apply command opens its own connection. Supply a distinct output directory for each cluster. A saved context holds client identity and endpoint information.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [config.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/config.rs), [ctx.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/ctx.rs), [simple.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/simple.rs).

## `katanactl gen`

Talos-style local configuration generation.

```text
katanactl gen [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`gen config`](configuration.md#katanactl-gen-config) | Generate MachineConfig v1 and kataconfig |

```bash
katanactl gen --help
katanactl gen help config
```

**Check:** The help screen lists the children and their usage. Use this short form for installation from [the physical image](../QUICKSTART.md). Check the persistent API port in the generated endpoint before submitting the local files.

## `katanactl gen config`

Generate MachineConfig v1 and kataconfig.

```text
katanactl gen config [OPTIONS] <CLUSTER_NAME> <ENDPOINT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<CLUSTER_NAME>` | — | string · positional | yes | — | Cluster name. |
| `<ENDPOINT>` | — | string · positional | yes | — | Persistent node API endpoint, for example https://192.168.1.10:50051. |
| `--output <OUTPUT_DIR>` | `-o` | string | no | `cluster name` | Output directory. |
| `--install-disk <INSTALL_DISK>` | — | string | no | unset | Destructive installation target. |
| `--factory <FACTORY>` | — | string | no | unset | Katana Factory URL. |
| `--schematic-id <SCHEMATIC_ID>` | — | string | no | unset | Content-addressed factory schematic ID. |
| `--version <VERSION>` | — | string | no | `v0.1.0` | Concrete factory version. |
| `--variant <VARIANT>` | — | enum | no | `production` | Factory image variant. Choices: `production`, `debug`. |
| `--extension <EXTENSIONS>` | — | string (repeat) | no | empty list | Desired system extension. |
| `--hostname <HOSTNAME>` | — | string | no | `cluster name` | Override node hostname. |

```bash
katanactl gen config lab https://192.0.2.50:50051 --output ./lab --hostname katana-lab
```

**Check:** Look for `lab/machineconfig.yaml` and `lab/kataconfig`. The directory and hostname fall back to the cluster name. Use a new directory and protect the embedded CA key. `--schematic-id` requires `--factory`. Factory contract discovery runs only when the factory, schematic ID and installation disk are all supplied. Use `kataconfig` with the runtime CLI. The separate `config generate` generator writes `katanaconfig`.

For disk installation, first identify the whole target disk on the console. Use the signed offline media and a fresh directory. The generated files stay local until you apply the MachineConfig.

```bash
katanactl gen config lab https://192.0.2.50:50051 --install-disk /dev/sda --output ./lab
```

Check the full [install and trust sequence](../QUICKSTART.md#install-and-connect) before submitting this document.

## `katanactl apply-config`

Apply MachineConfig to a maintenance-mode node.

```text
katanactl apply-config [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | MachineConfig YAML. |
| `--token <TOKEN>` | — | string | no | unset | Bootstrap token for a v1alpha1 provisioning document. |
| `--dry-run` | — | bool | no | `false` | Validate token provisioning without queuing installation. Requires the token option. |

!!! warning "Changes state"
    Expect an apply acknowledgement. Follow installation on the console to completion. Both apply paths require an explicit node or node list. `--dry-run` requires `--token` and targets token provisioning. The plain MachineConfig path can erase the selected disk. Verify the discovery fingerprint before using its CA.

```bash
katanactl apply-config --node 192.0.2.50 --ca node-ca.crt --file lab/machineconfig.yaml
```

## `katanactl config`

Generate MachineConfig YAML files (local, no node connection required).

```text
katanactl config [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`config generate`](configuration.md#katanactl-config-generate) | Generate machineconfig.yaml and katanaconfig with a full PKI (Ed25519 CA + admin cert) |
| [`config migrate`](configuration.md#katanactl-config-migrate) | Normalize an older MachineConfig document to the current schema |
| [`config schema`](configuration.md#katanactl-config-schema) | Print the current MachineConfig schema contract summary |

```bash
katanactl config --help
katanactl config help generate
```

**Check:** The help screen lists the children and their usage. Use the schema summary to check supported inputs. Migrate a copy of an existing file for review or generate a new identity in a clean directory. Keep signing keys private.

## `katanactl config generate`

Generate machineconfig.yaml and katanaconfig with a full PKI (Ed25519 CA + admin cert).

```text
katanactl config generate [OPTIONS] <CLUSTER_NAME> <ENDPOINT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<CLUSTER_NAME>` | — | string · positional | yes | — | Cluster name (e.g. "production", "test-cluster"). Used as the context name in katanaconfig and machine.cluster.name. |
| `<ENDPOINT>` | — | string · positional | yes | — | Node endpoint — IP address or full URL (e.g. "192.168.100.5" or "https://192.168.100.5:50051") |
| `--install-disk <INSTALL_DISK>` | — | string | no | unset | Target block device for bare-metal installation (e.g. /dev/sda, /dev/nvme0n1). Use `katanactl get disks --node <IP> --insecure` to discover available disks. Omit to produce a config-only apply (node reboots to pick up config, no wipe) |
| `--installer-image <INSTALLER_IMAGE>` | — | string | no | unset | Signed installer OCI image for immediate OCI-backed install. |
| `--installer-public-key <INSTALLER_PUBLIC_KEY>` | — | string | no | unset | Trusted Ed25519 installer public key as 32-byte hex; required when --installer-image is set. |
| `--schematic-id <SCHEMATIC_ID>` | — | string | no | unset | Factory schematic ID shared by live boot, installer, and upgrades. |
| `--factory-version <FACTORY_VERSION>` | — | string | no | `v0.1.0` | Factory version used to resolve ISO/PXE/UKI/raw/installer artifacts. |
| `--factory-url <FACTORY_URL>` | — | string | no | unset | Factory base URL for artifact discovery. |
| `--factory-variant <FACTORY_VARIANT>` | — | enum | no | `production` | Factory image variant: production \| debug. Choices: `production`, `debug`. |
| `--extension <EXTENSIONS>` | — | string (repeat) | no | empty list | Desired system extension name, optionally name=image@digest. |
| `--output-dir <OUTPUT_DIR>` | — | string | no | `.` | Directory to write generated files into (default: current directory) |

```bash
katanactl config generate lab https://192.0.2.50:50051 --output-dir ./generated
```

**Check:** Expect `generated/machineconfig.yaml` and `generated/katanaconfig`. Use an empty directory. An explicit installer image requires its verifying key and a disk. Installation is queued only when you submit the configuration.

## `katanactl config migrate`

Normalize an older MachineConfig document to the current schema.

```text
katanactl config migrate [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | Input MachineConfig YAML path. |
| `--output <OUTPUT>` | `-o` | string | no | `stdout` | Output path. Omit to write migrated YAML to stdout. |
| `--warnings-as-errors` | — | bool | no | `false` | Fail if validation emits warnings after migration. |
| `--validation-mode <VALIDATION_MODE>` | — | enum | no | `relaxed` | Validation mode: relaxed accepts normalized legacy input, strict requires current schema with no warnings. Choices: `relaxed`, `strict`. |
| `--report` | — | bool | no | `false` | Print the migration report as JSON to stderr. |

```bash
katanactl config migrate --file ./lab/machineconfig.yaml --output ./review.yaml --report
```

**Check:** Verify the normalized YAML and the migration report on stderr. Strict validation rejects a document needing migration and rejects warnings. Review the output before applying it and keep embedded credentials private.

## `katanactl config schema`

Print the current MachineConfig schema contract summary.

```text
katanactl config schema [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--output <OUTPUT>` | `-o` | string | no | `stdout` | Output path. Omit to write schema summary JSON to stdout. |

```bash
katanactl config schema --output ./schema.json
```

**Check:** Open the JSON summary and check the current API version, kind, supported versions and migration registry. This is a schema contract summary. Use migrate to check a specific document.

## `katanactl ctx`

Context management (local config, no gRPC).

```text
katanactl ctx [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`ctx add`](configuration.md#katanactl-ctx-add) | Add a new context |
| [`ctx use`](configuration.md#katanactl-ctx-use) | Switch active context |
| [`ctx list`](configuration.md#katanactl-ctx-list) | List all contexts |
| [`ctx remove`](configuration.md#katanactl-ctx-remove) | Remove a context |

```bash
katanactl ctx --help
katanactl ctx help add
```

**Check:** The help screen lists the children and their usage. List contexts before updating your operator file. An explicit config path keeps a lab context separate from the default file. Verify the selected endpoint before a mutation.

## `katanactl ctx add`

Add a new context.

```text
katanactl ctx add [OPTIONS] <NAME> [ENDPOINT]...
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Context name. |
| `[ENDPOINT]...` | — | URL list · positional | no | empty list | Repeat endpoint URLs as positionals. The first is primary. |
| `--crt <CRT>` | — | string | no | `""` | Client cert: file path, inline PEM, or base64-encoded PEM. |
| `--key <KEY>` | — | string | no | `""` | Client key: file path, inline PEM, or base64-encoded PEM. |
| `--ca <CA>` | — | string | no | `""` | CA cert: file path, inline PEM, or base64-encoded PEM. |
| `--node <IP>` | — | string (repeat) | no | empty list | Save a default target IP. Repeat for more IPs. This is local context data. |

```bash
katanactl ctx add lab https://192.0.2.50:50051 --crt ops/client.crt --key ops/client.key \
  --ca ops/ca.crt --node 192.0.2.50
```

**Check:** Verify the context list. Adding the same name replaces its entry. The first context becomes active. Supply at least one endpoint for actual use. The local CA, key and certificate settings differ from transport overrides.

## `katanactl ctx use`

Switch active context.

```text
katanactl ctx use [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Context name. |

```bash
katanactl ctx use lab
```

**Check:** Look for an acknowledgement, then check the active marker in the list. Use an existing name. This changes the default for subsequent commands that load this file.

## `katanactl ctx list`

List all contexts.

```text
katanactl ctx list [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl ctx list
```

**Check:** Look for the active marker, NAME and ENDPOINTS. An empty list can indicate a missing or unreadable local file because this handler falls back to an empty configuration.

## `katanactl ctx remove`

Remove a context.

```text
katanactl ctx remove [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Context name. |

```bash
katanactl ctx remove old-lab
```

**Check:** Verify the removal message. Removing the active entry selects the next available context or clears the active name. Choose the intended context explicitly afterwards.
