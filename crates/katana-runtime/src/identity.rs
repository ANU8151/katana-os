use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use containerd_client::types::Mount;
use nix::mount::{mount, umount, umount2, MntFlags, MsFlags};
use oci_spec::runtime::{Capability, User};
use rustix::fs::{chownat, fstat, mkdirat, openat2, AtFlags, FileType, Mode, OFlags, ResolveFlags};
use rustix::process::{Gid, Uid};
use serde::{Deserialize, Serialize};

use crate::error::{KatanaRuntimeError, Result};

fn process_user(uid: u32, gid: u32) -> User {
    let mut user = User::default();
    user.set_uid(uid).set_gid(gid);
    user
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct CapabilityChanges {
    pub add: Vec<String>,
    pub drop: Vec<String>,
}

fn user_parts(spec: &str) -> Result<(&str, Option<&str>)> {
    let (user, group) = spec
        .split_once(':')
        .map_or((spec, None), |(user, group)| (user, Some(group)));
    for name in std::iter::once(user).chain(group) {
        if name.is_empty()
            || name.contains([':', '/', '\0'])
            || name.chars().any(char::is_whitespace)
            || (name.bytes().all(|byte| byte.is_ascii_digit()) && numeric_id(name).is_none())
        {
            return Err(KatanaRuntimeError::InvalidWorkload(format!(
                "invalid OCI user {spec:?}"
            )));
        }
    }
    Ok((user, group))
}

pub(crate) fn validate_user(user: &str) -> Result<()> {
    if !user.is_empty() {
        user_parts(user)?;
    }
    Ok(())
}

fn numeric_id(value: &str) -> Option<u32> {
    value.parse::<u32>().ok().filter(|id| *id != u32::MAX)
}

pub(crate) fn prepare_process_rootfs(spec: &str, cwd: &Path, mounts: &[Mount]) -> Result<User> {
    let (user, group) = if spec.is_empty() {
        ("0", Some("0"))
    } else {
        user_parts(spec)?
    };
    let numeric_user = numeric_id(user)
        .zip(group.and_then(numeric_id))
        .map(|(uid, gid)| process_user(uid, gid));
    if cwd == Path::new("/") {
        if let Some(user) = numeric_user {
            return Ok(user);
        }
    }

    // Containerd's overlay snapshotter returns a single overlay or bind mount.
    // Read the merged snapshot so whiteouts and symlinks obey image semantics.
    let [layer] = mounts else {
        return Err(KatanaRuntimeError::ContainerdApi(
            "expected one rootfs mount from the overlayfs snapshotter".into(),
        ));
    };
    let dir = tempfile::Builder::new()
        .prefix("katana-image-rootfs-")
        .tempdir()?;
    let root_path = dir.path().join("root");
    std::fs::create_dir(&root_path)?;
    let (flags, options) = if layer.r#type == "bind" {
        (MsFlags::MS_BIND, String::new())
    } else {
        (
            if cwd == Path::new("/") {
                MsFlags::MS_RDONLY
            } else {
                MsFlags::empty()
            } | MsFlags::MS_NOSUID
                | MsFlags::MS_NODEV
                | MsFlags::MS_NOEXEC,
            layer
                .options
                .iter()
                .filter(|opt| !matches!(opt.as_str(), "ro" | "rw"))
                .cloned()
                .collect::<Vec<_>>()
                .join(","),
        )
    };
    mount(
        Some(layer.source.as_str()),
        &root_path,
        Some(layer.r#type.as_str()),
        flags,
        (!options.is_empty()).then_some(options.as_str()),
    )
    .map_err(io::Error::from)?;
    let result = (|| {
        let root = File::open(&root_path)?;
        let user = match numeric_user {
            Some(user) => user,
            None => {
                let passwd = if numeric_id(user).is_none() || group.is_none() {
                    read_account_file(&root, "etc/passwd")?
                } else {
                    String::new()
                };
                let groups = if group.is_some_and(|name| numeric_id(name).is_none()) {
                    read_account_file(&root, "etc/group")?
                } else {
                    String::new()
                };
                lookup_user(user, group, &passwd, &groups)?
            }
        };
        if cwd != Path::new("/") {
            ensure_working_dir(&root, cwd, &user).map_err(|error| {
                KatanaRuntimeError::InvalidWorkload(format!(
                    "prepare image WorkingDir {}: {error}",
                    cwd.display()
                ))
            })?;
        }
        Ok(user)
    })();
    if let Err(error) = umount(&root_path) {
        if umount2(&root_path, MntFlags::MNT_DETACH).is_err() {
            // Do not let TempDir descend into the mounted container filesystem.
            let _ = dir.keep();
        }
        return Err(io::Error::from(error).into());
    }
    result
}

fn ensure_working_dir(root: &File, cwd: &Path, user: &User) -> io::Result<()> {
    use rustix::io::Errno;

    // Scope symlink resolution to the snapshot, including absolute symlinks.
    let open_dir = |path: &Path| {
        openat2(
            root,
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        )
    };
    match open_dir(cwd) {
        Ok(_) => return Ok(()),
        Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }

    let mut path = PathBuf::from("/");
    for component in cwd.components().skip(1) {
        let parent = path.clone();
        path.push(component.as_os_str());
        match open_dir(&path) {
            Ok(_) => {}
            Err(Errno::NOENT) => {
                let Component::Normal(name) = component else {
                    return Err(Errno::NOENT.into());
                };
                let parent = open_dir(&parent)?;
                mkdirat(&parent, name, Mode::from_bits_truncate(0o755))?;
                if user.uid() != 0 || user.gid() != 0 {
                    chownat(
                        &parent,
                        name,
                        Some(Uid::from_raw(user.uid())),
                        Some(Gid::from_raw(user.gid())),
                        AtFlags::SYMLINK_NOFOLLOW,
                    )?;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn read_account_file(root: &File, path: &str) -> Result<String> {
    let fd = match openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(String::new()),
        Err(error) => return Err(io::Error::from(error).into()),
    };
    if FileType::from_raw_mode(fstat(&fd).map_err(io::Error::from)?.st_mode)
        != FileType::RegularFile
    {
        return Err(KatanaRuntimeError::InvalidWorkload(format!(
            "image {path} is not a regular file"
        )));
    }
    use std::os::fd::AsRawFd;
    const MAX_ACCOUNT_FILE: u64 = 1024 * 1024;
    let mut content = Vec::new();
    File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?
        .take(MAX_ACCOUNT_FILE + 1)
        .read_to_end(&mut content)?;
    if content.len() as u64 > MAX_ACCOUNT_FILE {
        return Err(KatanaRuntimeError::InvalidWorkload(format!(
            "image {path} exceeds 1 MiB"
        )));
    }
    Ok(String::from_utf8_lossy(&content).into_owned())
}

fn lookup_user(user: &str, group: Option<&str>, passwd: &str, groups: &str) -> Result<User> {
    let uid = numeric_id(user);
    let account = passwd
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            fields.next()?;
            Some((
                name,
                numeric_id(fields.next()?)?,
                numeric_id(fields.next()?)?,
            ))
        })
        .find(|(name, id, _)| uid.map_or(*name == user, |uid| *id == uid));
    let uid = uid.or(account.map(|(_, id, _)| id)).ok_or_else(|| {
        KatanaRuntimeError::InvalidWorkload(format!("user {user:?} not found in image /etc/passwd"))
    })?;
    let gid = match group {
        None => account.map_or(0, |(_, _, gid)| gid),
        Some(group) => numeric_id(group)
            .or_else(|| {
                groups.lines().find_map(|line| {
                    let mut fields = line.split(':');
                    (fields.next()? == group).then_some(())?;
                    fields.next()?;
                    numeric_id(fields.next()?)
                })
            })
            .ok_or_else(|| {
                KatanaRuntimeError::InvalidWorkload(format!(
                    "group {group:?} not found in image /etc/group"
                ))
            })?,
    };
    Ok(process_user(uid, gid))
}

pub(crate) fn normalize_capability(value: &str) -> Result<Capability> {
    let upper = value.to_ascii_uppercase();
    let name = upper.strip_prefix("CAP_").unwrap_or(&upper);
    name.parse().map_err(|_| {
        KatanaRuntimeError::InvalidWorkload(format!("unknown Linux capability {value:?}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_directory_is_created_inside_the_snapshot() -> Result<()> {
        let image = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let root = File::open(image.path())?;
        std::fs::create_dir(image.path().join("data"))?;
        std::os::unix::fs::symlink("/data", image.path().join("work"))?;
        std::os::unix::fs::symlink(outside.path(), image.path().join("escape"))?;

        ensure_working_dir(&root, Path::new("/work/subdir"), &User::default())?;
        assert!(image.path().join("data/subdir").is_dir());
        assert!(ensure_working_dir(&root, Path::new("/escape/subdir"), &User::default()).is_err());
        assert!(!outside.path().join("subdir").exists());
        Ok(())
    }

    #[test]
    fn resolves_numeric_and_named_users_against_image_accounts() -> Result<()> {
        let passwd = "postgres:x:70:99:Postgres:/var/lib/postgresql:/bin/sh\napp:x:1000:2500::/:/sbin/nologin";
        let group = "operators:x:3000:";
        assert_eq!(
            lookup_user("postgres", None, passwd, group)?,
            process_user(70, 99)
        );
        assert_eq!(
            lookup_user("1000", None, passwd, group)?,
            process_user(1000, 2500)
        );
        assert_eq!(
            lookup_user("1000", Some("operators"), passwd, group)?,
            process_user(1000, 3000)
        );
        assert_eq!(
            lookup_user("1234", None, passwd, group)?,
            process_user(1234, 0)
        );
        assert!(lookup_user("missing", None, passwd, group).is_err());
        assert!(validate_user("1000:").is_err());
        assert!(validate_user("4294967295").is_err());
        assert_eq!(
            prepare_process_rootfs("1000:1001", Path::new("/"), &[])?,
            process_user(1000, 1001)
        );
        Ok(())
    }
}
