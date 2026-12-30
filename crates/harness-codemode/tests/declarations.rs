//! The TypeScript a code tool declares its tools with, for schemas derived from Rust types, the
//! reference tools' schemas, and hand-written schemas using the keywords MCP servers send.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_codemode::CodeTool;
use harness_codemode::Vm;
use harness_codemode::VmLimits;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Image;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolOutput;
use harness_core::ToolSpec;
use harness_core::ToolValue;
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
    /// A circle.
    Circle { radius: f64 },
    /// A square.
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

impl Tool for Typed {
    type Input = Everything;
    type Output = Vec<Shape>;
    fn name(&self) -> &str {
        "everything"
    }
    fn description(&self) -> &str {
        "Take every shape."
    }
    async fn call(
        &self,
        _input: Everything,
        _cx: Cx,
    ) -> harness_core::Result<Vec<Shape>, ToolError> {
        Ok(Vec::new())
    }
}

/// A tool with hand-written schemas; its output is a string unless given.
struct Raw(&'static str, Value, Option<Value>);

#[async_trait]
impl DynTool for Raw {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: "A hand-written schema.".into(),
            input_schema: self.1.clone(),
        }
    }
    fn output_schema(&self) -> Value {
        self.2.clone().unwrap_or_else(|| json!({"type": "string"}))
    }
    async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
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
        Arc::new(
            harness_tools::ReadFileTool::new(&dir, harness_tools::ReadFileOptions::default())
                .unwrap(),
        ),
        Arc::new(
            harness_tools::BashTool::new(&dir, harness_tools::BashOptions::default()).unwrap(),
        ),
        Arc::new(
            harness_tools::EditTool::new(&dir, harness_tools::FileOptions::default()).unwrap(),
        ),
        Arc::new(
            harness_tools::WriteFileTool::new(&dir, harness_tools::FileOptions::default()).unwrap(),
        ),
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
        Arc::new(Raw(
            "screenshot",
            json!({"type": "object"}),
            Some(<Image as ToolOutput>::schema()),
        )),
    ]
}

/// The description a code tool over `tools` shows the model.
fn description(tools: Vec<Arc<dyn DynTool>>) -> String {
    let code = tools
        .into_iter()
        .fold(CodeTool::builder(Arc::new(Vm::new(VmLimits::default()).unwrap())), |code, tool| {
            code.tool(tool)
        })
        .build()
        .unwrap();
    code.description().to_string()
}

/// The TypeScript in a code tool's description as one program `tsc` can check: each tool's
/// `declare const tools` becomes part of one merged `Tools` interface, after declarations of the
/// globals the description lists.
fn declarations(tools: Vec<Arc<dyn DynTool>>) -> String {
    let mut program = String::from(
        "declare const tools: Tools;\n\
         declare function callTool(name: string, args: unknown): Promise<unknown>;\n\
         declare function text(value: unknown): void;\n\
         declare function image(image: NativeImage | string): void;\n\
         declare function exit(): never;\n\
         declare const console: { log(...values: unknown[]): void };\n",
    );
    for block in description(tools).split("```ts\n").skip(1) {
        let block = block.split_once("\n```").unwrap().0;
        program.push_str(&block.replace("declare const tools: {", "interface Tools {"));
        program.push('\n');
    }
    program
}

/// The TypeScript of the section for the tool `name` in `description`.
fn section<'a>(description: &'a str, name: &str) -> &'a str {
    let heading = format!("\n### tools.{name}\n");
    let start = description.find(&heading).unwrap_or_else(|| panic!("no {name} in {description}"));
    let rest = &description[start..];
    let code = rest.find("```ts\n").unwrap() + "```ts\n".len();
    let end = rest[code..].find("\n```").unwrap();
    &rest[code..code + end]
}

#[test]
fn rust_types_are_declared_as_the_typescript_they_serialize_to() {
    let description = description(vec![Arc::new(Typed)]);
    assert!(description.contains("\n### tools.everything\nTake every shape.\n\n```ts\n"));
    let expected = r#"type EverythingNode = {
  // @integer
  value: number;
  children: Array<EverythingNode>;
};
declare const tools: {
  everything(args: {
    // Some text.
    text: string;
    // @integer @minimum 0
    count: number;
    ratio: number;
    flag: boolean;
    maybe?: string;
    items: Array<{ name: string; }>;
    scores: { [key: string]: number | bigint; };
    pair: [string, number];
    mode: "Fast" | "Slow";
    shape:
      // A circle.
      | { kind: "Circle"; radius: number; }
      // A square.
      | { kind: "Square"; side: number; };
    either: number | bigint | string;
    action: "Stop" | {
      Move: {
        // @integer
        x: number;
        // @integer
        y: number;
      };
    };
    tree: {
      // @integer
      value: number;
      children: Array<EverythingNode>;
    };
    class: string;
    // @integer @minimum 0 @maximum 255
    "a b"?: number;
    note?: string;
  }): Promise<Array<
    // A circle.
    | { kind: "Circle"; radius: number; }
    // A square.
    | { kind: "Square"; side: number; }>>;
};"#;
    assert_eq!(section(&description, "everything"), expected);
}

