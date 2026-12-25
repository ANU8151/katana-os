# Troubleshooting

Record the release and the last stage that succeeded before collecting logs.
Use the [operations troubleshooting table](OPERATIONS.md#troubleshooting) to
check common causes.

| Stage | Evidence to collect |
| --- | --- |
| ISO boot | ISO filename and checksum, UEFI and Secure Boot settings, and the serial log or a VGA screenshot showing the last boot messages. |
| Install or reboot | The target disk and controller, install error, and boot messages after selecting the installed disk. |
| Runtime API | The result of `machine phase`, the `machine diagnostics` output, and `machine boot-status` for slot or reboot issues. |
| Kata workload | The workload name or ID, image tag, a minimal redacted Stack, and relevant `katana-api` or `containerd` logs. |

See [node inspection](OPERATIONS.md#inspect-a-node) for the exact CLI commands.
If the API is unreachable, use the console and include the connection error.
`journalctl` output applies to a Linux hypervisor host with journald. Katana OS
exposes supervised service logs through `katanactl machine logs`.

Use the [tester guide](https://github.com/ANU8151/katana-os/blob/main/CONTRIBUTING.md#report-results) to report the issue.
Include only relevant, redacted logs and configuration snippets.
