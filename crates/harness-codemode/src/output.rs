use std::time::Duration;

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

/// What a run has output so far: the items its program added with `text`, `image` and `return`,
/// its `console` lines, and the host's notices, which the limits leave out.
pub(crate) struct Output {
    items: Content,
    console: Vec<String>,
    notices: Vec<String>,
    budget: OutputBudget,
}

impl Output {
    pub(crate) fn new(limits: &Limits) -> Self {
        Self {
            items: Vec::new(),
            console: Vec::new(),
            notices: Vec::new(),
            budget: OutputBudget::new(limits.output_bytes, limits),
        }
    }

    /// Add a text or image item, if it fits the limits.
    pub(crate) fn add(&mut self, block: Box<dyn Block>) -> Result<()> {
        self.budget.charge(block.as_ref())?;
        self.items.push(block);
        Ok(())
    }

    /// Add a `console` line, if it fits the limits.
    pub(crate) fn log(&mut self, line: String) -> Result<()> {
        self.budget.charge(&Text { text: line.clone() })?;
        self.console.push(line);
        Ok(())
    }

    /// Add `notice` unless it was added before.
    pub(crate) fn notice(&mut self, notice: &str) {
        if !self.notices.iter().any(|added| added == notice) {
            self.notices.push(notice.into());
        }
    }

    /// The images added so far.
    pub(crate) fn images(&self) -> usize {
        self.budget.images
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.budget.finish()
    }

    /// The tool's result: whether the script completed and how long it ran, then its items in
    /// order, its `console` lines, the host's notices and, if it failed, `error`. Providers run
    /// adjacent text blocks together, so they are joined into one, and with several text items
    /// each is numbered.
    pub(crate) fn render(self, elapsed: Duration, error: Option<&str>) -> Content {
        let status = if error.is_none() { "Script completed" } else { "Script failed" };
        let header = format!("{status}\nWall time {:.1} seconds\nOutput:\n", elapsed.as_secs_f64());
        let mut blocks: Content = vec![Box::new(Text { text: header })];
        let texts = self.items.iter().filter(|item| item.as_any().is::<Text>()).count();
        let mut index = 0;
        for item in self.items {
            match item.as_any().downcast_ref::<Text>() {
                Some(Text { text }) if texts > 1 => {
                    index += 1;
                    let text = format!("==> text {index}/{texts} <==\n{text}");
                    blocks.push(Box::new(Text { text }));
                }
                _ => blocks.push(item),
            }
        }
        if !self.console.is_empty() {
            let text = format!("<console_output>\n{}\n</console_output>", self.console.join("\n"));
            blocks.push(Box::new(Text { text }));
        }
        for text in self.notices {
            blocks.push(Box::new(Text { text }));
        }
        if let Some(error) = error {
            blocks.push(Box::new(Text { text: format!("Script error:\n{error}") }));
        }
        joined(blocks)
    }
}

/// `blocks` with each run of adjacent text blocks joined into one, each part on its own line.
fn joined(blocks: Content) -> Content {
    let mut joined: Content = Vec::new();
    let mut run: Option<String> = None;
    for block in blocks {
        match (block.as_any().downcast_ref::<Text>(), &mut run) {
            (Some(next), Some(text)) => {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&next.text);
            }
            (Some(next), None) => run = Some(next.text.clone()),
            (None, _) => {
                if let Some(text) = run.take() {
                    joined.push(Box::new(Text { text }));
                }
                joined.push(block);
            }
        }
    }
    if let Some(text) = run {
        joined.push(Box::new(Text { text }));
    }
    joined
}

/// `content` as one string, for an error result, which holds only text.
pub(crate) fn as_text(content: &[Box<dyn Block>]) -> String {
    let parts: Vec<&str> = content
        .iter()
        .map(|block| match block.as_any().downcast_ref::<Text>() {
            Some(text) => text.text.trim_end_matches('\n'),
            None => "[An image the script output; a failed script's result shows no images.]",
        })
        .collect();
    parts.join("\n")
}

