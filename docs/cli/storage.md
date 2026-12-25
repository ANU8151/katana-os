# Storage and snapshots

Keep the IDs returned by the storage service. A positional volume or snapshot argument is sent as an ID. See [mounting and persistence](../volumes.md) for a guest-side write and read-back test.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [storage.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/storage.rs).

## `katanactl storage`

Storage volume, snapshot, and NAS management.

```text
katanactl storage [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`storage volume`](storage.md#katanactl-storage-volume) | Volume management |
| [`storage snapshot`](storage.md#katanactl-storage-snapshot) | Snapshot management |
| [`storage nas`](storage.md#katanactl-storage-nas) | NAS management |
| [`storage secret`](storage.md#katanactl-storage-secret) | Secret management (NAS credentials) |

```bash
katanactl storage --help
katanactl storage help volume
```

**Check:** The help screen lists the children and their usage. Start with a tenant-scoped volume list. Volume, snapshot and NAS commands use different identifiers. The storage credential branch serves network shares. Application TPM2 credentials have a [dedicated group](trust.md#katanactl-secret).

## `katanactl storage volume`

Volume management.

```text
katanactl storage volume [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`storage volume create`](storage.md#katanactl-storage-volume-create) | Create a volume |
| [`storage volume list`](storage.md#katanactl-storage-volume-list) | List volumes |
| [`storage volume delete`](storage.md#katanactl-storage-volume-delete) | Delete a volume |
| [`storage volume attach`](storage.md#katanactl-storage-volume-attach) | Attach a volume to a workload |

```bash
katanactl storage volume --help
katanactl storage volume help create
```

**Check:** The help screen lists the children and their usage. Use create and list to provision a block device. Record its ID for attach, snapshot and delete. The guest path is part of the workload definition in the [mounting guide](../volumes.md).

## `katanactl storage volume create`

Create a volume.

```text
katanactl storage volume create [OPTIONS] --name <NAME> --tenant <TENANT> --type <TYPE> --size <SIZE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--name <NAME>` | — | string | yes | — | Volume name. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |
| `--type <TYPE>` | — | enum | yes | — | Volume backend. Choices: `block` or `file`. |
| `--size <SIZE>` | — | u64 | yes | — | Size in GiB. |
| `--encrypted` | — | bool | no | `false` | Request encryption. The storage manager enforces it even when omitted. |
| `--lock-to-state` | — | bool | no | `false` | Bind LUKS key to STATE partition UUID (destroying STATE wipes all such volumes) |
| `--nas <NAS>` | — | string | no | unset | NAS attachment ID to place the sparse image on; omitted uses local storage. |

```bash
katanactl storage volume create --name pgdata --tenant demo --type block --size 8 \
  --encrypted
```

**Check:** Save the returned volume ID. Size is in GiB. The storage manager enforces encryption even with the flag omitted. State binding ties recovery to the STATE UUID.

## `katanactl storage volume list`

List volumes.

```text
katanactl storage volume list [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | no | unset | Filter by tenant. |

```bash
katanactl storage volume list --tenant demo
```

**Check:** Verify name, tenant, type, size, encryption, backend, device and attachment. Use `katanactl get Volume` or retain the ID from the create response. The normal table emphasizes the name.

## `katanactl storage volume delete`

Delete a volume.

```text
katanactl storage volume delete [OPTIONS] --tenant <TENANT> <VOL>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<VOL>` | — | string · positional | yes | — | Volume ID. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |
| `--force` | — | bool | no | `false` | Skip confirmation. |

!!! warning "Changes state"
    Confirm deletion and verify the target disappears. `--tenant` is required by Clap but omitted from the deletion RPC. Use the exact volume ID. Force bypasses the prompt.

```bash
katanactl storage volume delete "${VOL_ID:?set the disposable volume ID}" --tenant demo
```

## `katanactl storage volume attach`

Attach a volume to a workload.

```text
katanactl storage volume attach [OPTIONS] --workload <WORKLOAD> --tenant <TENANT> <VOL>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<VOL>` | — | string · positional | yes | — | Volume ID. |
| `--workload <WORKLOAD>` | — | string | yes | — | Workload name/ID. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |
| `--mount-path <MOUNT_PATH>` | — | string | no | `/data` | Mount path inside workload. |
| `--read-only` | — | bool | no | `false` | Read-only mount. |

```bash
katanactl storage volume attach "${VOL_ID:?set the volume ID}" --workload "${VM_ID:?set the workload ID}" \
  --tenant demo --mount-path /data
```

**Check:** Verify the attachment response. The CLI forwards the IDs unchanged and omits the required tenant from the RPC. For a reproducible guest mount put the volume in the Stack before launch.

## `katanactl storage snapshot`

Snapshot management.

```text
katanactl storage snapshot [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`storage snapshot create`](storage.md#katanactl-storage-snapshot-create) | Create a snapshot |
| [`storage snapshot list`](storage.md#katanactl-storage-snapshot-list) | List snapshots |
| [`storage snapshot restore`](storage.md#katanactl-storage-snapshot-restore) | Restore a snapshot |

```bash
katanactl storage snapshot --help
katanactl storage snapshot help create
```

**Check:** The help screen lists the children and their usage. For a rollback rehearsal, quiesce writers, create and list a snapshot, then restore into a fresh volume. Test the restored data before changing the live attachment.

## `katanactl storage snapshot create`

Create a snapshot.

```text
katanactl storage snapshot create [OPTIONS] --tenant <TENANT> <VOL>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<VOL>` | — | string · positional | yes | — | Volume ID. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |
| `--name <NAME>` | — | string | no | unset | Snapshot name. |

```bash
katanactl storage snapshot create "${VOL_ID:?set the volume ID}" --tenant demo --name before-upgrade
```

**Check:** Save the returned snapshot ID. Quiesce writers before snapshotting. The request sends the volume ID and optional name. The required tenant flag is local.

## `katanactl storage snapshot list`

List snapshots.

```text
katanactl storage snapshot list [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | no | unset | Filter by tenant. |

```bash
katanactl storage snapshot list --tenant demo
```

**Check:** Locate the snapshot ID, source volume ID, name and creation time. Record these IDs independently of the workload name.

## `katanactl storage snapshot restore`

Restore a snapshot.

```text
katanactl storage snapshot restore [OPTIONS] --tenant <TENANT> <SNAPSHOT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SNAPSHOT>` | — | string · positional | yes | — | Snapshot ID. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |
| `--name <NAME>` | — | string | no | unset | New volume name. |

```bash
katanactl storage snapshot restore "${SNAPSHOT_ID:?set a snapshot ID}" --tenant demo \
  --name restored-data
```

**Check:** Record the new volume ID. A restore creates a separate volume. The CLI sends the snapshot ID and optional new name and ignores the required tenant value.

## `katanactl storage nas`

NAS management.

```text
katanactl storage nas [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`storage nas attach`](storage.md#katanactl-storage-nas-attach) | Attach a NAS share |
| [`storage nas detach`](storage.md#katanactl-storage-nas-detach) | Detach a NAS share |
| [`storage nas list`](storage.md#katanactl-storage-nas-list) | List NAS shares |

```bash
katanactl storage nas --help
katanactl storage nas help attach
```

**Check:** The help screen lists the children and their usage. Register credentials if your remote service requires them. Attach the share, verify the returned attachment ID and use that ID for volumes placed on it. Release dependent storage before detaching.

## `katanactl storage nas attach`

Attach a NAS share.

```text
katanactl storage nas attach [OPTIONS] --tenant <TENANT> --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |
| `--file <FILE>` | `-f` | string | yes | — | NAS config YAML file. |

```bash
katanactl storage nas attach --tenant demo --file nas.yaml
```

**Check:** Verify the attachment ID and resolved path. The node must be able to reach the share. Quote option values in the YAML below.

Create `nas.yaml` first. Replace the server and export with an accessible test share. The CLI reads a single mapping, defaults the backend to NFS and recognizes `smb` and `iscsi`. It forwards only string keys and string values in `options`. Tenant selection comes from the flag.

```yaml
name: reports
type: nfs
server: 192.0.2.25
share: /exports/reports
mount_path: /mnt/reports
options:
  vers: "4"
```

Use [storage credentials](#katanactl-storage-secret) for a share requiring authentication. The workload secret service handles TPM2-backed application files separately.

## `katanactl storage nas detach`

Detach a NAS share.

```text
katanactl storage nas detach [OPTIONS] --tenant <TENANT> <NAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<NAME>` | — | string · positional | yes | — | NAS name or ID. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |

```bash
katanactl storage nas detach reports --tenant demo
```

**Check:** Verify the detach message and then list attachments. The request selects the share by tenant and name. Move dependent volumes first.

## `katanactl storage nas list`

List NAS shares.

```text
katanactl storage nas list [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | no | unset | Filter by tenant. |

```bash
katanactl storage nas list --tenant demo
```

**Check:** Inspect NAME, TENANT, TYPE, SERVER, SHARE, STATE and MOUNT. An attachment must be usable before placing a new volume on it.

## `katanactl storage secret`

Secret management (NAS credentials).

```text
katanactl storage secret [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`storage secret add`](storage.md#katanactl-storage-secret-add) | Store NAS credentials |
| [`storage secret list`](storage.md#katanactl-storage-secret-list) | List stored secrets |
| [`storage secret delete`](storage.md#katanactl-storage-secret-delete) | Delete a stored secret |

```bash
katanactl storage secret --help
katanactl storage secret help add
```

**Check:** The help screen lists the children and their usage. These username and password records support remote storage. List and remove them by tenant. Use [TPM2 secrets](../secrets.md) for application files inside a guest.

## `katanactl storage secret add`

Store NAS credentials.

```text
katanactl storage secret add [OPTIONS] --tenant <TENANT> --secret <SECRET> --username <USERNAME>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |
| `--secret <SECRET>` | — | string | yes | — | Secret name. |
| `--username <USERNAME>` | — | string | yes | — | Username. |
| `--password <PASSWORD>` | — | string | no | unset | Password (reads from stdin if not provided) |

```bash
katanactl storage secret add --tenant demo --secret fileserver --username backup
```

**Check:** Enter the password when prompted. The prompt reads and trims a line of stdin. The value can echo on the terminal. Supplying `--password` exposes it to process listings.

## `katanactl storage secret list`

List stored secrets.

```text
katanactl storage secret list [OPTIONS] --tenant <TENANT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |

```bash
katanactl storage secret list --tenant demo
```

**Check:** Expect NAME and TENANT. These credentials authenticate storage backends. Use the workload secret commands for guest files.

## `katanactl storage secret delete`

Delete a stored secret.

```text
katanactl storage secret delete [OPTIONS] --tenant <TENANT> <SECRET>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SECRET>` | — | string · positional | yes | — | Secret name. |
| `--tenant <TENANT>` | — | string | yes | — | Tenant name. |

!!! warning "Changes state"
    Review the prompt and check the tenant credential list afterwards. Removing credentials can prevent a share from reconnecting.

```bash
katanactl storage secret delete fileserver --tenant demo
```
