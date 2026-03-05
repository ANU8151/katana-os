You are an expert Rust systems engineer.

We are building "IronKata" — a Talos Linux-inspired, immutable, API-driven OS written entirely in Rust.

Your task for this session is PART 11 of 12: NAS Integration.

Context: Parts 1-10 are complete. ironkata-storage manages local dm-crypt volumes
and virtiofsd file volumes. The StorageService gRPC returns unimplemented for NAS
operations. You are now implementing NAS attachment support inside ironkata-storage,
adding NFS v4.1, SMB/CIFS, and iSCSI as external storage backends per tenant.

Architecture overview:
  NAS volumes are external — IronKata mounts them on the host, then shares into
  the Dragonball microVM either via virtiofsd (NFS/SMB) or as a block device (iSCSI).
  NAS credentials (username/password, IQN secrets) are stored encrypted using the
  same TPM2 sealing from Part 7.
  Each NAS attachment is scoped to a tenant — cross-tenant NAS access is forbidden.
  NAS config is declared in tenant YAML under storage.nas[].

Deliverables for this session:

1. New files inside ironkata-storage/src/
   - src/nas/mod.rs
   - src/nas/nfs.rs
   - src/nas/smb.rs
   - src/nas/iscsi.rs
   - src/nas/secret.rs
   - src/nas/record.rs

2. src/nas/record.rs — NAS attachment records
   - enum NasType: Nfs, Smb, Iscsi
   - struct NasRecord:
       id: String                   — UUID v4
       name: String
       tenant: String
       nas_type: NasType
       config: NasConfig            — enum variant per type
       state: NasState
       attached_to: Vec<String>     — workload IDs
       created_at: DateTime<Utc>
       mount_point: Option<PathBuf> — host-side mount point (NFS/SMB)

   - enum NasConfig:
       Nfs(NfsConfig)
       Smb(SmbConfig)
       Iscsi(IscsiConfig)

   - struct NfsConfig:
       server: String               — IP or hostname
       export: String               — e.g. "/volume1/media"
       mount_path_in_vm: PathBuf    — where to mount inside the VM
       options: String              — e.g. "vers=4.1,sec=krb5"
       use_krb5: bool

   - struct SmbConfig:
       server: String
       share: String                — e.g. "backup"
       mount_path_in_vm: PathBuf
       domain: Option<String>
       credentials_secret: String   — name of sealed secret in store

   - struct IscsiConfig:
       portal: String               — "192.168.1.102:3260"
       iqn: String                  — target IQN
       lun: u32                     — LUN number (default 0)
       initiator_name: String       — IQN of this host (generated at first boot)
       credentials_secret: Option<String>  — CHAP secret name if auth required

   - enum NasState:
       Disconnected
       Connected { since: Instant }
       MountedOnHost { mount_point: PathBuf }
       AttachedToVm { workload_id: String }
       Failed(String)

   - struct NasStore (same pattern as VolumeStore):
       data_dir: PathBuf
       records: Arc<RwLock<HashMap<String, NasRecord>>>
         — key: "<tenant>/<name>"
   - impl NasStore: new, insert, update, remove, get, list_by_tenant
   - persistence: /var/lib/ironkata/tenants/<tenant>/nas/<name>.json

3. src/nas/secret.rs — encrypted NAS credentials
   - struct NasCredentials:
       username: String
       password: String             — zeroized on drop

   - impl Drop for NasCredentials:
       zeroize password field

   - struct SecretStore:
       data_dir: PathBuf            — /var/lib/ironkata/tenants/<tenant>/secrets/

   - impl SecretStore:
       pub async fn store_credentials(
           &self,
           secret_name: &str,
           tenant: &str,
           creds: &NasCredentials,
           cfg: &StorageConfig,
       ) -> Result<()>
         - serialize creds as JSON
         - seal via tpm::seal_key (treat JSON bytes as the "key")
         - write .priv and .pub to secrets dir
         - zeroize plaintext JSON bytes

       pub async fn load_credentials(
           &self,
           secret_name: &str,
           tenant: &str,
           cfg: &StorageConfig,
       ) -> Result<NasCredentials>
         - tpm::unseal_key for secret_name
         - deserialize JSON → NasCredentials
         - zeroize intermediate bytes

       pub fn secret_exists(&self, secret_name: &str, tenant: &str) -> bool
       pub async fn delete_secret(&self, secret_name: &str, tenant: &str) -> Result<()>

