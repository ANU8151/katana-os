use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
    let ebpf_out = Path::new(&out_dir).join("katana-network-ebpf");

    println!("cargo:rerun-if-changed=ebpf/src/");
    println!("cargo:rerun-if-changed=ebpf/Cargo.toml");
    println!("cargo:rerun-if-changed=ebpf/target/bpfel-unknown-none/release/katana-network-ebpf");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    let ebpf_dir = Path::new(&manifest_dir).join("ebpf");
    let prebuilt = ebpf_dir
        .join("target")
        .join("bpfel-unknown-none")
        .join("release")
        .join("katana-network-ebpf");

    let src_dir = ebpf_dir.join("src");
    if prebuilt.exists()
        && prebuilt.metadata().map(|m| m.len()).unwrap_or(0) > 0
        && !source_newer_than_prebuilt(&src_dir, &prebuilt)
    {
        std::fs::copy(&prebuilt, &ebpf_out).expect("copy ebpf binary");
        return;
    }

    let llvm_lib = home_dir().join(".rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib");
    let status = Command::new("cargo")
        .args([
            "+nightly",
            "build",
            "--manifest-path",
            ebpf_dir.join("Cargo.toml").to_str().unwrap(),
            "--target",
            "bpfel-unknown-none",
            "-Z",
            "build-std=core",
            "--release",
            "--quiet",
        ])
        .env(
            "LD_LIBRARY_PATH",
            format!(
                "{}:{}",
                llvm_lib.display(),
                std::env::var("LD_LIBRARY_PATH").unwrap_or_default()
            ),
        )
        .status();

    if let Ok(status) = status {
        if status.success()
            && prebuilt.exists()
            && prebuilt.metadata().map(|m| m.len()).unwrap_or(0) > 0
        {
            std::fs::copy(&prebuilt, &ebpf_out).expect("copy ebpf binary after build");
            return;
        }
    }

    std::fs::write(&ebpf_out, b"").expect("write ebpf placeholder");
    println!(
        "cargo:warning=eBPF connection tracing not compiled - run: \
         LD_LIBRARY_PATH=~/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib \
         cargo +nightly build --manifest-path crates/katana-network/ebpf/Cargo.toml \
         --target bpfel-unknown-none -Z build-std=core --release"
    );
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/root"))
}

fn source_newer_than_prebuilt(src_dir: &Path, prebuilt: &Path) -> bool {
    let Ok(prebuilt_mtime) = prebuilt.metadata().and_then(|m| m.modified()) else {
        return true;
    };

    let mut stack = vec![PathBuf::from(src_dir)];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            if meta
                .modified()
                .map(|mtime| mtime > prebuilt_mtime)
                .unwrap_or(false)
            {
                return true;
            }
        }
    }

    false
}
