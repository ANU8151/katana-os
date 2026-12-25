# Katana OS on Hyper-V

This walkthrough creates a single Generation 2 virtual machine, installs Katana
from its signed maintenance ISO, removes the ISO and verifies the installed node
and its workloads. Run the PowerShell commands on the Windows Hyper-V host. All
operations inside Katana use the console dashboard or `katanactl` over the API.

## 1. Prepare the Windows host

Use an x64 Windows Pro/Enterprise or Windows Server host with Hyper-V enabled.
Enable hardware virtualization in the host firmware. Kata runs nested Linux
micro-VMs and needs the host to expose CPU virtualization extensions to the
Katana VM. On Intel, Hyper-V nesting requires VT-x/EPT and Windows 10 or Windows
Server 2016 or later. On AMD Ryzen/EPYC, use Windows 11 or Windows Server 2022
or later. Check the supported VM configuration versions and processor
requirements in Microsoft's [nested virtualization guide](https://learn.microsoft.com/en-us/virtualization/hyper-v-on-windows/user-guide/enable-nested-virtualization).

If Hyper-V is missing, enable it from Windows Features or use the command for
your host edition in administrator PowerShell. On Windows 10/11, enable the
optional feature.

```powershell
Enable-WindowsOptionalFeature -Online -FeatureName Microsoft-Hyper-V -All
```

On Windows Server, install the Hyper-V role and management tools.

```powershell
Install-WindowsFeature -Name Hyper-V -IncludeManagementTools -Restart
```

Restart the host if prompted. See Microsoft's
[Hyper-V installation guide](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/get-started/Install-Hyper-V).

