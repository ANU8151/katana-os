use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    if let Err(error) = run() {
        eprintln!("katana-network build error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let out_dir = std::env::var("OUT_DIR").map_err(|error| format!("OUT_DIR not set: {error}"))?;
    let ebpf_out = Path::new(&out_dir).join("katana-network-ebpf");

    println!("cargo:rerun-if-changed=ebpf/src/");
    println!("cargo:rerun-if-changed=ebpf/Cargo.toml");
    println!("cargo:rerun-if-changed=ebpf/target/bpfel-unknown-none/release/katana-network-ebpf");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .map_err(|error| format!("CARGO_MANIFEST_DIR not set: {error}"))?;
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
        std::fs::copy(&prebuilt, &ebpf_out)
            .map_err(|error| format!("copy prebuilt eBPF binary: {error}"))?;
        return Ok(());
    }

    let manifest_path = ebpf_dir.join("Cargo.toml");
    let manifest_path = manifest_path.to_str().ok_or_else(|| {
        format!(
            "eBPF Cargo.toml path is not UTF-8: {}",
            manifest_path.display()
        )
    })?;
    let llvm_lib = home_dir().join(".rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib");
    let status = Command::new("cargo")
        .args([
            "+nightly",
            "build",
            "--manifest-path",
            manifest_path,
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
        Ok(status)
            if status.success()
                && prebuilt.exists()
                && prebuilt.metadata().map(|m| m.len()).unwrap_or(0) > 0 =>
        {
            std::fs::copy(&prebuilt, &ebpf_out)
                .map_err(|error| format!("copy eBPF binary after build: {error}"))?;
            Ok(())
        }
        Ok(status) => Err(format!(
            "eBPF connection tracing failed to compile successfully: cargo exited with {status}"
        )),
        Err(error) => Err(format!("failed to execute eBPF build command: {error}")),
    }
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