4. src/nas/nfs.rs — NFS v4.1 attachment
   - async fn mount_nfs(
       cfg: &NfsConfig,
       tenant: &str,
       mount_point: &Path,
     ) -> Result<()>
     - create mount_point: /run/ironkata/nas/<tenant>/<name>/
     - use nix::mount::mount() directly:
         source: Some("<server>:<export>")
         target: mount_point
         fstype: Some("nfs4")
         flags: MsFlags::MS_RDONLY if read_only, else empty
         data: Some(&cfg.options)   — e.g. "vers=4.1,sec=krb5,proto=tcp"
     - if use_krb5: verify /etc/krb5.keytab exists (Kerberos ticket required)
     - verify mount succeeded by statfs(mount_point)

   - async fn unmount_nfs(mount_point: &Path) -> Result<()>
     - nix::mount::umount2(mount_point, MntFlags::MNT_DETACH)
     - remove mount_point directory

   - async fn share_nfs_into_vm(
       mount_point: &Path,
       workload_id: &str,
       cfg: &StorageConfig,
     ) -> Result<PathBuf>
     - spawn virtiofsd sharing mount_point (reuse virtiofsd::spawn_virtiofsd)
     - return socket_path for passing to Dragonball as virtio-fs device

   - fn nfs_host_mount_point(tenant: &str, name: &str) -> PathBuf
     - /run/ironkata/nas/<tenant>/<name>/

5. src/nas/smb.rs — SMB/CIFS attachment
   - async fn mount_smb(
       cfg: &SmbConfig,
       creds: &NasCredentials,
       tenant: &str,
       mount_point: &Path,
     ) -> Result<()>
     - create mount_point: /run/ironkata/nas/<tenant>/<name>/
     - write credentials to /tmp/<uuid>/smb_creds with mode 0o400:
         username=<creds.username>
         password=<creds.password>
         domain=<cfg.domain or "">
     - use nix::mount::mount():
         source: Some("//<server>/<share>")
         target: mount_point
         fstype: Some("cifs")
         flags: MsFlags::empty()
         data: Some("credentials=/tmp/<uuid>/smb_creds,vers=3.0,uid=0,gid=0")
     - shred credentials file immediately after mount
     - zeroize creds.password after mount

   - async fn unmount_smb(mount_point: &Path) -> Result<()>
     - nix::mount::umount2(mount_point, MntFlags::MNT_DETACH)

   - async fn share_smb_into_vm(
       mount_point: &Path,
       workload_id: &str,
       cfg: &StorageConfig,
     ) -> Result<PathBuf>
     - same virtiofsd pattern as NFS

   - fn validate_smb_share_name(share: &str) -> Result<()>
     - reject names with path traversal (../ etc.)
     - reject empty names

6. src/nas/iscsi.rs — iSCSI block device attachment
   - async fn iscsi_discover(portal: &str) -> Result<Vec<String>>
     - run: iscsiadm -m discovery -t sendtargets -p <portal>
     - parse output: one IQN per line
     - return Vec<String> of discovered IQNs

   - async fn iscsi_login(
       cfg: &IscsiConfig,
       creds: Option<&NasCredentials>,
     ) -> Result<PathBuf>
     - if credentials: configure CHAP via iscsiadm node update
         iscsiadm -m node -T <cfg.iqn> -p <cfg.portal>
           --op=update -n node.session.auth.authmethod -v CHAP
         iscsiadm -m node -T <cfg.iqn> -p <cfg.portal>
           --op=update -n node.session.auth.username -v <username>
         (write password via stdin pipe, never in args)
     - login: iscsiadm -m node -T <cfg.iqn> -p <cfg.portal> --login
     - wait up to 10s for block device to appear:
         poll /dev/disk/by-path/ for device matching IQN
     - return block device path e.g. /dev/sdb

   - async fn iscsi_logout(cfg: &IscsiConfig) -> Result<()>
     - iscsiadm -m node -T <cfg.iqn> -p <cfg.portal> --logout

   - fn find_iscsi_device(iqn: &str, lun: u32) -> Option<PathBuf>
     - scan /dev/disk/by-path/ for link containing iqn + lun
     - resolve symlink → actual /dev/sdX path

   - fn generate_initiator_name() -> String
     - "iqn.2024-01.io.ironkata:node-<uuid>"
     - written to /etc/iscsi/initiatorname.iscsi at first boot

   - async fn attach_iscsi_to_vm(
       block_device: &Path,
       cfg: &StorageConfig,
     ) -> Result<()>
     - iSCSI block devices are attached to Dragonball as virtio-blk
     - return block_device path (caller passes to VM as block device)

