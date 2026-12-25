# Resources and logs

The resource commands show usage and ceilings. Machine and tenant logs use the node log stream. For a workload’s own stdout and stderr use [workload logs](workloads.md#katanactl-workload-logs).

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [logs.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/logs.rs), [resources.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/resources.rs).

## `katanactl resources`

Resource usage and quota management.

```text
katanactl resources [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`resources node`](observability.md#katanactl-resources-node) | Show node resource usage |
| [`resources tenant`](observability.md#katanactl-resources-tenant) | Show tenant resource quota and usage |
| [`resources workload`](observability.md#katanactl-resources-workload) | Show workload resource usage |
| [`resources quota`](observability.md#katanactl-resources-quota) | Set tenant resource quota |

```bash
katanactl resources --help
katanactl resources help node
```

**Check:** The help screen lists the children and their usage. Choose the node for physical totals, a tenant for consumption against quota and a workload for a single VM. Take two samples before acting on transient CPU load.

## `katanactl resources node`

Show node resource usage.

```text
katanactl resources node [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl resources node
```

**Check:** Compare used and total CPU, RAM and storage, tenant count and reserved resources. Leave room for system reservations before admitting another microVM.

## `katanactl resources tenant`

Show tenant resource quota and usage.

```text
katanactl resources tenant [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Tenant name. |

```bash
katanactl resources tenant demo
```

**Check:** Compare used and maximum CPU, memory and storage. Check the tenant identifier if the quota request fails.

## `katanactl resources workload`

Show workload resource usage.

```text
katanactl resources workload [OPTIONS] --tenant <TENANT> <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Workload name/ID. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |

```bash
katanactl resources workload "${VM_ID:?set the workload UUID}" --tenant demo
```

**Check:** Look for CPU, used and limit RAM and storage usage. The handler passes the positional value as the workload ID and ignores `--tenant`. Copy the ID from the workload listing.

## `katanactl resources quota`

Set tenant resource quota.

```text
katanactl resources quota [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`resources quota set`](observability.md#katanactl-resources-quota-set) | Set quota for a tenant |

```bash
katanactl resources quota --help
katanactl resources quota help set
```

**Check:** The help screen lists the children and their usage. Read the existing limits before setting all three dimensions. Check the tenant after the write. Units in the setter differ from memory units in Stack YAML.

## `katanactl resources quota set`

Set quota for a tenant.

```text
katanactl resources quota set [OPTIONS] --cpu <CPU> --memory <MEMORY> <TENANT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<TENANT>` | — | string · positional | yes | — | Tenant name. |
| `--cpu <CPU>` | — | u32 | yes | — | Max vCPUs. |
| `--memory <MEMORY>` | — | u64 | yes | — | RAM ceiling in GiB. Sent to the server in MiB. |
| `--storage <STORAGE>` | — | u64 | no | `100` | Max storage in GiB. |

```bash
katanactl resources quota set demo --cpu 4 --memory 8 --storage 100
```

**Check:** Expect a quota acknowledgement, then read the tenant quota back. CPU is vCPUs. Both size arguments are GiB. The CLI multiplies the memory value by 1024 before sending MiB.

## `katanactl logs`

Log streaming.

```text
katanactl logs [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`logs node`](observability.md#katanactl-logs-node) | Stream node logs |
| [`logs tenant`](observability.md#katanactl-logs-tenant) | Stream tenant-specific logs |

```bash
katanactl logs --help
katanactl logs help node
```

**Check:** The help screen lists the children and their usage. Use node logs for a service failure and tenant logs to narrow the stream. [Workload logs](workloads.md#katanactl-workload-logs) read the output captured from the application itself.

## `katanactl logs node`

Stream node logs.

```text
katanactl logs node [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--follow` | — | bool | no | `false` | Follow (stream) logs. |
| `--severity <SEVERITY>` | — | enum | no | unset | Filter by severity. Choices: `error`, `warn`, `info`, `debug`. |
| `--tail <TAIL>` | — | i32 | no | `100` | Number of recent lines to show. |

```bash
katanactl logs node --severity warn --tail 120
```

**Check:** Read timestamp, service, level and message. The CLI drops entries below the chosen severity after receiving them. A short tail can therefore yield fewer matching lines. Add `--follow` for streaming.

## `katanactl logs tenant`

Stream tenant-specific logs.

```text
katanactl logs tenant [OPTIONS] <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | Tenant name. |
| `--follow` | — | bool | no | `false` | Follow (stream) logs. |
| `--tail <TAIL>` | — | i32 | no | `100` | Number of recent lines to show. |

```bash
katanactl logs tenant demo --tail 50
```

**Check:** Expect service log entries for the `tenant:demo` filter. Use the workload log command for an individual container's stdout and stderr.
