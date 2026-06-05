//! Initrd phase — runs when katana-machine is executed as /init inside the initrd.
//!
//! Talos-style: the same binary serves as both the initrd entry point and the
//! real PID 1.  At startup, main() checks if /rootfs.squashfs exists; if yes,
//! run() is called and never returns (exec's itself from the squashfs).

#![allow(unsafe_code)] // mknod / mount / ioctl / dm-verity ioctls — no safe wrapper exists
//!
//! Responsibilities:
//!   1. Mount pseudo-filesystems
//!   2. Load loop / squashfs / dm_mod / dm_verity kernel modules
//!   3. Parse /verity.params embedded in the initrd
//!   4. Verify root hash vs katana.verity_root= cmdline param
//!   5. Attach loop devices for squashfs data + hash tree
//!   6. Create /dev/mapper/katana-rootfs via device-mapper ioctls
//!   7. Mount dm-verity device as squashfs on /mnt/root
//!   8. Load KVM + networking modules from rootfs
//!   9. Create /dev/kvm node, bring loopback up
//!  10. switch_root → exec /usr/local/bin/katana-machine (ourselves, from squashfs)

use std::ffi::CString;
use std::fs;
use std::io::Write as _;
use std::os::unix::io::AsRawFd as _;
use std::path::Path;

fn log(msg: &str) {
    // /dev/kmsg broadcasts to ALL consoles (tty1 AND ttyS0 simultaneously).
    // Falls back to /dev/console before devtmpfs is mounted.
    let kmsg_line = format!("<6>katana-machine[initrd]: {msg}\n");
    if let Ok(mut f) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = f.write_all(kmsg_line.as_bytes());
    } else if let Ok(mut f) = fs::OpenOptions::new().write(true).open("/dev/console") {
        let _ = writeln!(f, "katana-machine[initrd]: {msg}");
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
    ] {
        let _ = fs::create_dir_all(dst);
        unsafe {
            let Ok(s) = cstring(src) else {
                log(&format!("mount {dst}: invalid source"));
                continue;
            };
            let Ok(d) = cstring(dst) else {
                log(&format!("mount {dst}: invalid target"));
                continue;
            };
            let Ok(f) = cstring(fstype) else {
                log(&format!("mount {dst}: invalid fstype"));
                continue;
            };
            libc::mount(s.as_ptr(), d.as_ptr(), f.as_ptr(), 0, std::ptr::null());
        }
    }
    let _ = fs::create_dir_all("/dev/mapper");
    let _ = fs::create_dir_all("/mnt/root");
}

// ── Kernel module loading ─────────────────────────────────────────────────────

fn insmod(path: &str) -> std::io::Result<()> {
    let file = fs::File::open(path)?;
    let ret =
        unsafe { libc::syscall(libc::SYS_finit_module, file.as_raw_fd(), c"".as_ptr(), 0i32) };
    if ret == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EEXIST) {
        return Ok(());
    }
    Err(err)
}

fn try_insmod(kver: &str, name: &str) {
    match find_ko(&format!("/lib/modules/{kver}"), name) {
        Err(_) => log(&format!(
            "insmod {name}: not in initrd (assume built-in or absent)"
        )),
        Ok(path) => match insmod(&path) {
            Ok(()) => log(&format!("insmod {name}: ok")),
            Err(e) => log(&format!("insmod {name}: FAILED: {e}")),
        },
    }
}

fn find_ko(base: &str, name: &str) -> std::io::Result<String> {
    // Module files use either underscores (dm_verity.ko) or dashes (dm-verity.ko).
    let target_under = format!("{}.ko", name);
    let target_dash = format!("{}.ko", name.replace('_', "-"));
    fn scan(dir: &Path, t1: &str, t2: &str) -> Option<String> {
        let Ok(rd) = fs::read_dir(dir) else {
            return None;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if let Some(r) = scan(&p, t1, t2) {
                    return Some(r);
                }
            } else {
                let fname = entry.file_name();
                let s = fname.to_string_lossy();
                if s == t1 || s == t2 {
                    return Some(p.to_string_lossy().into_owned());
                }
            }
        }
        None
    }
    scan(Path::new(base), &target_under, &target_dash)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "module not found"))
}