/// Its input has a flattened enum, whose schema holds `properties` beside a `oneOf`.
struct Notify;

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Notice {
    subject: String,
    #[serde(flatten)]
    target: Target,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "via")]
#[allow(dead_code)]
enum Target {
    Email { address: String },
    Phone { number: String },
}

impl Tool for Notify {
    type Input = Notice;
    type Output = String;
    fn name(&self) -> &str {
        "notify"
    }
    fn description(&self) -> &str {
        "Notify someone."
    }
    async fn call(&self, _input: Notice, _cx: Cx) -> harness_core::Result<String, ToolError> {
        Ok(String::new())
    }
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct Point {
    x: f64,
    y: f64,
}

/// An enum over structs, whose schema holds each tag beside a `$ref`.
#[derive(JsonSchema)]
#[serde(tag = "kind")]
#[allow(dead_code)]
enum Move {
    To(Point),
    By(Point),
}

#[test]
fn the_tag_beside_a_reference_is_declared() {
    let schema = schemars::schema_for!(Move).to_value();
    let description = description(vec![Arc::new(Raw("move", schema, None))]);
    let section = section(&description, "move");
    assert!(section.contains(r#"kind: "To""#) && section.contains(r#"kind: "By""#), "{section}");
}

#[test]
fn the_properties_beside_a_union_are_declared() {
    let description = description(vec![
        Arc::new(Notify),
        Arc::new(Raw(
            "find",
            json!({
                "type": "object",
                "properties": {"id": {"type": "string"}, "email": {"type": "string"}},
                "anyOf": [{"required": ["id"]}, {"required": ["email"]}],
            }),
            None,
        )),
    ]);
    let notify = section(&description, "notify");
    assert!(notify.contains("subject: string;"), "{notify}");
    let find = section(&description, "find");
    assert!(find.contains("id?: string;") && find.contains("email?: string;"), "{find}");
}

#[test]
fn the_reference_tools_declare_their_configured_limits_and_results() {
    let description = description(corpus()[1..5].to_vec());
    let read_file = r#"declare const tools: {
  read_file(args: {
    // File path, absolute or relative to the configured working directory. `.` and `..` are resolved by name, without following symlinks; no ~ or environment-variable expansion.
    file_path: string;
    // Line number to start reading from (0-indexed)
    // @integer @minimum 0 @default 0
    offset?: number | bigint;
    // Maximum number of lines to read
    // @integer @minimum 1 @maximum 2000 @default 2000
    limit?: number;
  }): Promise<string>;
};"#;
    let bash = r#"declare const tools: {
  bash(args: {
    // Shell command to execute
    command: string;
    // Timeout in milliseconds (optional; uses the default shown in this schema)
    // @integer @minimum 1 @maximum 600000 @default 120000
    timeout_ms?: number;
  }): Promise<{
    // The exit status, or -1 if the command timed out or was killed by a signal.
    // @integer
    exit_code: number;
    // Whether the command ran past its timeout and was killed.
    timed_out: boolean;
    // Standard output, up to the configured byte limit.
    stdout: string;
    // Standard error, up to the configured byte limit.
    stderr: string;
    // Whether standard output was cut at the limit.
    stdout_truncated: boolean;
    // Whether standard error was cut at the limit.
    stderr_truncated: boolean;
  }>;
};"#;
    let edit = r#"declare const tools: {
  edit(args: {
    // File path, absolute or relative to the configured working directory. `.` and `..` are resolved by name, without following symlinks; no ~ or environment-variable expansion.
    file_path: string;
    // One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.
    // @minItems 1
    edits: Array<{
      // Text to replace, copied exactly from the original file. Must identify one unique region without overlapping another edit.
      // @minLength 1
      old_text: string;
      // Replacement text; use an empty string to delete the matched text.
      new_text: string;
    }>;
  }): Promise<{
    // The absolute path edited.
    path: string;
    // A unified diff from the original file to the edited one, labelled with the `file_path` the call gave, cut after 64 KiB with a notice.
    diff: string;
  }>;
};"#;
    let write_file = r#"declare const tools: {
  write_file(args: {
    // File path, absolute or relative to the configured working directory. `.` and `..` are resolved by name, without following symlinks; no ~ or environment-variable expansion.
    file_path: string;
    // Complete UTF-8 file contents.
    content: string;
  }): Promise<{
    // The absolute path written.
    path: string;
    // The UTF-8 byte count written.
    // @integer @minimum 0
    bytes_written: number | bigint;
    // A unified diff from the file's previous contents to the written ones, labelled with the `file_path` the call gave, cut after 64 KiB with a notice. Null for a new file, and when the previous contents were not UTF-8 text within the file size limit.
    diff: string | null;
  }>;
};"#;
    for (name, expected) in
        [("read_file", read_file), ("bash", bash), ("edit", edit), ("write_file", write_file)]
    {
        assert_eq!(section(&description, name), expected, "{name}");
    }
    assert!(description.contains("\n### tools.bash\nExecute a bash command"), "{description}");
}

