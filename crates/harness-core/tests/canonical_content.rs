use harness_core::Content;
use harness_core::Image;
use harness_core::Json;
use harness_core::Message;
use harness_core::ToolResult;
use harness_core::json_content;
use harness_core::model_content;
use harness_core::programmatic_value;
use harness_core::text_content;
use harness_core::text_of;
use serde_json::Value;
use serde_json::json;

#[test]
fn domain_values_round_trip_without_wire_envelopes_or_text_inference() {
    for value in
        [Value::Null, json!(7), json!(true), json!("text"), json!([1, 2]), json!({"count":3})]
    {
        let content = json_content(value.clone()).unwrap();
        assert_eq!(programmatic_value(&content).unwrap(), value);
        assert_eq!(text_of(&model_content(&content).unwrap()), value.to_string());
        let message = Message::tool_results(vec![Box::new(ToolResult {
            id: "t".into(),
            content,
            is_error: false,
        })]);
        let wire = serde_json::to_value(&message).unwrap();
        assert!(wire["content"][0].get("structured").is_none());
        assert_eq!(wire["content"][0]["content"][0], json!({"type":"json","value":value}));
        let restored: Message = serde_json::from_value(wire).unwrap();
        let result = restored.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
        assert_eq!(programmatic_value(&result.content).unwrap(), value);
    }
    assert_eq!(programmatic_value(&text_content("{\"count\":3}")).unwrap(), json!("{\"count\":3}"));
    assert_eq!(programmatic_value(&Vec::new()).unwrap(), json!([]));
}

#[test]
fn mixed_content_preserves_order_and_images() {
    let content: Content = vec![
        Box::new(Json { value: json!({"count":3}) }),
        Box::new(Image { media_type: "image/png".into(), data: "base64".into() }),
        Box::new(harness_core::Text { text: "after".into() }),
    ];
    assert_eq!(
        programmatic_value(&content).unwrap(),
        json!([{"count":3},{"type":"image","media_type":"image/png","data":"base64"},"after"])
    );
    let projected = model_content(&content).unwrap();
    assert_eq!(projected.len(), 3);
    assert!(content[0].as_any().is::<Json>());
    assert!(projected[0].as_any().is::<harness_core::Text>());
    assert_eq!(projected[1].as_any().downcast_ref::<Image>().unwrap().data, "base64");
}

#[test]
fn unknown_blocks_remain_durable_but_fail_programmatic_projection() {
    let wire = json!({"role":"tool","content":[{"type":"tool_result","id":"t","is_error":false,"content":[{"type":"unknown-fixture","data":42}]}]});
    let message: Message = serde_json::from_value(wire.clone()).unwrap();
    let result = message.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    assert!(
        programmatic_value(&result.content)
            .unwrap_err()
            .to_string()
            .contains("no programmatic projection")
    );
    assert_eq!(serde_json::to_value(&message).unwrap(), wire);
}
