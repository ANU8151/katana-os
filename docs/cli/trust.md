# Attestation and secrets

Read [file delivery](../secrets.md) and [measured boot](../SECURITY.md) before choosing an access path. Attested value retrieval and workload file authorization have different checks. The storage credential commands are separate.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [attestation.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/attestation.rs), [secret.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/secret.rs).

## `katanactl attestation`

TPM2 attestation and policy management.

```text
katanactl attestation [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`attestation policy`](trust.md#katanactl-attestation-policy) | Attestation policy management |
| [`attestation status`](trust.md#katanactl-attestation-status) | Get attestation status for a workload |
| [`attestation revoke`](trust.md#katanactl-attestation-revoke) | Revoke an attestation token |

```bash
katanactl attestation --help
katanactl attestation help policy
```

**Check:** The help screen lists the children and their usage. Inspect the registered policy and workload status before revoking a token. A successful file mount and a fresh attestation are separate observations.

## `katanactl attestation policy`

Attestation policy management.

```text
katanactl attestation policy [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`attestation policy set`](trust.md#katanactl-attestation-policy-set) | Set attestation policy for a workload |
| [`attestation policy get`](trust.md#katanactl-attestation-policy-get) | Get attestation policy |
| [`attestation policy list`](trust.md#katanactl-attestation-policy-list) | List attestation policies for a tenant |
| [`attestation policy delete`](trust.md#katanactl-attestation-policy-delete) | Delete attestation policy |

```bash
katanactl attestation policy --help
katanactl attestation policy help set
```

**Check:** The help screen lists the children and their usage. Read the existing PCRs and secret names before setting a policy. Treat a policy update as a replacement. Test both an allowed and a denied binding in a disposable tenant.

## `katanactl attestation policy set`

Set attestation policy for a workload.

```text
katanactl attestation policy set [OPTIONS] --tenant <TENANT> --workload <WORKLOAD>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |
| `--workload <WORKLOAD>` | — | string | yes | — | Workload name used for policy or status lookup. |
| `--pcr <PCRS>` | — | PCR pair (repeat) | no | empty list | Repeat for each PCR as INDEX=HEX. The index is u32 and the value represents 32 bytes. |
| `--secrets <SECRETS>` | — | string CSV or repeat | no | empty list | File names allowed by policy, comma-separated. Supplying the binding remains a separate step. |

```bash
katanactl attestation policy set --tenant demo --workload pg-secret-test --secrets pg-test-pass
```

**Check:** Verify the policy with a read-back. This example replaces the policy and sets no PCR constraints. For a measured policy, repeat `--pcr` with an index and a trusted 32-byte SHA-256 value in hex. The parser accepts malformed hex and conversion can send empty bytes.

## `katanactl attestation policy get`

Get attestation policy.

```text
katanactl attestation policy get [OPTIONS] --tenant <TENANT> --workload <WORKLOAD>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |
| `--workload <WORKLOAD>` | — | string | yes | — | Workload name used for policy or status lookup. |

```bash
katanactl attestation policy get --tenant demo --workload pg-secret-test
```

**Check:** Inspect the required PCRs and allowed secret names. Verify the exact workload name matches the Stack. An empty allowlist blocks file injection when a policy exists.

## `katanactl attestation policy list`

List attestation policies for a tenant.

```text
katanactl attestation policy list [OPTIONS] --tenant <TENANT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |

```bash
katanactl attestation policy list --tenant demo
```

**Check:** Compare WORKLOAD, PCRs, SECRETS and UPDATED. Compose leaves existing policies in place. Inspect a pre-existing entry before changing a binding.

## `katanactl attestation policy delete`

Delete attestation policy.

```text
katanactl attestation policy delete [OPTIONS] --tenant <TENANT> --workload <WORKLOAD>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |
| `--workload <WORKLOAD>` | — | string | yes | — | Workload name used for policy or status lookup. |

!!! warning "Changes state"
    Check the deletion acknowledgement and policy list. Removing the entry can relax file authorization for same-tenant references, and Compose may recreate it. To deny all files keep an explicit empty allowlist.

```bash
katanactl attestation policy delete --tenant demo --workload retired-probe
```

## `katanactl attestation status`

Get attestation status for a workload.

```text
katanactl attestation status [OPTIONS] --tenant <TENANT> --workload <WORKLOAD>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |
| `--workload <WORKLOAD>` | — | string | yes | — | Workload name used for policy or status lookup. |

```bash
katanactl attestation status --tenant demo --workload pg-secret-test
```

**Check:** Inspect attestation status, last verification and token lifetime. A mounted file does not establish that a workload token was issued.

## `katanactl attestation revoke`

Revoke an attestation token.

```text
katanactl attestation revoke [OPTIONS] --token <TOKEN>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--token <TOKEN>` | — | string | yes | — | Token ID to revoke. |

```bash
katanactl attestation revoke --token "${REVOKE_ID:?set the token ID to invalidate}"
```

**Check:** The CLI echoes the revoked ID. Keep the terminal private. This invalidates a cached token. File delivery is governed separately by the workload binding and policy.

## `katanactl secret`

Secret management (TPM2-sealed, attestation-gated).

```text
katanactl secret [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`secret create`](trust.md#katanactl-secret-create) | Create a new secret (prompts for value via hidden input) |
| [`secret list`](trust.md#katanactl-secret-list) | List secrets for a tenant (never shows values) |
| [`secret delete`](trust.md#katanactl-secret-delete) | Delete a secret |
| [`secret rotate`](trust.md#katanactl-secret-rotate) | Rotate a secret (prompts for new value via hidden input) |
| [`secret show`](trust.md#katanactl-secret-show) | Retrieve a secret value (requires attestation token) |

```bash
katanactl secret --help
katanactl secret help create
```

**Check:** The help screen lists the children and their usage. Create a sealed value, declare its name in a [Stack](../secrets.md), then list bindings. Plan for a restart on rotation. The token-based lookup prints the value to the terminal.

## `katanactl secret create`

Create a new secret (prompts for value via hidden input).

```text
katanactl secret create [OPTIONS] --tenant <TENANT> --name <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |
| `--name <NAME>` | — | string | yes | — | Name of the sealed object in the tenant. |
| `--workloads <WORKLOADS>` | — | string CSV or repeat | no | empty list | Optional comma-separated workload allowlist for this secret. |
| `--rotation <ROTATION>` | — | string | no | `never` | Rotation interval (e.g., 24h, 7d, 30d, never) |

```bash
katanactl secret create --tenant demo --name pg-test-pass
```

**Check:** Enter the value at the hidden prompt. Success names the secret and tenant. `--rotation` accepts `never`, `0`, hours like `24h`, days like `7d` or plain seconds. Invalid numbers fall back to zero. The checker warns on overdue values. Plan an explicit rotation. An empty allowlist permits same-tenant file bindings subject to policy. See [the file workflow](../secrets.md) for a complete deployment.

## `katanactl secret list`

List secrets for a tenant (never shows values).

```text
katanactl secret list [OPTIONS] --tenant <TENANT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |

```bash
katanactl secret list --tenant demo
```

**Check:** Read NAME, WORKLOADS, LAST ROTATED and ROTATION. WORKLOADS contains sorted, deduplicated workload names referencing the file in this tenant. A blank cell means no declared binding. A queued workload can already appear.

For example, after applying the Stack in the [file guide](../secrets.md), look for this row. The timestamp reflects creation or the latest rotation.

```text
NAME          WORKLOADS       LAST ROTATED         ROTATION
pg-test-pass  pg-secret-test  2026-08-20 10:15:00  never
```

## `katanactl secret delete`

Delete a secret.

```text
katanactl secret delete [OPTIONS] --tenant <TENANT> --name <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |
| `--name <NAME>` | — | string | yes | — | Name of the sealed object in the tenant. |
| `--force` | — | bool | no | `false` | Skip confirmation prompt. |

!!! warning "Changes state"
    Confirm the prompt and check that the name disappears. Remove references first. Deleting a bound secret can invalidate running mounts and prevent relaunch.

```bash
katanactl secret delete --tenant demo --name retired-password
```

## `katanactl secret rotate`

Rotate a secret (prompts for new value via hidden input).

```text
katanactl secret rotate [OPTIONS] --tenant <TENANT> --name <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name for this operation. |
| `--name <NAME>` | — | string | yes | — | Name of the sealed object in the tenant. |

```bash
katanactl secret rotate --tenant demo --name pg-test-pass
```

**Check:** Enter the replacement at the hidden prompt. Check for the rotation acknowledgement, then watch bound workloads return to Running on reconciliation. Coordinate the application credential change separately.

## `katanactl secret show`

Retrieve a secret value (requires attestation token).

```text
katanactl secret show [OPTIONS] --tenant <TENANT> --name <NAME> --token <TOKEN>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Required at the CLI. The token supplies the lookup tenant to the server. |
| `--name <NAME>` | — | string | yes | — | Name of the sealed object in the tenant. |
| `--token <TOKEN>` | — | string | yes | — | Attestation token ID. |

```bash
katanactl secret show --tenant demo --name pg-test-pass --token "${ATTESTATION_TOKEN:?set a live token ID}"
```

**Check:** The CLI prints plaintext as lossy UTF-8 and emits a terminal clear sequence. Run only in a private session. The request carries the token and secret name. The token supplies tenant and workload, and the record must explicitly allow that workload. Avoid shell tracing and terminal capture.
