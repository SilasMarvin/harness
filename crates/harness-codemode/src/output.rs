use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use base64::Engine as _;
use harness_core::Block;
use harness_core::Content;
use harness_core::Image;
use harness_core::Json;
use harness_core::Text;
use harness_core::block_type;
use serde_json::Value;
use serde_json::json;

use crate::Limits;

/// The output a run may still produce: bytes of its serialized content, blocks and images.
pub(crate) struct OutputBudget {
    bytes: usize,
    blocks: usize,
    images: usize,
    cap: usize,
    max_blocks: usize,
    max_images: usize,
}
impl OutputBudget {
    pub(crate) fn new(cap: usize, limits: &Limits) -> Self {
        Self {
            bytes: 2,
            blocks: 0,
            images: 0,
            cap,
            max_blocks: limits.max_blocks,
            max_images: limits.max_images,
        }
    }
    pub(crate) fn finish(&self) -> Result<()> {
        ensure!(self.bytes <= self.cap, "emitted content exceeds output bound");
        Ok(())
    }
    /// The images appended so far.
    pub(crate) fn images(&self) -> usize {
        self.images
    }
    pub(crate) fn append(&mut self, content: &mut Content, block: &dyn Block) -> Result<()> {
        ensure!(self.blocks < self.max_blocks, "output item count exceeds bound");
        let image = usize::from(block.as_any().is::<Image>());
        ensure!(self.images + image <= self.max_images, "image count exceeds bound");
        let comma = usize::from(self.blocks > 0);
        ensure!(self.bytes + comma <= self.cap, "emitted content exceeds output bound");
        let mut counter =
            crate::bounded::ByteCounter { remaining: self.cap - self.bytes - comma, written: 0 };
        serde_json::to_writer(&mut counter, block)
            .map_err(|_| anyhow!("emitted content exceeds output bound"))?;
        self.bytes += comma + counter.written;
        self.blocks += 1;
        self.images += image;
        content.push(block.clone_box());
        Ok(())
    }
}
/// A tool result as the script sees it: one block as its value, any other number as an array of
/// them. Text is a string, JSON its value, and an image `{type: "image", media_type, data}`.
pub(crate) fn script_value(content: &[Box<dyn Block>]) -> Result<Value> {
    fn value(block: &dyn Block) -> Result<Value> {
        let any = block.as_any();
        if let Some(text) = any.downcast_ref::<Text>() {
            Ok(Value::String(text.text.clone()))
        } else if let Some(json) = any.downcast_ref::<Json>() {
            Ok(json.value.clone())
        } else if let Some(image) = any.downcast_ref::<Image>() {
            Ok(json!({"type": "image", "media_type": image.media_type, "data": image.data}))
        } else {
            bail!("a `{}` block cannot be passed to a script", block_type(block))
        }
    }
    match content {
        [block] => value(block.as_ref()),
        blocks => blocks.iter().map(|b| value(b.as_ref())).collect::<Result<_>>().map(Value::Array),
    }
}

/// Why an image cannot be output.
pub(crate) enum ImageError {
    /// It is not a tagged image of base64 PNG, JPEG, GIF or WebP data.
    Invalid,
    /// It exceeds the image size limit.
    TooLarge,
}

/// `value` as an image within `limits`.
pub(crate) fn validated_image(value: &Value, limits: &Limits) -> Result<Image, ImageError> {
    let encoded = value["data"].as_str().map_or(0, str::len);
    if limits.image_encoded_bytes().is_none_or(|bound| encoded > bound) {
        return Err(ImageError::TooLarge);
    }
    let image = checked_image(value).map_err(|_| ImageError::Invalid)?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(&image.data).map(|b| b.len());
    if decoded.is_ok_and(|len| len > limits.image_decoded_bytes) {
        return Err(ImageError::TooLarge);
    }
    Ok(image)
}

fn checked_image(value: &Value) -> Result<Image> {
    ensure!(
        value.as_object().is_some_and(|fields| fields.len() == 3) && value["type"] == "image",
        "invalid image tag or fields"
    );
    let media_type = value["media_type"].as_str().ok_or_else(|| anyhow!("invalid image MIME"))?;
    let data = value["data"].as_str().ok_or_else(|| anyhow!("invalid base64 data"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| anyhow!("invalid image base64"))?;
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
    use harness_core::Text;

    use super::OutputBudget;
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
}
