// The files under proto/ are the Canton Ledger API protos (Canton 3.5.7) exactly as the
// canton-proto 0.3.4 crate vendors them (Apache-2.0), each listed in its proto/SHA256SUMS.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config = prost_build::Config::new();

    // Generate our own google.protobuf types with serde::Serialize
    // (prost_types doesn't implement Serialize)
    config.compile_well_known_types();
    config.extern_path(".google.protobuf.BoolValue", "bool");
    // Empty is `()`, as prost generates it by default (the vendored hasher matches on it).
    config.extern_path(".google.protobuf.Empty", "()");

    config.type_attribute(".", "#[derive(serde::Serialize)]");

    config.compile_protos(
        &["proto/com/daml/ledger/api/v2/interactive/interactive_submission_service.proto"],
        &["proto"],
    )?;
    println!("cargo:rerun-if-changed=proto/");
    Ok(())
}
