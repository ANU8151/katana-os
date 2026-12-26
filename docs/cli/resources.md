# Resource graph and events

Use a current snapshot to investigate state, a live watch to follow transitions, and journal history to replay an incident. The two cursors are exclusive lower bounds. A journal token identifies the last sequence already seen.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [get.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/get.rs), [inspect.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/inspect.rs).

## `katanactl get`

Get resources by type (Workload, Tenant, Volume).

```text
katanactl get [OPTIONS] <RESOURCE_TYPE> [ID]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<RESOURCE_TYPE>` | — | string · positional | yes | — | Node resource kind, e.g. Workload, Tenant, Volume, Service or MachineResource. The CLI also handles disk(s) and MachineStatus. |
| `[ID]` | — | string · positional | no | unset | Optional resource ID or name. |

```bash
katanactl get MachineStatus current
```

```bash
katanactl get Workload --format yaml
```

**Check:** Look for TYPE, ID, NAME, PHASE, NS and GEN. For a running workload, match the tenant and name, then read the address in `spec.ip`. JSON and YAML both include the spec. Disk inventory has a separate renderer. A name can match more than one workload across tenants.

## `katanactl watch`

Watch resources of a kind for live changes (COSI-style streaming).

```text
katanactl watch [OPTIONS] <KIND>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<KIND>` | — | string · positional | yes | — | Resource kind to watch (e.g. Workload, Tenant, BootPhase) |
| `--namespace <NAMESPACE>` | — | string | no | `""` | Namespace filter (empty = all namespaces) |
| `--resume-after-sequence <RESUME_AFTER_SEQUENCE>` | — | u64 | no | `0` | Replay machine-resource events newer than this durable sequence. |
| `--resume-token <RESUME_TOKEN>` | — | string | no | `""` | Opaque journal token. Use the last value returned by the server. |

```bash
katanactl watch MachineResource
```

**Check:** Read event label, namespace/name, phase, generation and any sequence and token. Save the last token externally for a reconnect. A valid resume token takes precedence over the numeric cursor. Stop with Ctrl+C.

## `katanactl history`

Replay retained resource history from the node event journal.

```text
katanactl history [OPTIONS] <KIND> [NAME]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<KIND>` | — | string · positional | yes | — | Resource kind to replay (e.g. Service, NetworkAddress, MachineResource) |
| `[NAME]` | — | string · positional | no | unset | Optional resource name/id. |
| `--since-sequence <SINCE_SEQUENCE>` | — | u64 | no | `0` | Replay events newer than this sequence. |
| `--resume-token <RESUME_TOKEN>` | — | string | no | `""` | Opaque journal token. Prefer the returned next token. |
| `--limit <LIMIT>` | — | u32 | no | `256` | Maximum number of events per response. Server cap 2048, zero selects 256. |

```bash
katanactl history MachineResource --since-sequence 0 --limit 30
```

**Check:** Inspect SEQ, EVENT, TYPE, NAME, PHASE, GEN and TOKEN. Use the returned next token to continue. The service uses the machine journal, caps the page at 2048 and treats zero as 256.

## `katanactl inspect`

Inspect internal system structure (controller dependency graph, etc.).

```text
katanactl inspect [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`inspect dependencies`](resources.md#katanactl-inspect-dependencies) | Show the controller-resource dependency graph |

```bash
katanactl inspect --help
katanactl inspect help dependencies
```

**Check:** The help screen lists the children and their usage. Start with the dependency table and switch to the graph representation when tracing several controllers. Check resource kinds before looking for a specific instance.

## `katanactl inspect dependencies`

Show the controller-resource dependency graph.

```text
katanactl inspect dependencies [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--dot` | — | bool | no | `false` | Output as Graphviz DOT instead of a table. |

```bash
katanactl inspect dependencies --dot > dependencies.dot
```

**Check:** Expect a DOT digraph suitable for Graphviz. Omit the switch for a table of controller, kind and resource type. Inspect edges involving the resource whose reconciliation is stalled.