7. src/nas/mod.rs — NasManager
   - struct NasManager:
       store: NasStore
       secret_store: SecretStore
       config: StorageConfig
       event_tx: broadcast::Sender<NasEvent>

   - enum NasEvent:
       Attached { tenant: String, name: String, nas_type: NasType }
       Detached { tenant: String, name: String }
       Failed    { tenant: String, name: String, reason: String }

   - impl NasManager:
       pub async fn new(cfg: StorageConfig) -> Result<Self>
         - load NasStore
         - load SecretStore
         - reconcile: re-mount any NAS in MountedOnHost state after reboot

       pub async fn attach_nas(
           &self,
           tenant: &str,
           record: NasRecord,
       ) -> Result<NasAttachResult>
         - enum NasAttachResult:
             SharedFs { socket_path: PathBuf }  — NFS or SMB via virtiofsd
             BlockDevice { path: PathBuf }       — iSCSI
         dispatch by nas_type:
           NasType::Nfs:
             1. mount_nfs(&nfs_cfg, tenant, &mount_point)
             2. share_nfs_into_vm(&mount_point, workload_id, &cfg)
             3. update record state = AttachedToVm
             4. return SharedFs { socket_path }
           NasType::Smb:
             1. secret_store.load_credentials(&smb_cfg.credentials_secret, tenant)
             2. mount_smb(&smb_cfg, &creds, tenant, &mount_point)
             3. share_smb_into_vm(&mount_point, workload_id, &cfg)
             4. return SharedFs { socket_path }
           NasType::Iscsi:
             1. if iscsi_cfg.credentials_secret.is_some():
                  secret_store.load_credentials(...)
             2. iscsi_login(&iscsi_cfg, creds.as_ref())
             3. block_device = find_iscsi_device(iqn, lun)
             4. update record state = AttachedToVm
             5. return BlockDevice { path: block_device }

       pub async fn detach_nas(&self, tenant: &str, name: &str) -> Result<()>
         dispatch by type:
           Nfs/Smb: stop virtiofsd → unmount host mount point
           Iscsi:   iscsi_logout

       pub async fn list_nas(&self, tenant: Option<&str>) -> Vec<NasRecord>

       pub async fn store_secret(
           &self,
           tenant: &str,
           secret_name: &str,
           username: &str,
           password: &str,
       ) -> Result<()>
         - create NasCredentials { username, password }
         - secret_store.store_credentials(...)
         - zeroize password immediately

       pub async fn reconcile(&self) -> Result<()>
         - for each record in store with state MountedOnHost:
             verify mount_point is actually mounted (statfs)
             if not: attempt re-mount
         - for each record in state AttachedToVm:
             verify virtiofsd handle alive (NFS/SMB)
             verify block device exists (iSCSI)

       pub fn subscribe(&self) -> broadcast::Receiver<NasEvent>

8. Update ironkata-storage/src/storage.rs — add NasManager to StorageManager
   - add nas_manager: NasManager field
   - implement attach_nas():
       parse NasRecord from AttachNasRequest proto
       call nas_manager.attach_nas(tenant, record)
   - implement detach_nas(): call nas_manager.detach_nas(tenant, name)
   - implement list_nas(): call nas_manager.list_nas(tenant)

9. Update ironkata-api/src/services/storage.rs — implement NAS gRPC methods
   - AttachNas:
       parse proto AttachNasRequest → NasRecord
       call storage_manager.attach_nas(tenant, record)
       return socket_path or block_device_path in response
   - DetachNas:
       call storage_manager.detach_nas(tenant, name)
   - Add ListNas RPC to proto/storage.proto and implement here

10. Add to ikata CLI (src/commands/storage.rs) — NAS secret management
    ikata storage secret add --tenant <name> --secret <name> --username <u> --password <p>
      - call new StorageService::StoreSecret RPC
      - --password reads from stdin if not provided (never from args in shell history)
    ikata storage secret list --tenant <name>
    ikata storage secret delete --tenant <name> --secret <name>
    Add StoreSecret, ListSecrets, DeleteSecret to proto/storage.proto

Rules:
- NFS mounting uses nix::mount::mount() directly — no Command::new("mount")
- SMB mounting also uses nix::mount::mount() — CIFS kernel module must be loaded
- iSCSI uses iscsiadm CLI — no open-iscsi FFI; parse output carefully
- Credentials (SMB password, CHAP secret) are zeroized immediately after use
- Temp files for SMB credentials use a unique /tmp/<uuid>/ dir, deleted via Drop guard
- NAS mounts are strictly per-tenant: mount_points under /run/ironkata/nas/<tenant>/
- Cross-tenant NAS sharing is forbidden: NasManager.attach_nas verifies tenant ownership
- iscsiadm password is passed via stdin pipe — never in command arguments
- iSCSI initiator name generated once at first boot and persisted to /etc/iscsi/initiatorname.iscsi
- Reconciliation on startup must be non-destructive: log failures, don't crash
- Every file must compile with: cargo check -p ironkata-storage
- Use thiserror for all error types, no unwrap() in production paths
- zeroize crate on all credential types
