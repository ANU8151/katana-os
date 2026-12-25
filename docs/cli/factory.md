# Image factory

These commands use the factory HTTP API directly. The template is local. Use the [factory guide](../FACTORY.md) to operate the service. Replace example URLs and the version with values from your deployment. When required, provide credentials outside your command history.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [factory.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/factory.rs).

## `katanactl factory`

Image Factory discovery and artifact metadata.

```text
katanactl factory [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`factory catalog`](factory.md#katanactl-factory-catalog) | Show factory catalog: formats, architectures, platforms, and boot models |
| [`factory versions`](factory.md#katanactl-factory-versions) | List versions published by the factory |
| [`factory boot-assets`](factory.md#katanactl-factory-boot-assets) | Fetch the boot-assets manifest for a schematic/version pair |
| [`factory artifact`](factory.md#katanactl-factory-artifact) | Fetch metadata for one generated artifact and its sibling artifact matrix |
| [`factory create-schematic`](factory.md#katanactl-factory-create-schematic) | Register a schematic JSON document and print its content-addressed contract |
| [`factory submit-job`](factory.md#katanactl-factory-submit-job) | Submit an asynchronous factory build job |
| [`factory job`](factory.md#katanactl-factory-job) | Show an asynchronous factory build job |
| [`factory wait-job`](factory.md#katanactl-factory-wait-job) | Wait for an asynchronous factory build job to finish |
| [`factory download`](factory.md#katanactl-factory-download) | Download a generated factory artifact to disk |
| [`factory schematic-template`](factory.md#katanactl-factory-schematic-template) | Generate a schematic document locally |

```bash
katanactl factory --help
katanactl factory help catalog
```

**Check:** The help screen lists the children and their usage. Start with catalog and versions. Create a schematic, record its ID, submit a build and poll the job ID until successful. For downloads, match the original schematic, version and format.

## `katanactl factory catalog`

Show factory catalog: formats, architectures, platforms, and boot models.

```text
katanactl factory catalog [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory catalog --factory https://factory.example.com
```

**Check:** Verify advertised formats, architectures, platforms and boot models. An HTTP authentication error requires the appropriate factory credential. Use catalog values when choosing a build target.

## `katanactl factory versions`

List versions published by the factory.

```text
katanactl factory versions [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory versions --factory https://factory.example.com
```

**Check:** Read the VERSION column. Use a listed concrete version with your schematic. The local template version default does not select the newest release.

## `katanactl factory boot-assets`

Fetch the boot-assets manifest for a schematic/version pair.

```text
katanactl factory boot-assets [OPTIONS] <SCHEMATIC_ID> <VERSION>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SCHEMATIC_ID>` | — | string · positional | yes | — | Content ID from schematic registration. |
| `<VERSION>` | — | string · positional | yes | — | Published OS version, including the leading v. |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory boot-assets "${SCHEMATIC_ID:?set schematic ID}" v1.0.0 --factory https://factory.example.com
```

**Check:** Verify the boot asset paths, URLs, installer image and verification material for that exact ID and release. Verify the public key before using it for disk installation.

## `katanactl factory artifact`

Fetch metadata for one generated artifact and its sibling artifact matrix.

```text
katanactl factory artifact [OPTIONS] <SCHEMATIC_ID> <VERSION> <FORMAT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SCHEMATIC_ID>` | — | string · positional | yes | — | Content ID from schematic registration. |
| `<VERSION>` | — | string · positional | yes | — | Published OS version, including the leading v. |
| `<FORMAT>` | — | string · positional | yes | — | Factory format such as iso or installer-oci. |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory artifact "${SCHEMATIC_ID:?set schematic ID}" v1.0.0 iso --factory https://factory.example.com
```

**Check:** Inspect the selected format, metadata and verification state. This reads the artifact contract. Use download when you need the binary.

## `katanactl factory create-schematic`

Register a schematic JSON document and print its content-addressed contract.

```text
katanactl factory create-schematic [OPTIONS] --file <FILE>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--file <FILE>` | — | path | yes | — | Schematic JSON document. |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory create-schematic --file lab-schematic.json --factory https://factory.example.com
```

**Check:** Copy the returned schematic ID and keep the original JSON. The CLI reads a JSON document. A malformed file fails before submission. Registering different content can produce a new ID.

## `katanactl factory submit-job`

Submit an asynchronous factory build job.

```text
katanactl factory submit-job [OPTIONS] <SCHEMATIC_ID> <VERSION> <FORMAT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SCHEMATIC_ID>` | — | string · positional | yes | — | Content ID from schematic registration. |
| `<VERSION>` | — | string · positional | yes | — | Published OS version, including the leading v. |
| `<FORMAT>` | — | string · positional | yes | — | Factory format such as iso or installer-oci. |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory submit-job "${SCHEMATIC_ID:?set schematic ID}" v1.0.0 iso --factory https://factory.example.com
```

**Check:** Save the job ID and status. A successful submission queues work. Follow that ID instead of submitting the same build repeatedly.

## `katanactl factory job`

Show an asynchronous factory build job.

```text
katanactl factory job [OPTIONS] <JOB_ID>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<JOB_ID>` | — | string · positional | yes | — | ID returned on job submission. |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory job "${JOB_ID:?set the factory job ID}" --factory https://factory.example.com
```

**Check:** Verify the job ID, status and error or artifact information. A missing job often means the ID came from a different factory.

## `katanactl factory wait-job`

Wait for an asynchronous factory build job to finish.

```text
katanactl factory wait-job [OPTIONS] <JOB_ID>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<JOB_ID>` | — | string · positional | yes | — | ID returned on job submission. |
| `--timeout-secs <TIMEOUT_SECS>` | — | u64 | no | `300` | Maximum number of seconds to wait. At least 1 is used. |
| `--interval-secs <INTERVAL_SECS>` | — | u64 | no | `2` | Polling interval in seconds. At least 1 is used. |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory wait-job "${JOB_ID:?set the factory job ID}" --factory https://factory.example.com \
  --timeout-secs 600 --interval-secs 5
```

**Check:** Read the final status even when the process succeeds. Failure and cancellation count as terminal results. The polling loop clamps each duration to at least one second. Timeout stops local waiting.

## `katanactl factory download`

Download a generated factory artifact to disk.

```text
katanactl factory download [OPTIONS] <SCHEMATIC_ID> <VERSION> <FORMAT>
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<SCHEMATIC_ID>` | — | string · positional | yes | — | Content ID from schematic registration. |
| `<VERSION>` | — | string · positional | yes | — | Published OS version, including the leading v. |
| `<FORMAT>` | — | string · positional | yes | — | Factory format such as iso or installer-oci. |
| `--output <OUTPUT>` | `-o` | path | no | `derived filename` | Download path. Parent directories are created as needed. |
| `--force` | — | bool | no | `false` | Permit overwriting the destination. |
| `--factory <FACTORY>` | — | string | no | `http://localhost:8080` | Base URL of the image factory. |
| `--token <TOKEN>` | — | string | no | unset | Factory bearer credential. Falls back to `KATANA_FACTORY_AUTH_TOKEN` on authenticated requests. |

```bash
katanactl factory download "${SCHEMATIC_ID:?set schematic ID}" v1.0.0 iso --output ./lab.iso \
  --factory https://factory.example.com
```

**Check:** Success prints a destination path. Existing files require the force option. Compare the download digest to your trusted release metadata before booting.

## `katanactl factory schematic-template`

Generate a schematic document locally.

```text
katanactl factory schematic-template [OPTIONS]
```

| Argument or option | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `--version <VERSION>` | — | string | no | `v0.1.0` | Base release version. |
| `--architecture <ARCHITECTURE>` | — | string | no | `amd64` | Target CPU architecture. |
| `--platform <PLATFORM>` | — | string | no | `metal` | Target platform from the catalog. |
| `--extension <EXTENSIONS>` | — | string (repeat) | no | empty list | System extension to include. |
| `--kernel-arg <KERNEL_ARGS>` | — | string (repeat) | no | empty list | Extra kernel argument. |
| `--machine-config <MACHINE_CONFIG>` | — | path | no | unset | Read the MachineConfig file and embed its text. |
| `--oci-src <OCI_SRC>` | — | string | no | unset | OCI source reference for the schematic. |

```bash
katanactl factory schematic-template --version v1.0.0 --architecture amd64 --platform metal > lab-schematic.json
```

**Check:** Inspect the generated JSON for base version, platform, architecture, boot model and customization. Repeated lists are trimmed and normalized. MachineConfig file contents become part of the schematic. Remove credentials before sharing or registering it.
