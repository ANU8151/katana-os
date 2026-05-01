//! Katana mini-init — Talos-style initrd entry point.
//!
//! Compiled as a static musl binary; replaces the busybox shell script.
//! Responsibilities (in order):
//!   1. Mount pseudo-filesystems (proc / sysfs / devtmpfs / devpts)
//!   2. Load loop + squashfs kernel modules (no-op if builtin)
//!   3. Set up loop devices: loop0 = rootfs.squashfs, loop1 = rootfs.squashfs.verity
//!   4. Create dm-verity device /dev/mapper/katana-rootfs via DM ioctls
//!   5. Load KVM + networking modules from the rootfs
//!   6. Create /dev/kvm node if missing
//!   7. Bring loopback interface up
//!   8. switch_root → /usr/local/bin/katana-init
#![allow(unsafe_code)] // initrd: raw Linux syscalls only, no std runtime

use std::ffi::CString;
use std::fs;
use std::io::Write as _;
use std::os::unix::io::AsRawFd as _;
use std::path::Path;

// ── Logging ───────────────────────────────────────────────────────────────────

fn log(msg: &str) {
    // /dev/kmsg broadcasts to ALL consoles (tty1 AND ttyS0 simultaneously).
    // Falls back to /dev/console before devtmpfs is mounted (first log call).
    let kmsg_line = format!("<6>katana-mini-init: {msg}\n");
    if let Ok(mut f) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = f.write_all(kmsg_line.as_bytes());
    } else if let Ok(mut f) = fs::OpenOptions::new().write(true).open("/dev/console") {
        let _ = writeln!(f, "katana-mini-init: {msg}");
    }
}

fn fatal(msg: &str) -> ! {
    log(&format!("FATAL: {msg}"));
    unsafe { libc::sync() };
    loop { unsafe { libc::sleep(60) }; }
}

// ── Pseudo-filesystem mounts ──────────────────────────────────────────────────

fn mount_pseudo() {
    for (src, dst, fstype) in [
        ("proc",     "/proc",     "proc"),
        ("sysfs",    "/sys",      "sysfs"),
        ("devtmpfs", "/dev",      "devtmpfs"),
        ("devpts",   "/dev/pts",  "devpts"),
    ] {
        let _ = fs::create_dir_all(dst);
        let src_c = CString::new(src).unwrap();
        let dst_c = CString::new(dst).unwrap();
        let fs_c  = CString::new(fstype).unwrap();
        unsafe {
            libc::mount(src_c.as_ptr(), dst_c.as_ptr(), fs_c.as_ptr(), 0, std::ptr::null());
        }
    }
    // devtmpfs may not populate /dev/mapper — create the directory.
    let _ = fs::create_dir_all("/dev/mapper");
}

// ── Kernel module loading ─────────────────────────────────────────────────────

fn insmod(path: &str) -> std::io::Result<()> {
    let file = fs::File::open(path)?;
    let ret = unsafe {
        libc::syscall(
            libc::SYS_finit_module,
            file.as_raw_fd(),
            c"".as_ptr(),
            0i32,
        )
    };
    if ret == 0 { return Ok(()); }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EEXIST) { return Ok(()); }
    Err(err)
}

fn try_insmod(kver: &str, name: &str) {
    if let Ok(path) = find_ko(&format!("/lib/modules/{kver}"), name) {
        match insmod(&path) {
            Ok(()) => log(&format!("insmod {name}: ok")),
            Err(e) => log(&format!("insmod {name}: {e}")),
        }
    }
}