// ── losetup ──────────────────────────────────────────────────────────────────

const LOOP_CTL_GET_FREE: libc::Ioctl = 0x4C82_u32 as libc::Ioctl;
const LOOP_SET_FD: libc::Ioctl = 0x4C00_u32 as libc::Ioctl;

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
        let p = cstring(&loop_path)?;
        let dev = libc::makedev(7, free_num as _);
        unsafe {
            libc::mknod(p.as_ptr(), libc::S_IFBLK | 0o660, dev);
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

// ── Device Mapper / dm-verity ─────────────────────────────────────────────────

const DM_IOCTL_SIZE: usize = 312;
const DM_TARGET_SPEC_SIZE: usize = 40;
const DM_DEVICE_NAME: &str = "katana-rootfs";

const fn dm_code(cmd: u8) -> libc::Ioctl {
    ((3u32 << 30) | (0x138u32 << 16) | (0xFDu32 << 8) | cmd as u32) as libc::Ioctl
}
const DM_DEV_CREATE_IOCTL: libc::Ioctl = dm_code(3);
const DM_TABLE_LOAD_IOCTL: libc::Ioctl = dm_code(9);
const DM_DEV_SUSPEND_IOCTL: libc::Ioctl = dm_code(6); // 6=SUSPEND (5=RENAME — different cmd!)

fn make_dm_buf(name: &str, extra: usize) -> Vec<u8> {
    let total = DM_IOCTL_SIZE + extra;
    let mut buf = vec![0u8; total];
    // version[3] = {4,0,0}
    buf[0..4].copy_from_slice(&4u32.to_ne_bytes());
    // data_size
    (total as u32)
        .to_ne_bytes()
        .iter()
        .enumerate()
        .for_each(|(i, b)| buf[12 + i] = *b);
    // data_start = DM_IOCTL_SIZE
    (DM_IOCTL_SIZE as u32)
        .to_ne_bytes()
        .iter()
        .enumerate()
        .for_each(|(i, b)| buf[16 + i] = *b);
    // name at offset 48 (after dev: u64 at offset 40..48)
    // struct dm_ioctl: version[3](0) data_size(12) data_start(16) target_count(20)
    //   open_count(24) flags(28) event_nr(32) padding(36) dev(40) name(48)
    let nb = name.as_bytes();
    let l = nb.len().min(127);
    buf[48..48 + l].copy_from_slice(&nb[..l]);
    buf
}

struct VerityParams {
    data_blocks: u64,
    hash_start: u64,
    root_hash: String,
    salt: String,
}

fn read_verity_params() -> std::io::Result<VerityParams> {
    let s = fs::read_to_string("/verity.params")?;
    let p: Vec<&str> = s.split_whitespace().collect();
    if p.len() < 4 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad verity.params",
        ));
    }
    Ok(VerityParams {
        data_blocks: p[0]
            .parse()
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "data_blocks"))?,
        hash_start: p[1]
            .parse()
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "hash_start"))?,
        root_hash: p[2].to_string(),
        salt: p[3].to_string(),
    })
}

fn cmdline_verity_hash() -> Option<String> {
    let c = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    c.split_whitespace()
        .find_map(|p| p.strip_prefix("katana.verity_root=").map(|h| h.to_string()))
}

fn ensure_mapper_control() {
    // dm_mod is =y (built into kernel) but devtmpfs may not have auto-created
    // /dev/mapper/control yet if dm_mod init runs after devtmpfs mount.
    // mknod it explicitly: misc device, major=10, minor=236 (DM_CTRL_MINOR).
    if !Path::new("/dev/mapper/control").exists() {
        let Ok(p) = cstring("/dev/mapper/control") else {
            fatal("invalid /dev/mapper/control CString");
        };
        unsafe {
            libc::mknod(p.as_ptr(), libc::S_IFCHR | 0o600, libc::makedev(10, 236));
        }
        log("/dev/mapper/control: created via mknod (major=10, minor=236)");
    }
}

