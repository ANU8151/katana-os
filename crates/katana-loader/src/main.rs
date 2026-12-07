//! Katana loader — Talos-style initrd entry point.
//!
//! Compiled as a static musl binary; replaces the busybox shell script.
//! Responsibilities (in order):
//!   1. Mount pseudo-filesystems (proc / sysfs / devtmpfs / devpts)
//!   2. Discover live ISO payloads (or installed slot devices) and set up loop devices
//!   3. Create dm-verity device /dev/mapper/katana-rootfs via DM ioctls
//!   4. Create /dev/kvm node if missing
//!   5. Bring loopback interface up
//!   6. switch_root → /usr/local/bin/katana-machine
//!
//! All drivers (loop, squashfs, dm-verity, virtio, KVM) are compiled directly
//! into the monolithic kernel — no module loading (.ko) required.
#![allow(unsafe_code)] // initrd: raw Linux syscalls only, no std runtime

use std::ffi::CString;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::io::AsRawFd as _;
use std::path::Path;
use std::time::{Duration, Instant};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const DISCOVERY_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DISCOVERY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const LIVE_MEDIA_MOUNTPOINT: &str = "/mnt/katana-boot-media";

// ── Logging ───────────────────────────────────────────────────────────────────

fn log(msg: &str) {
    // /dev/kmsg broadcasts to ALL consoles (tty1 AND ttyS0 simultaneously).
    // Falls back to /dev/console before devtmpfs is mounted (first log call).
    let kmsg_line = format!("<6>katana-loader: {msg}\n");
    if let Ok(mut f) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = f.write_all(kmsg_line.as_bytes());
    } else if let Ok(mut f) = fs::OpenOptions::new().write(true).open("/dev/console") {
        let _ = writeln!(f, "katana-loader: {msg}");
    }
}

fn fatal(msg: &str) -> ! {
    log(&format!("FATAL: {msg}"));
    unsafe { libc::sync() };
    loop {
        unsafe { libc::sleep(60) };
    }
}

fn cstring(value: &str) -> std::io::Result<CString> {
    CString::new(value).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("string contains interior NUL: {value:?}"),
        )
    })
}

// ── Pseudo-filesystem mounts ──────────────────────────────────────────────────

fn mount_pseudo() {
    for (src, dst, fstype) in [
        ("proc", "/proc", "proc"),
        ("sysfs", "/sys", "sysfs"),
        ("devtmpfs", "/dev", "devtmpfs"),
        ("devpts", "/dev/pts", "devpts"),
        ("tmpfs", "/run", "tmpfs"),
    ] {
        let _ = fs::create_dir_all(dst);
        let Ok(src_c) = cstring(src) else {
            log(&format!("mount {dst}: invalid source"));
            continue;
        };
        let Ok(dst_c) = cstring(dst) else {
            log(&format!("mount {dst}: invalid target"));
            continue;
        };
        let Ok(fs_c) = cstring(fstype) else {
            log(&format!("mount {dst}: invalid fstype"));
            continue;
        };
        unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                fs_c.as_ptr(),
                0,
                std::ptr::null(),
            );
        }
    }
    // devtmpfs may not populate /dev/mapper — create the directory.
    let _ = fs::create_dir_all("/dev/mapper");
}

// ── losetup ──────────────────────────────────────────────────────────────────

const LOOP_CTL_GET_FREE: libc::Ioctl = 0x4C82_u32 as libc::Ioctl;
const LOOP_SET_FD: libc::Ioctl = 0x4C00_u32 as libc::Ioctl;
const LOOP_CLR_FD: libc::Ioctl = 0x4C01_u32 as libc::Ioctl;

/// Attach `image_path` to a free loop device; return the loop device path.
fn losetup(image_path: &str) -> std::io::Result<String> {
    let ctrl = fs::File::open("/dev/loop-control")?;
    let free_num = unsafe {
        let ret = libc::ioctl(ctrl.as_raw_fd(), LOOP_CTL_GET_FREE, 0i32);
        if ret < 0 {
            return Err(std::io::Error::last_os_error());
        }
        ret as u32
    };
    let loop_path = format!("/dev/loop{free_num}");
    if !Path::new(&loop_path).exists() {
        let path_c = cstring(&loop_path)?;
        let dev = libc::makedev(7, free_num as _);
        unsafe {
            libc::mknod(path_c.as_ptr(), libc::S_IFBLK | 0o660, dev);
        }
    }
    let image = fs::File::open(image_path)?;
    let loopdev = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&loop_path)?;
    let ret = unsafe { libc::ioctl(loopdev.as_raw_fd(), LOOP_SET_FD, image.as_raw_fd()) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(loop_path)
}

fn detach_loop(loop_path: &str) {
    if let Ok(loopdev) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(loop_path)
    {
        unsafe {
            libc::ioctl(loopdev.as_raw_fd(), LOOP_CLR_FD, 0i32);
        }
    }
}

// ── Device Mapper (dm-verity) ioctls ─────────────────────────────────────────
//
// We implement just the three DM ioctls needed to create a verity device:
//   DM_DEV_CREATE   → allocate /dev/mapper/<name>
//   DM_TABLE_LOAD   → load the verity target table
//   DM_DEV_SUSPEND  → activate (unsuspend) the device
//
// All three use struct dm_ioctl (312 bytes) from linux/dm-ioctl.h.

const DM_VERSION: [u32; 3] = [4, 0, 0]; // minimum protocol version

// sizeof(struct dm_ioctl) = 312 bytes.
const DM_IOCTL_SIZE: usize = 312;

// _IOWR(0xFD, cmd, dm_ioctl)
// = (3<<30) | (0x138<<16) | (0xFD<<8) | cmd
// where 0x138 = 312 = sizeof(dm_ioctl)
const fn dm_ioctl_code(cmd: u8) -> libc::Ioctl {
    ((3u32 << 30) | (0x138u32 << 16) | (0xFDu32 << 8) | cmd as u32) as libc::Ioctl
}
const DM_DEV_CREATE_IOCTL: libc::Ioctl = dm_ioctl_code(3);
const DM_TABLE_LOAD_IOCTL: libc::Ioctl = dm_ioctl_code(9);
const DM_DEV_SUSPEND_IOCTL: libc::Ioctl = dm_ioctl_code(6); // 6=SUSPEND; 5=RENAME (different!)

// dm_target_spec: 40 bytes (from linux/dm-ioctl.h)
const DM_TARGET_SPEC_SIZE: usize = 40;

