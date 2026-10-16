use std::time::Duration;
use std::time::Instant;

use crate::BuildError;

/// The bounds on every run of a [`Vm`](crate::Vm). A run may ask for a shorter timeout; nothing
/// else changes per run.
#[derive(Clone, Debug)]
pub struct VmLimits {
    /// Maximum time a run takes, including the tool calls it waits on. Sub-agents that tool calls
    /// spawned are cancelled when the run ends, and the tool's result waits for them, which may
    /// take longer.
    pub max_timeout: Duration,
    /// QuickJS heap limit in bytes. It, the bridge and the output must fit in
    /// [`max_wasm_memory`](Self::max_wasm_memory), so running out of it is an error the program
    /// can catch.
    pub max_qjs_memory: usize,
    /// WebAssembly linear memory limit in bytes.
    pub max_wasm_memory: usize,
    /// QuickJS stack limit in bytes, at most [`VmLimits::MAX_QJS_STACK`]. Reaching it raises an
    /// error the program can catch. Deep enough, recursion exhausts
    /// [`max_wasm_stack`](Self::max_wasm_stack) first and the run fails instead.
    pub max_qjs_stack: usize,
    /// WebAssembly stack limit in bytes. Deep JavaScript recursion uses about 2.5 times as much of
    /// it as of [`max_qjs_stack`](Self::max_qjs_stack), so keep it at least that much larger for
    /// QuickJS's own, catchable, limit to be reached first.
    pub max_wasm_stack: usize,
    /// Maximum WebAssembly fuel consumed per run.
    pub max_fuel: u64,
    /// Fuel interval between cooperative executor yields.
    pub fuel_yield: u64,
    /// Maximum UTF-8 JavaScript source length.
    pub max_source_bytes: usize,
    /// Maximum serialized size of one tool call's result, as the program receives it.
    pub max_bridge_bytes: usize,
    /// Maximum length of an error message in bytes, at least 64; longer ones are cut.
    pub max_diagnostic_bytes: usize,
    /// Maximum serialized size of a run's output in bytes: its `text`, `image` and `console`
    /// calls and its return value, as content blocks. The result's header, the numbering of its
    /// text items and the host's notices are not counted.
    pub max_output_bytes: usize,
    /// Maximum decoded bytes per emitted image.
    pub max_image_decoded_bytes: usize,
    /// Maximum `text`, `image` and `console` calls a run makes, counting its return value.
    pub max_blocks: usize,
    /// Maximum images a run outputs.
    pub max_images: usize,
    /// Maximum tool calls per run, counting those waiting to start. A call beyond it is refused.
    pub max_calls: u32,
    /// Maximum tool calls in flight at once. A call beyond it waits to start until one finishes.
    pub max_in_flight: usize,
    /// Maximum combined argument bytes of the tool calls in flight. A call that would exceed it
    /// waits to start until enough finish; one whose arguments alone exceed it is refused.
    /// Calls waiting to start keep their arguments in the guest's memory, so this bounds the
    /// arguments the host holds; many large waiting arguments can exhaust the guest's memory and
    /// fail the run.
    pub max_in_flight_bytes: usize,
    /// Maximum QuickJS Promise jobs per run.
    pub max_jobs: usize,
}
impl Default for VmLimits {
    fn default() -> Self {
        Self {
            max_timeout: Duration::from_secs(600),
            max_qjs_memory: 64 * 1024 * 1024,
            max_wasm_memory: 128 * 1024 * 1024,
            max_qjs_stack: 256 * 1024,
            max_wasm_stack: 1024 * 1024,
            max_fuel: 2_000_000_000,
            fuel_yield: 100_000,
            max_source_bytes: 64 * 1024,
            max_bridge_bytes: 4 * 1024 * 1024,
            max_diagnostic_bytes: 4 * 1024,
            max_output_bytes: 4 * 1024 * 1024,
            max_image_decoded_bytes: 2 * 1024 * 1024,
            max_blocks: 1024,
            max_images: 32,
            max_calls: 32,
            max_in_flight: 8,
            max_in_flight_bytes: 8 * 1024 * 1024,
            max_jobs: 100_000,
        }
    }
}
impl VmLimits {
    /// The largest [`max_qjs_stack`](Self::max_qjs_stack). The guest's own stack is 1 MiB with no
    /// guard page, so QuickJS must stop well short of it.
    pub const MAX_QJS_STACK: usize = 768 * 1024;

