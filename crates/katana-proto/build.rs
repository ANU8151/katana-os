fn main() -> Result<(), Box<dyn std::error::Error>> {
    let protos = [
        "../../proto/machine.proto",
        "../../proto/network.proto",
        "../../proto/workload.proto",
        "../../proto/gateway.proto",
        "../../proto/tenant.proto",
        "../../proto/resource.proto",
        "../../proto/storage.proto",
        "../../proto/attestation.proto",
        "../../proto/secret.proto",
        "../../proto/trustd.proto",
        "../../proto/events_sink.proto",
        "../../proto/maintenance.proto",
    ];

    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .type_attribute(
            "katana.workload.v1.SecretMount",
            "#[derive(serde::Serialize, serde::Deserialize)]",
        )
        .compile_protos(&protos, &["../../proto"])?;

    for proto in &protos {
        println!("cargo:rerun-if-changed={proto}");
    }

    Ok(())
}
