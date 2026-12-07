#!/bin/sh
set -eu

for command in docker oras curl; do
    command -v "${command}" >/dev/null 2>&1 || {
        echo "${command} is required" >&2
        exit 1
    }
done

name="katana-factory-registry-test-$$"
port="${KATANA_FACTORY_TEST_REGISTRY_PORT:-5001}"
tmp="$(mktemp -d)"
cleanup() {
    docker rm -f "${name}" >/dev/null 2>&1 || true
    rm -rf "${tmp}"
}
trap cleanup EXIT INT TERM

docker run -d --rm --name "${name}" -p "${port}:5000" registry:2 >/dev/null
until curl -fsS "http://127.0.0.1:${port}/v2/" >/dev/null; do sleep 1; done

printf 'schematic\n' > "${tmp}/schematic.json"
oras push --plain-http "127.0.0.1:${port}/katana/schematics:test" "${tmp}/schematic.json"
mkdir "${tmp}/restore"
oras pull --plain-http "127.0.0.1:${port}/katana/schematics:test" -o "${tmp}/restore"
cmp "${tmp}/schematic.json" "${tmp}/restore/schematic.json"

printf 'artifact\n' > "${tmp}/artifact.bin"
oras push --plain-http "127.0.0.1:${port}/katana/cache:test" "${tmp}/artifact.bin"
curl -fsS "http://127.0.0.1:${port}/v2/katana/cache/tags/list" | grep -q '"test"'

echo "factory registry integration harness passed"
