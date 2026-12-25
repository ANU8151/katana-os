# Katana OS

Katana OS runs OCI workloads in isolated microVMs on an immutable Linux host.
Use `katanactl` over mutual TLS to install a node, deploy a Stack, and inspect
workloads. Production images omit SSH and a host shell.

[Install Katana OS](QUICKSTART.md){ .md-button .md-button--primary }
[Hyper-V quickstart](hyper-v-quickstart.md){ .md-button }

## Deploy your first workload

1. [Install and connect](QUICKSTART.md#install-and-connect). Verify the node reaches `Running` and save the generated client configuration.
2. [Write a Compose Stack](STACK_SPEC.md). Declare a tenant, a workload image, and any ports or storage the application needs.
3. [Check workload status and logs](OPERATIONS.md#workload-output-and-logs). If startup fails, follow the [troubleshooting guide](TROUBLESHOOTING.md).

## Test the installed node

Run the [Hyper-V lab](hyper-v-quickstart.md#7-deploy-postgresql-and-verify-secret-injection) to create a sealed password, attach an encrypted disk and verify the same PostgreSQL row after a guest shutdown. For Linux operators, start with the [Bash deployment](secrets.md#launch-postgresql-with-one-binding) and continue with the [read-back test](volumes.md#verify-persistence).

## Choose where application data lives

| Need | Use |
| --- | --- |
| Give a process a password at startup | [A TPM2-backed file under `/run/secrets/`](secrets.md) |
| Keep database files across workload replacements | [An encrypted volume](volumes.md) |
| Roll out an OS image and retain a bootable fallback | [Atomic A/B updates](OPERATIONS.md#ab-ota-upgrades) |

## Understand the node

Kata Containers 4.5.0 and the Dragonball VMM give each microVM its own guest
kernel. Read the [architecture overview](ARCHITECTURE.md) for the boot sequence
and the [security guide](SECURITY.md) for measured boot, attestation, and access
control. The [CLI reference](CLI.md) lists commands and flags by resource.
