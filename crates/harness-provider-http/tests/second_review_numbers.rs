//! Arguments that hold a number no `f64` and no 64-bit integer holds.

use harness_provider_http::parse_tool_input;
use harness_provider_http::tool_input_object;

/// Refusing the arguments, by keeping their text as a string, would do as well.
#[test]
fn a_number_too_large_to_hold_is_not_changed() {
    let written = r#"{"id":123456789012345678901234567890}"#;
    let input = parse_tool_input(written);
    let sent_back = tool_input_object(&input).to_string();
    assert!(sent_back.contains("123456789012345678901234567890"), "{input:?} is {sent_back}");
}