/// The output a run may still produce: bytes of its serialized content, items and images.
struct OutputBudget {
    bytes: usize,
    blocks: usize,
    images: usize,
    cap: usize,
    max_blocks: usize,
    max_images: usize,
}
impl OutputBudget {
    fn new(cap: usize, limits: &Limits) -> Self {
        Self {
            bytes: 2,
            blocks: 0,
            images: 0,
            cap,
            max_blocks: limits.max_blocks,
            max_images: limits.max_images,
        }
    }
    fn finish(&self) -> Result<()> {
        ensure!(self.bytes <= self.cap, "emitted content exceeds output bound");
        Ok(())
    }
    fn charge(&mut self, block: &dyn Block) -> Result<()> {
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

/// The result of a tool without an output schema as the script sees it: its text blocks, and its
/// JSON blocks as JSON, one per line.
pub(crate) fn script_text(content: &[Box<dyn Block>]) -> Result<Value> {
    let mut parts = Vec::with_capacity(content.len());
    for block in content {
        let any = block.as_any();
        if let Some(text) = any.downcast_ref::<Text>() {
            parts.push(text.text.clone());
        } else if let Some(json) = any.downcast_ref::<Json>() {
            parts.push(json.value.to_string());
        } else {
            bail!(
                "the tool returned a `{}` block, which a script receives only from a tool that \
                 declares an output schema",
                block_type(block.as_ref())
            )
        }
    }
    Ok(Value::String(parts.join("\n")))
}

/// Why an image cannot be output.
pub(crate) enum ImageError {
    /// It is not one of the shapes `image()` takes, or its data is not base64 PNG, JPEG, GIF or
    /// WebP.
    Invalid,
    /// It exceeds the image size limit.
    TooLarge,
}

/// The image `value` passes to `image()`, within `limits`: a `NativeImage`, an image block with a
/// `mimeType`, a base64 `data:` URL, or `{image_url}` holding one. Line breaks in the base64 are
/// dropped, and the media type is the one the data's signature shows, whatever was declared, as
/// providers reject a mismatch.
pub(crate) fn validated_image(value: &Value, limits: &Limits) -> Result<Image, ImageError> {
    let data = match value {
        Value::String(url) => data_url(url)?,
        Value::Object(fields) => match (fields.get("image_url"), fields.get("type")) {
            (Some(Value::String(url)), _) => data_url(url)?,
            (None, Some(kind)) if kind == "image" => match fields.get("data") {
                Some(Value::String(data))
                    if data.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:")) =>
                {
                    data_url(data)?
                }
                Some(Value::String(data)) => data.as_str(),
                _ => return Err(ImageError::Invalid),
            },
            _ => return Err(ImageError::Invalid),
        },
        _ => return Err(ImageError::Invalid),
    };
    let data: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if limits.image_encoded_bytes().is_none_or(|bound| data.len() > bound) {
        return Err(ImageError::TooLarge);
    }
    let bytes =
        base64::engine::general_purpose::STANDARD.decode(&data).map_err(|_| ImageError::Invalid)?;
    if bytes.len() > limits.image_decoded_bytes {
        return Err(ImageError::TooLarge);
    }
    let media_type = media_type(&bytes).ok_or(ImageError::Invalid)?;
    Ok(Image { media_type: media_type.into(), data })
}

/// The base64 data of a `data:` URL.
fn data_url(url: &str) -> Result<&str, ImageError> {
    let rest = url
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("data:"))
        .map(|_| &url[5..])
        .ok_or(ImageError::Invalid)?;
    let (header, data) = rest.split_once(',').ok_or(ImageError::Invalid)?;
    let base64 = header.split(';').skip(1).any(|part| part.eq_ignore_ascii_case("base64"));
    if base64 { Ok(data) } else { Err(ImageError::Invalid) }
}

/// The media type whose signature `bytes` start with, of those providers accept.
fn media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine as _;
    use harness_core::Block;
    use harness_core::Content;
    use harness_core::Image;
    use harness_core::Text;
    use serde_json::json;

    use super::ImageError;
    use super::Output;
    use super::OutputBudget;
    use super::validated_image;
    use crate::Limits;

    fn text(text: &str) -> Box<dyn Block> {
        Box::new(Text { text: text.into() })
    }

    fn png() -> String {
        base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nrest")
    }

    /// Each block of `content`, text as itself and an image as `<image>`.
    fn shown(content: &Content) -> Vec<String> {
        content
            .iter()
            .map(|block| match block.as_any().downcast_ref::<Text>() {
                Some(text) => text.text.clone(),
                None => "<image>".into(),
            })
            .collect()
    }

