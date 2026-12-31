use std::time::Duration;

use base64::Engine as _;
use harness_core::Block;
use harness_core::Image;
use harness_core::Part;
use serde_json::Value;

use crate::VmLimits;

/// What a run has output so far: the items its program added with `text`, `image` and `return`,
/// its `console` lines, and the host's notices, which the limits leave out.
pub(crate) struct Output {
    items: Vec<Part>,
    console: Vec<String>,
    notices: Vec<String>,
    budget: OutputBudget,
}

/// Which limit refused an item.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The output's bytes.
    Bytes,
    /// Its items: `text`, `image` and `console` calls and the return value.
    Items,
    /// Its images.
    Images,
}

impl Output {
    pub(crate) fn new(limits: &VmLimits) -> Self {
        Self {
            items: Vec::new(),
            console: Vec::new(),
            notices: Vec::new(),
            budget: OutputBudget::new(limits.max_output_bytes, limits),
        }
    }

    /// Add a text item, if it fits the limits.
    pub(crate) fn add_text(&mut self, text: String) -> Result<(), Refused> {
        self.budget.charge(&Block::text(text.as_str()))?;
        self.items.push(Part::text(text));
        Ok(())
    }

    /// Add an image, if it fits the limits.
    pub(crate) fn add_image(&mut self, image: Image) -> Result<(), Refused> {
        let block = Block::Image(image);
        self.budget.charge(&block)?;
        self.items.push(Part::Block(block));
        Ok(())
    }

