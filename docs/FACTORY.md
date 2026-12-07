# Image factory

## Build the distribution

For local factory artifact generation, `make -C build factory-dist` first builds
the OS runtime binaries (`katana-machine`, `katana-network`, `katana-api`,
`katana-trustd`, and related boot services) and the standalone operator CLI.
It produces these files.

```text
build/dist/katana-qemu.iso
build/dist/katana-qemu.installer.oci.tar
build/dist/katana-metal.iso
build/dist/katana-metal.installer.oci.tar
build/dist/katana-{qemu,metal}-installer-public-key.hex
build/dist/katanactl
build/dist/katanactl.exe
```

`sudo make -C build factory-dist-raw` additionally writes
`build/dist/katana-qemu.raw.img` and `build/dist/katana-metal.raw.img`.
The Make targets use deterministic development signing keys by default; override
`FACTORY_SOURCE_SIGNING_KEY_HEX` and `FACTORY_OUTPUT_SIGNING_KEY_HEX` outside local testing.
`katanactl` is rebuilt by `factory-dist` as a standalone local artifact and can
be distributed fully through `make -C build katanactl-dist`; it is not part of
production ISO/rootfs media.

## Local development and release publishing

For local web-wizard development, use staged assets and the explicit in-process
imager fallback. This does not require access to the Docker daemon:

```bash
export KATANA_FACTORY_VERSIONS=v0.1.0
export KATANA_FACTORY_LOCAL_MODE=1
export KATANA_FACTORY_IMAGER_LOCAL=1
export KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX="$(cat build/_factory/assets/installer-public-key.hex)"
export KATANA_FACTORY_SIGNING_KEY_HEX="$(openssl rand -hex 32)"
cargo run -p katana-factory
```

Production Factory workers execute `katana-imager:<version>` containers and
must have permission to access their configured container runtime socket.

Production model builds run in a release-specific
`ghcr.io/anu8151/katana-imager:<version>` container. Publish it alongside the
base boot-assets image for each Katana release. `katana-factory
stage-base-assets` creates the signed kernel/initrd/rootfs/verity directory and
`Dockerfile.base` packages it as a normal Docker image. This release path builds
OS assets only; it skips UKI, ESP, and ISO packaging:

```bash
export CR_USER=anu8151
export CR_PAT='<GitHub classic PAT with write:packages>'
export FACTORY_SOURCE_SIGNING_KEY_HEX='<64 hex characters from release secret storage>'
make -C build factory-publish-release FACTORY_BASE_VERSION=v1.0.0
```

Use `make -C build factory-publish-base` to publish only
`ghcr.io/anu8151/katana:<version>`, or `make -C build factory-publish-imager`
to publish only the imager. Both targets use regular `docker push`. If Docker is
run through `sudo`, authenticate and publish through the same context:

```bash
printf '%s' "$CR_PAT" | sudo docker login ghcr.io -u "$CR_USER" --password-stdin
sudo docker push ghcr.io/anu8151/katana-imager:v1.0.0
```

Tagged CI builds publish the imager with the workflow `GITHUB_TOKEN`.
Override the image with
`KATANA_FACTORY_IMAGER_IMAGE_TEMPLATE=registry.example.com/katana/imager:{version}`.
The default base source is also versioned as `ghcr.io/anu8151/katana:{version}`;
override it with a fixed reference or a `{version}` template in
`KATANA_FACTORY_BASE_IMAGE`.
Use `KATANA_FACTORY_IMAGER_RUNTIME=podman` when required. Raw disk builds need
`KATANA_FACTORY_IMAGER_PRIVILEGED=1`. Local development and `make -C build
factory-dist` explicitly use `KATANA_FACTORY_IMAGER_LOCAL=1`.

## Installer OCI and factory flow