fn find_ko(base: &str, name: &str) -> std::io::Result<String> {
    let target = format!("{name}.ko");
    for entry in walkdir(base)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy() == target {
            return Ok(entry.path().to_string_lossy().into_owned());
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
}

// ── Minimal recursive directory walk ─────────────────────────────────────────

struct WalkDir { stack: Vec<fs::ReadDir> }
struct DirEntry { path: std::path::PathBuf, file_name: std::ffi::OsString }

impl DirEntry {
    fn path(&self) -> &Path { &self.path }
    fn file_name(&self) -> &std::ffi::OsStr { &self.file_name }
}

fn walkdir(root: &str) -> std::io::Result<WalkDir> {
    Ok(WalkDir { stack: vec![fs::read_dir(root)?] })
}

impl Iterator for WalkDir {
    type Item = std::io::Result<DirEntry>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let rd = self.stack.last_mut()?;
            match rd.next() {
                None => { self.stack.pop(); }
                Some(Err(e)) => return Some(Err(e)),
                Some(Ok(entry)) => {
                    let path = entry.path();
                    if path.is_dir() {
                        if let Ok(child) = fs::read_dir(&path) { self.stack.push(child); }
                    }
                    return Some(Ok(DirEntry { file_name: entry.file_name(), path }));
                }
            }
        }
    }
}

// ── losetup ──────────────────────────────────────────────────────────────────

const LOOP_CTL_GET_FREE: libc::Ioctl = 0x4C82_u32 as libc::Ioctl;
const LOOP_SET_FD: libc::Ioctl       = 0x4C00_u32 as libc::Ioctl;

/// Attach `image_path` to a free loop device; return the loop device path.
fn losetup(image_path: &str) -> std::io::Result<String> {
    let ctrl = fs::File::open("/dev/loop-control")?;
    let free_num = unsafe {
        let ret = libc::ioctl(ctrl.as_raw_fd(), LOOP_CTL_GET_FREE, 0i32);
        if ret < 0 { return Err(std::io::Error::last_os_error()); }
        ret as u32
    };
    let loop_path = format!("/dev/loop{free_num}");
    if !Path::new(&loop_path).exists() {
        let path_c = CString::new(loop_path.clone()).unwrap();
        let dev = libc::makedev(7, free_num as _);
        unsafe { libc::mknod(path_c.as_ptr(), libc::S_IFBLK | 0o660, dev); }
    }
    let image  = fs::File::open(image_path)?;
    let loopdev = fs::OpenOptions::new().read(true).write(true).open(&loop_path)?;
    let ret = unsafe { libc::ioctl(loopdev.as_raw_fd(), LOOP_SET_FD, image.as_raw_fd()) };
    if ret < 0 { return Err(std::io::Error::last_os_error()); }
    Ok(loop_path)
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
const DM_DEV_CREATE_IOCTL: libc::Ioctl  = dm_ioctl_code(3);
const DM_TABLE_LOAD_IOCTL: libc::Ioctl  = dm_ioctl_code(9);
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
    (total as u32).to_ne_bytes().iter().enumerate().for_each(|(i, b)| buf[12 + i] = *b);

    // data_start at offset 16 — points to target specs (= DM_IOCTL_SIZE)
    (DM_IOCTL_SIZE as u32).to_ne_bytes().iter().enumerate().for_each(|(i, b)| buf[16 + i] = *b);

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

fn read_verity_params() -> std::io::Result<VerityParams> {
    let s = fs::read_to_string("/verity.params")?;
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 4 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad verity.params"));
    }
    Ok(VerityParams {
        data_blocks: parts[0].parse().map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad data_blocks"))?,
        hash_start:  parts[1].parse().map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad hash_start"))?,
        root_hash:   parts[2].to_string(),
        salt:        parts[3].to_string(),
    })
}

/// Verify the cmdline root hash matches the embedded params (tamper detection).
fn cmdline_verity_hash() -> Option<String> {
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    for param in cmdline.split_whitespace() {
        if let Some(h) = param.strip_prefix("katana.verity_root=") {
            return Some(h.to_string());
        }
    }
    None
}

const DM_DEVICE_NAME: &str = "katana-rootfs";

