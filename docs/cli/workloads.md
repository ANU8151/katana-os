# Compose, tenants and workloads

Read [Stack fields](../STACK_SPEC.md) for YAML types. Tenant and standalone workload creation each accept an individual mapping. Compose takes the enclosing Stack. Wait for Running before issuing exec requests.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [compose.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/compose.rs), [template.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/template.rs), [tenant.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/tenant.rs), [workload.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/workload.rs).

## `katanactl template`

Generate declarative manifests.

```text
katanactl template [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`template stack`](workloads.md#katanactl-template-stack) | Generate a boilerplate katana-compose.yaml stack file |

```bash
katanactl template --help
katanactl template help stack
```

**Check:** The help screen lists the children and their usage. Generate the example locally, review tenant and network choices and rename resources before deploying it. Existing tenant names can cause quota updates.

## `katanactl template stack`

Generate a boilerplate katana-compose.yaml stack file.

```text
katanactl template stack [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--output <OUTPUT>` | `-o` | path | no | `stdout` | Write the template to a file instead of stdout. |

```bash
katanactl template stack --output ./demo-stack.yaml
```

**Check:** Inspect the generated tenant, volume, rule and workload. Omit the output path to print YAML. Review network ranges and published ports before applying the template.

## `katanactl compose`

Reconcile declarative Katana stacks.

```text
katanactl compose [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`compose up`](workloads.md#katanactl-compose-up) | Reconcile a katana-compose.yaml stack |
| [`compose down`](workloads.md#katanactl-compose-down) | Remove resources declared in a stack YAML file |

```bash
katanactl compose --help
katanactl compose help up
```

**Check:** The help screen lists the children and their usage. Use the same manifest for successive applies and inspect asynchronous status separately. Review every declaration before teardown because the deletion path includes the tenant and its volume data.

## `katanactl compose up`

Reconcile a katana-compose.yaml stack.

```text
katanactl compose up [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | Stack YAML file. |

```bash
katanactl compose up --file ./pg-secret-test.yaml
```

**Check:** Look for create, unchanged or replacement lines. Application queues launch asynchronously. Check workload state separately. Volume drift can trigger force deletion and recreation.

## `katanactl compose down`

Remove resources declared in a stack YAML file.

```text
katanactl compose down [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | Stack YAML file. |

!!! warning "Changes state"
    Destructive. The CLI deletes declared workloads, matching rules, volumes and the primary tenant. This loses volume contents. Only use a disposable, dedicated tenant. Review the manifest and backups before running.

```bash
katanactl compose down --file ./disposable-stack.yaml
```

## `katanactl tenant`

Tenant lifecycle management.

```text
katanactl tenant [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`tenant create`](workloads.md#katanactl-tenant-create) | Create a tenant from YAML spec |
| [`tenant list`](workloads.md#katanactl-tenant-list) | List all tenants |
| [`tenant delete`](workloads.md#katanactl-tenant-delete) | Delete a tenant |
| [`tenant status`](workloads.md#katanactl-tenant-status) | Show detailed tenant status |
| [`tenant rotate-key`](workloads.md#katanactl-tenant-rotate-key) | Rotate tenant encryption key |

```bash
katanactl tenant --help
katanactl tenant help create
```

**Check:** The help screen lists the children and their usage. Start with the list to avoid a name collision. For a new tenant, create the tenant before sealing any application credentials. Check its network range and quota before placing guests.

## `katanactl tenant create`

Create a tenant from YAML spec.

```text
katanactl tenant create [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | Path to tenant YAML file. |

```bash
katanactl tenant create --file tenant.yaml
```

**Check:** Expect a tenant name and assigned ID. Use the single-object tenant YAML below. This reader defaults the quota to 4 vCPUs, 8192 MiB and 100 GiB. Select a non-overlapping network.

Save as `tenant.yaml`. The three quota fields and `network_cidr` are optional with this reader. Omission of the CIDR sends an empty string for automatic allocation. Specify numeric quotas as YAML integers.

```yaml
name: demo
max_vcpus: 4
max_memory_mb: 4096
max_storage_gib: 16
```

## `katanactl tenant list`

List all tenants.

```text
katanactl tenant list [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl tenant list
```

**Check:** Look for NAME, VMs, NETWORK, CPU%, RAM, STORAGE and HEALTH. Check that the intended tenant exists before creating a tenant secret.

## `katanactl tenant delete`

Delete a tenant.

```text
katanactl tenant delete [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Tenant name. |
| `--force` | — | bool | no | `false` | Skip confirmation prompt. |

!!! warning "Changes state"
    Confirm the tenant name and read the deletion response. Removing a tenant can affect multiple workloads. Inspect tenant usage and back up its data before confirming.

```bash
katanactl tenant delete demo
```

## `katanactl tenant status`

Show detailed tenant status.

```text
katanactl tenant status [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Tenant name. |

```bash
katanactl tenant status demo
```

**Check:** Review network allocation, quotas, usage and health. Check the spelling against the tenant list if lookup fails.

## `katanactl tenant rotate-key`

Rotate tenant encryption key.

```text
katanactl tenant rotate-key [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Tenant name. |
| `--force` | — | bool | no | `false` | Skip confirmation prompt. |

!!! warning "Changes state"
    Confirm the interactive prompt, then look for a key-rotation acknowledgement. Verify tenant connectivity after changing the encryption key.

```bash
katanactl tenant rotate-key demo
```

## `katanactl workload`

Workload (microVM) management.

```text
katanactl workload [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`workload create`](workloads.md#katanactl-workload-create) | Create a workload from YAML spec |
| [`workload list`](workloads.md#katanactl-workload-list) | List workloads |
| [`workload delete`](workloads.md#katanactl-workload-delete) | Delete a workload |
| [`workload stats`](workloads.md#katanactl-workload-stats) | Stream workload resource stats |
| [`workload logs`](workloads.md#katanactl-workload-logs) | Show captured stdout and stderr from a workload |
| [`workload exec`](workloads.md#katanactl-workload-exec) | Execute a command inside a workload |

```bash
katanactl workload --help
katanactl workload help create
```

**Check:** The help screen lists the children and their usage. Use a tenant filter when names repeat. Start with [list](#katanactl-workload-list), then [logs](#katanactl-workload-logs) for startup failures or [exec](#katanactl-workload-exec) for a running guest.

## `katanactl workload create`

Create a workload from YAML spec.

```text
katanactl workload create [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | `-f` | string | yes | — | Path to workload YAML file. |
| `--tenant <TENANT>` | — | string | no | unset | Tenant name. |

```bash
katanactl workload create --file workload.yaml --tenant demo
```

**Check:** Success prints a workload ID. Supply one workload mapping. The CLI tenant overrides the file, then defaults to an empty string if both are missing. Use actual volume IDs in a standalone file because Stack name resolution is unavailable here.

Save as `workload.yaml`. In production mode check tenant attestation policy registration first. Standalone creation submits the workload directly to the API.

```yaml
name: writer
image: docker.io/library/busybox:1.37
command: ["/bin/sh", "-ec"]
args: ["echo started && exec sleep 3600"]
```

For automatic policy registration, place this object inside a [Stack](../STACK_SPEC.md#workloads).

## `katanactl workload list`

List workloads.

```text
katanactl workload list [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | no | unset | Filter by tenant. |

```bash
katanactl workload list --tenant demo
```

**Check:** Follow the state through pull and startup to `Running`. Record the ID for unambiguous operations. Check VSOCK CID together with node virtualization status. The current table maps the tier to Guaranteed even for other requested tiers.

A typical successful row has the following shape. IDs, guest CIDs and ages depend on the node.

```text
NAME            TENANT  STATE    IP          vCPUs  RAM      TIER        VSOCK CID  AGE  ID
pg-secret-test  demo    Running  10.100.0.2  2      512 MiB  Guaranteed  12         2m   <workload-id>
```

`IP` is the running workload's tenant address. An unavailable address appears as `-` in the table and an empty string in structured output. Use `katanactl get Workload --format yaml` to see `spec.ip`.

`STATE` tracks lifecycle. `VSOCK CID` identifies the guest communication endpoint. Use `ID` for an unambiguous RPC. For automation, `katanactl --format json workload list --tenant demo` exposes `id`, `name`, `state`, `ip` and `vsock_cid` in each row. Check readiness separately through [logs](#katanactl-workload-logs) and [exec](#katanactl-workload-exec).

## `katanactl workload delete`

Delete a workload.

```text
katanactl workload delete [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Workload name/ID. |
| `--tenant <TENANT>` | — | string | no | unset | Limit workload name lookup to this tenant. |
| `--force` | — | bool | no | `false` | Skip confirmation. |

```bash
katanactl workload delete writer --tenant demo
```

**Check:** Confirm the resolved target. The CLI prints the deleted name. Use the ID to avoid a same-name collision. Verify persistent volumes separately.

## `katanactl workload stats`

Stream workload resource stats.

```text
katanactl workload stats [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Workload name/ID. |
| `--tenant <TENANT>` | — | string | no | unset | Limit workload name lookup to this tenant. |
| `--interval <INTERVAL>` | — | u32 | no | `2` | Update interval in seconds. |

```bash
katanactl workload stats writer --tenant demo --interval 5
```

**Check:** Watch timestamped CPU, memory, disk and network samples. The interval is in seconds. Stop with Ctrl+C. A VM still starting can lack counters.

## `katanactl workload logs`

Show captured stdout and stderr from a workload.

```text
katanactl workload logs [OPTIONS] --tenant <TENANT> <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Workload name or ID. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant that owns the workload. |
| `--tail <TAIL>` | — | u32 | no | `100 (server)` | History lines. Zero starts with new entries only. |
| `--follow` | `-f` | bool | no | `false` | Wait for new output. |
| `--timestamps` | — | bool | no | `false` | Include RFC3339 timestamps. |

```bash
katanactl workload logs pg-secret-test --tenant demo --tail 150 --timestamps
```

**Check:** Look for `database system is ready to accept connections`. The RPC receives the tenant and literal workload name. Zero skips history. For a live-only stream combine `--tail` 0 with `--follow`.

## `katanactl workload exec`

Execute a command inside a workload.

```text
katanactl workload exec [OPTIONS] <NAME> -- <COMMAND>...
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Workload name/ID. |
| `--tenant <TENANT>` | — | string | no | unset | Limit workload name lookup to this tenant. |
| `-- <COMMAND>...` | — | string list · positional | yes | — | Executable and arguments after the literal `--`. Pass a shell explicitly to interpret shell syntax. |

```bash
katanactl workload exec writer --tenant persistence-demo -- cat /data/first-start
```

**Check:** The guest process writes to stdout and stderr. A nonzero remote exit status becomes the CLI exit status. Include the `--` separator. Execution needs a running workload and an executable in its image.
