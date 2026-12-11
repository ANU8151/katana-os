# Stack specification

`katanactl compose` applies a `katana.io/v1` Stack of tenant workloads, volumes,
gateway rules and attestation policies. For node installation and configuration,
use [MachineConfig](ARCHITECTURE.md#machineconfig-v1-contract).

```bash
katanactl template stack --output katana-compose.yaml
katanactl --config katana-demo/kataconfig compose up --file katana-compose.yaml
```

The YAML types and request conversions live in [`katanactl`'s compose implementation](../crates/katanactl/src/commands/compose.rs). The API and runtime validate the resulting requests.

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

Use the field spelling shown below inside nested objects. Unknown keys are rejected at the document level and in `gatewayRules`, `workloads`, `resources`, `capabilities` and `storage_mounts` entries. The tenant, volume, attestation policy and PCR structs accept extra keys through Serde, so check their spelling against the tables before applying.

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
| `allowed_secrets` | list of strings | `[]`. Secret names stored as policy metadata. Stack application does not inject these into the workload. |

Outside dev mode, the workload creation API checks that the tenant has at least one policy. PCR checks run during attestation. `compose up` registers explicit policies in the primary tenant and creates an empty policy for a workload when neither the manifest nor the API has one for its name. It leaves existing policies in place, including when their manifest entries change.

### `workloads[]`

| Field | Type | Default and behavior |
| --- | --- | --- |
| `name` | string | Required. The workload name and tenant must each be a single path component. |
| `tenant` | string or null | Defaults to `tenant.name`. An override must refer to an existing tenant. Compose manages volume creation, policy registration and teardown under the primary tenant, so use that tenant for self-contained Stacks. |
| `image` | string | Required. OCI image reference. Use a fully qualified registry reference and pin the tested digest for production deployments. |
| `command` | list of strings | `[]` uses the image's `Entrypoint` and `Cmd`. A nonempty list supplies the executable and initial arguments. |
| `args` | list of strings | `[]`. Nonempty arguments are appended to an explicit `command`, or replace the image Cmd when using the image Entrypoint. |
| `env` | map of string keys to string values | `{}`. Entries override image environment variables and are stored with the workload. Quote values that resemble numbers or booleans. |
| `user` | string | `""` uses the OCI image user or root when the image has no user. Accepts `user` or `user:group` using names or numeric IDs. Names resolve against the image filesystem. |
| `capabilities` | object or null | Optional. `add` and `drop` are lists of Linux capability names, each defaulting to `[]`. Names may include the `CAP_` prefix. |
| `tier` | string | `guaranteed`. Also accepts `burstable` and `best_effort` (alias `besteffort`). Matching is case-insensitive. Other values map to `guaranteed`. |
| `resources` | object or null | Optional. Omission uses the node runtime defaults, which ship as 1 vCPU and 256 MiB for both memory bounds. |
| `storage_mounts` | list of objects | `[]`. See [storage mounts](#storage-mounts). |
| `ports` | list of strings | `[]`. Publish guest service ports on the node's IPv4 addresses. |

Use quoted `"host:guest"`, `"host:guest/tcp"` or `"host:guest/udp"` port mappings. Both port numbers must be in `1`–`65535` and TCP is the default. A host port and protocol pair can appear only once across workloads on the node. Host TCP ports 50051 and 9090 are reserved for management.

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

## Update and teardown behavior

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

Save each example as its own Stack manifest. Replace credential placeholders through your deployment process before applying it and protect the rendered manifest. Katana persists the workload's environment and command arguments. Replace the example subnets with unused tenant subnets if needed, and pin the tested image digests before rollout.

### PostgreSQL 16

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
    image: docker.io/library/postgres:16-alpine
    env:
      POSTGRES_DB: app
      POSTGRES_PASSWORD: "REPLACE_WITH_POSTGRES_PASSWORD"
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

Redis uses append-only persistence on the encrypted `/data` volume. The command invokes the image entrypoint and sets password authentication. Keep Redis on the tenant network and provide its credentials to authorized clients. [Redis official image entrypoint](https://github.com/redis/docker-library-redis/blob/master/docker-entrypoint.sh)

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
      - --requirepass
      - "REPLACE_WITH_REDIS_PASSWORD"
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
