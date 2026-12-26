# Deliver TPM2 secrets as files

A Stack binds a tenant secret by name. The application receives a read-only file. For PostgreSQL, the only credential setting in the Stack is the path in `POSTGRES_PASSWORD_FILE`. Use the [Hyper-V lab](hyper-v-quickstart.md) for the Windows version of this exercise.

## Create a tenant and seal the value

Use an installed node with a persistent STATE partition, working TPM2 or vTPM, registry access and a configured operator session. Use the same tenant and workload name throughout. Run these Bash commands on the operator machine.

```bash
katanactl machine security
katanactl tenant list
```

For a fresh lab, save the single tenant mapping and create it first. If `demo` already exists, check its quotas and use it directly.

```bash
cat > tenant.yaml <<'YAML'
name: demo
max_vcpus: 4
max_memory_mb: 4096
max_storage_gib: 16
YAML
katanactl tenant create --file tenant.yaml
katanactl tenant status demo
```

```bash
katanactl secret create --tenant demo --name pg-test-pass --workloads pg-secret-test
katanactl secret list --tenant demo
```

Enter a unique single-line value in the hidden prompt. The CLI converts the returned string to UTF-8 bytes. Pressing Enter finishes input. The terminator stays out of the value. Staging uses a byte write, preserving any existing bytes including whitespace. The CLI prompt handles text. A trailing newline added by a different producer would be part of its input. Check creation succeeded before continuing. If sealing fails, inspect TPM availability and the node's sealing backend.

## Launch PostgreSQL with one binding

