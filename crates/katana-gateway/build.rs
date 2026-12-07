/// Build script for katana-gateway.
///
/// If the pre-built eBPF binary already exists (from a prior
/// `cargo +nightly build --target bpfel-unknown-none ...` run), copy it
/// directly. Otherwise build it and fail hard if a valid artifact is not
/// produced.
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
    let ebpf_dir = Path::new(&manifest_dir).join("ebpf");
    let prebuilt = ebpf_dir.join("target/bpfel-unknown-none/release/katana-gateway-ebpf");
    let src_dir = ebpf_dir.join("src");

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
        .current_dir(&ebpf_dir)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC")
        .env_remove("RUSTDOC")
        .args([
            "+nightly",
            "build",
            "--target-dir",
            "target",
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

    match status {
        Ok(s)
            if s.success()
                && prebuilt.exists()
                && prebuilt.metadata().map(|m| m.len()).unwrap_or(0) > 0 =>
        {
            std::fs::copy(&prebuilt, &ebpf_out).expect("copy ebpf binary after build");
        }
        Ok(s) => {
            panic!("eBPF programs failed to compile successfully: cargo exited with {s}");
        }
        Err(e) => {
            panic!("failed to execute eBPF build command: {e}");
        }
    }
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
