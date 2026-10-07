use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use base64::Engine as _;
use harness_core::Block;
use harness_core::Content;
use harness_core::Image;
use serde_json::Value;

use crate::Limits;

// Count actual emitted blocks before copying, even if guest helpers were bypassed.
pub(super) struct OutputBudget {
    bytes: usize,
    blocks: usize,
    images: usize,
    cap: usize,
    max_blocks: usize,
    max_images: usize,
}
impl OutputBudget {
    pub(super) fn new(cap: usize, limits: &Limits) -> Self {
        Self {
            bytes: 2,
            blocks: 0,
            images: 0,
            cap,
            max_blocks: limits.max_blocks,
            max_images: limits.max_images,
        }
    }
    pub(super) fn finish(&self) -> Result<()> {
        ensure!(self.bytes <= self.cap, "emitted content exceeds output bound");
        Ok(())
    }
    pub(super) fn append(&mut self, content: &mut Content, block: &dyn Block) -> Result<()> {
        ensure!(self.blocks < self.max_blocks, "output item count exceeds bound");
        let image = usize::from(block.as_any().is::<Image>());
        ensure!(self.images + image <= self.max_images, "image count exceeds bound");
        let comma = usize::from(self.blocks > 0);
        ensure!(self.bytes + comma <= self.cap, "emitted content exceeds output bound");
        let mut counter = ByteCounter { remaining: self.cap - self.bytes - comma, written: 0 };
        serde_json::to_writer(&mut counter, block)
            .map_err(|_| anyhow!("emitted content exceeds output bound"))?;
        self.bytes += comma + counter.written;
        self.blocks += 1;
        self.images += image;
        content.push(block.clone_box());
        Ok(())
    }
}
pub(super) struct ByteCounter {
    pub(super) remaining: usize,
    pub(super) written: usize,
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

pub(super) struct BoundedBuffer {
    pub(super) bytes: Vec<u8>,
    pub(super) cap: usize,
}
impl std::io::Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.cap.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("bridge bound"));
        }
        let next = self.bytes.len() + bytes.len();
        if self.bytes.capacity() < next {
            self.bytes.reserve_exact(bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl std::fmt::Write for BoundedBuffer {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        std::io::Write::write_all(self, text.as_bytes()).map_err(|_| std::fmt::Error)
    }
}
pub(super) fn bounded_message(args: std::fmt::Arguments<'_>, cap: usize) -> Result<String> {
    let mut message = BoundedBuffer { bytes: Vec::new(), cap };
    std::fmt::write(&mut message, args)
        .map_err(|_| anyhow!("native error exceeds bridge bound"))?;
    Ok(String::from_utf8(message.bytes)?)
}
pub(super) fn validated_image(value: &Value, limits: &Limits) -> Result<Image> {
    ensure!(
        value.as_object().is_some_and(|fields| fields.len() == 3) && value["type"] == "image",
        "invalid image tag or fields"
    );
    let media_type = value["media_type"].as_str().ok_or_else(|| anyhow!("invalid image MIME"))?;
    let data = value["data"].as_str().ok_or_else(|| anyhow!("invalid base64 data"))?;
    ensure!(data.len() <= limits.image_encoded_bytes()?, "image encoded bytes exceed bound");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| anyhow!("invalid image base64"))?;
    ensure!(bytes.len() <= limits.image_decoded_bytes, "image decoded bytes exceed bound");
    let matches = match media_type {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    };
    ensure!(matches, "unsupported image MIME or mismatched signature");
    Ok(Image { media_type: media_type.into(), data: data.into() })
}

#[cfg(test)]
mod tests {
    use harness_core::Block;
    use harness_core::Error;
    use harness_core::Text;

    use super::BoundedBuffer;
    use super::OutputBudget;
    use super::bounded_message;
    use crate::Limits;

    #[test]
    fn empty_content_still_counts_array_delimiters() {
        assert!(OutputBudget::new(1, &Limits::default()).finish().is_err());
        OutputBudget::new(2, &Limits::default()).finish().unwrap();
    }
    #[test]
    fn expanded_blocks_cannot_exceed_host_item_limit() {
        let mut out = Vec::new();
        let mut budget = OutputBudget::new(65536, &Limits::default());
        let block = Text { text: String::new() };
        for _ in 0..1024 {
            budget.append(&mut out, &block).unwrap();
        }
        assert!(budget.append(&mut out, &block).unwrap_err().to_string().contains("item count"));
        assert_eq!(out.len(), 1024);
    }
    #[test]
    fn serialized_byte_bound_is_exact_and_checked_before_copying() {
        let block = Text { text: "\n文".into() };
        let cap = serde_json::to_vec(&vec![&block as &dyn Block]).unwrap().len();
        let mut out = Vec::new();
        OutputBudget::new(cap, &Limits::default()).append(&mut out, &block).unwrap();
        assert_eq!(serde_json::to_vec(&out).unwrap().len(), cap);
        let mut out = Vec::new();
        assert!(OutputBudget::new(cap - 1, &Limits::default()).append(&mut out, &block).is_err());
        assert!(out.is_empty());
    }
    #[test]
    fn native_error_formatting_is_bounded() {
        let oversized = Error::Tool("x".repeat(100_000));
        assert!(bounded_message(format_args!("{oversized}"), 64).is_err());
        let ordinary = Error::Tool("fixture failed".into());
        assert_eq!(bounded_message(format_args!("{ordinary}"), 64).unwrap(), ordinary.to_string());
        let mut buffer = BoundedBuffer { bytes: Vec::new(), cap: 8 };
        assert!(std::fmt::write(&mut buffer, format_args!("{oversized}")).is_err());
        assert!(buffer.bytes.len() <= 8 && buffer.bytes.capacity() <= 8);
    }
}
