//! The TypeScript a code tool declares its tools with, for schemas derived from Rust types, the
//! reference tools' schemas, and hand-written schemas using the keywords MCP servers send.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_codemode::CodeTool;
use harness_codemode::Vm;
use harness_core::Content;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Tool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Everything {
    /// Some text.
    text: String,
    count: u32,
    ratio: f64,
    flag: bool,
    maybe: Option<String>,
    items: Vec<Item>,
    scores: HashMap<String, i64>,
    pair: (String, u8),
    mode: Mode,
    shape: Shape,
    either: Either,
    action: Action,
    tree: Node,
    #[serde(rename = "class")]
    class_name: String,
    #[serde(rename = "a b")]
    spaced: Option<u8>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Item {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
enum Mode {
    Fast,
    Slow,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind")]
enum Shape {
    Circle { radius: f64 },
    Square { side: f64 },
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum Either {
    Number(i64),
    Text(String),
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
enum Action {
    Move { x: i32, y: i32 },
    Stop,
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct Node {
    value: i32,
    children: Vec<Node>,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Extra {
    note: Option<String>,
}

/// A typed tool over every shape above, returning a tree.
struct Typed;

#[async_trait]
impl Tool for Typed {
    type Input = Everything;
    type Output = Vec<Shape>;
    fn name(&self) -> &str {
        "everything"
    }
    fn description(&self) -> &str {
        "Take every shape."
    }
    async fn call(&self, _input: Everything, _cx: Cx) -> harness_core::Result<Vec<Shape>> {
        Ok(Vec::new())
    }
}

/// A tool with hand-written schemas.
struct Raw(&'static str, Value, Option<Value>);

#[async_trait]
impl DynTool for Raw {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "A hand-written schema."
    }
    fn schema(&self) -> Value {
        self.1.clone()
    }
    fn output_schema(&self) -> Option<Value> {
        self.2.clone()
    }
    async fn call(&self, _: Value, _: Cx) -> harness_core::Result<Content> {
        unreachable!()
    }
}

fn corpus() -> Vec<Arc<dyn DynTool>> {
    let dir = std::env::temp_dir();
    let mut deep = json!({"type": "string"});
    for _ in 0..40 {
        deep = json!({"type": "array", "items": deep});
    }
    vec![
        Arc::new(Typed),
        Arc::new(harness_tools::ReadFileTool::new(&dir).unwrap()),
        Arc::new(harness_tools::BashTool::new(&dir).unwrap()),
        Arc::new(harness_tools::EditFileTool::new(&dir).unwrap()),
        Arc::new(harness_tools::WriteFileTool::new(&dir).unwrap()),
        Arc::new(Raw(
            "mcp-search",
            json!({
                "type": "object",
                "required": ["query", "filters"],
                "properties": {
                    "query": {"type": "string", "description": "Ends a comment */ early?"},
                    "filters": {"type": "array", "items": {"$ref": "#/$defs/filter"}},
                    "page": {"type": ["integer", "null"], "minimum": 1},
                    "sort": {"enum": ["asc", "desc", null]},
                    "options": {"type": "object", "properties": {"x": {"type": "string"}}, "additionalProperties": {"type": "number"}},
                    "tuple": {"type": "array", "prefixItems": [{"type": "string"}, {"type": "boolean"}]},
                    "anything": true,
                    "nothing": false,
                    "both": {"allOf": [{"anyOf": [{"type": "string"}, {"type": "number"}]}, {"type": "string"}]},
                    "legacy": {"type": "string", "nullable": true},
                    "none": {"enum": []},
                    "spaced": {"$ref": "#/$defs/two%20words"},
                    "deep": deep,
                    "self": {"$ref": "#"},
                    "0starts-with-digit": {"type": "string"},
                    "日本": {"type": "string"},
                },
                "$defs": {
                    "filter": {
                        "type": "object",
                        "required": ["field"],
                        "properties": {"field": {"type": "string"}, "or": {"type": "array", "items": {"$ref": "#/$defs/filter"}}},
                    },
                    "two words": {"const": {"nested": [1, "two", null]}},
                },
            }),
            Some(
                json!({"type": "object", "properties": {"hits": {"type": "array", "items": {"$ref": "#/definitions/filter"}}}, "definitions": {"filter": {"type": "string"}}}),
            ),
        )),
        Arc::new(Raw(
            "3d",
            json!({"type": "object", "properties": {"image": {"$ref": "#/definitions/image"}}, "definitions": {"image": {"type": "string"}}}),
            None,
        )),
        Arc::new(Raw(
            "native",
            json!({"type": "object", "properties": {"image": {"$ref": "#/definitions/image"}}, "definitions": {"image": {"type": "number"}}}),
            None,
        )),
        Arc::new(Raw("delete", json!({}), Some(json!(true)))),
    ]
}

/// The declarations a code tool over `tools` shows the model.
fn declarations(tools: Vec<Arc<dyn DynTool>>) -> String {
    let code = CodeTool::new(Arc::new(Vm::new().unwrap()), tools).unwrap();
    let description = DynTool::description(&code);
    let start = description.find("type NativeImage").unwrap();
    description[start..].to_string()
}

#[test]
fn rust_types_are_declared_as_the_typescript_they_serialize_to() {
    let actual = declarations(vec![Arc::new(Typed)]);
    for expected in [
        "/** Some text. */\n    text: string;",
        "count: number;",
        "maybe?: string | null;",
        "items: Array<{\n      name: string;\n    }>;",
        "scores: Record<string, number>;",
        "pair: [string, number];",
        r#"mode: "Fast" | "Slow";"#,
        "shape: {\n      radius: number;\n      kind: \"Circle\";\n    } | {\n      side: number;\n      kind: \"Square\";\n    };",
        "either: number | string;",
        "class: string;",
        "\"a b\"?: number | null;",
        "note?: string | null;",
        "action: \"Stop\" | {\n      Move: {\n        x: number;\n        y: number;\n      };\n    };",
        "tree: {\n      value: number;\n      children: Array<EverythingNode>;\n    };",
        "type EverythingNode = {\n  value: number;\n  children: Array<EverythingNode>;\n};",
        "Promise<Array<{\n    radius: number;\n    kind: \"Circle\";\n  } | {\n    side: number;\n    kind: \"Square\";\n  }>>;",
    ] {
        assert!(actual.contains(expected), "missing {expected:?} in\n{actual}");
    }
}

#[test]
fn the_reference_tools_declare_their_configured_limits_and_results() {
    let actual = declarations(corpus()[1..5].to_vec());
    for expected in [
        "read_file(args: {",
        "/** Maximum number of lines to read @minimum 1 @maximum 2000 @default 2000 */\n    limit?: number;",
        "}): Promise<string>;",
        "/** The exit status, or -1 if the command timed out or was killed by a signal. */\n    exit_code: number;",
        "edits: Array<{",
        "/** Text to replace, copied exactly from the original file. Must identify one unique region without overlapping another edit. @minLength 1 */\n      oldText: string;",
        "bytes_written: number;",
    ] {
        assert!(actual.contains(expected), "missing {expected:?} in\n{actual}");
    }
}

/// Checks the declarations for the whole corpus with the TypeScript compiler, together with a
/// program that uses them as the model would. Needs `tsc` on `PATH`.
#[test]
#[ignore = "needs tsc on PATH"]
fn the_declarations_type_check() {
    let program = r#"
export {};
async function uses(): Promise<void> {
    const page: string = await tools.read_file({ file_path: "a.txt", limit: 5 });
    const run = await tools.bash({ command: "ls" });
    const out: string = run.stdout;
    const code: number = run.exit_code;
    const shapes = await tools.everything({
        text: "", count: 1, ratio: 0.5, flag: true, items: [{ name: "n" }], scores: { a: 1 },
        pair: ["x", 1], mode: "Fast", shape: { kind: "Square", side: 2 }, either: 3,
        action: "Stop", tree: { value: 1, children: [] }, class: "c",
    });
    for (const shape of shapes) {
        const area: number = shape.kind === "Circle" ? shape.radius : shape.side;
    }
    const hits = await tools["mcp-search"]({ query: "q", filters: [{ field: "f", or: [] }] });
    const deleted: unknown = await tools.delete({});
    text(page + out + code);
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("declarations.ts");
    std::fs::write(&file, format!("{}{program}", declarations(corpus()))).unwrap();
    let output = std::process::Command::new("tsc")
        .args([
            "--noEmit",
            "--strict",
            "--noUnusedLocals",
            "false",
            "--target",
            "es2022",
            "--lib",
            "es2022",
        ])
        .arg(&file)
        .output()
        .expect("tsc runs");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        std::fs::read_to_string(&file).unwrap()
    );
}

/// A deterministic xorshift generator, so a failing seed can be rerun.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// Names and text chosen to break quoting, escaping and comments.
const AWKWARD: &[&str] = &[
    "a",
    "b_c",
    "$d",
    "class",
    "delete",
    "0lead",
    "two words",
    "",
    "quote\"d",
    "back\\slash",
    "new\nline",
    "*/",
    "/*",
    "日本",
    "a-b",
    "x.y",
    "`tick`",
    "${x}",
    "@tag",
    "Array",
    "NativeImage",
];

fn literal(rng: &mut Rng) -> Value {
    match rng.below(6) {
        0 => json!(rng.pick(AWKWARD)),
        1 => json!(rng.below(100) as i64 - 50),
        2 => json!(1.5),
        3 => json!(true),
        4 => Value::Null,
        _ => json!({rng.pick(AWKWARD): [rng.pick(AWKWARD), 1, null]}),
    }
}

/// A random schema at most `depth` levels deep, which may refer to `definitions`.
fn schema(rng: &mut Rng, depth: usize, definitions: &[String]) -> Value {
    let leaf = depth == 0;
    let mut schema = match rng.below(if leaf { 6 } else { 16 }) {
        0 => json!({"type": rng.pick(&["string", "integer", "number", "boolean", "null"])}),
        1 => json!({"enum": (0..rng.below(4)).map(|_| literal(rng)).collect::<Vec<_>>()}),
        2 => json!({"const": literal(rng)}),
        3 => {
            json!({"type": (0..rng.below(4)).map(|_| rng.pick(&["string", "number", "null", "object", "array"])).collect::<Vec<_>>()})
        }
        4 => json!(rng.below(2) == 0),
        5 if !definitions.is_empty() => {
            json!({"$ref": format!("#/definitions/{}", definitions[rng.below(definitions.len())])})
        }
        5 => json!({}),
        6 | 7 => {
            let key = rng.pick(&["anyOf", "oneOf", "allOf"]);
            let all: Vec<Value> =
                (0..rng.below(4)).map(|_| schema(rng, depth - 1, definitions)).collect();
            json!({key: all})
        }
        8 => json!({"type": "array", "items": schema(rng, depth - 1, definitions)}),
        9 => {
            let key = rng.pick(&["items", "prefixItems"]);
            let items: Vec<Value> =
                (0..rng.below(4)).map(|_| schema(rng, depth - 1, definitions)).collect();
            json!({"type": "array", key: items})
        }
        _ => {
            let mut properties = serde_json::Map::new();
            for _ in 0..rng.below(5) {
                properties
                    .insert(rng.pick(AWKWARD).to_string(), schema(rng, depth - 1, definitions));
            }
            let required: Vec<&str> =
                properties.keys().map(String::as_str).filter(|_| rng.below(2) == 0).collect();
            let mut object =
                json!({"type": "object", "properties": properties, "required": required});
            match rng.below(3) {
                0 => object["additionalProperties"] = json!(false),
                1 => object["additionalProperties"] = schema(rng, depth - 1, definitions),
                _ => {}
            }
            object
        }
    };
    if let Some(fields) = schema.as_object_mut() {
        if rng.below(3) == 0 {
            fields.insert("description".into(), json!(rng.pick(AWKWARD)));
        }
        if rng.below(4) == 0 {
            let tag =
                rng.pick(&["minimum", "pattern", "format", "default", "maxItems", "deprecated"]);
            fields.insert(tag.into(), literal(rng));
        }
        if rng.below(6) == 0 {
            fields.insert("nullable".into(), json!(true));
        }
    }
    schema
}

/// A random tool schema with random definitions, some recursive.
fn tool_schema(rng: &mut Rng) -> Value {
    let names: Vec<String> =
        (0..rng.below(4)).map(|_| rng.pick(AWKWARD).replace(['/', '~'], "")).collect();
    let mut root = schema(rng, 4, &names);
    if let Some(fields) = root.as_object_mut() {
        let definitions: serde_json::Map<String, Value> = names
            .iter()
            .map(|name| (name.clone(), schema(&mut Rng(name.len() as u64 + 7), 3, &names)))
            .collect();
        fields.insert("definitions".into(), Value::Object(definitions));
    }
    root
}

/// Declares a few hundred random schemas, with awkward names, nesting and references, and checks
/// them with the TypeScript compiler. Needs `tsc` on `PATH`.
#[test]
#[ignore = "needs tsc on PATH"]
fn random_schemas_type_check() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let tools: Vec<Arc<dyn DynTool>> = (0..300)
        .map(|i| {
            let name: &'static str = Box::leak(
                format!("{}{i}", rng.pick(AWKWARD).replace(char::is_control, "")).into_boxed_str(),
            );
            let output = (rng.below(2) == 0).then(|| tool_schema(&mut rng));
            Arc::new(Raw(name, tool_schema(&mut rng), output)) as Arc<dyn DynTool>
        })
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("random.ts");
    std::fs::write(&file, declarations(tools)).unwrap();
    let output = std::process::Command::new("tsc")
        .args(["--noEmit", "--strict", "--target", "es2022", "--lib", "es2022"])
        .arg(&file)
        .output()
        .expect("tsc runs");
    let errors = String::from_utf8_lossy(&output.stdout);
    let source = std::fs::read_to_string(&file).unwrap();
    let context: String = errors
        .lines()
        .take(5)
        .filter_map(|line| line.split_once(".ts(")?.1.split_once(',')?.0.parse::<usize>().ok())
        .map(|n| format!("{n}: {}\n", source.lines().nth(n - 1).unwrap_or_default()))
        .collect();
    assert!(output.status.success(), "{errors}\n{context}");
}