/// Raw dm_ioctl buffer — allocated on the heap because it's 312+ bytes plus
/// the target spec and table string that follow it.
fn make_dm_buf(name: &str, extra: usize) -> Vec<u8> {
    let total = DM_IOCTL_SIZE + extra;
    let mut buf = vec![0u8; total];

    // version[3] at offset 0
    let v = DM_VERSION;
    buf[0..4].copy_from_slice(&v[0].to_ne_bytes());
    buf[4..8].copy_from_slice(&v[1].to_ne_bytes());
    buf[8..12].copy_from_slice(&v[2].to_ne_bytes());

    // data_size at offset 12
    (total as u32)
        .to_ne_bytes()
        .iter()
        .enumerate()
        .for_each(|(i, b)| buf[12 + i] = *b);

    // data_start at offset 16 — points to target specs (= DM_IOCTL_SIZE)
    (DM_IOCTL_SIZE as u32)
        .to_ne_bytes()
        .iter()
        .enumerate()
        .for_each(|(i, b)| buf[16 + i] = *b);

    // name at offset 48: version[3](0..12) data_size(12) data_start(16) target_count(20)
    //   open_count(24) flags(28) event_nr(32) padding(36) dev:u64(40..48) name(48)
    let name_bytes = name.as_bytes();
    let len = name_bytes.len().min(127);
    buf[48..48 + len].copy_from_slice(&name_bytes[..len]);

    buf
}

/// Build the dm-verity params string passed after dm_target_spec in DM_TABLE_LOAD.
/// Sector range and target type are in the spec struct — only verity args go here:
///   "<version> <data_dev> <hash_dev> <data_block_sz> <hash_block_sz>
///    <num_data_blocks> <hash_start_block> <algorithm> <digest> <salt>"
fn verity_table(
    data_dev: &str,
    hash_dev: &str,
    data_blocks: u64,
    hash_start: u64,
    root_hash: &str,
    salt: &str,
) -> String {
    format!(
        "1 {data_dev} {hash_dev} 4096 4096 {data_blocks} {hash_start} sha256 {root_hash} {salt}"
    )
}

/// Verity parameters parsed from /verity.params embedded in the initrd.
struct VerityParams {
    data_blocks: u64,
    hash_start: u64,
    root_hash: String,
    salt: String,
}

fn read_verity_params(path: &str) -> std::io::Result<VerityParams> {
    let s = fs::read_to_string(path)?;
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 4 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad verity.params",
        ));
    }
    Ok(VerityParams {
        data_blocks: parts[0]
            .parse()
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad data_blocks"))?,
        hash_start: parts[1]
            .parse()
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad hash_start"))?,
        root_hash: parts[2].to_string(),
        salt: parts[3].to_string(),
    })
}

struct LiveIsoPayload {
    rootfs: String,
    verity: String,
    params: String,
    media_root: Option<String>,
}

struct DiscoveredLivePayload {
    payload: LiveIsoPayload,
    source: String,
    filesystem: &'static str,
}

fn mount_read_only(source: &str, target: &str, filesystem: &str) -> std::io::Result<()> {
    fs::create_dir_all(target)?;
    let source = cstring(source)?;
    let target = cstring(target)?;
    let fstype = cstring(filesystem)?;
    // Ventoy data partitions commonly contain Unicode filenames.  Without an
    // explicit UTF-8 charset ntfs3 falls back to the kernel's legacy default
    // NLS table and emits one conversion error per directory entry.
    let mount_data = match filesystem {
        // NTFS/exFAT need this for Ventoy volumes with Unicode paths.  vfat's
        // kernel driver warns when forced to UTF-8, and the ESP does not host
        // the nested ISO payload, so retain its safe default charset.
        "ntfs3" | "exfat" => Some(cstring("iocharset=utf8")?),
        _ => None,
    };
    let data = mount_data
        .as_ref()
        .map_or(std::ptr::null(), |value| value.as_ptr().cast());
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            data,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn read_device_bytes(device: &str, offset: u64, output: &mut [u8]) -> std::io::Result<()> {
    let mut input = fs::File::open(device)?;
    input.seek(SeekFrom::Start(offset))?;
    input.read_exact(output)
}

fn has_iso9660_signature(device: &str) -> bool {
    let mut signature = [0_u8; 5];
    read_device_bytes(device, 32_769, &mut signature).is_ok() && signature == *b"CD001"
}

fn has_fat_signature(device: &str) -> bool {
    let mut sector = [0_u8; 512];
    if read_device_bytes(device, 0, &mut sector).is_err() || sector[510..512] != [0x55, 0xaa] {
        return false;
    }
    sector[54..62].starts_with(b"FAT") || sector[82..90].starts_with(b"FAT")
}

fn has_boot_sector_signature(device: &str, signature: &[u8; 8]) -> bool {
    let mut actual = [0_u8; 8];
    read_device_bytes(device, 3, &mut actual).is_ok() && actual == *signature
}

fn candidate_filesystems(device: &str) -> Vec<&'static str> {
    let mut filesystems = Vec::with_capacity(4);
    if has_iso9660_signature(device) {
        filesystems.push("iso9660");
    }
    if has_fat_signature(device) {
        filesystems.push("vfat");
    }
    if has_boot_sector_signature(device, b"EXFAT   ") {
        filesystems.push("exfat");
    }
    if has_boot_sector_signature(device, b"NTFS    ") {
        filesystems.push("ntfs3");
    }
    filesystems
}

fn nested_iso_candidates(root: &Path) -> Vec<std::path::PathBuf> {
    const MAX_DEPTH: usize = 4;
    const MAX_ENTRIES: usize = 4096;
    const MAX_ISOS: usize = 64;

    let mut directories = vec![(root.to_path_buf(), 0_usize)];
    let mut candidates = Vec::new();
    let mut visited = 0_usize;

    while let Some((directory, depth)) = directories.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES || candidates.len() >= MAX_ISOS {
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() && depth < MAX_DEPTH {
                directories.push((path, depth + 1));
                continue;
            }
            if !file_type.is_file()
                || !path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("iso"))
            {
                continue;
            }
            let Some(path_text) = path.to_str() else {
                continue;
            };
            if has_iso9660_signature(path_text) {
                candidates.push(path);
            }
        }
        if visited > MAX_ENTRIES || candidates.len() >= MAX_ISOS {
            break;
        }
    }
    candidates.sort();
    candidates
}

fn payload_at(mountpoint: &str) -> Option<LiveIsoPayload> {
    let media_root = format!("{mountpoint}/katana");
    let rootfs = format!("{mountpoint}/katana/rootfs.squashfs");
    let verity = format!("{mountpoint}/katana/rootfs.squashfs.verity");
    let params = format!("{mountpoint}/katana/verity.params");
    (Path::new(&rootfs).is_file() && Path::new(&verity).is_file() && Path::new(&params).is_file())
        .then_some(LiveIsoPayload {
            rootfs,
            verity,
            params,
            media_root: Path::new(&format!("{media_root}/installer/installer-manifest.json"))
                .is_file()
                .then_some(media_root),
        })
}

