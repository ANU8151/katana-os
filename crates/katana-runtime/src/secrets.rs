//! Only references and rotation metadata enter desired state and containerd.
//! PID1 mounts /run as tmpfs. Refuse to stage on a persistent filesystem.
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use katana_proto::workload::SecretMount;
use katana_secrets::secret::WorkloadSecrets;
use nix::sys::statfs::{statfs, TMPFS_MAGIC};
use rustix::process::{Gid, Uid};
use uuid::Uuid;

use crate::error::Result;
use crate::vm::MicroVm;

pub(crate) const ROOT: &str = "/run/katana/secrets";

pub(crate) fn source(id: Uuid, index: usize) -> PathBuf {
    Path::new(ROOT).join(id.to_string()).join(index.to_string())
}

fn private_root(root: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(root)?;
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o777 != 0o700
        || statfs(root).map_err(io::Error::from)?.filesystem_type() != TMPFS_MAGIC
    {
        return Err(io::Error::other("secret staging requires private tmpfs"));
    }
    Ok(())
}

// Truncate before unlink so an outstanding bind or open descriptor also loses
// its data. The private parent is owned by the runtime, never by the file UID.
fn erase(dir: &Path) -> io::Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("invalid secret staging directory"));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let path = entry.path();
            fs::set_permissions(&path, Permissions::from_mode(0o600))?;
            OpenOptions::new()
                .write(true)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(&path)?
                .set_len(0)?;
        }
        fs::remove_file(entry.path())?;
    }
    fs::remove_dir(dir)
}

pub(crate) fn cleanup(id: Uuid) -> io::Result<()> {
    erase(&Path::new(ROOT).join(id.to_string()))
}

pub(crate) fn reconcile(root: &Path, live: &std::collections::HashSet<String>) -> io::Result<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    private_root(root)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if Uuid::parse_str(&id).is_ok() && !live.contains(&id) {
            erase(&entry.path())?;
        }
    }
    Ok(())
}

/// Armed until containerd has successfully started the task. Dropping the
/// launch future (including timeout or cancellation) removes partial writes.
pub(crate) struct Staging {
    dir: PathBuf,
    armed: bool,
}

impl Staging {
    fn new(root: &Path, id: Uuid) -> io::Result<Self> {
        private_root(root)?;
        let dir = root.join(id.to_string());
        erase(&dir)?;
        DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self { dir, armed: true })
    }

    fn write(&self, index: usize, binding: &SecretMount, value: &[u8]) -> io::Result<()> {
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.dir.join(index.to_string()))?;
        file.write_all(value)?;
        if binding.uid != 0 || binding.gid != 0 {
            rustix::fs::fchown(
                &file,
                Some(Uid::from_raw(binding.uid)),
                Some(Gid::from_raw(binding.gid)),
            )?;
        }
        file.set_permissions(Permissions::from_mode(binding.permissions()))
    }

    pub(crate) fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.armed {
            if let Err(error) = erase(&self.dir) {
                tracing::warn!(%error, "could not clear partial secret staging");
            }
        }
    }
}

pub(crate) async fn stage(vm: &mut MicroVm, store: &WorkloadSecrets) -> Result<Staging> {
    katana_proto::workload::validate_secret_mounts(&vm.secrets)
        .map_err(crate::error::KatanaRuntimeError::InvalidWorkload)?;
    let staging = Staging::new(Path::new(ROOT), super::runtime::workload_uuid(&vm.id)?)?;
    let mut versions = Vec::with_capacity(vm.secrets.len());
    for (index, binding) in vm.secrets.iter().enumerate() {
        let (version, bytes) = store
            .unseal(&vm.tenant, &vm.workload_name, &binding.name)
            .await?;
        staging.write(index, binding, &bytes)?;
        versions.push(version);
    }
    vm.secret_versions = versions;
    Ok(staging)
}

pub(crate) async fn current(vm: &MicroVm, store: &WorkloadSecrets) -> bool {
    if vm.secrets.len() != vm.secret_versions.len() {
        return false;
    }
    let Ok(id) = super::runtime::workload_uuid(&vm.id) else {
        return false;
    };
    for (index, binding) in vm.secrets.iter().enumerate() {
        let version = store
            .version(&vm.tenant, &vm.workload_name, &binding.name)
            .await;
        if version.as_ref().ok() != vm.secret_versions.get(index) || !source(id, index).is_file() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn tmpfs_staging_erases_partial_writes_and_reconciles_only_orphans() {
        let root = tempfile::tempdir_in("/dev/shm").unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
        let id = Uuid::new_v4();
        let binding = SecretMount {
            name: "test".into(),
            ..Default::default()
        };
        let stage = Staging::new(root.path(), id).unwrap();
        assert_eq!(stage.dir.metadata().unwrap().mode() & 0o777, 0o700);
        let bytes = [0xff, 0x00, 0x42, 0x0a, 0x20];
        stage.write(0, &binding, &bytes).unwrap();
        let path = stage.dir.join("0");
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o444);
        assert!(fs::read(&path).unwrap() == bytes);
        if !rustix::process::geteuid().is_root() {
            assert_eq!(
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        let handle = File::open(&path).unwrap();
        drop(stage);
        assert!(!path.parent().unwrap().exists());
        assert_eq!(handle.metadata().unwrap().len(), 0);

        let live = Staging::new(root.path(), id).unwrap();
        live.write(0, &binding, &bytes).unwrap();
        live.commit();
        let orphan = Staging::new(root.path(), Uuid::new_v4()).unwrap();
        orphan.write(1, &binding, &bytes).unwrap();
        let orphan_dir = orphan.dir.clone();
        orphan.commit();
        reconcile(root.path(), &HashSet::from([id.to_string()])).unwrap();
        assert!(!orphan_dir.exists());
        assert!(path.exists());
        reconcile(root.path(), &HashSet::new()).unwrap();
        assert!(!path.parent().unwrap().exists());
    }
}
