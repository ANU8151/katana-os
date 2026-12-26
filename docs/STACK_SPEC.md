# Stack specification

`katanactl compose` applies a `katana.io/v1` Stack of tenant workloads, volumes,
gateway rules and attestation policies. For node installation and configuration,
use [MachineConfig](ARCHITECTURE.md#machineconfig-v1-contract).

```bash
katanactl template stack --output katana-compose.yaml
katanactl --config katana-demo/kataconfig compose up --file katana-compose.yaml
```

The YAML types and request conversions live in [`katanactl`'s compose implementation](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/compose.rs). The API and runtime validate the resulting requests.

## Build and check a Stack

Use one primary tenant per file. Start with the generated template, then open the YAML and change the tenant, CIDR, image and ports. The client reads one document per file. A minimal Stack can omit both metadata strings.

```yaml
tenant:
  name: hello-lab
workloads:
  - name: web
    image: docker.io/library/nginx:alpine
    ports: ["8088:80/tcp"]
```

Save as `hello.yaml`. After selecting a node, apply it and wait for the asynchronous launch.

```bash
katanactl compose up --file hello.yaml
katanactl workload list --tenant hello-lab
katanactl workload logs web --tenant hello-lab --tail 50
katanactl workload exec web --tenant hello-lab -- nginx -t
```

Expect `Running` and a successful nginx configuration test. A second identical apply should reuse the workload. [Compose command reference](cli/workloads.md#katanactl-compose)

!!! note "Validation happens in stages"
    The Stack reader parses the document, enforces unique workload names per tenant and validates published bindings. Apply additionally checks the memory floor, secret destinations and matching manifest policies. The API validates the converted requests. Some late errors can leave earlier resources in place. Supply the documented metadata values. The reader deserializes these fields as strings.

## Document fields

| Field | Type | Default and behavior |
| --- | --- | --- |
| `apiVersion` | string | `katana.io/v1`. |
| `kind` | string | `Stack`. |
| `tenant` | object | Required. The primary tenant for the Stack. |
| `volumes` | list of objects | `[]`. Volumes created in the primary tenant. |
| `gatewayRules` | list of objects | `[]`. Also accepts `gateway_rules`. |
| `attestationPolicies` | list of objects | `[]`. Also accepts `attestation_policies`. |
| `workloads` | list of objects | `[]`. |

Use the field spelling shown below inside nested objects. Unknown keys are rejected at the document level and in `gatewayRules`, `workloads`, `resources`, `capabilities`, `storage_mounts` and secret objects. The tenant, volume, attestation policy and PCR structs accept extra keys through Serde, so check their spelling against the tables before applying.

### `tenant`

| Field | Type | Default and behavior |
| --- | --- | --- |
| `name` | string | Required. Tenant name. |
| `network_cidr` | string | `""` selects an automatically allocated IPv4 subnet. Explicit subnets must leave room for a gateway and a workload and must avoid overlap with other tenants. |
| `max_vcpus` | unsigned 32-bit integer | `0`. Tenant CPU quota sent to the API. |
| `max_memory_mb` | unsigned 64-bit integer | `0`. Tenant memory quota in MiB. |
| `max_storage_gib` | unsigned 64-bit integer | `0`. Tenant storage quota in GiB. |

### `volumes[]`

| Field | Type | Default and behavior |
| --- | --- | --- |
| `name` | string | Required. Used to match an existing volume in the tenant and to resolve workload mounts. |
| `type` | string | `block`. The CLI maps `file` case-insensitively to the file type and other strings to `block`. |
| `size_gib` | unsigned 64-bit integer | Required. Must be greater than zero. |
| `encrypted` | boolean | `true`. The storage service also upgrades `false` requests to LUKS2. |
| `lock_to_state` | boolean | `false`. `true` derives the LUKS key using the STATE partition UUID. |
| `nas_id` | string or null | Omit for local storage. Set to the ID of an existing, mounted NAS attachment belonging to the tenant to store the encrypted sparse backing image there. |

Katana formats new LUKS2 devices as ext4. The default key derivation uses the tenant and volume context. `lock_to_state` selects the STATE UUID-based derivation.

### `gatewayRules[]`

| Field | Type | Default and behavior |
| --- | --- | --- |
| `name` | string or null | Optional label printed by compose. The gateway assigns the rule ID. |
| `tenant` | string or null | Defaults to `tenant.name`. |
| `direction` | string | `ingress`. Accepts `ingress` or `egress`, case-insensitively. |
| `action` | string | `allow`. Accepts `allow`, `drop` or `dnat`, case-insensitively. |
| `src_cidr` | string | `""` matches any source. Accepts an IPv4 CIDR or a single IPv4 address. |
| `dst_cidr` | string | `""` matches any destination for `allow` and `drop`. Accepts an IPv4 CIDR or single IPv4 address. A `dnat` request uses this field for the `IPv4:port` target. |
| `proto` | string | `""` or `any` matches all protocols. Accepts `tcp`, `udp`, `icmp` or a quoted decimal IP protocol number in `0`–`255`. `protocol` is an alias. |
| `port_range` | string, integer or list of integers | `""` matches any port. Use a single port such as `443`, an inclusive range such as `"8000-8010"`, or a nonempty contiguous list such as `[8000, 8001]`. Ports must be in `1`–`65535`. `ports` is an alias for this rule filter. |
| `priority` | unsigned 32-bit integer | `100`. Lower numbers are evaluated first. |

The first matching `allow` or `drop` rule decides the packet's fate. Unmatched traffic passes. The gateway supports up to 64 rules per tenant per direction and matches either the published host port or the translated guest port on published ingress traffic. The rule API accepts a `dnat` record, and the packet filter skips that action. Publish workload ports using `workloads[].ports`.

### `attestationPolicies[]`

| Field | Type | Default and behavior |
| --- | --- | --- |
| `workload` | string | Required. Policy lookup name in the primary tenant. |
| `pcrs` | list of objects | `[]`. An empty list imposes no PCR comparison when evaluating the policy. |
| `pcrs[].index` | unsigned 32-bit integer | Required. TPM PCR index. |
| `pcrs[].value` | string | Required. Use the expected SHA-256 PCR value as 64 lowercase hex digits. The API stores 32 bytes, padding or truncating decoded input. Malformed hex becomes an empty byte sequence in the CLI. |
| `allowed_secrets` | list of strings | `[]`. Alias `allowedSecrets`. Names that this workload may mount. An explicit empty list denies all secret files. |

Outside dev mode, the workload creation API checks that the tenant has at least one policy. PCR checks run during attestation. `compose up` registers explicit policies in the primary tenant and creates a policy allowing the declared secret names for a workload when neither the manifest nor the API has one for its name. It leaves existing policies in place, including when their manifest entries change.

The following top-level fragment is sufficient to authorize the file for an explicitly named consumer. Replace an empty PCR list with approved index/value pairs for a measured policy. Use trusted measurements for that node and image.

```yaml
attestationPolicies:
  - workload: pg-secret-test
    allowed_secrets: [pg-test-pass]
    pcrs: []
```

!!! warning "Check both access lists"
    Every binding must satisfy the workload policy and any nonempty secret-side workload allowlist. An omitted `allowed_secrets` defaults to an empty list on an explicit policy. The CLI accepts `attestationPolicies` and `attestation_policies` for this section. See [binding authorization](secrets.md#how-access-is-decided).

### `workloads[]`

| Field | Type | Default and behavior |
| --- | --- | --- |
| `name` | string | Required. The workload name and tenant must each be a single path component. |
| `tenant` | string or null | Defaults to `tenant.name`. An override must refer to an existing tenant. Compose manages volume creation, policy registration and teardown under the primary tenant, so use that tenant for self-contained Stacks. |
| `depends_on` | list of strings | Defaults to `[]`. Each name must identify another workload in this Stack and tenant. Compose rejects self-dependencies and cycles. |
| `image` | string | Required. OCI image reference. Use a fully qualified registry reference and pin the tested digest for production deployments. |
| `command` | list of strings | `[]` uses the image's `Entrypoint` and `Cmd`. A nonempty list supplies the executable and initial arguments. |
| `args` | list of strings | `[]`. Nonempty arguments are appended to an explicit `command`, or replace the image Cmd when using the image Entrypoint. |
| `env` | map of string keys to string values | `{}`. Entries override image environment variables and are stored with the workload. Quote values that resemble numbers or booleans. |
| `user` | string | `""` uses the OCI image user or root when the image has no user. Accepts `user` or `user:group` using names or numeric IDs. Names resolve against the image filesystem. |
| `capabilities` | object or null | Optional. `add` and `drop` are lists of Linux capability names, each defaulting to `[]`. Names may include the `CAP_` prefix. |
| `tier` | string | `guaranteed`. Also accepts `burstable` and `best_effort` (alias `besteffort`). Matching is case-insensitive. Other values map to `guaranteed`. |
| `resources` | object or null | Optional. Omission uses the node runtime defaults, which ship as 1 vCPU and 256 MiB for both memory bounds. |
| `secrets` | list | Defaults to `[]`. Each entry is a tenant secret name or a file binding. See [Secret files](#secret-files). |
| `storage_mounts` | list of objects | `[]`. See [storage mounts](#storage-mounts). |
| `ports` | list of strings | `[]`. Publish guest service ports on the node's IPv4 addresses. |

Use quoted `"host:guest"`, `"host:guest/tcp"` or `"host:guest/udp"` port mappings. Both port numbers must be in `1`–`65535` and TCP is the default. A host port and protocol pair can appear only once across workloads on the node. Host TCP ports 50051 and 9090 are reserved for management.

In a gateway rule, `ports` is a filter. In a workload, `ports` creates the publication.

#### Reach another workload by name

Katana mounts a read-only `/etc/hosts` at guest startup. It includes localhost and the assigned addresses of workloads in the same tenant. Use the workload name and guest port for internal connections. For example, when PostgreSQL is named `pg-secret-test`, set these fields on Adminer.

```yaml
depends_on: [pg-secret-test]
env:
  ADMINER_DEFAULT_SERVER: pg-secret-test
```

`compose up` waits for PostgreSQL's create request to return before submitting Adminer's create request, even if Adminer appears first in the YAML. By then PostgreSQL has an allocated IP, so Adminer's startup `/etc/hosts` includes it. Compose uses YAML order to break ties between eligible workloads. Launches run in the background and can overlap. Compose does not wait for application readiness, such as PostgreSQL finishing `initdb`.

Check the mapping from Adminer against the IP column in the list.

```bash
katanactl workload list --tenant default
katanactl workload exec adminer --tenant default -- cat /etc/hosts
```

Select **PostgreSQL** in Adminer and connect to `pg-secret-test:5432`. On reapply, an unchanged dependent keeps its startup `/etc/hosts` snapshot. If you add a peer or its address changes, relaunch the client to refresh its hosts file. A user-supplied mount at `/etc/hosts` takes precedence.

#### Capabilities

| Field | Type | Default and behavior |
| --- | --- | --- |
| `add` | list of strings | `[]`. Request additional capabilities, for example `["NET_ADMIN"]`. |
| `drop` | list of strings | `[]`. Remove listed capabilities, for example `["KILL"]`. |

#### Resources

| Field | Type | Default within `resources` |
| --- | --- | --- |
| `vcpus` | unsigned 32-bit integer | `1`. |
| `memory_mb_min` | unsigned 64-bit integer | `256` MiB. |
| `memory_mb_max` | unsigned 64-bit integer | `256` MiB. |
| `hugepages` | boolean | `false`. |
| `balloon` | boolean | `false`. |

Kata micro-VMs require at least 256 MiB RAM (`memory_mb_min >= 256` after
defaults). `compose up` rejects explicit minimums of 1–255 MiB, and direct
workload creation returns gRPC `InvalidArgument` for the same range. Zero for
vCPUs or either memory bound selects the node runtime default. When `resources`
is omitted entirely, both memory bounds use the node default, which has a
256 MiB floor. The API checks that the resolved minimum fits within the maximum
and both fit in 32 bits. In a Stack, set `memory_mb_max` explicitly when raising
the minimum above 256 MiB.

#### Storage mounts

| Field | Type | Default and behavior |
| --- | --- | --- |
| `volume` | string | Required. Name of a volume declared in this Stack or an existing volume ID. `volume_id` and `name` are aliases. The volume must belong to the workload's tenant. |
| `mount_path` | string | `""` assigns `/dev/vdb` for the first entry, `/dev/vdc` for the next, and so on through `/dev/vdz`. Specify an absolute guest destination with no `..` components. Destinations must be unique within the workload. `/`, `/dev`, `/proc` and `/sys` are reserved. |
| `read_only` | boolean | `false`. Set to `true` for a read-only mount. |

Use a path under `/dev/` for raw block access. For a directory such as `/data`,
Katana creates ext4 on an unformatted volume on first use and preserves existing
ext4 filesystems. Kata mounts the volume before starting the entrypoint, so the
container needs no extra mount capability. `read_only: true` makes the guest
mount read-only.

#### Secret files

Each entry in `workloads[].secrets` is an untagged union. The scalar `pg-test-pass` and the object `{name: pg-test-pass}` select the same defaults. A Stack carries only references. Create the tenant and sealed values first.

| Field | Type | Default and behavior |
| --- | --- | --- |
| `name` | string | Required in object form. A single safe component of 1–255 bytes. Slashes, backslashes, control characters, `.` and `..` are invalid. |
| `mount_path` | string or null | Missing, null or empty selects `/run/secrets/<name>`. Otherwise supply an absolute file path. |
| `mode` | unsigned 32-bit integer, octal string or null | Missing or null selects `0444`. Use a quoted octal value such as `"0400"`, `"0o440"` or the numeric permission bits (decimal 256 for `0400`). Maximum `0777`. |
| `uid` | unsigned 32-bit integer | `0`. Numeric owner, maximum 4294967294. |
| `gid` | unsigned 32-bit integer | `0`. Numeric group, maximum 4294967294. |

Destinations must be absolute with nonempty components. Avoid dot components, control characters, trailing slashes, and paths at or below `/proc`, `/sys` and `/dev`. Secret destinations must be distinct and cannot be parents of each other. The runtime rejects duplicate OCI destinations. Keep volume directories separate from the secret files. The runtime enforces read-only binds even for writable mode bits.

!!! tip "Choose the reader"
    Prefer `secrets: [pg-test-pass]` for an image that drops privileges. For a known numeric reader, choose an explicit owner and restrictive mode. The image must support the selected file setting. See the [non-root smoke test](secrets.md#verify-exact-bytes-as-an-unprivileged-reader).

```yaml
secrets:
  - pg-test-pass
  - name: client-key
    mount_path: /etc/app/client.key
    mode: "0440"
    uid: 1000
    gid: 1000
```

## File formats by command

| Command | Root object read from disk | Tenant and reference rules |
| --- | --- | --- |
| [Compose up](cli/workloads.md#katanactl-compose-up) | One Stack | Resolves declared volume names and registers missing policies. The CLI needs a readable file path. |
| [Workload create](cli/workloads.md#katanactl-workload-create) | One workload | CLI tenant wins, then the object's tenant. Use volume IDs. Create prerequisites separately. |
| [Tenant create](cli/workloads.md#katanactl-tenant-create) | One tenant | The standalone reader uses its own quota defaults. |
| [Gateway rules add](cli/network.md#katanactl-gateway-rules-add) | One rule | Supply `tenant` in the rule. The caller provides an empty tenant fallback. |

!!! tip "When a field fails to parse"
    Use a single document. Keep `apiVersion` and the section names in camel case. Inside the workload, the file binding field is `mount_path`. A missing `name` or unknown binding field can appear as an error about the untagged enum. Start with a scalar name and add one override at a time. Use `workloads[].env` for application configuration such as a file path.

## Update and teardown behavior

- Keep the tenant quotas in the file. An existing tenant with differing quota fields receives an update, including when omitted fields deserialize to zero. An explicit CIDR change fails and requires a network migration plan.
- The volume matcher compares type, size, encryption and NAS ID. A matching encrypted volume survives a change to `lock_to_state` alone. Use a separate migration for key changes.
- Workload comparison includes resolved secret bindings. A path or mode change can replace the workload. A [secret rotation](secrets.md#rotate-and-check-recovery) updates the sealed data independently through the runtime controller.

`compose up` creates resources in order: tenant, volumes, gateway rules, attestation policies and workloads. Workload launch happens in the background. Use `workload list` to check for `Running`. Reapplying the same Stack reuses matching resources, but the operation can leave resources created before a later step fails.

Existing workloads are matched by tenant and name. Changing the workload
spec, including its image, command, arguments, environment, resources, mounts
or published ports, replaces it and reports `[~] Workload <name> updated`.
The replacement reuses its configured volumes and briefly interrupts the
workload. Gateway rules are matched by their fields, so editing a rule can
leave the old one in place. Changing a volume's size, type or NAS attachment
can cause compose to force-delete and recreate it. Back up stateful workloads
before changing their volume definitions.

`compose down --file katana-compose.yaml` force-deletes the declared workloads, matching gateway rules and declared volumes in the primary tenant, then force-deletes the tenant. Tenant deletion also removes its remaining workloads and gateway rules. It deletes the declared volume data and does not explicitly remove the attestation policy records. Use a dedicated tenant for each Stack you plan to tear down.

## Production deployment examples

Save each example as its own Stack manifest. Create referenced secrets before applying the manifest and protect the operator context. Katana persists the workload's environment and command arguments. Replace the example subnets with unused tenant subnets if needed, and pin the tested image digests before rollout.

### Minimal secret binding

Create `pg-test-pass` using `katanactl secret create --tenant demo --name pg-test-pass`.
Enter the value at the hidden prompt. A workload in tenant `demo` can reference it directly.

```yaml
tenant: { name: demo }
workloads:
  - name: pg-secret-test
    image: docker.io/library/postgres:16-alpine
    env:
      POSTGRES_USER: katana
      POSTGRES_DB: testdb
      POSTGRES_PASSWORD_FILE: /run/secrets/pg-test-pass
    secrets: [pg-test-pass]
```

The node unseals each file on launch. The guest gets a read-only file owned by
`0:0` with mode `0444`. For a different destination or file identity use
`secrets: [{ name: pg-test-pass, mount_path: /etc/db/pass, mode: "0400", uid: 70, gid: 70 }]`.
Quote octal modes or use YAML `0o400`. The bind stays read-only for every mode.

An existing workload policy must allow each reference. A nonempty
`secret create --workloads` list further limits access by workload name.
`secret list` shows declared bindings within the tenant. Rotation causes the
controller to restart bound workloads with fresh files on reconciliation.
Applications that copy credentials into their own state may need a separate
credential update.

### PostgreSQL 16

Create the `postgres-prod` tenant first using the [tenant example](secrets.md#create-a-tenant-and-seal-the-value) with the name and network below. Seal the password before applying.

```bash
katanactl secret create --tenant postgres-prod --name pg-prod-pass --workloads postgres
```

The encrypted volume mounts at `/var/lib/postgresql/data`. `PGDATA` places the database in a subdirectory so `initdb` sees an empty directory on first startup. The manifest publishes no host port for PostgreSQL. [PostgreSQL official image documentation](https://github.com/docker-library/docs/tree/master/postgres)

```yaml
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: postgres-prod
  network_cidr: 10.42.10.0/24
volumes:
  - name: pgdata
    type: block
    size_gib: 32
    encrypted: true
workloads:
  - name: postgres
    secrets: [pg-prod-pass]
    image: docker.io/library/postgres:16-alpine
    env:
      POSTGRES_DB: app
      POSTGRES_PASSWORD_FILE: /run/secrets/pg-prod-pass
      PGDATA: /var/lib/postgresql/data/pgdata
    resources:
      vcpus: 2
      memory_mb_min: 512
      memory_mb_max: 1024
    storage_mounts:
      - volume: pgdata
        mount_path: /var/lib/postgresql/data
```

### Redis 7

Redis uses append-only persistence on the encrypted `/data` disk. Create tenant `redis-prod` with the network below, then create the file with the hidden prompt. Supply one complete Redis ACL rule for the default user, using your approved password hash and access restrictions. Keep this workload on the tenant network. [Redis ACL file syntax](https://redis.io/docs/latest/operate/oss_and_stack/management/security/acl/)

```bash
katanactl secret create --tenant redis-prod --name redis-acl --workloads redis
```

```yaml
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: redis-prod
  network_cidr: 10.42.11.0/24
volumes:
  - name: redis-data
    type: block
    size_gib: 8
    encrypted: true
workloads:
  - name: redis
    image: docker.io/library/redis:7-alpine
    command:
      - docker-entrypoint.sh
      - redis-server
      - --appendonly
      - "yes"
      - --aclfile
      - /run/secrets/redis-acl
    secrets: [redis-acl]
    resources:
      vcpus: 1
      memory_mb_min: 256
      memory_mb_max: 512
    storage_mounts:
      - volume: redis-data
        mount_path: /data
```

### Nginx

Nginx uses its stock entrypoint. The node publishes TCP 8080 to guest TCP 80. Replace `192.0.2.0/24` with the IPv4 subnet of the load balancer or authorized clients. The higher-priority `allow` admits that subnet, and the second rule drops other traffic to the published port.

```yaml
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: nginx-prod
  network_cidr: 10.42.12.0/24
gatewayRules:
  - name: allow-http-from-load-balancer
    direction: ingress
    action: allow
    src_cidr: 192.0.2.0/24
    proto: tcp
    port_range: "8080"
    priority: 10
  - name: drop-other-http
    direction: ingress
    action: drop
    proto: tcp
    port_range: "8080"
    priority: 20
workloads:
  - name: nginx
    image: docker.io/library/nginx:alpine
    ports: ["8080:80"]
    resources:
      vcpus: 1
      memory_mb_min: 256
      memory_mb_max: 512
```

These examples use compose's default permissive policies. Sites with measured-attestation requirements should supply approved PCR values through `attestationPolicies` for new workloads and manage any existing policy through the attestation API.