fn locate_nested_iso_payload(
    outer_mountpoint: &str,
    last_error: &mut Option<String>,
) -> std::io::Result<Option<DiscoveredLivePayload>> {
    const NESTED_MOUNTPOINT: &str = "/mnt/katana-ventoy-iso";
    for iso_path in nested_iso_candidates(Path::new(outer_mountpoint)) {
        let Some(iso_text) = iso_path.to_str() else {
            continue;
        };
        let loop_device = match losetup(iso_text) {
            Ok(device) => device,
            Err(error) => {
                *last_error = Some(format!("{}: loop attach: {error}", iso_path.display()));
                continue;
            }
        };
        if let Err(error) = mount_read_only(&loop_device, NESTED_MOUNTPOINT, "iso9660") {
            detach_loop(&loop_device);
            *last_error = Some(format!("{}: ISO mount: {error}", iso_path.display()));
            continue;
        }
        if let Some(payload) = payload_at(NESTED_MOUNTPOINT) {
            return Ok(Some(DiscoveredLivePayload {
                payload,
                source: iso_path.display().to_string(),
                filesystem: "iso9660",
            }));
        }
        let target = cstring(NESTED_MOUNTPOINT)?;
        unsafe {
            libc::umount(target.as_ptr());
        }
        detach_loop(&loop_device);
    }
    Ok(None)
}

fn parse_block_device_numbers(value: &str) -> std::io::Result<(u64, u64)> {
    let (major, minor) = value.trim().split_once(':').ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid sysfs block device number {value:?}"),
        )
    })?;
    let major = major.parse::<u64>().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid block major number {major:?}"),
        )
    })?;
    let minor = minor.parse::<u64>().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid block minor number {minor:?}"),
        )
    })?;
    Ok((major, minor))
}

/// Materialize a block-device node directly from sysfs when devtmpfs has not
/// populated it yet. The stage-1 initrd intentionally has no udev daemon, and
/// physical USB storage can finish probing immediately before `/init` starts.
fn ensure_block_device_node(name: &str) -> std::io::Result<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid sysfs block device name {name:?}"),
        ));
    }

    let device_path = format!("/dev/{name}");
    if Path::new(&device_path).exists() {
        return Ok(device_path);
    }

    let numbers = fs::read_to_string(format!("/sys/class/block/{name}/dev"))?;
    let (major, minor) = parse_block_device_numbers(&numbers)?;
    let path = cstring(&device_path)?;
    let rc = unsafe {
        libc::mknod(
            path.as_ptr(),
            libc::S_IFBLK | 0o600,
            libc::makedev(major as _, minor as _),
        )
    };
    if rc < 0 {
        let error = std::io::Error::last_os_error();
        if !Path::new(&device_path).exists() {
            return Err(error);
        }
    }
    log(&format!(
        "created late block device node {device_path} ({major}:{minor})"
    ));
    Ok(device_path)
}

fn live_iso_candidates(inspected: &mut std::collections::BTreeMap<String, String>) -> Vec<String> {
    let mut devices = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/class/block") {
        for name in entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .filter(|name| {
                !name.starts_with("loop")
                    && !name.starts_with("dm-")
                    && !name.starts_with("ram")
                    && !name.starts_with("zram")
            })
        {
            match ensure_block_device_node(&name) {
                Ok(path) => devices.push(path),
                Err(error) => {
                    inspected.insert(format!("/dev/{name}"), format!("device node: {error}"));
                }
            }
        }
    }
    // Scan label links when present, alongside the sysfs-discovered whole
    // disks and partitions. The latter also works without udev in the initrd.
    for directory in ["/dev/disk/by-label", "/dev/disk/by-partlabel"] {
        if let Ok(entries) = fs::read_dir(directory) {
            devices.extend(
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.exists())
                    .filter_map(|path| path.to_str().map(str::to_string)),
            );
        }
    }
    devices.sort_by_key(|path| {
        if path.starts_with("/dev/sr") {
            0
        } else if path.starts_with("/dev/sd") {
            1
        } else if path.starts_with("/dev/vd") {
            2
        } else {
            3
        }
    });
    devices.dedup();
    devices
}

fn scan_live_payload(
    inspected: &mut std::collections::BTreeMap<String, String>,
) -> std::io::Result<Option<DiscoveredLivePayload>> {
    const MOUNTPOINT: &str = LIVE_MEDIA_MOUNTPOINT;
    for device in live_iso_candidates(inspected) {
        let filesystems = candidate_filesystems(&device);
        if filesystems.is_empty() {
            inspected.insert(device, "no recognized filesystem signature".to_string());
            continue;
        }
        for filesystem in filesystems {
            inspected.insert(device.clone(), format!("{filesystem}: no Katana payload"));
            match mount_read_only(&device, MOUNTPOINT, filesystem) {
                Ok(()) => {
                    if let Some(payload) = payload_at(MOUNTPOINT) {
                        return Ok(Some(DiscoveredLivePayload {
                            payload,
                            source: device,
                            filesystem,
                        }));
                    }
                    if matches!(filesystem, "exfat" | "ntfs3" | "vfat") {
                        let mut nested_error = None;
                        if let Some(discovered) =
                            locate_nested_iso_payload(MOUNTPOINT, &mut nested_error)?
                        {
                            return Ok(Some(discovered));
                        }
                        if let Some(error) = nested_error {
                            inspected.insert(device.clone(), format!("{filesystem}: {error}"));
                        }
                    }
                    let target = cstring(MOUNTPOINT)?;
                    unsafe {
                        libc::umount(target.as_ptr());
                    }
                }
                Err(error) => {
                    inspected.insert(device.clone(), format!("{filesystem}: mount: {error}"));
                }
            }
        }
    }
    Ok(None)
}

fn wait_for_live_payload(timeout: Duration) -> std::io::Result<LiveIsoPayload> {
    log(&format!(
        "scanning for boot payload (timeout: {}s)...",
        timeout.as_secs()
    ));
    let start = Instant::now();
    let mut next_heartbeat = DISCOVERY_HEARTBEAT_INTERVAL;
    let mut inspected = std::collections::BTreeMap::new();
    loop {
        if let Some(discovered) = scan_live_payload(&mut inspected)? {
            // Keep the outer mount visible after switch_root. For a Ventoy
            // boot, this identifies the physical medium beneath the ISO loop.
            let target = "/run/katana/live-boot-media";
            fs::create_dir_all(target)?;
            let source = cstring(LIVE_MEDIA_MOUNTPOINT)?;
            let target = cstring(target)?;
            if unsafe {
                libc::mount(
                    source.as_ptr(),
                    target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                )
            } < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            log(&format!(
                "boot payload discovered at {} (filesystem: {}, elapsed: {:.1}s)",
                discovered.source,
                discovered.filesystem,
                start.elapsed().as_secs_f32()
            ));
            return Ok(discovered.payload);
        }

        let elapsed = start.elapsed();
        if elapsed >= timeout {
            if inspected.is_empty() {
                log("FATAL: no block devices appeared during live-media discovery");
            }
            for (device, status) in &inspected {
                log(&format!("FATAL: inspected block device {device}: {status}"));
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "no direct or Ventoy-hosted Katana boot payload found after {:.1}s; inspected {} block devices (see diagnostics above)",
                    elapsed.as_secs_f32(),
                    inspected.len()
                ),
            ));
        }

        if elapsed >= next_heartbeat {
            log(&format!(
                "waiting for boot media to settle... ({}s elapsed, {}s remaining)",
                elapsed.as_secs(),
                timeout.saturating_sub(elapsed).as_secs()
            ));
            next_heartbeat = elapsed + DISCOVERY_HEARTBEAT_INTERVAL;
        }
        std::thread::sleep(DISCOVERY_POLL_INTERVAL.min(timeout.saturating_sub(elapsed)));
    }
}

