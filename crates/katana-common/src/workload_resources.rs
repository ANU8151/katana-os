pub const MIN_KATA_MEMORY_MIB: u32 = 256;

/// Validate the requested minimum. Zero selects the node's runtime default.
pub fn validate_kata_memory_min(memory_mb_min: u64) -> Result<(), String> {
    if memory_mb_min != 0 && memory_mb_min < u64::from(MIN_KATA_MEMORY_MIB) {
        return Err(format!(
            "memory_mb_min is {memory_mb_min} MiB, but Kata micro-VMs require at least {MIN_KATA_MEMORY_MIB} MiB RAM"
        ));
    }
    Ok(())
}