/// Ensure /dev/mapper/control exists — dm_mod is built-in but devtmpfs may not
/// have created the misc device node before we reach this code.
fn ensure_mapper_control() {
    if !Path::new("/dev/mapper/control").exists() {
        let _ = fs::create_dir_all("/dev/mapper");
        let p = CString::new("/dev/mapper/control").unwrap();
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
    let ctrl_path = CString::new("/dev/mapper/control").unwrap();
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
        data_loop, hash_loop,
        params.data_blocks, params.hash_start,
        &params.root_hash, &params.salt,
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
    buf[ts_off..ts_off+8].copy_from_slice(&0u64.to_ne_bytes());
    buf[ts_off+8..ts_off+16].copy_from_slice(&data_sectors.to_ne_bytes());
    // status (i32) = 0
    buf[ts_off+16..ts_off+20].copy_from_slice(&0i32.to_ne_bytes());
    // next (u32) = offset to next target from start of this spec = DM_TARGET_SPEC_SIZE + table_len + 1
    let next = (DM_TARGET_SPEC_SIZE + table_bytes.len() + 1) as u32;
    buf[ts_off+20..ts_off+24].copy_from_slice(&next.to_ne_bytes());
    // target_type[16] = "verity\0"
    let ttype = b"verity\0";
    buf[ts_off+24..ts_off+24+ttype.len()].copy_from_slice(ttype);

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
    if ret < 0 { return Err(std::io::Error::last_os_error()); }

    // 4. Create /dev/mapper/katana-rootfs device node.
    // devtmpfs auto-creates /dev/dm-N when the DM device is activated; wait for it
    // then symlink.  Fall back to mknod if devtmpfs is too slow.
    let dev_raw = u64::from_ne_bytes(buf[40..48].try_into().unwrap());
    let minor = ((dev_raw & 0xff) | ((dev_raw >> 12) & 0xfffff00)) as u32;
    let target = format!("/dev/mapper/{DM_DEVICE_NAME}");
    let dm_auto = format!("/dev/dm-{minor}");
    for _ in 0..20 {
        if Path::new(&dm_auto).exists() { break; }
        unsafe { libc::usleep(50_000) };
    }
    if Path::new(&dm_auto).exists() {
        let _ = std::os::unix::fs::symlink(&dm_auto, &target);
        log(&format!("dm node: {target} -> {dm_auto}"));
    } else {
        let node = CString::new(target.as_str()).unwrap();
        unsafe { libc::mknod(node.as_ptr(), libc::S_IFBLK | 0o600, dev_raw as libc::dev_t) };
        log(&format!("dm node: mknod {target} (dev={dev_raw:#x})"));
    }

    Ok(())
}

// ── squashfs mount ────────────────────────────────────────────────────────────

fn mount_squashfs(src: &str, mountpoint: &str) -> std::io::Result<()> {
    let src_c = CString::new(src).unwrap();
    let dst_c = CString::new(mountpoint).unwrap();
    let fs_c  = CString::new("squashfs").unwrap();
    let ret = unsafe {
        libc::mount(src_c.as_ptr(), dst_c.as_ptr(), fs_c.as_ptr(), libc::MS_RDONLY, std::ptr::null())
    };
    if ret < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

// ── First-boot installer prompt ────────────────────────────────────────────────
//
// Runs BEFORE switch_root so the user's disk choice is available before we
// pivot.  The choice is forwarded to katana-init via the KATANA_INSTALL_DISK
// environment variable (inherited through execv).

fn disk_size_str(name: &str) -> String {
    let sectors = fs::read_to_string(format!("/sys/block/{name}/size"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let gib = sectors as f64 * 512.0 / (1024.0 * 1024.0 * 1024.0);
    format!("{gib:.1} GiB")
}

/// List block devices from /sys/block/ that are real disks (not loop/cdrom/ram).
fn list_disks() -> Vec<String> {
    let mut disks = Vec::new();
    if let Ok(rd) = fs::read_dir("/sys/block") {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let skip = name.starts_with("loop")
                || name.starts_with("sr")
                || name.starts_with("ram")
                || name.starts_with("zram")
                || name.starts_with("nbd")
                || name.starts_with("dm-");
            if !skip { disks.push(name); }
        }
    }
    disks.sort();
    disks
}

/// Read one line from a raw file descriptor without BufReader (avoids borrow
/// conflict when the same File is used for both read and write).
fn fd_readline(fd: libc::c_int) -> String {
    let mut buf: Vec<u8> = Vec::with_capacity(32);
    let mut ch = 0u8;
    loop {
        let n = unsafe { libc::read(fd, &mut ch as *mut u8 as *mut libc::c_void, 1) };
        if n <= 0 || ch == b'\n' || ch == b'\r' { break; }
        // Rudimentary backspace support.
        if ch == 8 || ch == 127 { buf.pop(); } else { buf.push(ch); }
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// Display the First-Boot Installer menu on /dev/tty1 (VGA) and collect the
/// user's disk choice.  Returns Some("/dev/<disk>") or None (skip).
fn run_disk_prompt() -> Option<String> {
    // Open the VGA console directly — /dev/console may point to ttyS0 (serial).
    let mut tty = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty1")
        .or_else(|_| fs::OpenOptions::new().read(true).write(true).open("/dev/console"))
        .ok()?;
    let tty_fd = tty.as_raw_fd();

    let disks = list_disks();

    // Suppress kernel log noise so it doesn't overwrite the prompt text.
    let printk_saved = fs::read_to_string("/proc/sys/kernel/printk")
        .unwrap_or_default();
    let _ = fs::write("/proc/sys/kernel/printk", "1 4 1 7\n");

    let _ = writeln!(tty, "\r\n\x1b[1mKatana OS — First-Boot Installer\x1b[0m");
    let _ = writeln!(tty, "  0) Skip  (boot live, no installation)");
    for (i, name) in disks.iter().enumerate() {
        let _ = writeln!(tty, "  {}) /dev/{name}  ({})", i + 1, disk_size_str(name));
    }
    let _ = write!(tty, "Select disk [0 to skip]: ");

    // Read input via raw fd — `tty` stays in scope so the fd remains valid.
    let line = fd_readline(tty_fd);

    // Restore kernel log level before returning.
    if !printk_saved.is_empty() {
        let _ = fs::write("/proc/sys/kernel/printk", &printk_saved);
    }

    let choice = line.trim().to_string();
    if choice == "0" || choice.is_empty() {
        log("installer: skip selected — booting live");
        return None;
    }
    if let Ok(n) = choice.parse::<usize>() {
        if n >= 1 && n <= disks.len() {
            let disk = format!("/dev/{}", disks[n - 1]);
            log(&format!("installer: disk selected: {disk}"));
            return Some(disk);
        }
    }
    log("installer: unrecognised input — skipping");
    None
}

// ── /dev/kvm node ─────────────────────────────────────────────────────────────

fn ensure_kvm_node() {
    if Path::new("/dev/kvm").exists() { return; }
    let path_c = CString::new("/dev/kvm").unwrap();
    let dev = libc::makedev(10, 232);
    let ret = unsafe { libc::mknod(path_c.as_ptr(), libc::S_IFCHR | 0o666, dev) };
    if ret == 0 { log("/dev/kvm created"); }
}

// ── Loopback interface ────────────────────────────────────────────────────────

fn loopback_up() {
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if sock < 0 { return; }
    unsafe {
        let mut ifr: libc::ifreq = std::mem::zeroed();
        let name = b"lo\0";
        std::ptr::copy_nonoverlapping(name.as_ptr() as *const libc::c_char, ifr.ifr_name.as_mut_ptr(), name.len());
        if libc::ioctl(sock, libc::SIOCGIFFLAGS as _, &mut ifr as *mut _) == 0 {
            ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as i16;
            libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &ifr as *const _);
        }
        libc::close(sock);
    }
}

// ── switch_root ───────────────────────────────────────────────────────────────

fn switch_root(newroot: &str, init: &str) -> ! {
    // Step 1: move each pseudo-fs into the new root so katana-init has
    // /dev/console, /proc/cmdline, /sys, /run from the very first instruction.
    // Without this, execv succeeds but the new process has no /dev and dies
    // silently before printing a single byte.
    for fs in ["/dev", "/proc", "/sys", "/run"] {
        let dst = format!("{newroot}{fs}");
        let _ = fs::create_dir_all(&dst);
        let src_c = CString::new(fs).unwrap();
        let dst_c = CString::new(dst.as_str()).unwrap();
        let rc = unsafe {
            libc::mount(
                src_c.as_ptr(), dst_c.as_ptr(),
                std::ptr::null(), libc::MS_MOVE, std::ptr::null(),
            )
        };
        if rc < 0 {
            log(&format!("WARN: mount --move {fs} {dst}: {}", std::io::Error::last_os_error()));
        } else {
            log(&format!("mount --move {fs} → {dst}: ok"));
        }
    }

    // Step 2: pivot into the new root and exec the real init.
    let newroot_c = CString::new(newroot).unwrap();
    let init_c    = CString::new(init).unwrap();
    unsafe {
        if libc::chdir(newroot_c.as_ptr()) < 0 {
            fatal(&format!("chdir({newroot}): {}", std::io::Error::last_os_error()));
        }
        let dot   = CString::new(".").unwrap();
        let slash = CString::new("/").unwrap();
        let rc = libc::mount(
            dot.as_ptr(), slash.as_ptr(),
            std::ptr::null(), libc::MS_MOVE, std::ptr::null(),
        );
        if rc < 0 {
            fatal(&format!("mount --move . /: {}", std::io::Error::last_os_error()));
        }
        if libc::chroot(CString::new(".").unwrap().as_ptr()) < 0 {
            fatal(&format!("chroot .: {}", std::io::Error::last_os_error()));
        }
        let args: [*const libc::c_char; 2] = [init_c.as_ptr(), std::ptr::null()];
        libc::execv(init_c.as_ptr(), args.as_ptr());
        // execv only returns on failure — log it to /dev/console (already in newroot).
        fatal(&format!("execv({init}) failed: {}", std::io::Error::last_os_error()));
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() {
    // 1. Pseudo-filesystems.
    mount_pseudo();

    // 2. Kernel version.
    let kver = fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default().trim().to_string();

    // 3. Load loop + squashfs + dm-mod modules (no-op if builtin).
    for name in ["loop", "squashfs", "dm_mod", "dm_verity"] {
        try_insmod(&kver, name);
    }

    // 4. Parse verity params embedded in initrd.
    let params = match read_verity_params() {
        Ok(p) => p,
        Err(e) => fatal(&format!("read /verity.params: {e}")),
    };

    // 5. Verify cmdline root hash matches embedded params (tamper detection).
    if let Some(cmdline_hash) = cmdline_verity_hash() {
        if cmdline_hash != params.root_hash {
            fatal(&format!(
                "root hash mismatch: cmdline={} params={}",
                &cmdline_hash[..16], &params.root_hash[..16]
            ));
        }
        log(&format!("verity root hash verified: {}...", &params.root_hash[..16]));
    } else {
        log("WARN: katana.verity_root not in cmdline — skipping hash verification");
    }

    // 6. Attach loop devices: loop0 = squashfs data, loop1 = hash tree.
    log("mounting rootfs.squashfs via dm-verity...");
    let data_loop = match losetup("/rootfs.squashfs") {
        Ok(p) => p,
        Err(e) => fatal(&format!("losetup squashfs: {e}")),
    };
    let hash_loop = match losetup("/rootfs.squashfs.verity") {
        Ok(p) => p,
        Err(e) => fatal(&format!("losetup verity: {e}")),
    };
    log(&format!("loop devices: data={data_loop} hash={hash_loop}"));

    // 7. Create dm-verity device /dev/mapper/katana-rootfs.
    if let Err(e) = create_verity_device(&data_loop, &hash_loop, &params) {
        fatal(&format!("dm-verity create: {e}"));
    }
    log("dm-verity device created: /dev/mapper/katana-rootfs");

    // 8. Mount dm-verity device as squashfs.
    if let Err(e) = mount_squashfs("/dev/mapper/katana-rootfs", "/mnt/root") {
        fatal(&format!("mount squashfs: {e}"));
    }
    log("rootfs mounted (dm-verity verified)");

    // 9. Sanity check.
    if !Path::new("/mnt/root/usr/local/bin/katana-init").exists() {
        fatal("katana-init not found in squashfs");
    }

    // 10. Load additional modules from rootfs.
    let rootfs_mods = format!("/mnt/root/lib/modules/{kver}");

    // virtio transport + NIC — load in dependency order.
    // virtio_ring → virtio → virtio_pci → virtio_net
    // Without virtio_net the guest has no NIC and DHCP fails immediately.
    for name in ["virtio_ring", "virtio", "virtio_pci", "virtio_net"] {
        if let Ok(path) = find_ko(&rootfs_mods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e} (may already be built-in)")),
            }
        }
    }

    for name in ["overlay", "udp_tunnel", "ip6_udp_tunnel", "vxlan", "irqbypass", "kvm"] {
        if let Ok(path) = find_ko(&rootfs_mods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e}")),
            }
        }
    }
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let kvm_mod = if cpuinfo.contains("vmx") { "kvm_intel" }
                  else if cpuinfo.contains("svm") { "kvm_amd" }
                  else { log("WARN: no VMX/SVM (TCG)"); "" };
    if !kvm_mod.is_empty() {
        if let Ok(path) = find_ko(&rootfs_mods, kvm_mod) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {kvm_mod}: ok")),
                Err(e) => log(&format!("insmod {kvm_mod}: {e}")),
            }
        }
    }

    // 11. USB controllers + HID (keyboard support for the installer prompt).
    //
    // Dependency order is mandatory — finit_module rejects a module whose
    // symbol dependencies are not yet satisfied:
    //   usb_common → usbcore → [xhci/ehci/ohci]_hcd → hid → usbhid/hid_generic
    //
    // Pass 1: USB core + host controllers.
    for name in ["usb_common", "usbcore",
                 "ehci_hcd", "ohci_hcd", "xhci_hcd"] {
        if let Ok(path) = find_ko(&rootfs_mods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e} (may be built-in)")),
            }
        }
    }
    // Allow USB host controllers time to enumerate the bus before HID binds.
    unsafe { libc::usleep(500_000) };
    // Pass 2: HID core → HID drivers → input event interface.
    for name in ["hid", "usbhid", "hid_generic", "evdev"] {
        if let Ok(path) = find_ko(&rootfs_mods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e} (may be built-in)")),
            }
        }
    }

    // 12. /dev/kvm node + loopback.
    ensure_kvm_node();
    loopback_up();

    // 13. First-boot installer prompt — MUST run before switch_root.
    //     The result is passed to katana-init via KATANA_INSTALL_DISK env var
    //     so it can skip the interactive prompt (which would run after pivot_root
    //     and block the tokio async runtime).
    let install_disk = run_disk_prompt();
    let choice = install_disk.as_deref().unwrap_or("skip");
    let env_key = CString::new("KATANA_INSTALL_DISK").unwrap();
    let env_val = CString::new(choice).unwrap();
    unsafe { libc::setenv(env_key.as_ptr(), env_val.as_ptr(), 1) };

    // 14. switch_root — replaces this process; must be the final instruction.
    log("switch_root -> /mnt/root /usr/local/bin/katana-init");
    switch_root("/mnt/root", "/usr/local/bin/katana-init");
}
