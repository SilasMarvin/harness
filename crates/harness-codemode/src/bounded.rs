//! Writing without exceeding a byte limit.

/// Counts the bytes written to it, failing once they would exceed `remaining`.
pub(crate) struct ByteCounter {
    pub(crate) remaining: usize,
    pub(crate) written: usize,
}

impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::Error::other("output bound"));
        }
        self.remaining -= bytes.len();
        self.written += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A buffer that fails a write which would take it past `cap` bytes, without growing past it.
pub(crate) struct BoundedBuffer {
    pub(crate) bytes: Vec<u8>,
    pub(crate) cap: usize,
}

impl std::io::Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.cap.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("bridge bound"));
        }
        self.bytes.reserve_exact(bytes.len());
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const TRUNCATED: &str = "… (truncated)";

/// `args` formatted, cut at a character boundary to fit `cap` bytes, marked when cut.
pub(crate) fn truncated(args: std::fmt::Arguments<'_>, cap: usize) -> String {
    let mut text = args.to_string();
    if text.len() > cap {
        let mut end = cap.saturating_sub(TRUNCATED.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        if cap >= TRUNCATED.len() {
            text.push_str(TRUNCATED);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::truncated;

    #[test]
    fn long_text_is_cut_at_a_character_boundary_and_marked() {
        let text = truncated(format_args!("{}", "文".repeat(100)), 64);
        assert!(text.len() <= 64 && text.ends_with("… (truncated)"), "{text}");
        assert_eq!(truncated(format_args!("short"), 64), "short");
    }
}