Save as `pg-secret-test.yaml`. This example uses a dedicated encrypted disk. Keep this manifest for the [volume test](volumes.md#verify-persistence). The node mounts each file before the image entrypoint runs.

```yaml
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: demo
volumes:
  - name: pgdata
    type: block
    size_gib: 2
    encrypted: true
    lock_to_state: true
workloads:
  - name: pg-secret-test
    image: docker.io/library/postgres:16-alpine
    env:
      POSTGRES_USER: katana
      POSTGRES_DB: testdb
      POSTGRES_PASSWORD_FILE: /run/secrets/pg-test-pass
      PGDATA: /var/lib/postgresql/data/pgdata
    secrets: [pg-test-pass]
    resources:
      vcpus: 2
      memory_mb_min: 512
      memory_mb_max: 1024
    storage_mounts:
      - volume: pgdata
        mount_path: /var/lib/postgresql/data
```

```bash
katanactl compose up --file pg-secret-test.yaml
katanactl secret list --tenant demo
katanactl workload list --tenant demo
katanactl workload logs pg-secret-test --tenant demo --tail 150
```

In `secret list`, find `pg-test-pass` and look for `pg-secret-test` under **WORKLOADS**. The API joins desired references with secret metadata in this tenant. It sorts and deduplicates workload names. The column can be empty before deployment or populated while a VM is still starting. The secret's access list controls authorization separately.

Wait for **STATE** to reach `Running` and look for `database system is ready to accept connections`. Run a local readiness probe and check the file without revealing its contents.

```bash
katanactl workload exec pg-secret-test --tenant demo -- pg_isready -U katana -d testdb
katanactl workload exec pg-secret-test --tenant demo -- test -s /run/secrets/pg-test-pass
katanactl workload exec pg-secret-test --tenant demo -- stat -c '%a %u:%g' /run/secrets/pg-test-pass
```

Expect `444 0:0` with the short form. The local readiness probe checks availability. PostgreSQL can allow local socket connections without a password. To verify password authentication, use a client on a permitted route with the original password at its hidden prompt and a server rule requiring password authentication. The example keeps the database private.

!!! note "The application controls its own process environment"
    Katana supplies the file path and binds the file before the task starts. The image entrypoint may import a file into its own shell environment. Check image behavior when the application must keep credentials out of its process environment throughout its lifetime. [PostgreSQL image entrypoint](https://github.com/docker-library/postgres/blob/master/docker-entrypoint.sh)

## Check the database session

Use a private terminal with the operator context. PostgreSQL's `psql` client can open a TCP connection from the database guest. For a disposable lab, configure the server to require password authentication on the tested route and use an interactive client with a protected prompt. The following SQL query reports the active role, database and transport.

```bash
katanactl workload exec pg-secret-test --tenant demo -- psql -U katana -d testdb -tAc 'SELECT current_user, current_database(), inet_client_addr()'
```

The local command should show `katana`, `testdb` and an empty address for the socket. A TCP session returns an address. Compare an intentional failed login with a successful login using a separate client before accepting the password test. The CLI exec command streams output. A prompt that needs interactive standard input requires a separate client.

## Change the path or reader

The following object replaces the short entry on the same workload. Use the UID and GID from your image. For this example the intended reader is UID 999. Adapt the path supplied to the application too.

```yaml
env:
  POSTGRES_PASSWORD_FILE: /etc/db/password
secrets:
  - name: pg-test-pass
    mount_path: /etc/db/password
    mode: "0400"
    uid: 999
    gid: 999
```

The default `0444` allows a non-root account in the guest to read a root-owned file. A restrictive mode requires the right owner or group. The read-only bind also blocks writes with custom permissions. Avoid startup scripts that try to change ownership of the file. See [mode parsing and destination limits](STACK_SPEC.md#secret-files).

## Verify exact bytes as an unprivileged reader

Use a separate disposable probe so a failed write test cannot damage a database credential. Create an independent secret with a workload allowlist. At the hidden prompt enter the public **test fixture** `katana-probe` exactly once (12 ASCII bytes). Save this Stack as `probe.yaml`.

```bash
katanactl secret create --tenant demo --name read-probe --workloads reader
```

```yaml
tenant:
  name: demo
  max_vcpus: 4
  max_memory_mb: 4096
  max_storage_gib: 16
workloads:
  - name: reader
    image: docker.io/library/busybox:1.37
    user: "1000:1000"
    command: ["/bin/sh", "-ec"]
    args:
      - |
        p=/run/secrets/read-probe
        test "$(id -u)" = 1000
        test -r "$p"
        if printf %s katana-probe | cmp -s - "$p"; then
          version=1
        elif printf %s katana-probe-v2 | cmp -s - "$p"; then
          version=2
        else
          exit 1
        fi
        if (printf x >> "$p") 2>/dev/null; then exit 1; fi
        echo "non-root read, exact bytes and write denial passed for fixture v$version"
        exec sleep 3600
    secrets: [read-probe]
```

```bash
katanactl compose up --file probe.yaml
katanactl workload logs reader --tenant demo --tail 20
```

Wait for the success line ending in `fixture v1`. The byte comparison catches an extra line feed. An attempted append must fail. Use this probe only with the public fixtures.

### Verify automatic restaging

Keep the same manifest and running workload. Run the rotation command and enter `katana-probe-v2` at the hidden prompt. To observe the transition, start the log command again after the guest returns.

```bash
katanactl secret rotate --tenant demo --name read-probe
katanactl secret list --tenant demo
katanactl workload list --tenant demo
katanactl workload logs reader --tenant demo --tail 20
```

Look for a newer rotation time and the line ending in `fixture v2` from the relaunched task. The shell compares bytes once at startup. A v2 success therefore verifies both restaging and application relaunch. If you still see only v1, wait for the next controller pass, then check API and runtime logs for a staging failure.

Remove only this reader and its probe secret when finished. A full Stack teardown also targets the shared tenant.

```bash
katanactl workload delete reader --tenant demo
katanactl secret delete --tenant demo --name read-probe
```

## How access is decided

1. Compose checks each binding against matching `attestationPolicies` entries. Every requested name must be present in `allowed_secrets`. An explicit empty list denies all. With no policy in the Stack or on the server, Compose derives one from the declared names. Existing server policies survive reapplication.
2. The node looks up the secret in the workload tenant. A nonempty secret-side `--workloads` list must include the workload. A stored policy for the workload must also allow the name. The file path uses the node's workload authorization and TPM2 unseal path. Interactive `secret show --token` uses the separate attested retrieval path and prints the value. See [attestation](SECURITY.md#measured-boot-and-attestation).
3. Before task creation the runtime checks that the staging root lives on tmpfs, unseals into memory and creates numbered files in `/run/katana/secrets/<vm-uuid>/`. The host directory is private (`0700`). The Kata OCI spec binds each file with `bind,ro,nosuid,nodev,noexec` into the Dragonball guest. The workload record stores binding metadata.
4. Failed staging drops the partial files. On teardown the runtime truncates files, unlinks them and removes the directory. Reconciliation removes orphan directories. The runtime also checks live bindings for missing files, changed versions or revoked access.

To exercise denial, add this top-level section to a **copy** of the PostgreSQL manifest. Applying the copy should report a policy denial before Compose begins the update. Restore the original file afterwards.

```yaml
attestationPolicies:
  - workload: pg-secret-test
    allowed_secrets: []
```

```bash
katanactl attestation policy get --tenant demo --workload pg-secret-test
```

Review PCR constraints before replacing a policy. The policy setter replaces the supplied lists. A policy authorizes names. The workload's `secrets` list selects the files.

## Rotate and check recovery

```bash
katanactl secret rotate --tenant demo --name pg-test-pass
katanactl secret list --tenant demo
katanactl workload list --tenant demo
katanactl workload logs pg-secret-test --tenant demo --tail 100
```

Enter the replacement privately. Check **LAST ROTATED** and **WORKLOADS**. The controller detects a stale version on periodic reconciliation, removes the stale task and stages the new value on relaunch. Allow for downtime and repeat the readiness and file checks. Every fresh launch unseals again. If startup fails, check the tenant, actual policy, workload allowlist, TPM and file owner in that order.

!!! warning "Stateful databases and rotation"
    After `secret rotate`, Katana restarts attached workloads on reconciliation and refreshes `/run/secrets/<name>` by default. The [PostgreSQL image](https://github.com/docker-library/docs/tree/master/postgres#environment-variables) reads `POSTGRES_PASSWORD_FILE` to initialize the role password during the first `initdb`. With an existing volume, change the role password separately using [`ALTER USER`](https://www.postgresql.org/docs/16/sql-alteruser.html), coordinate client credentials and test a fresh authenticated connection. Katana v1.0.0-rc.2 has no `post-rotate` hook.

See the [complete secret and policy commands](cli/trust.md) for create, list, rotation, deletion and token lookup.