    #[test]
    fn empty_content_still_counts_array_delimiters() {
        assert!(OutputBudget::new(1, &Limits::default()).finish().is_err());
        OutputBudget::new(2, &Limits::default()).finish().unwrap();
    }

    #[test]
    fn items_and_console_lines_share_the_item_limit() {
        let mut output = Output::new(&Limits::default());
        for _ in 0..512 {
            output.add(text("")).unwrap();
            output.log(String::new()).unwrap();
        }
        assert!(output.add(text("")).unwrap_err().to_string().contains("item count"));
        assert!(output.log(String::new()).unwrap_err().to_string().contains("item count"));
    }

    #[test]
    fn serialized_byte_bound_is_exact_and_checked_before_adding() {
        let block = Text { text: "\n文".into() };
        let cap = serde_json::to_vec(&vec![&block as &dyn Block]).unwrap().len();
        let limits = Limits { output_bytes: cap, ..Default::default() };
        Output::new(&limits).add(text("\n文")).unwrap();
        let limits = Limits { output_bytes: cap - 1, ..Default::default() };
        let mut output = Output::new(&limits);
        assert!(output.add(text("\n文")).is_err());
        assert!(output.items.is_empty());
    }

    #[test]
    fn the_result_has_a_header_numbered_text_items_and_console_lines_last() {
        let mut output = Output::new(&Limits::default());
        output.log("first log".into()).unwrap();
        output.add(text("one")).unwrap();
        output.add(Box::new(Image { media_type: "image/png".into(), data: png() })).unwrap();
        output.add(text("two\n")).unwrap();
        output.log("second log".into()).unwrap();
        output.notice("A notice.");
        output.notice("A notice.");
        let content = output.render(Duration::from_millis(1300), None);
        assert_eq!(
            shown(&content),
            [
                "Script completed\nWall time 1.3 seconds\nOutput:\n==> text 1/2 <==\none",
                "<image>",
                "==> text 2/2 <==\ntwo\n<console_output>\nfirst log\nsecond log\n</console_output>\nA notice.",
            ]
        );
    }

    #[test]
    fn a_failed_script_keeps_its_output_and_ends_with_the_error() {
        let mut output = Output::new(&Limits::default());
        output.add(text("partial")).unwrap();
        let content = output.render(Duration::ZERO, Some("Error: boom"));
        assert_eq!(
            shown(&content),
            ["Script failed\nWall time 0.0 seconds\nOutput:\npartial\nScript error:\nError: boom"]
        );
        let content = Output::new(&Limits::default()).render(Duration::ZERO, None);
        assert_eq!(shown(&content), ["Script completed\nWall time 0.0 seconds\nOutput:\n"]);
    }

    #[test]
    fn images_are_taken_in_each_shape_with_the_media_type_their_data_shows() {
        let limits = Limits::default();
        let data = png();
        let wrapped = format!("{}\n{}", &data[..8], &data[8..]);
        for value in [
            json!({"type": "image", "media_type": "image/png", "data": data}),
            json!({"type": "image", "mimeType": "image/jpeg", "data": wrapped, "note": "resized"}),
            json!({"type": "image", "data": format!("data:image/png;base64,{data}")}),
            json!(format!("DATA:;base64,{data}")),
            json!({"image_url": format!("data:image/gif;charset=x;base64,{data}")}),
        ] {
            let image = validated_image(&value, &limits).unwrap_or_else(|_| panic!("{value}"));
            assert_eq!(
                (image.media_type.as_str(), image.data.as_str()),
                ("image/png", data.as_str())
            );
        }
        for value in [
            json!({"type": "image", "data": "bm90IGFuIGltYWdl"}),
            json!({"type": "picture", "data": data}),
            json!(format!("https://example.com/a.png")),
            json!(format!("data:image/png,{data}")),
            json!({"image_url": {"url": format!("data:image/png;base64,{data}")}}),
            json!({"type": "image", "data": "!!"}),
            json!(1),
        ] {
            assert!(
                matches!(validated_image(&value, &limits), Err(ImageError::Invalid)),
                "{value}"
            );
        }
        let small = Limits { image_decoded_bytes: 4, ..Default::default() };
        assert!(matches!(
            validated_image(&json!(format!("data:;base64,{data}")), &small),
            Err(ImageError::TooLarge)
        ));
    }
}