The factory binds outputs to a schematic, version, architecture, and platform. Artifact downloads are checked against signed factory attestations before serving. Installer images are published on demand through the OCI Distribution path `/v2/<platform>-installer/<schematic>/...`. `/v2/installer/<schematic>/...` is an alias for metal.
For node consumption, expose the factory OCI endpoint behind TLS (or a TLS-terminating reverse proxy) and set `KATANA_FACTORY_REGISTRY_HOST` to that externally reachable registry host. The node pulls anonymously. When `KATANA_FACTORY_AUTH_TOKEN` protects the factory, publish the installer OCI layout to a node-reachable registry that permits anonymous pulls. See [installer references and OTA](OPERATIONS.md#ab-ota-upgrades).

```bash
export KATANA_FACTORY_SIGNING_KEY_HEX='<factory-ed25519-private-key>'
export KATANA_FACTORY_VERIFY_PUBLIC_KEY_HEX='<factory-ed25519-public-key>'
export KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX='<base-installer-public-key>'
export KATANA_FACTORY_REGISTRY_HOST=factory.example.com
# Direct TLS listener (omit behind a TLS-terminating ingress)
export KATANA_FACTORY_TLS_CERT=/etc/katana-factory/tls.crt
export KATANA_FACTORY_TLS_KEY=/etc/katana-factory/tls.key
export KATANA_FACTORY_REQUIRE_HTTPS=1
# Protect API, UI, downloads, and OCI pulls. Health/readiness remain probeable.
export KATANA_FACTORY_AUTH_TOKEN='<long-random-bearer-token>'
export KATANA_FACTORY_RATE_LIMIT_PER_MINUTE=120
# Optional shared volume for multi-replica verified artifact cache.
export KATANA_FACTORY_OBJECT_STORE_DIR=/var/lib/katana-factory/artifacts
# Share registered schematics between replicas.
export KATANA_FACTORY_SCHEMATIC_STORE_DIR=/var/lib/katana-factory/schematics
# Optional S3-compatible cache. Requires the `aws` CLI and standard AWS credentials.
export KATANA_FACTORY_S3_BUCKET=katana-factory
export KATANA_FACTORY_S3_PREFIX=artifacts
export KATANA_FACTORY_S3_ENDPOINT=https://minio.example.com
# Optional OCI-backed schematic and verified artifact repositories. Requires `oras`.
export KATANA_FACTORY_OCI_SCHEMATIC_REPOSITORY=registry.example.com/katana/schematics
export KATANA_FACTORY_OCI_CACHE_REPOSITORY=registry.example.com/katana/cache
# Development registries only:
# export KATANA_FACTORY_OCI_PLAIN_HTTP=1
# Optional shared journal for build status across factory replicas.
export KATANA_FACTORY_JOB_STORE_DIR=/var/lib/katana-factory/jobs
export KATANA_FACTORY_JOB_LEASE_TTL_SECONDS=900
# Optional CDN overlay. Artifacts are verified locally before a 307 redirect.
export KATANA_FACTORY_CDN_BASE_URL=https://cdn.example.com/katana-factory
# Optional release channels. Channel names resolve to concrete versions before cache lookup.
export KATANA_FACTORY_CHANNELS=stable=v1.0.0,beta=v1.1.0-beta.1
cargo run -p katana-factory
```

Run the API examples from a separate shell after the factory is ready. Set
`KATANA_FACTORY_AUTH_TOKEN` there to the configured operator token.

```bash
curl -fsS https://factory.example.com/healthz
curl -fsS https://factory.example.com/readyz
curl -fsS https://factory.example.com/api/v1/catalog \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"

curl -sS -X POST https://factory.example.com/api/v1/schematics \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}" \
  -H 'content-type: application/json' \
  -d '{"architecture":"amd64","platform":"metal","boot_model":"uki-v1","customization":{"system_extensions":[],"kernel_args":[]}}'
# {"id":"<schematic-id>","installer_image":"factory.example.com/metal-installer/<schematic-id>:v1.0.0"}

SCHEMATIC_ID='<schematic-id>'
JOB_ID='<job-id>'
curl -fLO "https://factory.example.com/api/v1/image/${SCHEMATIC_ID}/v1.0.0/iso" \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"
curl -fsS "https://factory.example.com/api/v1/artifacts/${SCHEMATIC_ID}/v1.0.0/installer-oci" \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"
curl -fsS "https://factory.example.com/api/v1/boot-assets/${SCHEMATIC_ID}/v1.0.0" \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"

katanactl factory boot-assets "$SCHEMATIC_ID" v1.0.0 \
  --factory https://factory.example.com \
  --token "${KATANA_FACTORY_AUTH_TOKEN}"

katanactl factory submit-job "$SCHEMATIC_ID" v1.0.0 installer-oci \
  --factory https://factory.example.com \
  --token "${KATANA_FACTORY_AUTH_TOKEN}"

katanactl factory wait-job "$JOB_ID" \
  --factory https://factory.example.com \
  --timeout-secs 600 \
  --token "${KATANA_FACTORY_AUTH_TOKEN}"

katanactl factory download "$SCHEMATIC_ID" v1.0.0 iso \
  --factory https://factory.example.com \
  --output katana-metal.iso \
  --token "${KATANA_FACTORY_AUTH_TOKEN}"

katanactl --format json factory schematic-template \
  --version v1.0.0 \
  --platform metal \
  --extension katana/network-tools \
  > schematic.json

curl -sS -X POST https://factory.example.com/api/v1/jobs \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}" \
  -H 'content-type: application/json' \
  -d '{"schematic_id":"<schematic-id>","version":"v1.0.0","format":"installer-oci"}'
# Poll GET /api/v1/jobs/<job-id> until status is completed or failed.
```

Set `KATANA_FACTORY_COSIGN_PUBLIC_KEY` to additionally require cosign signatures when the factory pulls base or extension images.
The factory serializes concurrent builds for the same schematic and format, verifies persisted schematic hashes on lookup, and returns JSON errors for API and registry failures. `/readyz` and `/api/v1/catalog` expose artifact cache, CDN, channel, Ed25519, and cosign state so CI/CD can assert the release pipeline before publishing.
Behind a TLS-terminating ingress, omit `KATANA_FACTORY_TLS_CERT`/`KATANA_FACTORY_TLS_KEY`, set `KATANA_FACTORY_TRUST_FORWARDED_PROTO=1`, and preserve `X-Forwarded-Proto: https`.

Talos-compatible discovery and download routes are also available:

```bash
export KATANA_FACTORY_VERSIONS=v1.0.0,v1.1.0 # optional; otherwise registry tags are discovered
SCHEMATIC_ID='<schematic-id>'
curl -fsS https://factory.example.com/versions
curl -fsS https://factory.example.com/version/v1.0.0/extensions/official
curl -fsS "https://factory.example.com/image/${SCHEMATIC_ID}/v1.0.0/manifest.json"
curl -fLO "https://factory.example.com/image/${SCHEMATIC_ID}/v1.0.0/metal-amd64.iso"
curl -fsS "https://factory.example.com/pxe/${SCHEMATIC_ID}/v1.0.0/metal-amd64"
docker pull "factory.example.com/metal-installer/${SCHEMATIC_ID}:v1.0.0"
```

Schematics are version-independent: the schematic ID hashes customization,
architecture, platform, and boot model but excludes the legacy `base_version`
field. Select the release in image, PXE, OCI tag, and async-job requests.
When `KATANA_FACTORY_CHANNELS` is set, requests for `stable`, `beta`, or
`latest` resolve to concrete versions before manifest generation, installer OCI
publication, and remote cache reads/writes.

Versioned extension and overlay catalogs are JSON files under
`build/_factory/catalog/<version>/extensions.json` and `overlays.json`. Override
the root with `KATANA_FACTORY_CATALOG_DIR`. Configure
`KATANA_FACTORY_SECUREBOOT_SIGNING_CERT` and
`KATANA_FACTORY_COSIGN_SIGNING_PUBLIC_KEY_FILE` to expose the public enrollment
and OCI verification endpoints. Set `KATANA_FACTORY_SECUREBOOT_SIGNING_KEY` to
emit signed UKI, Secure Boot ISO, and enrollment ISO variants. Set
`KATANA_FACTORY_COSIGN_SIGNING_KEY` as well
to emit and verify detached cosign signatures for generated factory blobs.
Mirror base OCI images and catalog extension/overlay references into an air-gapped
registry with `hack/mirror-factory-artifacts.sh <source> <destination> <version>...`.
Run `hack/test-factory-registry.sh` to validate OCI push/pull against a disposable
local registry before deploying registry-backed persistence.

## Release smoke checks

```bash
# Against a deployed factory, verify readyz/catalog supply-chain state and channel metadata.
FACTORY_URL=https://factory.example.com \
FACTORY_TOKEN="${KATANA_FACTORY_AUTH_TOKEN}" \
CHANNEL=stable \
hack/smoke-factory-infra.sh

# Add SCHEMATIC_ID and BUILD=1 to force a channel build/download smoke.
FACTORY_URL=https://factory.example.com \
FACTORY_TOKEN="${KATANA_FACTORY_AUTH_TOKEN}" \
SCHEMATIC_ID='<schematic-id>' \
CHANNEL=stable \
FORMAT=iso \
BUILD=1 \
hack/smoke-factory-infra.sh
```