fn partition_name_from_uevent(uevent: &str) -> Option<&str> {
    uevent
        .lines()
        .find_map(|line| line.strip_prefix("PARTNAME="))
}

/// Provide canonical device paths for PID 1 and the boot metadata consumers
/// on the disk that actually supplied the verified rootfs.
fn link_boot_disk_partitions(data: &str) -> std::io::Result<()> {
    let device = fs::canonicalize(data)?;
    let Some(name) = device.file_name() else {
        return Ok(());
    };
    let partition = fs::canonicalize(Path::new("/sys/class/block").join(name))?;
    let Some(disk) = partition
        .parent()
        .filter(|_| partition.join("partition").is_file())
    else {
        return Ok(());
    };
    let labels = Path::new("/dev/disk/by-partlabel");
    fs::create_dir_all(labels)?;
    for entry in fs::read_dir(disk)? {
        let entry = entry?;
        if !entry.path().join("partition").is_file() {
            continue;
        }
        let uevent = fs::read_to_string(entry.path().join("uevent"))?;
        let Some(
            label @ ("EFI" | "KATANA-EFI" | "KATANA-ROOT-A" | "KATANA-VERITY-A" | "KATANA-ROOT-B"
            | "KATANA-VERITY-B" | "KATANA-META" | "KATANA_STATE" | "KATANA_EPHEMERAL"),
        ) = partition_name_from_uevent(&uevent)
        else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let node = ensure_block_device_node(name)?;
        match std::os::unix::fs::symlink(node, labels.join(label)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Resolve the paths emitted by disk-image boot entries even in the initrd,
/// where no udev process exists to create /dev/disk/by-partlabel links.
fn resolve_disk_boot_device(path: &str) -> Option<String> {
    if Path::new(path).exists() {
        return Some(path.to_string());
    }
    let label = path.strip_prefix("/dev/disk/by-partlabel/")?;
    let entries = fs::read_dir("/sys/class/block").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(uevent) = fs::read_to_string(entry.path().join("uevent")) else {
            continue;
        };
        if partition_name_from_uevent(&uevent) == Some(label) {
            return ensure_block_device_node(name).ok();
        }
    }
    None
}

fn wait_for_disk_boot_devices(
    data: &str,
    hash: &str,
    timeout: Duration,
) -> std::io::Result<(String, String)> {
    log(&format!(
        "scanning for disk-boot devices (timeout: {}s): data={data} hash={hash}",
        timeout.as_secs()
    ));
    let start = Instant::now();
    let mut next_heartbeat = DISCOVERY_HEARTBEAT_INTERVAL;
    loop {
        let data_device = resolve_disk_boot_device(data);
        let hash_device = resolve_disk_boot_device(hash);
        if let (Some(data_device), Some(hash_device)) = (data_device, hash_device) {
            log(&format!(
                "disk-boot devices discovered: data={data_device} (squashfs), hash={hash_device} (verity), elapsed: {:.1}s",
                start.elapsed().as_secs_f32()
            ));
            return Ok((data_device, hash_device));
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "disk-boot devices unavailable after {:.1}s: data={data}, hash={hash}",
                    elapsed.as_secs_f32()
                ),
            ));
        }
        if elapsed >= next_heartbeat {
            log(&format!(
                "waiting for boot media to settle... ({}s elapsed, {}s remaining)",
                elapsed.as_secs(),
                timeout.saturating_sub(elapsed).as_secs()
            ));
            next_heartbeat = elapsed + DISCOVERY_HEARTBEAT_INTERVAL;
        }
        std::thread::sleep(DISCOVERY_POLL_INTERVAL.min(timeout.saturating_sub(elapsed)));
    }
}

/// Verify the cmdline root hash matches the embedded params (tamper detection).
fn cmdline_verity_hash() -> Option<String> {
    cmdline_value("katana.verity_root")
}

fn cmdline_value(name: &str) -> Option<String> {
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    cmdline
        .split_whitespace()
        .find_map(|p| p.strip_prefix(&format!("{name}=")))
        .map(str::to_string)
}

fn cmdline_disk_verity_params() -> std::io::Result<(String, VerityParams)> {
    let missing = |name: &str| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("disk boot requires {name}"),
        )
    };
    let hash_dev = cmdline_value("katana.verity").ok_or_else(|| missing("katana.verity"))?;
    if !hash_dev.starts_with("/dev/") {
        return Err(missing("a /dev/... katana.verity block device"));
    }
    let parse_num = |name: &str| -> std::io::Result<u64> {
        cmdline_value(name)
            .ok_or_else(|| missing(name))?
            .parse()
            .map_err(|_| missing(name))
    };
    Ok((
        hash_dev,
        VerityParams {
            data_blocks: parse_num("katana.verity_data_blocks")?,
            hash_start: parse_num("katana.verity_hash_start")?,
            root_hash: cmdline_value("katana.verity_root")
                .ok_or_else(|| missing("katana.verity_root"))?,
            salt: cmdline_value("katana.verity_salt")
                .ok_or_else(|| missing("katana.verity_salt"))?,
        },
    ))
}

/// Return the block device path from `katana.squashfs=/dev/...` if present.
///
/// When this returns `Some`, the loader is in disk-boot mode: the squashfs
/// was written raw to a block partition by the installer and must be paired
/// with its dm-verity hash partition and signed root hash from the UKI cmdline.
fn cmdline_squashfs_dev() -> Option<String> {
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    cmdline
        .split_whitespace()
        .find_map(|p| p.strip_prefix("katana.squashfs="))
        .filter(|v| v.starts_with("/dev/"))
        .map(|v| v.to_string())
}

const DM_DEVICE_NAME: &str = "katana-rootfs";

/// Ensure /dev/mapper/control exists — dm_mod is built-in but devtmpfs may not
/// have created the misc device node before we reach this code.
fn ensure_mapper_control() {
    if !Path::new("/dev/mapper/control").exists() {
        let _ = fs::create_dir_all("/dev/mapper");
        let Ok(p) = cstring("/dev/mapper/control") else {
            fatal("invalid /dev/mapper/control CString");
        };
        // DM control: misc char device, major=10, minor=236 (DM_CTRL_MINOR).
        unsafe { libc::mknod(p.as_ptr(), libc::S_IFCHR | 0o600, libc::makedev(10, 236)) };
        log("/dev/mapper/control: created (major=10 minor=236)");
    }
}