    /// Add a `console` line, if it fits the limits.
    pub(crate) fn log(&mut self, line: String) -> Result<(), Refused> {
        self.budget.charge(&Block::text(line.as_str()))?;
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

    pub(crate) fn check(&self) -> anyhow::Result<()> {
        self.budget.finish()
    }

    /// The tool's result: whether the script completed and how long it ran, then its items in
    /// order, its `console` lines, the host's notices and, if it failed, `error`. Providers run
    /// adjacent text blocks together, so they are joined into one, and with several text items
    /// each is numbered.
    pub(crate) fn render(self, elapsed: Duration, error: Option<&str>) -> Vec<Part> {
        let status = if error.is_none() { "Script completed" } else { "Script failed" };
        let header = format!("{status}\nWall time {:.1} seconds\nOutput:", elapsed.as_secs_f64());
        let mut parts = vec![Part::text(header)];
        let texts = self.items.iter().filter(|item| matches!(item, Part::Json(_))).count();
        let mut index = 0;
        for item in self.items {
            match item {
                Part::Json(Value::String(text)) if texts > 1 => {
                    index += 1;
                    parts.push(Part::text(format!("==> text {index}/{texts} <==\n{text}")));
                }
                item => parts.push(item),
            }
        }
        if !self.console.is_empty() {
            let console = self.console.join("\n");
            parts.push(Part::text(format!("<console_output>\n{console}\n</console_output>")));
        }
        parts.extend(self.notices.into_iter().map(Part::text));
        if let Some(error) = error {
            parts.push(Part::text(format!("Script error:\n{error}")));
        }
        joined(parts)
    }
}

/// `parts` with each run of adjacent text joined into one, each piece on its own line.
fn joined(parts: Vec<Part>) -> Vec<Part> {
    let mut joined = Vec::new();
    let mut run: Option<String> = None;
    for part in parts {
        match (part, &mut run) {
            (Part::Json(Value::String(next)), Some(text)) => {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&next);
            }
            (Part::Json(Value::String(next)), None) => run = Some(next),
            (part, _) => {
                joined.extend(run.take().map(Part::text));
                joined.push(part);
            }
        }
    }
    joined.extend(run.map(Part::text));
    joined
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
    fn new(cap: usize, limits: &VmLimits) -> Self {
        Self {
            bytes: 2,
            blocks: 0,
            images: 0,
            cap,
            max_blocks: limits.max_blocks,
            max_images: limits.max_images,
        }
    }
    fn finish(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.bytes <= self.cap, "emitted content exceeds output bound");
        Ok(())
    }
    fn charge(&mut self, block: &Block) -> Result<(), Refused> {
        if self.blocks >= self.max_blocks {
            return Err(Refused::Items);
        }
        let image = usize::from(matches!(block, Block::Image(_)));
        if self.images + image > self.max_images {
            return Err(Refused::Images);
        }
        let comma = usize::from(self.blocks > 0);
        if self.bytes + comma > self.cap {
            return Err(Refused::Bytes);
        }
        let mut counter =
            crate::bounded::ByteCounter { remaining: self.cap - self.bytes - comma, written: 0 };
        serde_json::to_writer(&mut counter, block).map_err(|_| Refused::Bytes)?;
        self.bytes += comma + counter.written;
        self.blocks += 1;
        self.images += image;
        Ok(())
    }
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
pub(crate) fn validated_image(value: &Value, limits: &VmLimits) -> Result<Image, ImageError> {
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
    if bytes.len() > limits.max_image_decoded_bytes {
        return Err(ImageError::TooLarge);
    }
    Image::from_bytes(&bytes).map_err(|_| ImageError::Invalid)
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine as _;
    use harness_core::Image;
    use harness_core::Part;
    use harness_core::Source;
    use serde_json::Value;
    use serde_json::json;

    use super::ImageError;
    use super::Output;
    use super::OutputBudget;
    use super::Refused;
    use super::validated_image;
    use crate::VmLimits;

    fn png() -> String {
        base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nrest")
    }

    /// Each item of a result, text as itself and an image as `<image>`.
    fn shown(items: &[Part]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                Part::Json(Value::String(text)) => text.clone(),
                _ => "<image>".into(),
            })
            .collect()
    }

    #[test]
    fn empty_content_still_counts_array_delimiters() {
        assert!(OutputBudget::new(1, &VmLimits::default()).finish().is_err());
        OutputBudget::new(2, &VmLimits::default()).finish().unwrap();
    }

    #[test]
    fn items_and_console_lines_share_the_item_limit() {
        let mut output = Output::new(&VmLimits::default());
        for _ in 0..512 {
            output.add_text(String::new()).unwrap();
            output.log(String::new()).unwrap();
        }
        assert!(matches!(output.add_text(String::new()), Err(Refused::Items)));
        assert!(matches!(output.log(String::new()), Err(Refused::Items)));
    }

    #[test]
    fn serialized_byte_bound_is_exact_and_checked_before_adding() {
        let cap = serde_json::to_vec(&harness_core::text_content("\n文")).unwrap().len();
        let limits = VmLimits { max_output_bytes: cap, ..Default::default() };
        Output::new(&limits).add_text("\n文".into()).unwrap();
        let limits = VmLimits { max_output_bytes: cap - 1, ..Default::default() };
        let mut output = Output::new(&limits);
        assert!(matches!(output.add_text("\n文".into()), Err(Refused::Bytes)));
        assert!(output.items.is_empty());
    }

    #[test]
    fn the_result_has_a_header_numbered_text_items_and_console_lines_last() {
        let mut output = Output::new(&VmLimits::default());
        output.log("first log".into()).unwrap();
        output.add_text("one".into()).unwrap();
        output
            .add_image(Image::new(Source::Inline { media_type: "image/png".into(), data: png() }))
            .unwrap();
        output.add_text("two\n".into()).unwrap();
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
        let mut output = Output::new(&VmLimits::default());
        output.add_text("partial".into()).unwrap();
        let content = output.render(Duration::ZERO, Some("Error: boom"));
        assert_eq!(
            shown(&content),
            ["Script failed\nWall time 0.0 seconds\nOutput:\npartial\nScript error:\nError: boom"]
        );
        let content = Output::new(&VmLimits::default()).render(Duration::ZERO, None);
        assert_eq!(shown(&content), ["Script completed\nWall time 0.0 seconds\nOutput:"]);
    }

    #[test]
    fn an_image_follows_the_header_with_no_blank_line() {
        let mut output = Output::new(&VmLimits::default());
        output
            .add_image(Image::new(Source::Inline { media_type: "image/png".into(), data: png() }))
            .unwrap();
        let content = output.render(Duration::ZERO, None);
        assert_eq!(
            shown(&content),
            ["Script completed\nWall time 0.0 seconds\nOutput:", "<image>"]
        );
    }

    #[test]
    fn images_are_taken_in_each_shape_with_the_media_type_their_data_shows() {
        let limits = VmLimits::default();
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
            let data = data.clone();
            assert_eq!(image.source, Source::Inline { media_type: "image/png".into(), data });
        }
        for value in [
            json!({"type": "image", "data": "bm90IGFuIGltYWdl"}),
            json!({"type": "image", "url": "https://example.com/a.png"}),
            json!({"type": "image", "reference": "a"}),
            json!({"type": "picture", "data": data}),
            json!("https://example.com/a.png"),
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
        let small = VmLimits { max_image_decoded_bytes: 4, ..Default::default() };
        assert!(matches!(
            validated_image(&json!(format!("data:;base64,{data}")), &small),
            Err(ImageError::TooLarge)
        ));
    }
}
