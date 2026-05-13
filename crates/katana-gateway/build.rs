/// Build script for katana-gateway.
///
/// If the pre-built eBPF binary already exists (from a prior
/// `cargo +nightly build --target bpfel-unknown-none ...` run), copy it
/// directly.  Otherwise try to build it, falling back to an empty
/// placeholder so `include_bytes!()` still compiles.
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
    let ebpf_out = Path::new(&out_dir).join("katana-gateway-ebpf");

    println!("cargo:rerun-if-changed=ebpf/src/");
    println!("cargo:rerun-if-changed=ebpf/Cargo.toml");
    // Re-run if the pre-built binary appears or is updated (e.g. after a manual
    // `cargo +nightly build --target bpfel-unknown-none` invocation).
    println!("cargo:rerun-if-changed=ebpf/target/bpfel-unknown-none/release/katana-gateway-ebpf");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    let prebuilt = Path::new(&manifest_dir)
        .join("ebpf")
        .join("target")
        .join("bpfel-unknown-none")
        .join("release")
        .join("katana-gateway-ebpf");

    let src_dir = Path::new(&manifest_dir).join("ebpf").join("src");

    // 1. If a non-empty pre-built binary exists and is newer than the eBPF
    // source, use it. Otherwise rebuild so verifier-sensitive changes, like
    // checksum loop removal, are reflected in the embedded object.
    if prebuilt.exists()
        && prebuilt.metadata().map(|m| m.len()).unwrap_or(0) > 0
        && !source_newer_than_prebuilt(&src_dir, &prebuilt)
    {
        std::fs::copy(&prebuilt, &ebpf_out).expect("copy ebpf binary");
        return;
    }

    // 2. Try to compile with nightly + build-std.
    let llvm_lib = home_dir().join(".rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib");
    let status = Command::new("cargo")
        .args([
            "+nightly",
            "build",
            "--manifest-path",
            prebuilt
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("Cargo.toml")
                .to_str()
                .unwrap(),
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

    if let Ok(s) = status {
        if s.success() && prebuilt.exists() && prebuilt.metadata().map(|m| m.len()).unwrap_or(0) > 0
        {
            std::fs::copy(&prebuilt, &ebpf_out).expect("copy ebpf binary after build");
            return;
        }
    }

    // 3. Fallback: empty placeholder.
    std::fs::write(&ebpf_out, b"").expect("write ebpf placeholder");
    println!(
        "cargo:warning=eBPF programs not compiled — run: \
         LD_LIBRARY_PATH=~/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib \
         cargo +nightly build --manifest-path crates/katana-gateway/ebpf/Cargo.toml \
         --target bpfel-unknown-none -Z build-std=core --release"
    );
}

fn home_dir() -> std::path::PathBuf {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/root"))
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