fn create_verity_device(data_loop: &str, hash_loop: &str, p: &VerityParams) -> std::io::Result<()> {
    ensure_mapper_control();
    let ctrl = unsafe { libc::open(c"/dev/mapper/control".as_ptr(), libc::O_RDWR) };
    if ctrl < 0 {
        return Err(std::io::Error::last_os_error());
    }

    // 1. DM_DEV_CREATE
    let mut buf = make_dm_buf(DM_DEVICE_NAME, 0);
    if unsafe { libc::ioctl(ctrl, DM_DEV_CREATE_IOCTL, buf.as_mut_ptr()) } < 0 {
        unsafe { libc::close(ctrl) };
        return Err(std::io::Error::last_os_error());
    }

    // 2. DM_TABLE_LOAD
    // dm_target_spec already carries sector_start, length, and target_type ("verity").
    // The params string contains only verity-specific arguments (no sector/type prefix):
    //   <version> <data_dev> <hash_dev> <data_block_size> <hash_block_size>
    //   <num_data_blocks> <hash_start_block> <algorithm> <digest> <salt>
    let data_sectors = p.data_blocks * 8;
    let table = format!(
        "1 {data_loop} {hash_loop} 4096 4096 {} {} sha256 {} {}",
        p.data_blocks, p.hash_start, p.root_hash, p.salt
    );
    let tb = table.as_bytes();
    let extra = DM_TARGET_SPEC_SIZE + tb.len() + 1;
    let mut buf = make_dm_buf(DM_DEVICE_NAME, extra);
    // target_count = 1 at offset 20; flags = DM_READONLY_FLAG (1) at offset 28
    buf[20..24].copy_from_slice(&1u32.to_ne_bytes());
    buf[28..32].copy_from_slice(&1u32.to_ne_bytes());
    let ts = DM_IOCTL_SIZE;
    // dm_target_spec offsets (within the spec struct):
    //   0: sector_start (u64)   8: length (u64)   16: status (i32)
    //   20: next (u32)          24: target_type[16]
    // next = 0 for the last (only) target — non-zero causes kernel to seek another target.
    buf[ts + 8..ts + 16].copy_from_slice(&data_sectors.to_ne_bytes());
    // next = 0 (single target, no successor)
    buf[ts + 20..ts + 24].copy_from_slice(&0u32.to_ne_bytes());
    buf[ts + 24..ts + 30].copy_from_slice(b"verity");
    buf[DM_IOCTL_SIZE + DM_TARGET_SPEC_SIZE..DM_IOCTL_SIZE + DM_TARGET_SPEC_SIZE + tb.len()]
        .copy_from_slice(tb);
    if unsafe { libc::ioctl(ctrl, DM_TABLE_LOAD_IOCTL, buf.as_mut_ptr()) } < 0 {
        unsafe { libc::close(ctrl) };
        return Err(std::io::Error::last_os_error());
    }

    // 3. DM_DEV_SUSPEND (flags=0 = activate)
    let mut buf = make_dm_buf(DM_DEVICE_NAME, 0);
    buf[28..32].copy_from_slice(&0u32.to_ne_bytes());
    let ret = unsafe { libc::ioctl(ctrl, DM_DEV_SUSPEND_IOCTL, buf.as_mut_ptr()) };
    unsafe { libc::close(ctrl) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error());
    }

    // 4. Create the device node.
    // dm_ioctl.dev (offset 40, u64) is filled by huge_encode_dev() which calls
    // new_encode_dev(): (minor&0xff) | (major<<8) | ((minor&~0xff)<<12).
    // This is already the userspace dev_t format — pass directly to mknod.
    let mut dev_raw_bytes = [0u8; 8];
    dev_raw_bytes.copy_from_slice(&buf[40..48]);
    let dev_raw = u64::from_ne_bytes(dev_raw_bytes);
    let major = ((dev_raw >> 8) & 0xfff) as u32;
    let minor = ((dev_raw & 0xff) | ((dev_raw >> 12) & 0xfffff00)) as u32;
    log(&format!(
        "dm device: raw={dev_raw:#x} major={major} minor={minor}"
    ));

    let target = format!("/dev/mapper/{DM_DEVICE_NAME}");

    // devtmpfs auto-creates /dev/dm-N when the DM device is activated.
    let dm_auto = format!("/dev/dm-{minor}");
    for _ in 0..20 {
        if Path::new(&dm_auto).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    if Path::new(&dm_auto).exists() {
        let _ = std::os::unix::fs::symlink(&dm_auto, &target);
        log(&format!("dm node: symlinked {target} -> {dm_auto}"));
    } else {
        // Fallback: mknod using dev_raw directly (already userspace dev_t format)
        let node = cstring(&target)?;
        unsafe {
            libc::mknod(node.as_ptr(), libc::S_IFBLK | 0o600, dev_raw as libc::dev_t);
        }
        log(&format!("dm node: mknod {target} (raw={dev_raw:#x})"));
    }

    Ok(())
}