/// Create /dev/mapper/katana-rootfs using dm-verity over loop0 + loop1.
fn create_verity_device(
    data_loop: &str,
    hash_loop: &str,
    params: &VerityParams,
) -> std::io::Result<()> {
    ensure_mapper_control();
    let ctrl_path = cstring("/dev/mapper/control")?;
    let ctrl_fd = unsafe { libc::open(ctrl_path.as_ptr(), libc::O_RDWR) };
    if ctrl_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    // 1. DM_DEV_CREATE
    let mut buf = make_dm_buf(DM_DEVICE_NAME, 0);
    let ret = unsafe { libc::ioctl(ctrl_fd, DM_DEV_CREATE_IOCTL, buf.as_mut_ptr()) };
    if ret < 0 {
        unsafe { libc::close(ctrl_fd) };
        return Err(std::io::Error::last_os_error());
    }

    // 2. DM_TABLE_LOAD — struct dm_ioctl + struct dm_target_spec + table string
    let table_str = verity_table(
        data_loop,
        hash_loop,
        params.data_blocks,
        params.hash_start,
        &params.root_hash,
        &params.salt,
    );
    let table_bytes = table_str.as_bytes();
    // total buffer = dm_ioctl + dm_target_spec + table_string + null
    let extra = DM_TARGET_SPEC_SIZE + table_bytes.len() + 1;
    let mut buf = make_dm_buf(DM_DEVICE_NAME, extra);

    // target_count = 1 at offset 20
    buf[20..24].copy_from_slice(&1u32.to_ne_bytes());
    // flags = DM_READONLY_FLAG (bit 0) at offset 28
    buf[28..32].copy_from_slice(&1u32.to_ne_bytes());

    // dm_target_spec at offset DM_IOCTL_SIZE:
    // sector_start (u64) = 0
    // length (u64) = data_sectors
    let data_sectors = params.data_blocks * 8;
    let ts_off = DM_IOCTL_SIZE;
    buf[ts_off..ts_off + 8].copy_from_slice(&0u64.to_ne_bytes());
    buf[ts_off + 8..ts_off + 16].copy_from_slice(&data_sectors.to_ne_bytes());
    // status (i32) = 0
    buf[ts_off + 16..ts_off + 20].copy_from_slice(&0i32.to_ne_bytes());
    // next (u32) = offset to next target from start of this spec = DM_TARGET_SPEC_SIZE + table_len + 1
    let next = (DM_TARGET_SPEC_SIZE + table_bytes.len() + 1) as u32;
    buf[ts_off + 20..ts_off + 24].copy_from_slice(&next.to_ne_bytes());
    // target_type[16] = "verity\0"
    let ttype = b"verity\0";
    buf[ts_off + 24..ts_off + 24 + ttype.len()].copy_from_slice(ttype);

    // table string immediately after dm_target_spec
    let table_off = ts_off + DM_TARGET_SPEC_SIZE;
    buf[table_off..table_off + table_bytes.len()].copy_from_slice(table_bytes);

    let ret = unsafe { libc::ioctl(ctrl_fd, DM_TABLE_LOAD_IOCTL, buf.as_mut_ptr()) };
    if ret < 0 {
        unsafe { libc::close(ctrl_fd) };
        return Err(std::io::Error::last_os_error());
    }

    // 3. DM_DEV_SUSPEND with flags=0 activates the device.
    // After the ioctl the kernel fills buf.dev (offset 40..48) with the device number.
    let mut buf = make_dm_buf(DM_DEVICE_NAME, 0);
    buf[28..32].copy_from_slice(&0u32.to_ne_bytes()); // flags=0 = activate
    let ret = unsafe { libc::ioctl(ctrl_fd, DM_DEV_SUSPEND_IOCTL, buf.as_mut_ptr()) };
    unsafe { libc::close(ctrl_fd) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error());
    }

    // 4. Create /dev/mapper/katana-rootfs device node.
    // devtmpfs auto-creates /dev/dm-N when the DM device is activated; wait for it
    // then symlink.  Fall back to mknod if devtmpfs is too slow.
    let mut dev_raw_bytes = [0u8; 8];
    dev_raw_bytes.copy_from_slice(&buf[40..48]);
    let dev_raw = u64::from_ne_bytes(dev_raw_bytes);
    let minor = ((dev_raw & 0xff) | ((dev_raw >> 12) & 0xfffff00)) as u32;
    let target = format!("/dev/mapper/{DM_DEVICE_NAME}");
    let dm_auto = format!("/dev/dm-{minor}");
    for _ in 0..20 {
        if Path::new(&dm_auto).exists() {
            break;
        }
        unsafe { libc::usleep(50_000) };
    }
    if Path::new(&dm_auto).exists() {
        let _ = std::os::unix::fs::symlink(&dm_auto, &target);
        log(&format!("dm node: {target} -> {dm_auto}"));
    } else {
        let node = cstring(&target)?;
        unsafe { libc::mknod(node.as_ptr(), libc::S_IFBLK | 0o600, dev_raw as libc::dev_t) };
        log(&format!("dm node: mknod {target} (dev={dev_raw:#x})"));
    }

    Ok(())
}

// ── squashfs mount ────────────────────────────────────────────────────────────

fn mount_squashfs(src: &str, mountpoint: &str) -> std::io::Result<()> {
    let src_c = cstring(src)?;
    let dst_c = cstring(mountpoint)?;
    let fs_c = cstring("squashfs")?;
    let ret = unsafe {
        libc::mount(
            src_c.as_ptr(),
            dst_c.as_ptr(),
            fs_c.as_ptr(),
            libc::MS_RDONLY,
            std::ptr::null(),
        )
    };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// ── /dev/kvm node ─────────────────────────────────────────────────────────────

fn ensure_kvm_node() {
    if Path::new("/dev/kvm").exists() {
        return;
    }
    let path_c = cstring("/dev/kvm").unwrap_or_else(|e| fatal(&format!("/dev/kvm CString: {e}")));
    let dev = libc::makedev(10, 232);
    let ret = unsafe { libc::mknod(path_c.as_ptr(), libc::S_IFCHR | 0o666, dev) };
    if ret == 0 {
        log("/dev/kvm created");
    }
}

// ── Loopback interface ────────────────────────────────────────────────────────

fn loopback_up() {
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if sock < 0 {
        return;
    }
    unsafe {
        let mut ifr: libc::ifreq = std::mem::zeroed();
        let name = b"lo\0";
        std::ptr::copy_nonoverlapping(
            name.as_ptr() as *const libc::c_char,
            ifr.ifr_name.as_mut_ptr(),
            name.len(),
        );
        if libc::ioctl(sock, libc::SIOCGIFFLAGS as _, &mut ifr as *mut _) == 0 {
            ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as i16;
            libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &ifr as *const _);
        }
        libc::close(sock);
    }
}

