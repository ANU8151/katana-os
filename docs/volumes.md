# Mount an encrypted volume and verify persistence

Use a block volume for data that must survive a workload replacement or an OS reboot. A volume and a workload each have their own ID. Record the volume ID on the first launch. It is the identity to compare after restart.

## Choose a mount

| Goal | Stack setting | Guest sees |
| --- | --- | --- |
| Application files | `storage_mounts` with `mount_path: /data` | An ext4 directory mounted before the process starts |
| Raw device | `mount_path: /dev/vdb` or an omitted path for the first device | A block device that the application must understand |
| Read-only consumer | `read_only: true` | A read-only attachment |
| PostgreSQL 16 | `mount_path: /var/lib/postgresql/data` plus `PGDATA: /var/lib/postgresql/data/pgdata` | A dedicated database directory on the mounted filesystem |

The storage service enforces LUKS2 encryption. Set `type: block` and `encrypted: true` explicitly to make the intent clear. The [Stack fields](STACK_SPEC.md#volumes) cover sizing in GiB, local versus NAS placement, and key derivation. The filesystem mount and the credential file use independent paths.

!!! warning "Plan recovery before choosing a key"
    The default derives the encryption key using tenant and volume context. With `lock_to_state: true`, derivation depends on the installed STATE partition UUID. Replacing STATE can make that volume inaccessible. Keep an application backup outside the test VM. [Storage integrity](SECURITY.md#boot-and-storage-integrity)

## Mount a data directory

Save as `persistence.yaml`. A fresh tenant, a two-GiB volume and a writer give you a check independent of database startup. The shell creates one marker only on the first launch.

```yaml
tenant:
  name: persistence-demo
  max_vcpus: 2
  max_memory_mb: 1024
  max_storage_gib: 8
volumes:
  - name: data
    type: block
    size_gib: 2
    encrypted: true
workloads:
  - name: writer
    image: docker.io/library/busybox:1.37
    command: ["/bin/sh", "-ec"]
    args:
      - |
        if [ ! -f /data/first-start ]; then
          date -u > /data/first-start
        fi
        exec sleep 86400
    storage_mounts:
      - volume: data
        mount_path: /data
        read_only: false
```

```bash
katanactl compose up --file persistence.yaml
katanactl storage volume list --tenant persistence-demo
katanactl get Volume data
katanactl workload list --tenant persistence-demo
```

Wait for `Running`. Verify a mount at the destination, then record the timestamp.

```bash
katanactl workload exec writer --tenant persistence-demo -- grep ' /data ' /proc/mounts
katanactl workload exec writer --tenant persistence-demo -- cat /data/first-start
```

Look for `ext4`, `rw` and a nonempty date. Change `86400` to `86401`, save and run the same deployment commands again. Check for a replaced workload, the original volume ID and the original timestamp. A missing marker with a new ID suggests the mount resolved to a new disk.

## Provision a volume separately

For an existing tenant called `demo`, use the CLI if storage should have its own provisioning lifecycle. This example creates a **different** disk from the PostgreSQL lab.

```bash
katanactl storage volume create --tenant demo --name reports --type block --size 4 --encrypted
katanactl storage volume list --tenant demo
katanactl get Volume reports
```

Copy the volume ID into the `volume` field below. Use the existing ID directly and omit this disk from the Stack's `volumes` declarations. With a declared volume, Compose instead resolves the matching name to an ID. Include the binding when creating the guest.

```yaml
storage_mounts:
  - volume: "REPLACE_WITH_REPORTS_VOLUME_ID"
    mount_path: /srv/reports
```

The separate [volume attach operation](cli/storage.md#katanactl-storage-volume-attach) takes a volume ID and a workload ID. Use the Stack for a repeatable directory mapping. Avoid concurrent writers to the same ext4 disk.

## Place PostgreSQL on ext4

Use the complete [PostgreSQL Stack and tenant setup](secrets.md#launch-postgresql-with-one-binding). The relevant sections are shown here.

```yaml
volumes:
  - name: pgdata
    type: block
    size_gib: 2
    encrypted: true
    lock_to_state: true
```

```yaml
env:
  PGDATA: /var/lib/postgresql/data/pgdata
  POSTGRES_PASSWORD_FILE: /run/secrets/pg-test-pass
storage_mounts:
  - volume: pgdata
    mount_path: /var/lib/postgresql/data
secrets: [pg-test-pass]
```

A fresh ext4 root can contain `lost+found`. Pointing `initdb` at that root can fail with `directory exists but is not empty`. Set `PGDATA` one level deeper before first launch. For an existing database, check its current `PG_VERSION` and back it up before changing paths. An empty subdirectory can cause initialization of a second cluster. [PostgreSQL cluster creation](https://www.postgresql.org/docs/16/creating-cluster.html)

## Verify persistence

After the first successful launch, capture the volume ID and check the active directory. Insert one test row in a disposable database.

```bash
katanactl storage volume list --tenant demo
katanactl get Volume pgdata
katanactl workload exec pg-secret-test --tenant demo -- psql -U katana -d testdb -tAc 'SHOW data_directory'
katanactl workload exec pg-secret-test --tenant demo -- psql -U katana -d testdb -v ON_ERROR_STOP=1 -c 'CREATE TABLE IF NOT EXISTS persistence_test (value integer PRIMARY KEY); INSERT INTO persistence_test VALUES (42) ON CONFLICT DO NOTHING;'
```

Expect `/var/lib/postgresql/data/pgdata`. Shut down the VM gracefully, wait for Off and start it from the installed disk. Follow the [Hyper-V shutdown procedure](hyper-v-quickstart.md#hyper-v-shutdown-integration-service) if using Windows. Allow the API and controller to recover before querying.

```bash
katanactl machine phase
katanactl storage volume list --tenant demo
katanactl get Volume pgdata
katanactl workload list --tenant demo
katanactl secret list --tenant demo
katanactl workload logs pg-secret-test --tenant demo --tail 200
katanactl workload exec pg-secret-test --tenant demo -- psql -U katana -d testdb -tAc 'SELECT value FROM persistence_test'
```

Require the original volume ID, `Running`, the same secret binding, a startup that skips initialization and the value `42`. If the table is missing, compare the ID, `PGDATA`, mount path and logged initialization messages before retrying. Recreating the test row would mask a persistence failure.

### Diagnose a failed mount

| Observation | Next check |
| --- | --- |
| No volume row | Check tenant and size, then review the Compose response for an earlier quota or storage error. |
| Volume present but writer exited | Check the workload logs and duplicate destinations. Compare the actual volume ID with the declared name or ID. |
| A device appears in the guest but no data directory | Set an explicit directory `mount_path`. An empty destination or a device name selects raw access. |
| Permission denied on a mounted directory | Check `read_only` and the image's numeric UID and GID. Initialize the application subdirectory with appropriate ownership. |
| Database logs show fresh initialization | Compare `PGDATA`, the mount, volume ID and operator endpoint. Restore the original binding before writing data. |
| Disk fails to open after reinstall | Compare STATE identity with the one used for the key and inspect the backup before provisioning replacements. |

## Snapshot and restore

Quiesce writes and keep a separate backup. In Bash, substitute the ID recorded for the marker test at the prompt.

```bash
read -r -p 'Source volume ID: ' VOL_ID
katanactl storage snapshot create --tenant persistence-demo "$VOL_ID" --name before-upgrade
katanactl storage snapshot list --tenant persistence-demo
read -r -p 'Snapshot ID: ' SNAPSHOT_ID
katanactl storage snapshot restore --tenant persistence-demo "$SNAPSHOT_ID" --name restore-check
katanactl storage volume list --tenant persistence-demo
```

A restore creates a new volume. Check the returned ID, mount it on an isolated reader and compare `/data/first-start`. For databases, verify the restored data with database tools. Review the [storage commands](cli/storage.md) for backend limitations.

!!! danger "Keep the original volume declaration"
    `compose down` force-deletes declared volumes and the tenant. Changing type, size or NAS placement can trigger volume deletion during `compose up`. Matching uses type, size, encryption and NAS attachment. A change to `lock_to_state` alone leaves a matching disk in place. Back up and migrate explicitly when changing key derivation.
