fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure().compile(
        &["../../proto/export.proto", "../../proto/stats.proto"],
        &["../../proto"],
    )?;
    Ok(())
}