// ── switch_root ───────────────────────────────────────────────────────────────

fn do_switch_root(newroot: &str, init: &str) -> ! {
    unsafe {
        let nr = cstring(newroot).unwrap_or_else(|e| fatal(&format!("switch_root newroot: {e}")));
        let iv = cstring(init).unwrap_or_else(|e| fatal(&format!("switch_root init: {e}")));
        if libc::chdir(nr.as_ptr()) < 0 {
            fatal("chdir failed");
        }
        let dot = cstring(".").unwrap_or_else(|e| fatal(&format!("switch_root dot: {e}")));
        let slash = cstring("/").unwrap_or_else(|e| fatal(&format!("switch_root slash: {e}")));
        libc::mount(
            dot.as_ptr(),
            slash.as_ptr(),
            std::ptr::null(),
            libc::MS_MOVE,
            std::ptr::null(),
        );
        libc::chroot(dot.as_ptr());
        let args: [*const libc::c_char; 2] = [iv.as_ptr(), std::ptr::null()];
        libc::execv(iv.as_ptr(), args.as_ptr());
        fatal("execv failed");
    }
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Called from main() when /rootfs.squashfs is detected. Never returns.
pub fn run() -> ! {
    log("initrd phase — Talos-style single binary boot");

    // 1. Pseudo-filesystems.
    mount_pseudo();

    // 2. Kernel version.
    let kver = fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_string();

    // 3. Load essential modules in dependency order.
    // With the Katana custom kernel (monolithic), these are all built-in (=y)
    // and try_insmod will log "not in initrd (assume built-in or absent)" for each.
    // With an Ubuntu generic kernel, dm_mod/dm_bufio/dm_verity are =m and must
    // be in the initrd — iso.sh copies them from linux-modules-${HOST_KVER}.deb.
    // Load order matters: dm_mod → dm_bufio → dm_verity (dependency chain).
    for name in ["loop", "squashfs", "dm_mod", "dm_bufio", "dm_verity"] {
        try_insmod(&kver, name);
    }

    // 4. Verity params.
    let params = match read_verity_params() {
        Ok(p) => p,
        Err(e) => fatal(&format!("read verity.params: {e}")),
    };

    // 5. Verify root hash.
    match cmdline_verity_hash() {
        Some(h) if h == params.root_hash => log(&format!(
            "root hash verified: {}...",
            &params.root_hash[..16]
        )),
        Some(h) => fatal(&format!(
            "hash mismatch: cmdline={} params={}",
            &h[..16],
            &params.root_hash[..16]
        )),
        None => log("WARN: katana.verity_root not in cmdline"),
    }

    // 6. Loop devices.
    log("attaching loop devices...");
    let data_loop =
        losetup("/rootfs.squashfs").unwrap_or_else(|e| fatal(&format!("losetup squashfs: {e}")));
    let hash_loop = losetup("/rootfs.squashfs.verity")
        .unwrap_or_else(|e| fatal(&format!("losetup verity: {e}")));

    // 7. dm-verity device.
    create_verity_device(&data_loop, &hash_loop, &params)
        .unwrap_or_else(|e| fatal(&format!("dm-verity: {e}")));
    log("dm-verity: /dev/mapper/katana-rootfs ready");

    // 8. Mount rootfs.
    unsafe {
        let src = cstring("/dev/mapper/katana-rootfs")
            .unwrap_or_else(|e| fatal(&format!("mount source CString: {e}")));
        let dst =
            cstring("/mnt/root").unwrap_or_else(|e| fatal(&format!("mount target CString: {e}")));
        let fs = cstring("squashfs").unwrap_or_else(|e| fatal(&format!("mount fs CString: {e}")));
        if libc::mount(
            src.as_ptr(),
            dst.as_ptr(),
            fs.as_ptr(),
            libc::MS_RDONLY,
            std::ptr::null(),
        ) < 0
        {
            fatal(&format!(
                "mount squashfs: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    log("rootfs mounted (dm-verity verified)");

    let real_init = if Path::new("/mnt/root/usr/local/bin/katana-machine").exists() {
        "/usr/local/bin/katana-machine"
    } else if Path::new("/mnt/root/usr/local/bin/katana-init").exists() {
        "/usr/local/bin/katana-init"
    } else {
        fatal("katana-machine not found in squashfs");
    };

    // 9. Load KVM + networking modules from rootfs.
    // Load virtio transport + NIC first (dependency order) so the guest NIC
    // is available before DHCP runs.  On the custom monolithic kernel these
    // are built-in (=y); try_insmod logs "not in rootfs" and continues.
    // On the Ubuntu generic kernel they are =m and MUST be loaded here.
    let rmods = format!("/mnt/root/lib/modules/{kver}");
    for name in ["virtio_ring", "virtio", "virtio_pci", "virtio_net"] {
        if let Ok(path) = find_ko(&rmods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e} (may be built-in)")),
            }
        }
    }
    for name in [
        "overlay",
        "udp_tunnel",
        "ip6_udp_tunnel",
        "vxlan",
        "irqbypass",
        "kvm",
    ] {
        if let Ok(path) = find_ko(&rmods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e}")),
            }
        }
    }
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let kvm_mod = if cpuinfo.contains("vmx") {
        "kvm_intel"
    } else if cpuinfo.contains("svm") {
        "kvm_amd"
    } else {
        ""
    };
    if !kvm_mod.is_empty() {
        if let Ok(path) = find_ko(&rmods, kvm_mod) {
            let _ = insmod(&path);
            log(&format!("insmod {kvm_mod}: ok"));
        }
    }

    // 10. USB controllers + HID (keyboard support for the installer prompt).
    //
    // Dependency order is mandatory — finit_module rejects a module whose
    // symbol dependencies are not yet satisfied:
    //   usb_common → usbcore → [xhci/ehci/ohci]_hcd → hid → usbhid/hid_generic
    //
    // Pass 1: USB core + host controllers.
    for name in ["usb_common", "usbcore", "ehci_hcd", "ohci_hcd", "xhci_hcd"] {
        if let Ok(path) = find_ko(&rmods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e} (may be built-in)")),
            }
        }
    }
    // Allow the USB host controllers time to enumerate the bus and announce
    // connected devices before the HID driver tries to bind to the keyboard.
    std::thread::sleep(std::time::Duration::from_millis(500));
    // Pass 2: HID core → HID drivers → input event interface.
    for name in ["hid", "usbhid", "hid_generic", "evdev"] {
        if let Ok(path) = find_ko(&rmods, name) {
            match insmod(&path) {
                Ok(()) => log(&format!("insmod {name}: ok")),
                Err(e) => log(&format!("insmod {name}: {e} (may be built-in)")),
            }
        }
    }

    // 12. /dev/kvm + loopback.
    if !Path::new("/dev/kvm").exists() {
        let p = cstring("/dev/kvm").unwrap_or_else(|e| fatal(&format!("/dev/kvm CString: {e}")));
        unsafe {
            libc::mknod(p.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(10, 232));
        }
        log("/dev/kvm created");
    }
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if sock >= 0 {
        unsafe {
            let mut ifr: libc::ifreq = std::mem::zeroed();
            let n = b"lo\0";
            std::ptr::copy_nonoverlapping(
                n.as_ptr() as *const libc::c_char,
                ifr.ifr_name.as_mut_ptr(),
                3,
            );
            if libc::ioctl(sock, libc::SIOCGIFFLAGS as _, &mut ifr as *mut _) == 0 {
                ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as i16;
                libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &ifr as *const _);
            }
            libc::close(sock);
        }
    }

    // 13. switch_root → exec ourselves from squashfs (Talos-style).
    log(&format!("switch_root -> /mnt/root {real_init}"));
    do_switch_root("/mnt/root", real_init);
}