/// What the TypeScript compiler says of `file`.
fn tsc(file: &std::path::Path) -> std::process::Output {
    std::process::Command::new("tsc")
        .args(["--noEmit", "--strict", "--target", "es2022", "--lib", "es2022"])
        .arg(file)
        .output()
        .expect("tsc runs")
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
    const deleted: unknown = await tools.delete();
    const shot: NativeImage = await tools.screenshot();
    image(shot);
    const plain: string = await tools["3d"]({ image: "x" });
    console.log(plain, deleted);
    text(page + out + code);
    if (code !== 0) exit();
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

/// A map of itself.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct Tree(HashMap<String, Tree>);

/// A union that holds a map of itself.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum Config {
    Text(String),
    Table(HashMap<String, Config>),
}

/// TypeScript refuses an alias that refers to itself through `Record`. Needs `tsc` on `PATH`.
#[test]
#[ignore = "needs tsc on PATH"]
fn a_type_that_holds_a_map_of_itself_type_checks() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("map.ts");
    let schemas =
        [schemars::schema_for!(Tree).to_value(), schemars::schema_for!(Config).to_value()];
    for schema in schemas {
        let tool = Raw("load", json!({"type": "object"}), Some(schema));
        std::fs::write(&file, declarations(vec![Arc::new(tool)])).unwrap();
        let output = tsc(&file);
        let source = std::fs::read_to_string(&file).unwrap();
        assert!(output.status.success(), "{}\n{source}", String::from_utf8_lossy(&output.stdout));
    }
}

/// The program gets an integer a JavaScript number would round as a `BigInt`.
#[test]
fn every_integer_of_64_bits_or_more_is_declared_as_one_that_may_be_a_bigint() {
    for (name, schema) in [
        ("i64", schemars::schema_for!(i64)),
        ("u64", schemars::schema_for!(u64)),
        ("isize", schemars::schema_for!(isize)),
        ("usize", schemars::schema_for!(usize)),
        ("i128", schemars::schema_for!(i128)),
        ("u128", schemars::schema_for!(u128)),
    ] {
        let tool = Raw("size", json!({"type": "object"}), Some(schema.to_value()));
        let description = description(vec![Arc::new(tool)]);
        let section = section(&description, "size");
        assert!(section.contains("Promise<number | bigint>"), "{name}: {section}");
    }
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
    if !leaf
        && rng.below(3) == 0
        && let (Some(fields), Value::Object(more)) =
            (schema.as_object_mut(), self::schema(rng, depth - 1, definitions))
    {
        // Keywords of both apply, such as `properties` beside a `$ref`.
        more.into_iter().for_each(|(keyword, value)| {
            fields.entry(keyword).or_insert(value);
        });
    }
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

/// A random input schema: [`tool_schema`]'s, made a property of an object when it is not an
/// object schema or has a `type` other than `"object"`, since a tool's input must be an object.
fn input_schema(rng: &mut Rng) -> Value {
    let mut root = tool_schema(rng);
    if root.as_object().is_some_and(|fields| fields.get("type").is_none_or(|kind| kind == "object"))
    {
        return root;
    }
    let definitions = root.as_object_mut().and_then(|fields| fields.remove("definitions"));
    let mut input = json!({"type": "object", "properties": {"value": root}});
    if let Some(definitions) = definitions {
        input["definitions"] = definitions;
    }
    input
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
            Arc::new(Raw(name, input_schema(&mut rng), output)) as Arc<dyn DynTool>
        })
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("random.ts");
    std::fs::write(&file, declarations(tools)).unwrap();
    let output = tsc(&file);
    let errors = String::from_utf8_lossy(&output.stdout);
    let source = std::fs::read_to_string(&file).unwrap();
    let context: String = errors
        .lines()
        .take(5)
        .filter_map(|line| line.split_once(".ts(")?.1.split_once(',')?.0.parse::<usize>().ok())
        .map(|n| format!("{n}: {}\n", source.lines().nth(n - 1).unwrap_or_default()))
        .collect();
    assert!(output.status.success(), "{errors}\n{context}");
    assert!(!source.lines().any(|line| line.ends_with(' ')), "a line ends in a space");
}