    pub(crate) fn validate(&self) -> Result<(), BuildError> {
        let check =
            |ok: bool, why: &str| if ok { Ok(()) } else { Err(BuildError::VmLimits(why.into())) };
        for size in [
            self.max_qjs_memory,
            self.max_wasm_memory,
            self.max_qjs_stack,
            self.max_wasm_stack,
            self.max_source_bytes,
            self.max_bridge_bytes,
            self.max_diagnostic_bytes,
            self.max_output_bytes,
            self.max_image_decoded_bytes,
            self.max_blocks,
            self.max_images,
            self.max_in_flight,
            self.max_in_flight_bytes,
            self.max_jobs,
        ] {
            check(size > 0 && size <= i32::MAX as usize, "every size is from 1 to i32::MAX")?;
        }
        check(self.max_diagnostic_bytes >= 64, "the diagnostic limit is at least 64 bytes")?;
        check(
            self.max_qjs_stack <= Self::MAX_QJS_STACK,
            "the QuickJS stack exceeds MAX_QJS_STACK",
        )?;
        check(
            self.max_timeout.as_millis() > 0
                && Instant::now().checked_add(self.max_timeout).is_some(),
            "the timeout is positive and representable",
        )?;
        check(
            self.max_fuel > 0 && self.fuel_yield > 0 && self.fuel_yield <= self.max_fuel,
            "fuel and its yield interval are positive, the interval at most the fuel",
        )?;
        check(
            self.max_calls > 0
                && self.max_calls <= i32::MAX as u32
                && self.max_in_flight <= self.max_calls as usize
                && self.max_images <= self.max_blocks,
            "calls in flight are at most calls, and images at most blocks",
        )?;
        let image = self
            .image_encoded_bytes()
            .ok_or(BuildError::VmLimits("image size overflows".into()))?;
        check(image + 256 <= self.max_bridge_bytes, "the bridge holds the largest image")?;
        let envelope =
            self.envelope_bytes().ok_or(BuildError::VmLimits("output size overflows".into()))?;
        // The guest's linear memory holds the QuickJS heap, its result buffer, the serialized
        // output it hands the host and its envelope, with room for the program's source and the
        // runtime itself.
        let used = [
            self.max_qjs_memory,
            self.max_bridge_bytes,
            self.max_output_bytes,
            envelope,
            2 * self.max_source_bytes,
            4 << 20,
        ]
        .into_iter()
        .try_fold(0usize, usize::checked_add);
        check(
            used.is_some_and(|used| used <= self.max_wasm_memory),
            "the QuickJS heap, bridge and output fit in WebAssembly memory",
        )
    }

    pub(crate) fn image_encoded_bytes(&self) -> Option<usize> {
        self.max_image_decoded_bytes.checked_add(2)?.checked_div(3)?.checked_mul(4)
    }

    /// The largest envelope the guest returns: an error, which JSON may escape to six bytes a
    /// byte.
    pub(crate) fn envelope_bytes(&self) -> Option<usize> {
        self.max_diagnostic_bytes
            .checked_mul(6)?
            .checked_add(256)
            .filter(|n| *n <= i32::MAX as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::VmLimits;
    use crate::Vm;

    fn rejection(limits: VmLimits) -> String {
        limits.validate().unwrap_err().to_string()
    }

    #[test]
    fn limits_are_checked_before_the_guest_is_compiled() {
        let invalid = VmLimits { max_images: 1025, ..Default::default() };
        let error = Vm::from_guest(b"not a module", invalid).err().unwrap().to_string();
        assert!(error.contains("images at most blocks"), "{error}");
        for cap in [1, 63] {
            assert!(
                rejection(VmLimits { max_diagnostic_bytes: cap, ..Default::default() })
                    .contains("64")
            );
        }
        VmLimits { max_diagnostic_bytes: 64, ..Default::default() }.validate().unwrap();
        assert!(
            rejection(VmLimits { max_bridge_bytes: 1, ..Default::default() }).contains("bridge")
        );
        let stack = VmLimits { max_qjs_stack: VmLimits::MAX_QJS_STACK + 1, ..Default::default() };
        assert!(rejection(stack).contains("stack"));
    }

    #[test]
    fn the_quickjs_heap_must_fit_in_webassembly_memory() {
        let limits =
            VmLimits { max_qjs_memory: 128 << 20, max_wasm_memory: 8 << 20, ..Default::default() };
        assert!(rejection(limits).contains("fit in WebAssembly memory"));
        VmLimits::default().validate().unwrap();
    }
}
