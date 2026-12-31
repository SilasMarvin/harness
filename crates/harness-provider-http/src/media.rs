//! Images and documents that an API cannot be sent.

use harness_core::Block;
use harness_core::ProviderError;
use harness_core::Source;

/// The error of a request to `api` that holds `block`, an image or a document whose `source` the
/// API does not take.
pub fn unsupported_source(api: &str, block: &Block, source: &Source) -> ProviderError {
    let tag = block.tag();
    ProviderError::unsupported(match source {
        Source::Inline { media_type, .. } => {
            format!("{api} cannot represent an `{tag}` block of type `{media_type}`")
        }
        Source::Url { .. } => format!("{api} cannot represent an `{tag}` block at a URL"),
        Source::File { api: other, .. } => {
            format!("{api} cannot represent an `{tag}` block in a file of `{other}`")
        }
        Source::Reference { .. } => format!(
            "an `{tag}` block holds a reference that nothing resolved; layer \
             `harness_middleware::ResolveMedia`"
        ),
    })
}