fn preserve_rootfs_payload(newroot: &str, src: &str) {
    if !std::path::Path::new(src).exists() {
        return;
    }

    let dst = format!("{newroot}/usr/lib/katana/kernel/rootfs.squashfs");
    if !std::path::Path::new(&dst).exists() {
        if let Some(parent) = std::path::Path::new(&dst).parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(e) = fs::File::create(&dst) {
            log(&format!(
                "WARN: create squashfs payload bind target {dst}: {e}"
            ));
            return;
        }
    }

    let src_c = match cstring(src) {
        Ok(value) => value,
        Err(e) => {
            log(&format!("WARN: bind-mount source CString failed: {e}"));
            return;
        }
    };
    let dst_c = match cstring(&dst) {
        Ok(value) => value,
        Err(e) => {
            log(&format!("WARN: bind-mount target CString failed: {e}"));
            return;
        }
    };
    let rc = unsafe {
        libc::mount(
            src_c.as_ptr(),
            dst_c.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    if rc < 0 {
        log(&format!(
            "WARN: bind-mount {src} -> {dst}: {}",
            std::io::Error::last_os_error()
        ));
    } else {
        log(&format!("bind-mounted install payload {src} -> {dst}"));
    }
}

fn preserve_offline_installer(newroot: &str, media_root: &str) {
    let dst = format!("{newroot}/run/katana/offline-media");
    if let Err(error) = fs::create_dir_all(&dst) {
        fatal(&format!(
            "create offline installer mountpoint {dst}: {error}"
        ));
    }
    let src_c = cstring(media_root)
        .unwrap_or_else(|error| fatal(&format!("offline installer source path: {error}")));
    let dst_c = cstring(&dst)
        .unwrap_or_else(|error| fatal(&format!("offline installer target path: {error}")));
    let rc = unsafe {
        libc::mount(
            src_c.as_ptr(),
            dst_c.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND | libc::MS_RDONLY,
            std::ptr::null(),
        )
    };
    if rc < 0 {
        fatal(&format!(
            "bind offline installer media {media_root} -> {dst}: {}",
            std::io::Error::last_os_error()
        ));
    }
    log(&format!("offline installer media available at {dst}"));
}

fn verify_offline_installer_key(payload: &LiveIsoPayload) {
    let Some(media_root) = payload.media_root.as_deref() else {
        return;
    };
    let key_path = format!("{media_root}/installer/installer-public-key.hex");
    let key = fs::read_to_string(&key_path)
        .unwrap_or_else(|error| fatal(&format!("read offline installer public key: {error}")));
    let key = key.trim();
    if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        fatal("offline installer public key is invalid");
    }
    let expected = cmdline_value("katana.installer_key")
        .unwrap_or_else(|| fatal("offline installer key is not bound to the boot command line"));
    if !key.eq_ignore_ascii_case(expected.trim()) {
        fatal("offline installer public key does not match the boot-bound key");
    }
    log("offline installer public key matches boot-bound key");
}

// ── switch_root ───────────────────────────────────────────────────────────────

fn switch_root(newroot: &str, init: &str, install_payload: Option<&LiveIsoPayload>) -> ! {
    if let Some(payload) = install_payload {
        preserve_rootfs_payload(newroot, &payload.rootfs);
    }

    // Step 1: move each pseudo-fs into the new root so katana-init has
    // /dev/console, /proc/cmdline, /sys, /run from the very first instruction.
    // Without this, execv succeeds but the new process has no /dev and dies
    // silently before printing a single byte.
    for fs in ["/dev", "/proc", "/sys", "/run"] {
        let dst = format!("{newroot}{fs}");
        let _ = fs::create_dir_all(&dst);
        let src_c = cstring(fs).unwrap_or_else(|e| fatal(&format!("mount --move source: {e}")));
        let dst_c = cstring(&dst).unwrap_or_else(|e| fatal(&format!("mount --move target: {e}")));
        let rc = unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                std::ptr::null(),
                libc::MS_MOVE,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            log(&format!(
                "WARN: mount --move {fs} {dst}: {}",
                std::io::Error::last_os_error()
            ));
        } else {
            log(&format!("mount --move {fs} → {dst}: ok"));
        }
    }
    if let Some(media_root) = install_payload.and_then(|payload| payload.media_root.as_deref()) {
        preserve_offline_installer(newroot, media_root);
    }

    // Step 2: pivot into the new root and exec the real init.
    let newroot_c =
        cstring(newroot).unwrap_or_else(|e| fatal(&format!("switch_root newroot: {e}")));
    let init_c = cstring(init).unwrap_or_else(|e| fatal(&format!("switch_root init: {e}")));
    unsafe {
        if libc::chdir(newroot_c.as_ptr()) < 0 {
            fatal(&format!(
                "chdir({newroot}): {}",
                std::io::Error::last_os_error()
            ));
        }
        let dot = cstring(".").unwrap_or_else(|e| fatal(&format!("switch_root dot: {e}")));
        let slash = cstring("/").unwrap_or_else(|e| fatal(&format!("switch_root slash: {e}")));
        let rc = libc::mount(
            dot.as_ptr(),
            slash.as_ptr(),
            std::ptr::null(),
            libc::MS_MOVE,
            std::ptr::null(),
        );
        if rc < 0 {
            fatal(&format!(
                "mount --move . /: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::chroot(dot.as_ptr()) < 0 {
            fatal(&format!("chroot .: {}", std::io::Error::last_os_error()));
        }
        let args: [*const libc::c_char; 2] = [init_c.as_ptr(), std::ptr::null()];
        libc::execv(init_c.as_ptr(), args.as_ptr());
        // execv only returns on failure — log it to /dev/console (already in newroot).
        fatal(&format!(
            "execv({init}) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
}

// ── /etc/kata-containers writable overlay ────────────────────────────────────

/// Overlay /etc/kata-containers in the new root with a writable tmpfs copy
/// so that katana-runtime can patch configuration.toml at runtime when it
/// detects nested-hypervisor KVM constraints during ioctl preflight.
///
/// The squashfs rootfs is dm-verity protected and entirely read-only (EROFS).
/// We resolve this before switch_root by:
///   1. mounting a private tmpfs at a scratch path inside the initrd
///   2. copying every file from the squashfs /etc/kata-containers into it
///   3. bind-mounting the populated tmpfs over {newroot}/etc/kata-containers
///
/// After switch_root the kernel keeps the tmpfs alive via the bind-mount
/// reference, so /etc/kata-containers is writable in the running system.
/// Recursively copy `src` directory tree into `dst`, creating subdirectories
/// as needed.  Returns the total number of regular files copied.
fn copy_dir_recursive(src: &Path, dst: &Path) -> usize {
    let mut count = 0usize;
    let entries = match fs::read_dir(src) {
        Ok(e) => e,
        Err(e) => {
            log(&format!(
                "WARN: kata-cfg-overlay: read_dir {}: {e}",
                src.display()
            ));
            return 0;
        }
    };
    for entry in entries.flatten() {
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => {
                if let Err(e) = fs::create_dir_all(&dst_path) {
                    log(&format!(
                        "WARN: kata-cfg-overlay: mkdir {}: {e}",
                        dst_path.display()
                    ));
                    continue;
                }
                count += copy_dir_recursive(&src_path, &dst_path);
            }
            Ok(ft) if ft.is_file() => match fs::copy(&src_path, &dst_path) {
                Ok(_) => count += 1,
                Err(e) => log(&format!(
                    "WARN: kata-cfg-overlay: copy {} -> {}: {e}",
                    src_path.display(),
                    dst_path.display()
                )),
            },
            Ok(ft) if ft.is_symlink() => {
                if let Ok(target) = fs::read_link(&src_path) {
                    if let Err(e) = std::os::unix::fs::symlink(&target, &dst_path) {
                        log(&format!(
                            "WARN: kata-cfg-overlay: symlink {} -> {}: {e}",
                            dst_path.display(),
                            target.display()
                        ));
                    } else {
                        count += 1;
                    }
                }
            }
            Ok(_) => log(&format!(
                "WARN: kata-cfg-overlay: skipping special file {}",
                src_path.display()
            )),
            Err(e) => log(&format!(
                "WARN: kata-cfg-overlay: file_type {}: {e}",
                src_path.display()
            )),
        }
    }
    count
}

fn link_dragonball_config(root: &Path) -> std::io::Result<()> {
    let runtime_dir = root.join("runtime-rs");
    let config = runtime_dir.join("configuration.toml");
    let target = Path::new("../configuration-dragonball.toml");
    if !root.join("configuration-dragonball.toml").is_file()
        || fs::read_link(&config).is_ok_and(|link| link == target)
    {
        return Ok(());
    }

    fs::create_dir_all(&runtime_dir)?;
    match fs::remove_file(&config) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::os::unix::fs::symlink(target, config)
}

fn overlay_kata_config(newroot: &str) {
    let src_dir = format!("{newroot}/etc/kata-containers");
    if !Path::new(&src_dir).exists() {
        log("kata-cfg-overlay: /etc/kata-containers absent — skipping overlay");
        return;
    }

    // 1. Mount a private tmpfs at a scratch path (inside the initrd's ramfs).
    let scratch = "/tmp/kata-cfg-rw";
    let _ = fs::create_dir_all(scratch);
    let scratch_c = match cstring(scratch) {
        Ok(value) => value,
        Err(e) => {
            log(&format!(
                "WARN: kata-cfg-overlay: scratch CString failed: {e}"
            ));
            return;
        }
    };
    let tmpfs_c = match cstring("tmpfs") {
        Ok(value) => value,
        Err(e) => {
            log(&format!(
                "WARN: kata-cfg-overlay: tmpfs CString failed: {e}"
            ));
            return;
        }
    };
    let opts_c = match cstring("mode=0755") {
        Ok(value) => value,
        Err(e) => {
            log(&format!(
                "WARN: kata-cfg-overlay: options CString failed: {e}"
            ));
            return;
        }
    };
    let rc = unsafe {
        libc::mount(
            tmpfs_c.as_ptr(),
            scratch_c.as_ptr(),
            tmpfs_c.as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            opts_c.as_ptr() as *const libc::c_void,
        )
    };
    if rc < 0 {
        log(&format!(
            "WARN: kata-cfg-overlay: tmpfs at {scratch} failed: {} \
             — /etc/kata-containers stays read-only",
            std::io::Error::last_os_error()
        ));
        return;
    }
    log(&format!("kata-cfg-overlay: tmpfs mounted at {scratch}"));

    // 2. Deep-copy the full directory tree from the squashfs source into the
    //    writable tmpfs, preserving subdirectories (e.g. runtime-rs/).
    let scratch_dir = Path::new(scratch);
    let copied = copy_dir_recursive(Path::new(&src_dir), scratch_dir);
    if let Err(e) = link_dragonball_config(scratch_dir) {
        log(&format!(
            "WARN: kata-cfg-overlay: link runtime-rs/configuration.toml: {e}"
        ));
    }
    log(&format!(
        "kata-cfg-overlay: {copied} entries copied to writable tmpfs (recursive)"
    ));

    // 3. Bind-mount the populated tmpfs over the squashfs directory in the
    //    new root.  After switch_root this is visible as /etc/kata-containers.
    let dst_c = match cstring(&src_dir) {
        Ok(value) => value,
        Err(e) => {
            log(&format!(
                "WARN: kata-cfg-overlay: destination CString failed: {e}"
            ));
            return;
        }
    };
    let rc = unsafe {
        libc::mount(
            scratch_c.as_ptr(),
            dst_c.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    if rc < 0 {
        log(&format!(
            "WARN: kata-cfg-overlay: bind-mount {scratch} -> {src_dir} failed: {} \
             — /etc/kata-containers stays read-only",
            std::io::Error::last_os_error()
        ));
    } else {
        log(&format!(
            "kata-cfg-overlay: {src_dir} is now writable (tmpfs overlay, \
             katana-runtime may patch configuration.toml)"
        ));
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() {
    // 1. Pseudo-filesystems.
    mount_pseudo();

    // 2–6. Mount the squashfs rootfs — two modes depending on boot source:
    //
    //   Disk-boot  (katana.squashfs=/dev/sdaX in cmdline):
    //     The installer wrote rootfs and hash tree to slot partitions. Verify
    //     them with dm-verity before mounting the mapped device.
    //
    //   ISO-boot (default, no katana.squashfs= block device):
    //     Discover /katana/rootfs.squashfs and its verity tree on the live ISO.
    //     Legacy images with an embedded payload remain supported.

    let install_payload;
    if let Some(squashfs_dev) = cmdline_squashfs_dev() {
        // ── Disk-boot path ────────────────────────────────────────────────────
        let (hash_dev, params) = match cmdline_disk_verity_params() {
            Ok(values) => values,
            Err(e) => fatal(&format!(
                "disk-boot: missing mandatory verity parameters: {e}"
            )),
        };
        let (squashfs_dev, hash_dev) =
            wait_for_disk_boot_devices(&squashfs_dev, &hash_dev, DISCOVERY_TIMEOUT)
                .unwrap_or_else(|e| fatal(&format!("disk-boot: locate block devices: {e}")));
        log(&format!(
            "disk-boot mode: verifying rootfs data={squashfs_dev} hash={hash_dev}"
        ));
        match create_verity_device(&squashfs_dev, &hash_dev, &params) {
            Ok(()) => {}
            Err(e) => fatal(&format!("disk-boot: create dm-verity device: {e}")),
        }
        if let Err(e) = mount_squashfs("/dev/mapper/katana-rootfs", "/mnt/root") {
            fatal(&format!(
                "disk-boot: mount verified rootfs as squashfs: {e}"
            ));
        }
        log("rootfs mounted from /dev/mapper/katana-rootfs (verified disk-boot)");
        if let Err(error) = link_boot_disk_partitions(&squashfs_dev) {
            log(&format!(
                "WARN: cannot publish disk-boot partition links: {error}"
            ));
        }
        install_payload = None;
    } else {
        // ── ISO-boot path (dm-verity) ─────────────────────────────────────────
        let payload = if Path::new("/rootfs.squashfs").is_file()
            && Path::new("/rootfs.squashfs.verity").is_file()
        {
            log("using legacy rootfs payload embedded in initrd");
            LiveIsoPayload {
                rootfs: "/rootfs.squashfs".to_string(),
                verity: "/rootfs.squashfs.verity".to_string(),
                params: "/verity.params".to_string(),
                media_root: None,
            }
        } else {
            match wait_for_live_payload(DISCOVERY_TIMEOUT) {
                Ok(payload) => payload,
                Err(e) => fatal(&format!("locate external live ISO payload: {e}")),
            }
        };

        let params = match read_verity_params(&payload.params) {
            Ok(p) => p,
            Err(e) => fatal(&format!("read {}: {e}", payload.params)),
        };
        verify_offline_installer_key(&payload);

        // Verify cmdline root hash matches embedded params (tamper detection).
        if let Some(cmdline_hash) = cmdline_verity_hash() {
            if cmdline_hash != params.root_hash {
                fatal(&format!(
                    "root hash mismatch: cmdline={} params={}",
                    &cmdline_hash[..16],
                    &params.root_hash[..16]
                ));
            }
            log(&format!(
                "verity root hash verified: {}...",
                &params.root_hash[..16]
            ));
        } else {
            log("WARN: katana.verity_root not in cmdline — skipping hash verification");
        }

        // Attach loop devices: loop0 = squashfs data, loop1 = hash tree.
        log("mounting rootfs.squashfs via dm-verity...");
        let data_loop = match losetup(&payload.rootfs) {
            Ok(p) => p,
            Err(e) => fatal(&format!("losetup squashfs: {e}")),
        };
        let hash_loop = match losetup(&payload.verity) {
            Ok(p) => p,
            Err(e) => fatal(&format!("losetup verity: {e}")),
        };
        log(&format!("loop devices: data={data_loop} hash={hash_loop}"));

        // Create dm-verity device /dev/mapper/katana-rootfs.
        if let Err(e) = create_verity_device(&data_loop, &hash_loop, &params) {
            fatal(&format!("dm-verity create: {e}"));
        }
        log("dm-verity device created: /dev/mapper/katana-rootfs");

        // Mount dm-verity device as squashfs.
        if let Err(e) = mount_squashfs("/dev/mapper/katana-rootfs", "/mnt/root") {
            fatal(&format!("mount squashfs: {e}"));
        }
        log("rootfs mounted (dm-verity verified)");
        install_payload = Some(payload);
    }

    // 7. Sanity check — both boot modes must land here with the rootfs mounted.
    let real_init = if Path::new("/mnt/root/usr/local/bin/katana-machine").exists() {
        "/usr/local/bin/katana-machine"
    } else if Path::new("/mnt/root/usr/local/bin/katana-init").exists() {
        "/usr/local/bin/katana-init"
    } else {
        fatal("katana-machine not found in squashfs");
    };

    // 8. /dev/kvm node + loopback.
    ensure_kvm_node();
    loopback_up();

    // 8a. Overlay /etc/kata-containers with a writable tmpfs so that
    //     katana-runtime can patch configuration.toml for nested KVM compat.
    overlay_kata_config("/mnt/root");

    // 9. Zero-touch provisioning: no interactive installer prompt.
    //     Boot directly into Live/Maintenance mode; katana-machine enters maintenance
    //     on first boot (no STATE disk / no config).  The operator drives
    //     installation exclusively via `katanactl machine apply-config` on port 50000.
    log("INFO [katana-loader]: Booting in Live/Maintenance mode. Awaiting cluster configuration via API.");
    let env_key =
        cstring("KATANA_INSTALL_DISK").unwrap_or_else(|e| fatal(&format!("env key: {e}")));
    let env_val = cstring("skip").unwrap_or_else(|e| fatal(&format!("env value: {e}")));
    unsafe { libc::setenv(env_key.as_ptr(), env_val.as_ptr(), 1) };

    // 10. switch_root — replaces this process; must be the final instruction.
    log(&format!("switch_root -> /mnt/root {real_init}"));
    switch_root("/mnt/root", real_init, install_payload.as_ref());
}

#[cfg(test)]
mod tests {
    use super::{
        candidate_filesystems, link_dragonball_config, nested_iso_candidates,
        parse_block_device_numbers, partition_name_from_uevent,
    };

    #[test]
    fn runtime_rs_config_uses_active_dragonball_config() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("configuration-dragonball.toml");
        let runtime_dir = root.path().join("runtime-rs");
        let config = runtime_dir.join("configuration.toml");
        std::fs::create_dir(&runtime_dir).unwrap();
        std::fs::write(&config, "stale config").unwrap();
        std::fs::write(&active, "[hypervisor.dragonball]").unwrap();

        link_dragonball_config(root.path()).unwrap();
        link_dragonball_config(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "[hypervisor.dragonball]"
        );
        std::fs::write(&config, "patched").unwrap();
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "patched");
    }

    #[test]
    fn parses_sysfs_block_device_numbers() {
        assert_eq!(parse_block_device_numbers("8:17\n").unwrap(), (8, 17));
        assert!(parse_block_device_numbers("8").is_err());
        assert!(parse_block_device_numbers("disk:1").is_err());
    }

    #[test]
    fn reads_partition_label_from_sysfs_uevent() {
        assert_eq!(
            partition_name_from_uevent("MAJOR=8\nMINOR=1\nPARTNAME=KATANA-ROOT-A\n"),
            Some("KATANA-ROOT-A")
        );
        assert_eq!(partition_name_from_uevent("MAJOR=8\nMINOR=1\n"), None);
    }

    #[test]
    fn detects_iso9660_and_fat_boot_media_signatures() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("iso.img");
        let mut iso_bytes = vec![0_u8; 32_774];
        iso_bytes[32_769..32_774].copy_from_slice(b"CD001");
        std::fs::write(&iso, iso_bytes).unwrap();
        assert_eq!(candidate_filesystems(iso.to_str().unwrap()), ["iso9660"]);

        let fat = dir.path().join("fat.img");
        let mut fat_bytes = [0_u8; 512];
        fat_bytes[82..90].copy_from_slice(b"FAT32   ");
        fat_bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        std::fs::write(&fat, fat_bytes).unwrap();
        assert_eq!(candidate_filesystems(fat.to_str().unwrap()), ["vfat"]);

        let exfat = dir.path().join("exfat.img");
        let mut exfat_bytes = [0_u8; 512];
        exfat_bytes[3..11].copy_from_slice(b"EXFAT   ");
        std::fs::write(&exfat, exfat_bytes).unwrap();
        assert_eq!(candidate_filesystems(exfat.to_str().unwrap()), ["exfat"]);

        let ntfs = dir.path().join("ntfs.img");
        let mut ntfs_bytes = [0_u8; 512];
        ntfs_bytes[3..11].copy_from_slice(b"NTFS    ");
        std::fs::write(&ntfs, ntfs_bytes).unwrap();
        assert_eq!(candidate_filesystems(ntfs.to_str().unwrap()), ["ntfs3"]);
    }

    #[test]
    fn finds_nested_iso_with_bounded_recursive_scan() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("images/katana");
        std::fs::create_dir_all(&nested).unwrap();
        let iso = nested.join("katana-metal.ISO");
        let mut bytes = vec![0_u8; 32_774];
        bytes[32_769..32_774].copy_from_slice(b"CD001");
        std::fs::write(&iso, bytes).unwrap();
        assert_eq!(nested_iso_candidates(dir.path()), [iso]);
    }
}
