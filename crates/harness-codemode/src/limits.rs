use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;

/// Startup resource policy. Per-call options may only lower these bounds.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Maximum script execution time; owned child cleanup may take longer.
    pub timeout: Duration,
    /// QuickJS heap limit in bytes.
    pub qjs_memory: usize,
    /// WebAssembly linear memory limit in bytes.
    pub wasm_memory: usize,
    /// QuickJS stack limit in bytes.
    pub qjs_stack: usize,
    /// WebAssembly stack limit in bytes.
    pub wasm_stack: usize,
    /// Maximum WebAssembly fuel consumed per call.
    pub fuel: u64,
    /// Fuel interval between cooperative executor yields.
    pub fuel_yield: u64,
    /// Maximum UTF-8 JavaScript source length.
    pub source_bytes: usize,
    /// Maximum serialized native completion size in bytes.
    pub bridge_bytes: usize,
    /// Maximum error diagnostic length in bytes; at least 64.
    pub diagnostic_bytes: usize,
    /// Maximum serialized output size in bytes.
    pub output_bytes: usize,
    /// Maximum decoded bytes per emitted image.
    pub image_decoded_bytes: usize,
    /// Maximum emitted content blocks, including cleanup notices.
    pub max_blocks: usize,
    /// Maximum emitted image blocks.
    pub max_images: usize,
    /// Maximum native calls and retained child-agent leases per invocation.
    pub max_calls: u32,
    /// Maximum outstanding native calls and queued results.
    pub max_pending: usize,
    /// Maximum combined serialized argument and queued-result bytes.
    pub pending_bytes: usize,
    /// Maximum QuickJS Promise jobs executed per invocation.
    pub max_jobs: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(2),
            qjs_memory: 64 * 1024 * 1024,
            wasm_memory: 128 * 1024 * 1024,
            qjs_stack: 256 * 1024,
            wasm_stack: 512 * 1024,
            fuel: 2_000_000_000,
            fuel_yield: 100_000,
            source_bytes: 64 * 1024,
            bridge_bytes: 4 * 1024 * 1024,
            diagnostic_bytes: 4 * 1024,
            output_bytes: 4 * 1024 * 1024,
            image_decoded_bytes: 2 * 1024 * 1024,
            max_blocks: 1024,
            max_images: 32,
            max_calls: 32,
            max_pending: 8,
            pending_bytes: 8 * 1024 * 1024,
            max_jobs: 100_000,
        }
    }
}
impl Limits {
    pub(super) fn validate(&self) -> Result<()> {
        for size in [
            self.qjs_memory,
            self.wasm_memory,
            self.qjs_stack,
            self.wasm_stack,
            self.source_bytes,
            self.bridge_bytes,
            self.diagnostic_bytes,
            self.output_bytes,
            self.image_decoded_bytes,
            self.max_blocks,
            self.max_images,
            self.max_pending,
            self.pending_bytes,
            self.max_jobs,
        ] {
            ensure!(size > 0 && size <= i32::MAX as usize, "invalid startup limit");
        }
        ensure!(self.diagnostic_bytes >= 64, "diagnostic limit must be at least 64 bytes");
        ensure!(
            self.timeout.as_millis() > 0
                && self.timeout.as_millis() <= usize::MAX as u128
                && Instant::now().checked_add(self.timeout).is_some(),
            "invalid startup deadline"
        );
        ensure!(
            self.fuel > 0 && self.fuel_yield > 0 && self.fuel_yield <= self.fuel,
            "invalid startup fuel"
        );
        ensure!(
            self.max_calls > 0
                && self.max_calls <= i32::MAX as u32
                && self.max_pending <= self.max_calls as usize
                && self.max_images <= self.max_blocks,
            "invalid startup count limits"
        );
        ensure!(
            self.image_encoded_bytes()? + 256 <= self.bridge_bytes,
            "bridge cannot hold the configured image limit"
        );
        self.envelope_bytes(self.output_bytes)?;
        Ok(())
    }
    pub(super) fn image_encoded_bytes(&self) -> Result<usize> {
        self.image_decoded_bytes
            .checked_add(2)
            .and_then(|n| n.checked_div(3))
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| anyhow!("image limit overflow"))
    }
    pub(super) fn envelope_bytes(&self, output: usize) -> Result<usize> {
        // JSON string wrapping may escape every byte; bound the envelope before reading it.
        output
            .checked_mul(6)
            .and_then(|n| n.checked_add(256))
            .filter(|n| *n <= i32::MAX as usize)
            .ok_or_else(|| anyhow!("envelope limit overflow"))
    }
}

#[cfg(test)]
mod tests {
    use super::Limits;
    use crate::Vm;
    use crate::output::bounded_message;

    #[test]
    fn startup_limits_are_checked_before_module_compilation() {
        let invalid = Limits { max_images: 1025, ..Default::default() };
        assert!(
            Vm::from_bytes_with_limits(b"not a module", invalid)
                .err()
                .unwrap()
                .to_string()
                .contains("startup count")
        );
        for cap in [1, 63] {
            let invalid = Limits { diagnostic_bytes: cap, ..Default::default() };
            assert!(invalid.validate().unwrap_err().to_string().contains("at least 64"));
        }
        Limits { diagnostic_bytes: 64, ..Default::default() }.validate().unwrap();
        let fallback = bounded_message(format_args!("{}", "x".repeat(65)), 64)
            .unwrap_or_else(|_| "host bridge error exceeds diagnostic bound".into());
        assert!(fallback.len() <= 64);
        let invalid = Limits { bridge_bytes: 1, ..Default::default() };
        assert!(invalid.validate().unwrap_err().to_string().contains("bridge"));
    }
}
