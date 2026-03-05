/// Build script for ironkata-gateway.
///
/// Ensures eBPF bytecode placeholder exists for `include_bytes!()`.
/// Real eBPF programs are compiled separately for bpfel-unknown-none:
///
///   cargo +nightly build -p ironkata-gateway-ebpf \
///     --target bpfel-unknown-none -Z build-std=core --release
///
/// The compiled ELF is then copied to `$OUT_DIR/ironkata-gateway-ebpf`.
fn main() {
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");

    println!("cargo:rerun-if-changed=ebpf/src/");
    println!("cargo:rerun-if-changed=ebpf/Cargo.toml");

    // Write an empty placeholder so include_bytes! succeeds even when
    // eBPF programs have not been compiled for the BPF target.
    let ebpf_path = std::path::Path::new(&out_dir).join("ironkata-gateway-ebpf");
    if !ebpf_path.exists() {
        std::fs::write(&ebpf_path, b"").expect("write ebpf placeholder");
    }
}