Download both of the following amd64 artifacts from the
[Katana OS releases](https://github.com/ANU8151/katana-os/releases).

- `katana-metal.iso`
- `katanactl.exe` (extract the Windows amd64 release archive if needed)

Use a release with the Hyper-V Shutdown IC support and boot identity dashboard.
For local testing, build matching artifacts on Linux using
`make -C build factory-dist` and copy `build/dist/katana-metal.iso` and
`build/dist/katanactl.exe` to Windows. See [factory builds](FACTORY.md#build-the-distribution)
for prerequisites and signing.

Choose a new VM name and a directory for its VHDX. Adjust the variables in the
following administrator PowerShell commands to match your host.

```powershell
$Vm = "Katana-Node-01"
$Lab = "C:\Katana"
$Iso = Join-Path $Lab "katana-metal.iso"
$Ctl = Join-Path $Lab "katanactl.exe"
$VmRoot = Join-Path $Lab "VMs"
$Vhd = Join-Path $VmRoot "$Vm.vhdx"

& $Ctl --version
Get-FileHash -Algorithm SHA256 $Iso
Get-VMSwitch | Format-Table Name, SwitchType
```

Compare the ISO's SHA-256 against the checksum supplied with its release, when
available. Use an external virtual switch with DHCP, a reachable gateway and
DNS. In Hyper-V Manager, use **Virtual Switch Manager** to create an external
switch bound to the appropriate physical network adapter if one is needed.
Creating an external switch can briefly interrupt the host's network connection.
Use a trusted provisioning network where the operator workstation can reach
the guest directly. If using the Default
Switch, account for its NAT and potentially changing DHCP addresses. A DHCP
reservation is preferable because the runtime endpoint is part of the node's
TLS identity.

## 2. Create the virtual machine

Use a dedicated empty disk. The following allocations are a starting point for
the two-workload lab in this guide.

| Setting | Value |
| --- | --- |
| Generation | 2 (UEFI) |
| vCPUs | 4 |
| RAM | 8 GiB, fixed allocation |
| Disk | New 64 GiB VHDX, SCSI |
| Network | Reachable virtual switch |
| Secure Boot | Off for the standard Katana ISO |
| Nested virtualization | Enabled |
| Virtual TPM | Enabled for TPM-backed features |
| Integration Services | Operating system shutdown enabled |

To create it in Hyper-V Manager, choose **New → Virtual Machine**, use the
settings above, create the VHDX and select the ISO under installation options.
Finish the wizard with the VM off. Under **Security**, clear Enable Secure Boot
and enable the Trusted Platform Module. Under **Firmware**, move the hard drive
above the DVD. Under **Integration Services**, enable Operating system shutdown.
Run the `Set-VMProcessor` command below for nested virtualization before starting
the GUI-created VM, then continue with the configuration checks and boot steps.

For VM creation from PowerShell, replace `External` with the actual switch name
from `Get-VMSwitch`. Choose an unused VM name and VHDX path before running the
creation commands.

```powershell
$Switch = "External"
New-Item -ItemType Directory -Path $VmRoot -Force | Out-Null
New-VM -Name $Vm -Generation 2 -MemoryStartupBytes 8GB -Path $VmRoot `
    -SwitchName $Switch -NewVHDPath $Vhd -NewVHDSizeBytes 64GB
Set-VMMemory -VMName $Vm -DynamicMemoryEnabled $false -StartupBytes 8GB
Set-VMProcessor -VMName $Vm -Count 4 -ExposeVirtualizationExtensions $true
Set-VMKeyProtector -VMName $Vm -NewLocalKeyProtector
Enable-VMTPM -VMName $Vm
Enable-VMIntegrationService -VMName $Vm -Name "Shutdown"
Set-VMFirmware -VMName $Vm -EnableSecureBoot Off
Add-VMDvdDrive -VMName $Vm -Path $Iso

$Disk = Get-VMHardDiskDrive -VMName $Vm
$DVD = Get-VMDvdDrive -VMName $Vm
Set-VMFirmware -VMName $Vm -BootOrder $Disk, $DVD

Get-VMProcessor -VMName $Vm | Format-List Count, ExposeVirtualizationExtensions
Get-VMMemory -VMName $Vm | Format-List Startup, DynamicMemoryEnabled
Get-VMIntegrationService -VMName $Vm
Get-VMNetworkAdapter -VMName $Vm | Format-Table SwitchName, MacAddress
Get-VMFirmware -VMName $Vm
```

The disk-first order lets the empty VHDX fall through to the DVD at the first
boot and lets the installed disk boot after the installer reboots. The ISO
remains attached throughout installation. If necessary, temporarily place the
DVD first while the VM is off. Hyper-V Manager exposes these settings in the
VM's **Firmware**, **Security**, **Memory**, **Processor**, **SCSI Controller**
and **Integration Services** panes. Enable nested virtualization with
`Set-VMProcessor` while the VM is off even if you create the VM in the GUI.
See [firmware settings](https://learn.microsoft.com/en-us/powershell/module/hyper-v/set-vmfirmware),
[virtual TPM](https://learn.microsoft.com/en-us/powershell/module/hyper-v/enable-vmtpm)
and [integration services](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/manage/manage-hyper-v-integration-services).

```powershell
Start-VM -Name $Vm
vmconnect.exe localhost $Vm
```

Use the VM console to watch boot progress. The dashboard will reach
`STAGE Maintenance`. It displays the IP address and gateway. Press **3** to view
the Storage tab and confirm the intended 64 GiB disk is present. For a single
Hyper-V SCSI disk, the usual Linux device name is `sda` (`/dev/sda`). Confirm
the device and capacity before proceeding.

## 3. Generate the node configuration

Use the maintenance IP displayed on the console. The following address is an
example. Replace it with the actual IP, preferably reserved for the VM using
its network adapter MAC address. CA discovery needs TCP 50000, maintenance
configuration needs TCP 50001, and the installed runtime API uses TCP 50051.

```powershell
$VM_IP = "192.168.1.50"
$InstallDisk = "/dev/sda"
$Cluster = "katana-hyperv"
$ConfigDir = Join-Path $Lab $Cluster
$MachineConfig = Join-Path $ConfigDir "machineconfig.yaml"
$KatanaConfig = Join-Path $ConfigDir "kataconfig"
$MaintenanceCA = Join-Path $ConfigDir "node-ca.crt"

Test-NetConnection -ComputerName $VM_IP -Port 50000
Test-NetConnection -ComputerName $VM_IP -Port 50001

& $Ctl gen config $Cluster "https://${VM_IP}:50051" `
    --hostname "katana-node-01" --install-disk $InstallDisk --output $ConfigDir
```

The command generates `machineconfig.yaml` with the desired configuration and
runtime CA, and `kataconfig` with the endpoint and operator mTLS credentials.
Generate the files once, keep both private, and reuse them after reboots.
Protect any copy of the files as a credential.

The install target is the **whole disk to erase**. The generated config should
contain `machine.install.disk: /dev/sda` for this example. Keep the installer
image field unset to use the signed offline payload carried by the ISO. Review
the generated network configuration and adjust `machine.network.nameservers`
and `machine.time.servers` if your network requires internal DNS or NTP servers.
Preserve the generated PKI and the API endpoint/SANs. For other installer
sources, see [factory installation](QUICKSTART.md#install-from-a-factory-registry).

## 4. Install Katana OS

Fetch the node's temporary maintenance CA.

```powershell
& $Ctl machine bootstrap --node $VM_IP --out $MaintenanceCA
```

Compare the returned SHA-256 CA fingerprint with the temporary maintenance TLS
fingerprint shown on the VM console at boot. Confirm it through a trusted
channel before submitting MachineConfig. The maintenance CA is separate from
the CA in the generated runtime configuration.

**Installation erases the selected VHDX.** Check the VM name, disk device and
capacity again. Then apply the generated MachineConfig using the verified CA.

```powershell
& $Ctl --ca $MaintenanceCA apply-config --node $VM_IP --file $MachineConfig
```

On an isolated trusted provisioning network, the alternative first-use flow is
`& $Ctl apply-config --insecure --node $VM_IP --file $MachineConfig` in place of
the pinned-CA command. It discovers and trusts the temporary CA for this
request. See [maintenance trust](SECURITY.md#maintenance-trust).

The installer verifies the signed manifest and payload, writes GPT partitions
for EFI, both root and verity slots, META, STATE and EPHEMERAL, persists
MachineConfig and reboots. Watch the console through `Installing` and the
automatic reboot. A successful apply-config response means the install has
been queued. Wait for the installer to complete its disk writes. Keep the VM
running and the ISO attached through this stage.

## 5. Remove the ISO and boot the installed disk

With the disk-first boot order, the machine should enter `STAGE Running` after
the install reboot. Check the runtime endpoint with `machine phase`.

```powershell
& $Ctl --config $KatanaConfig machine phase
```

If the dashboard instead returns to Maintenance, it may have booted the ISO
again. Confirm the installer had completed and rebooted. Use the console
dashboard's **q** key to request a graceful shutdown and wait for the VM to turn
off. Complete the DVD removal steps below, then boot the disk. If installation
failed, keep the ISO attached and inspect the console logs before retrying.

When the installed node is Running, request a clean shutdown through its
authenticated API and wait until Hyper-V reports `Off`. The CLI's `--force`
option skips its interactive confirmation.

```powershell
& $Ctl --config $KatanaConfig machine shutdown --force
Get-VM -Name $Vm | Format-Table Name, State, Status
```

While the VM is off, the following commands eject the installation media,
prioritize the VHDX and start the VM again.

```powershell
Get-VMDvdDrive -VMName $Vm | Set-VMDvdDrive -Path $null
Set-VMFirmware -VMName $Vm -FirstBootDevice (Get-VMHardDiskDrive -VMName $Vm)
Get-VMDvdDrive -VMName $Vm | Format-List Path
Start-VM -Name $Vm
```

The GUI equivalent is **Settings → SCSI Controller → DVD Drive → None**,
followed by **Firmware** with the hard drive first. See [DVD media ejection](https://learn.microsoft.com/en-us/powershell/module/hyper-v/set-vmdvddrive).

Wait for `Running` on the console again and check TCP 50051. The DVD path should
be empty and the node should boot from the installed disk. If DHCP assigned a
different address, restore the configured reservation or use a reachable
address present in the node certificate's SANs.

```powershell
Test-NetConnection -ComputerName $VM_IP -Port 50051
& $Ctl --config $KatanaConfig machine phase
& $Ctl --config $KatanaConfig machine version
& $Ctl --config $KatanaConfig machine boot-status
```

Keep using `--config $KatanaConfig` for runtime management.

## 6. Verify the installed system

Run the node diagnostics and inventory commands after the ISO-free boot.

```powershell
& $Ctl --config $KatanaConfig machine diagnostics
& $Ctl --config $KatanaConfig machine service-list
& $Ctl --config $KatanaConfig machine platform
& $Ctl --config $KatanaConfig machine security
& $Ctl --config $KatanaConfig machine mounts
& $Ctl --config $KatanaConfig get disks
& $Ctl --config $KatanaConfig network list
& $Ctl --config $KatanaConfig machine net-stats
& $Ctl --config $KatanaConfig gateway status
& $Ctl --config $KatanaConfig machine logs --tail 100
```

| Check | Expected result |
| --- | --- |
| Dashboard | Running, OS version, actual slot and first eight characters of the rootfs SHA-256 when available. For example, `Katana v0.1.1 [Slot B · d30e4b2e]`. |
| A/B boot | Fresh install boots A. Wait for health-policy confirmation, then expect the active and last boot slot to agree, `Boot Confirmed yes`, zero boot attempts, EFI and META available, and populated factory hashes. |
| Rootfs and storage | Verified, read-only SquashFS root from the installed slot, plus persistent STATE and writable operational data mounts. |
| Network | IPv4 address, gateway and working DNS. |
| Services | API, networking, trustd, containerd and gateway running. Review failed services and health diagnostics. |
| Virtualization | Dashboard `HW Accel` or `Nested Compat`, with KVM available in `machine platform`. Microsoft DMI may be classified as Azure by platform detection on an on-premises Hyper-V VM. |
| Security | TPM present when vTPM is enabled, authenticated mTLS API, and Secure Boot off for the standard ISO as configured. |
| Gateway | eBPF loaded. Review diagnostics/logs if unavailable. |

If the dashboard displays `runc Fallback`, workload tests may still run with
native container isolation. Resolve nested virtualization before treating them as
Kata micro-VM validation. A successful TPM presence check also needs separate
[measured-boot verification](SECURITY.md#measured-boot-and-attestation) for
TPM-backed attestation.

For a live view of metrics or logs, run either command and press Ctrl+C when
finished.

```powershell
& $Ctl --config $KatanaConfig machine stats
& $Ctl --config $KatanaConfig machine logs --service katana-api --tail 100 --follow
```

## 7. Deploy PostgreSQL and verify secret injection

Use the installed disk, a working vTPM and an unused tenant. The guest needs DNS and outbound access to pull images. The lab uses Kata Containers 4.5.0, Dragonball and containerd runtime `io.containerd.kata.v2`. Keep this PowerShell session open for the persistence checks. The separate nginx workload exercises published TCP 8080. PostgreSQL stays on the tenant network.

### Create the tenant and seal the password

The instructions below assume steps 1–6 configured `$Ctl`, `$KatanaConfig`, `$VM_IP`, `$Vm` and `$ConfigDir`. If reconnecting, check the endpoint first.

```powershell
if (!(Test-Path $Ctl) -or !(Test-Path $KatanaConfig)) { throw "Set paths from steps 1 and 3" }
if (!(Test-NetConnection -ComputerName $VM_IP -Port 50051 -InformationLevel Quiet)) { throw "Check node address or firewall" }
& $Ctl --config $KatanaConfig machine version
```

```powershell
$Tenant = "hyperv-smoke"
$Stack = Join-Path $ConfigDir "pg-secret-test.yaml"
$TenantFile = Join-Path $ConfigDir "tenant.yaml"
Get-VMProcessor -VMName $Vm | Select-Object ExposeVirtualizationExtensions
& $Ctl --config $KatanaConfig machine security
& $Ctl --config $KatanaConfig tenant list
```

Check for TPM availability and exposed CPU extensions. If `hyperv-smoke` already exists, choose a new name now. Start with a new database volume.

```powershell
@"
name: $Tenant
max_vcpus: 4
max_memory_mb: 4096
max_storage_gib: 16
"@ | Set-Content -Path $TenantFile -Encoding ascii

& $Ctl --config $KatanaConfig tenant create --file $TenantFile
if ($LASTEXITCODE -ne 0) { throw "Check tenant creation" }
& $Ctl --config $KatanaConfig secret create --tenant $Tenant --name pg-test-pass --workloads pg-secret-test
if ($LASTEXITCODE -ne 0) { throw "Check TPM2 and tenant access" }
& $Ctl --config $KatanaConfig secret list --tenant $Tenant
```

Enter a unique lab password once at the hidden prompt. The secret exists before its consumer, so **WORKLOADS** can be blank here. Keep the same vTPM and STATE partition through the restart.

### Write pg-secret-test.yaml and apply it

The volume declaration creates an encrypted two-GiB block volume. The mount points at the data directory. `PGDATA` uses a child directory so the ext4 root can retain `lost+found`. Put the secret name on the PostgreSQL workload. Compose derives a new policy for its references when a matching policy is absent.

```powershell
@"
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: $Tenant
  max_vcpus: 4
  max_memory_mb: 4096
  max_storage_gib: 16
volumes:
  - name: pgdata
    type: block
    size_gib: 2
    encrypted: true
    lock_to_state: true
workloads:
  - name: web
    image: docker.io/library/nginx:alpine
    ports: ["8080:80/tcp"]
    resources:
      vcpus: 1
      memory_mb_min: 256
      memory_mb_max: 256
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
"@ | Set-Content -Path $Stack -Encoding ascii

& $Ctl --config $KatanaConfig compose up --file $Stack
if ($LASTEXITCODE -ne 0) { throw "Check Stack validation and authorization" }
& $Ctl --config $KatanaConfig storage volume list --tenant $Tenant
& $Ctl --config $KatanaConfig get Volume pgdata
& $Ctl --config $KatanaConfig secret list --tenant $Tenant
& $Ctl --config $KatanaConfig workload list --tenant $Tenant
```

The API accepts desired state before image pulls and micro-VM startup finish. Repeat the list commands. Use these acceptance criteria.

| Output | Pass condition |
| --- | --- |
| `storage volume list` | Use `get Volume pgdata` to record the ID for `pgdata`. Verify block type, size and encryption. |
| `secret list` | `NAME` is `pg-test-pass` and `WORKLOADS` includes `pg-secret-test`. The binding can appear before the guest is ready. |
| `workload list` | Both rows reach `Running` in `STATE`. Record `ID`. Check `VSOCK CID` where available and confirm guest virtualization on the node. |
| PostgreSQL logs | Wait for the final `database system is ready to accept connections` after initialization. |

```powershell
& $Ctl --config $KatanaConfig workload logs --tenant $Tenant pg-secret-test --tail 200
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- uname -r
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- test -s /run/secrets/pg-test-pass
if ($LASTEXITCODE -ne 0) { throw "Guest secret missing or empty" }
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- stat -c "%a %u:%g" /run/secrets/pg-test-pass
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- pg_isready -U katana -d testdb
```

Expect `444 0:0` and `accepting connections`. Use the separate [non-root read and write-denial test](secrets.md#verify-exact-bytes-as-an-unprivileged-reader) for an exact byte check using a public fixture. Keep the database value out of the console. The log line `database system is ready to accept connections` and the final readiness probe should agree. The [secrets guide](secrets.md) also covers credential rotation and TCP authentication.

### HTTP, workload execution, logs and metrics

```powershell
$HttpUrl = "http://${VM_IP}:8080/"
(Invoke-WebRequest -UseBasicParsing -Uri $HttpUrl -TimeoutSec 10).StatusCode

& $Ctl --config $KatanaConfig workload exec --tenant $Tenant web -- nginx -v
& $Ctl --config $KatanaConfig workload logs --tenant $Tenant web --tail 50
& $Ctl --config $KatanaConfig workload stats --tenant $Tenant web --interval 2
```

Expect HTTP 200 and nginx version output. Press Ctrl+C to exit live stats.
Generate additional HTTP requests from a second PowerShell window and check
that traffic and resource counters update.

### Gateway policy test

Verify the published HTTP port can be blocked and restored by the gateway. This
rule applies only to ingress TCP 8080 for the dedicated test tenant.

```powershell
$RuleFile = Join-Path $ConfigDir "drop-web.yaml"
@"
tenant: $Tenant
direction: ingress
action: drop
proto: tcp
port_range: 8080
priority: 10
"@ | Set-Content -Path $RuleFile -Encoding ascii

& $Ctl --config $KatanaConfig gateway rules add --file $RuleFile
& $Ctl --config $KatanaConfig gateway rules list --tenant $Tenant
Test-NetConnection -ComputerName $VM_IP -Port 8080 -InformationLevel Quiet
& $Ctl --config $KatanaConfig gateway status
```

Expect a drop rule in the list, a failed TCP connection (`False`) and eBPF
gateway counters reflecting the blocked traffic. Copy the rule ID from the list
or the add command, then pass it to the removal command.

```powershell
$RuleId = Read-Host "Enter the test drop rule ID"
& $Ctl --config $KatanaConfig gateway rules remove $RuleId
(Invoke-WebRequest -UseBasicParsing -Uri $HttpUrl -TimeoutSec 10).StatusCode
```

HTTP should return 200 again.

### Write a database marker

Check the active directory and save a marker unique to this run. Its value is public test data. These commands use local SQL sockets. They test guest execution and database state. The PostgreSQL image can allow local connections through trust authentication.

```powershell
$Marker = Get-Random -Minimum 100000 -Maximum 999999
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- psql -U katana -d testdb -tAc "SHOW data_directory"
$Write = "CREATE TABLE IF NOT EXISTS persistence_test (value integer PRIMARY KEY); INSERT INTO persistence_test VALUES ($Marker);"
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- psql -U katana -d testdb -v ON_ERROR_STOP=1 -c $Write
if ($LASTEXITCODE -ne 0) { throw "Marker insert failed" }

function Test-KatanaData {
    $Query = "SELECT value FROM persistence_test WHERE value = $Marker"
    $Value = & $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- psql -U katana -d testdb -tAc $Query
    if ($LASTEXITCODE -ne 0 -or ($Value -join "").Trim() -ne "$Marker") {
        throw "Expected the original marker $Marker"
    }
    "Persistence check passed for $Marker"
}

Test-KatanaData
$Before = ((& $Ctl --config $KatanaConfig --format json workload list --tenant $Tenant) -join "`n") | ConvertFrom-Json
$DbId = ($Before | Where-Object { $_.name -eq "pg-secret-test" }).id
$WebId = ($Before | Where-Object { $_.name -eq "web" }).id
if (-not $DbId -or -not $WebId) { throw "Missing workload IDs" }
```

Require `/var/lib/postgresql/data/pgdata` and a successful marker read. During recovery **only call `Test-KatanaData`**. Repeating the insert would invalidate the test.

## 8. Verify shutdown, start and persistence

Keep the Stack deployed and the ISO detached. First run the Hyper-V shutdown test, then the optional API shutdown and reboot checks. After **each** start, run the acceptance checks below.

### Check the installed node after each start

Wait for the API to return. If TCP fails, verify the dashboard IP and the switch before retrying. The controller restores desired workloads asynchronously. Allow image and encrypted storage recovery to finish.

```powershell
Test-NetConnection -ComputerName $VM_IP -Port 50051
& $Ctl --config $KatanaConfig machine phase
& $Ctl --config $KatanaConfig machine boot-status
& $Ctl --config $KatanaConfig workload list --tenant $Tenant
& $Ctl --config $KatanaConfig secret list --tenant $Tenant
& $Ctl --config $KatanaConfig storage volume list --tenant $Tenant
& $Ctl --config $KatanaConfig get Volume pgdata
```

After both workloads reach `Running`, run these **read-only checks** before reapplying the Stack.

```powershell
$After = ((& $Ctl --config $KatanaConfig --format json workload list --tenant $Tenant) -join "`n") | ConvertFrom-Json
if (($After | Where-Object { $_.name -eq "pg-secret-test" }).id -ne $DbId -or
    ($After | Where-Object { $_.name -eq "web" }).id -ne $WebId) {
    throw "Workload identity changed after restart"
}
& $Ctl --config $KatanaConfig workload logs --tenant $Tenant pg-secret-test --tail 200
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- test -r /run/secrets/pg-test-pass
if ($LASTEXITCODE -ne 0) { throw "Secret binding failed after restart" }
& $Ctl --config $KatanaConfig workload exec --tenant $Tenant pg-secret-test -- test -s /var/lib/postgresql/data/pgdata/PG_VERSION
if ($LASTEXITCODE -ne 0) { throw "Check volume and PGDATA" }
Test-KatanaData
(Invoke-WebRequest -UseBasicParsing -Uri $HttpUrl -TimeoutSec 10).StatusCode
```

Require the same volume ID, the original marker, HTTP 200, the restored secret binding and a readable file in the new guest. Host tmpfs is recreated on boot. This tests fresh access to the sealed secret. In the latest boot's logs look for `Skipping initialization` and `database system is ready to accept connections`. First deployment can also log a temporary server startup and shutdown. Compare timestamps and look for an orderly `database system is shut down` message when prior logs are available. An unexpected new `initdb` warrants a mount check before further writes.

After completing all cycles, reapply the identical file. Expect unchanged workloads and volume.

```powershell
& $Ctl --config $KatanaConfig compose up --file $Stack
```

### Hyper-V Shutdown Integration Service

With both workloads running, inspect the host integration service and the
guest's kernel log.

```powershell
Get-VMIntegrationService -VMName $Vm -Name "Shutdown"
& $Ctl --config $KatanaConfig machine dmesg --tail 5000 | Select-String "hv_utils|Shutdown IC"
```

Use a Katana kernel with built-in `hv_utils` and the `/sbin/poweroff` applet.
Look for the utility driver registration and `Shutdown IC version` negotiation
in the guest boot log.
The expected path is the VMBus Shutdown IC, Linux orderly power-off, and PID 1's
graceful workload drain. The service must be enabled in Hyper-V.

In Hyper-V Manager select the VM and choose **Action → Shut Down...**. The
following PowerShell command requests the same guest shutdown.

```powershell
Stop-VM -Name $Vm
Get-VM -Name $Vm | Format-Table Name, State, Status
if ((Get-VM -Name $Vm).State -ne 'Off') { throw "Wait for guest shutdown" }
```

Wait for `Off`. Use the console log to check for a graceful shutdown request,
successful workload drain and service shutdown. Start the VM again.

```powershell
Start-VM -Name $Vm
```

Run the [post-start checks](#check-the-installed-node-after-each-start). The SQL row, workload IDs and HTTP port
must survive this Hyper-V-initiated shutdown. Use the guest shutdown action
throughout this test. **Turn Off**, `Stop-VM -TurnOff` and Hyper-V's forced
shutdown option can interrupt the guest's filesystem and workload shutdown.
[Hyper-V shutdown service](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/integration-services).

### API shutdown

Repeat the poweroff test using Katana's API-based shutdown.

```powershell
& $Ctl --config $KatanaConfig machine shutdown --force
Get-VM -Name $Vm | Format-Table Name, State, Status
```

Wait for `Off` before using `Start-VM -Name $Vm`. Repeat the persistence checks
again. In the VM console, Ctrl+Alt+Delete (VMConnect can send the key
combination) should be ignored on the updated guest while workloads are
running. Verify that SQL and HTTP still work after sending it.

### Optional guest reboot

After the shutdown test succeeds, exercise the reboot path too.

```powershell
& $Ctl --config $KatanaConfig machine reboot --force
```

Wait for the node to return and repeat the same read-back tests with the original marker.

## 9. Clean up the test Stack

**This deletes the test workloads, tenant, declared volume and database data.**
Only run this after all persistence checks are complete and when you no longer
need the test data.

```powershell
& $Ctl --config $KatanaConfig workload delete pg-secret-test --tenant $Tenant
& $Ctl --config $KatanaConfig secret delete --tenant $Tenant --name pg-test-pass
& $Ctl --config $KatanaConfig compose down --file $Stack
& $Ctl --config $KatanaConfig tenant list
& $Ctl --config $KatanaConfig workload list
```

The installed OS and its generated mTLS context remain available for future
deployments. See the [Stack specification](STACK_SPEC.md) for more examples and
[operations guide](OPERATIONS.md#ab-ota-upgrades) for signed A/B upgrades.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| Black console or ISO does not boot | Generation 2, Secure Boot disabled for the standard ISO, correct ISO path and DVD in the boot order. |
| Maintenance IP absent or inaccessible | VM switch attachment, DHCP, gateway, firewall and TCP 50000/50001 reachability. Read the address from the dashboard. |
| Wrong disk or no install target | Attach a dedicated writable VHDX over SCSI and check device name and size in the dashboard Storage tab. |
| Installation completed but Maintenance returns | Confirm the install reboot completed, shut down the live boot and remove the ISO with the VHDX first in the firmware boot order. |
| Runtime TLS connection fails | Boot from disk, use the generated `kataconfig`, preserve the configured endpoint and address reservation, and check TCP 50051. |
| Workloads fail to start | Check dashboard VIRT status, `machine platform`, API and containerd logs. Verify nested virtualization, available RAM and registry access. |
| `initdb` complains about a nonempty directory or `lost+found` | Use the child `PGDATA` from step 7. Inspect existing data before switching directories. |
| Password file missing | Check the exact tenant, `WORKLOADS`, the policy and the spelling of `POSTGRES_PASSWORD_FILE`. Inspect the startup error for a TPM unseal failure. |
| Permission denied on the secret | Check mode and ownership with `stat`. The default `0444` supports non-root readers. The mount is read-only. Use the binding's UID, GID and mode overrides to select a different reader. |
| Alpine reports `no usable system locales were found` or `no valid system locales were found` | Inspect the following log lines. When readiness and the SQL checks succeed, the locale warning is incidental. Choose an image with the required locale for locale-sensitive applications. |
| PostgreSQL volume inaccessible after power cycle | Check STATE/operational mounts, volume state and workload logs. Reuse the original MachineConfig and Stack. Avoid recreating the volume with different parameters. |
| HTTP port unreachable | Ensure web is Running, check gateway status and rules, and test TCP 8080 from the operator host. |
| Hyper-V reports Failed to stop | Confirm Shutdown integration service is enabled and the installed kernel includes `CONFIG_HYPERV_UTILS=y` (check dmesg). Use the updated kernel/rootfs and verify the guest graceful poweroff path with `machine shutdown`. |

Collect a support bundle from the running node if needed.

```powershell
& $Ctl --config $KatanaConfig machine support-bundle --output (Join-Path $ConfigDir "support-bundle.json")
```

Additional details are in [troubleshooting](TROUBLESHOOTING.md) and the
[CLI reference](CLI.md). Keep the original generated configuration files and
credential material private.
