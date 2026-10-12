//! The TypeScript a code tool describes its tools with, generated from their JSON Schemas (draft 7,
//! with the keywords common to later drafts). Constraints TypeScript cannot express, such as
//! bounds and patterns, become JSDoc tags.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use harness_core::DynTool;
use serde_json::Value;

/// Deeper schemas are declared `unknown`, so a pathological schema cannot blow up the
/// description.
const MAX_DEPTH: usize = 32;

/// Keywords shown as JSDoc tags, in this order.
const TAGS: &[&str] = &[
    "minimum",
    "exclusiveMinimum",
    "maximum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "default",
    "deprecated",
];

/// Names an alias never takes: the declarations' own, and the TypeScript globals a type may use.
const RESERVED: &[&str] = &[
    "NativeImage",
    "Array",
    "ArrayLike",
    "Awaited",
    "BigInt",
    "Boolean",
    "Date",
    "Error",
    "Exclude",
    "Extract",
    "Function",
    "JSON",
    "Map",
    "Math",
    "NonNullable",
    "Number",
    "Object",
    "Omit",
    "Partial",
    "Pick",
    "Promise",
    "PromiseLike",
    "Readonly",
    "Record",
    "RegExp",
    "Required",
    "ReturnType",
    "Set",
    "String",
    "Symbol",
    "WeakMap",
    "WeakSet",
];

/// TypeScript declarations of `tools` for the model: each tool's description and argument and
/// result types, with type aliases for the definitions their schemas refer to.
pub(crate) fn declarations(tools: &[Arc<dyn DynTool>]) -> String {
    let mut aliases = Aliases::default();
    let mut members = String::new();
    for tool in tools {
        let prefix = pascal_case(tool.name());
        let input = tool.schema();
        let input = Printer::new(&input, tool.name(), "input", &prefix, &mut aliases).render();
        let output = match tool.output_schema() {
            Some(output) => {
                Printer::new(&output, tool.name(), "output", &prefix, &mut aliases).render()
            }
            None => "unknown /* no declared result type */".into(),
        };
        let _ = write!(
            members,
            "  {}\n  {}(args: {input}): Promise<{output}>;\n",
            doc(tool.description()),
            property_name(tool.name()),
        );
    }
    let mut result =
        String::from("type NativeImage = { type: \"image\"; media_type: string; data: string };\n");
    for (name, body) in &aliases.bodies {
        let _ = writeln!(result, "type {name} = {};", body.as_deref().unwrap_or("unknown"));
    }
    let _ = write!(
        result,
        "declare const tools: {{\n{members}}};\n\
         declare function callTool(name: string, args: unknown): Promise<unknown>;\n\
         declare function text(value: unknown): void;\n\
         declare function image(result: NativeImage): void;\n"
    );
    result
}

/// The type aliases of every tool's definitions.
#[derive(Default)]
struct Aliases {
    /// Each alias's name, by the schema it was found in and the reference to it.
    names: HashMap<(String, String), String>,
    /// Each alias's body by name, `None` while it is being rendered.
    bodies: BTreeMap<String, Option<String>>,
}

impl Aliases {
    /// A name starting with `base` that no alias or reserved name has.
    fn unique(&self, base: &str) -> String {
        let base = match base.chars().next() {
            None => "Type".to_string(),
            Some(c) if c.is_ascii_digit() => format!("T{base}"),
            Some(_) => base.to_string(),
        };
        let taken = |name: &str| self.bodies.contains_key(name) || RESERVED.contains(&name);
        let mut name = base.clone();
        let mut n = 2;
        while taken(&name) {
            name = format!("{base}{n}");
            n += 1;
        }
        name
    }
}

/// Renders one schema of a tool, adding the definitions it refers to to `aliases`.
struct Printer<'a> {
    /// The schema `$ref`s resolve against.
    root: &'a Value,
    /// Identifies `root` among every tool's schemas, so equal references in two schemas are told
    /// apart.
    scope: String,
    /// Starts the names of this tool's aliases.
    prefix: &'a str,
    aliases: &'a mut Aliases,
}

impl<'a> Printer<'a> {
    fn new(
        root: &'a Value,
        tool: &str,
        which: &str,
        prefix: &'a str,
        aliases: &'a mut Aliases,
    ) -> Self {
        Self { root, scope: format!("{tool}\0{which}"), prefix, aliases }
    }

    /// The type of the whole schema, as a tool's argument or result.
    fn render(&mut self) -> String {
        let root = self.root;
        self.ty(root, 1, 0)
    }

    /// The TypeScript type of `schema`, written at nesting `indent`.
    fn ty(&mut self, schema: &Value, indent: usize, depth: usize) -> String {
        let Some(fields) = schema.as_object() else {
            return if schema == &Value::Bool(false) { "never".into() } else { "unknown".into() };
        };
        if depth > MAX_DEPTH {
            return "unknown".into();
        }
        let ty = if let Some(reference) = fields.get("$ref").and_then(Value::as_str) {
            self.reference(reference)
        } else if let Some(all) = fields.get("allOf").and_then(Value::as_array) {
            self.join(all, " & ", indent, depth)
        } else if let Some(any) =
            fields.get("anyOf").or(fields.get("oneOf")).and_then(Value::as_array)
        {
            self.join(any, " | ", indent, depth)
        } else if let Some(value) = fields.get("const") {
            value.to_string()
        } else if let Some(values) = fields.get("enum").and_then(Value::as_array) {
            match values.as_slice() {
                [] => "never".into(),
                values => values.iter().map(Value::to_string).collect::<Vec<_>>().join(" | "),
            }
        } else if let Some(kinds) = fields.get("type").and_then(Value::as_array) {
            let kinds: Vec<String> = kinds
                .iter()
                .filter_map(Value::as_str)
                .map(|kind| self.of_type(kind, schema, indent, depth))
                .collect();
            if kinds.is_empty() { "unknown".into() } else { kinds.join(" | ") }
        } else if let Some(kind) = fields.get("type").and_then(Value::as_str) {
            self.of_type(kind, schema, indent, depth)
        } else if fields.contains_key("properties") {
            self.object(schema, indent, depth)
        } else {
            "unknown".into()
        };
        if fields.get("nullable") == Some(&Value::Bool(true)) { format!("{ty} | null") } else { ty }
    }

    fn of_type(&mut self, kind: &str, schema: &Value, indent: usize, depth: usize) -> String {
        match kind {
            "string" => "string".into(),
            "integer" | "number" => "number".into(),
            "boolean" => "boolean".into(),
            "null" => "null".into(),
            "array" => self.array(schema, indent, depth),
            "object" => self.object(schema, indent, depth),
            _ => "unknown".into(),
        }
    }

    fn join(&mut self, schemas: &[Value], separator: &str, indent: usize, depth: usize) -> String {
        let types: Vec<String> = schemas
            .iter()
            .map(|schema| {
                let ty = self.ty(schema, indent, depth + 1);
                if separator == " & " && ty.contains(" | ") { format!("({ty})") } else { ty }
            })
            .collect();
        if types.is_empty() { "unknown".into() } else { types.join(separator) }
    }

    fn array(&mut self, schema: &Value, indent: usize, depth: usize) -> String {
        match schema.get("prefixItems").or(schema.get("items")) {
            Some(Value::Array(items)) => {
                let items: Vec<String> =
                    items.iter().map(|item| self.ty(item, indent, depth + 1)).collect();
                format!("[{}]", items.join(", "))
            }
            Some(items) => format!("Array<{}>", self.ty(items, indent, depth + 1)),
            None => "Array<unknown>".into(),
        }
    }

    fn object(&mut self, schema: &Value, indent: usize, depth: usize) -> String {
        let properties = schema.get("properties").and_then(Value::as_object);
        let extra = schema.get("additionalProperties");
        let Some(properties) = properties.filter(|p| !p.is_empty()) else {
            return match extra {
                Some(Value::Bool(false)) => "{}".into(),
                Some(extra @ Value::Object(_)) => {
                    format!("Record<string, {}>", self.ty(extra, indent, depth + 1))
                }
                _ => "Record<string, unknown>".into(),
            };
        };
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|names| names.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let pad = "  ".repeat(indent + 1);
        let mut body = String::from("{\n");
        for (name, property) in properties {
            let comment = property_doc(property);
            if !comment.is_empty() {
                let _ = writeln!(body, "{pad}{comment}");
            }
            let optional = if required.contains(&name.as_str()) { "" } else { "?" };
            let ty = self.ty(property, indent + 1, depth + 1);
            let _ = writeln!(body, "{pad}{}{optional}: {ty};", property_name(name));
        }
        if matches!(extra, Some(Value::Object(_))) {
            let _ = writeln!(body, "{pad}[key: string]: unknown;");
        }
        let _ = write!(body, "{}}}", "  ".repeat(indent));
        body
    }

    /// The alias for the definition `reference` points to, rendering it the first time. Only
    /// references within the schema resolve.
    fn reference(&mut self, reference: &str) -> String {
        let key = (self.scope.clone(), reference.to_string());
        if let Some(name) = self.aliases.names.get(&key) {
            return name.clone();
        }
        let Some(pointer) = reference.strip_prefix('#').and_then(percent_decoded) else {
            return "unknown".into();
        };
        let root = self.root;
        let Some(target) = root.pointer(&pointer) else {
            return "unknown".into();
        };
        let last = pointer.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or("Root");
        let name = self.aliases.unique(&format!("{}{}", self.prefix, pascal_case(last)));
        self.aliases.names.insert(key, name.clone());
        self.aliases.bodies.insert(name.clone(), None);
        // Each alias is rendered once, so its body starts at depth 0 wherever it is first used.
        let body = self.ty(target, 0, 0);
        self.aliases.bodies.insert(name.clone(), Some(body));
        name
    }
}

/// `fragment` with its percent-escapes decoded, as a JSON Pointer in a URI fragment is written, or
/// `None` if they are malformed or decode to invalid UTF-8.
fn percent_decoded(fragment: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(fragment.len());
    let mut rest = fragment.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

/// A property's description and constraints as a JSDoc comment, or nothing.
fn property_doc(schema: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(description) = schema.get("description").and_then(Value::as_str) {
        parts.push(description.to_string());
    }
    for tag in TAGS {
        let Some(value) = schema.get(*tag) else { continue };
        let value = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        // Numeric formats such as `uint` repeat what the type says.
        if *tag == "format" && is_numeric_format(&value) {
            continue;
        }
        parts.push(format!("@{tag} {value}"));
    }
    if parts.is_empty() { String::new() } else { doc(&parts.join(" ")) }
}

fn is_numeric_format(format: &str) -> bool {
    ["int", "uint", "float", "double"].iter().any(|prefix| format.starts_with(prefix))
}

/// `text` as a one-line JSDoc comment.
fn doc(text: &str) -> String {
    format!("/** {} */", text.split_whitespace().collect::<Vec<_>>().join(" ").replace("*/", "* /"))
}

/// `name` as written in a TypeScript object type: bare when it is an identifier, quoted otherwise.
fn property_name(name: &str) -> String {
    let mut chars = name.chars();
    let identifier = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if identifier { name.into() } else { Value::String(name.into()).to_string() }
}

/// `name` in PascalCase, keeping only ASCII letters and digits, for alias names.
fn pascal_case(name: &str) -> String {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|c| c.to_ascii_uppercase())
                .into_iter()
                .chain(chars)
                .collect::<String>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use harness_core::Content;
    use harness_core::Cx;
    use harness_core::DynTool;
    use serde_json::Value;
    use serde_json::json;

    use super::declarations;

    /// A tool with the given name and schemas.
    struct Schemas(&'static str, Value, Option<Value>);

    #[async_trait]
    impl DynTool for Schemas {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "Look up a fixture. */ Safe comment"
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

    fn declare(name: &'static str, input: Value, output: Option<Value>) -> String {
        declarations(&[Arc::new(Schemas(name, input, output))])
    }

    #[test]
    fn objects_are_written_out_with_their_documentation_and_constraints() {
        let input = json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": {"type": "string", "description": "What to find.", "minLength": 1},
                "limit": {"type": ["integer", "null"], "format": "uint32", "minimum": 1, "maximum": 50, "default": 10},
                "my-flag": {"type": "boolean"},
            },
        });
        let actual =
            declare("search", input, Some(json!({"type": "array", "items": {"type": "string"}})));
        let expected = r#"  /** Look up a fixture. * / Safe comment */
  search(args: {
    /** What to find. @minLength 1 */
    query: string;
    /** @minimum 1 @maximum 50 @default 10 */
    limit?: number | null;
    "my-flag"?: boolean;
  }): Promise<Array<string>>;
"#;
        assert!(actual.contains(expected), "{actual}");
    }

    #[test]
    fn unions_intersections_literals_and_tuples() {
        let input = json!({
            "type": "object",
            "required": ["mode", "pair", "both"],
            "properties": {
                "mode": {"oneOf": [{"const": "fast"}, {"enum": ["slow", 3]}]},
                "pair": {"type": "array", "items": [{"type": "string"}, {"type": "number"}]},
                "both": {"allOf": [{"anyOf": [{"type": "string"}, {"type": "null"}]}, {"nullable": true, "type": "string"}]},
                "map": {"type": "object", "additionalProperties": {"type": "integer"}},
                "closed": {"type": "object", "additionalProperties": false},
            },
        });
        let actual = declare("t", input, None);
        for expected in [
            r#"mode: "fast" | "slow" | 3;"#,
            "pair: [string, number];",
            "both: (string | null) & (string | null);",
            "map?: Record<string, number>;",
            "closed?: {};",
            "Promise<unknown /* no declared result type */>",
        ] {
            assert!(actual.contains(expected), "missing {expected} in {actual}");
        }
    }

    #[test]
    fn definitions_become_aliases_even_when_recursive() {
        let input = json!({
            "type": "object",
            "required": ["root"],
            "properties": {"root": {"$ref": "#/definitions/node"}},
            "definitions": {
                "node": {
                    "type": "object",
                    "required": ["children"],
                    "properties": {"children": {"type": "array", "items": {"$ref": "#/definitions/node"}}},
                },
            },
        });
        let actual = declare("tree-walk", input, None);
        assert!(
            actual.contains("type TreeWalkNode = {\n  children: Array<TreeWalkNode>;\n};"),
            "{actual}"
        );
        assert!(actual.contains("root: TreeWalkNode;"), "{actual}");
    }

    #[test]
    fn an_unresolvable_or_too_deep_schema_is_unknown() {
        let mut deep = json!({"type": "string"});
        for _ in 0..40 {
            deep = json!({"type": "array", "items": deep});
        }
        let input = json!({"type": "object", "properties": {"far": {"$ref": "other.json#/x"}, "deep": deep}});
        let actual = declare("t", input, None);
        assert!(actual.contains("far?: unknown;") && actual.contains("Array<unknown>"), "{actual}");
    }

    fn declare_all(tools: Vec<(&'static str, Value, Option<Value>)>) -> String {
        let tools: Vec<Arc<dyn DynTool>> = tools
            .into_iter()
            .map(|(name, input, output)| Arc::new(Schemas(name, input, output)) as Arc<dyn DynTool>)
            .collect();
        declarations(&tools)
    }

    /// An object schema with one required property `p` of `property`, and `definitions`.
    fn with(property: Value, definitions: Value) -> Value {
        json!({"type": "object", "required": ["p"], "properties": {"p": property}, "definitions": definitions})
    }

    #[test]
    fn definitions_whose_names_collide_get_numbered_aliases() {
        let input = json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {"a": {"$ref": "#/definitions/foo-bar"}, "b": {"$ref": "#/$defs/fooBar"}},
            "definitions": {"foo-bar": {"type": "string"}},
            "$defs": {"fooBar": {"type": "number"}},
        });
        let actual = declare("t", input, None);
        assert!(actual.contains("type TFooBar = string;"), "{actual}");
        assert!(actual.contains("type TFooBar2 = number;"), "{actual}");
        assert!(actual.contains("a: TFooBar;") && actual.contains("b: TFooBar2;"), "{actual}");
    }

    #[test]
    fn each_schema_of_each_tool_has_its_own_aliases() {
        let string =
            with(json!({"$ref": "#/definitions/node"}), json!({"node": {"type": "string"}}));
        let number =
            with(json!({"$ref": "#/definitions/node"}), json!({"node": {"type": "number"}}));
        let actual = declare_all(vec![
            ("a-b", string.clone(), Some(number.clone())),
            ("aB", number, Some(string)),
        ]);
        for expected in [
            "type ABNode = string;",
            "type ABNode2 = number;",
            "type ABNode3 = number;",
            "type ABNode4 = string;",
            "\"a-b\"(args: {\n    p: ABNode;\n  }): Promise<{\n    p: ABNode2;\n  }>;",
            "aB(args: {\n    p: ABNode3;\n  }): Promise<{\n    p: ABNode4;\n  }>;",
        ] {
            assert!(actual.contains(expected), "missing {expected:?} in {actual}");
        }
    }

    #[test]
    fn alias_names_are_identifiers_that_shadow_nothing() {
        let definitions = json!({"image": {"type": "string"}, "---": {"type": "boolean"}});
        let input = json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {"a": {"$ref": "#/definitions/image"}, "b": {"$ref": "#/definitions/---"}},
            "definitions": definitions,
        });
        let actual = declare_all(vec![("native", input.clone(), None), ("3d", input, None)]);
        for expected in [
            "type NativeImage2 = string;",
            "type Native = boolean;",
            "type T3dImage = string;",
            "type T3d = boolean;",
        ] {
            assert!(actual.contains(expected), "missing {expected:?} in {actual}");
        }
        let input = with(json!({"$ref": "#/definitions/x"}), json!({"x": {"type": "string"}}));
        assert!(declare("-", input, None).contains("type X = string;"));
        let input = with(json!({"$ref": "#/definitions/-"}), json!({"-": {"type": "string"}}));
        assert!(declare("-", input, None).contains("type Type = string;"));
    }

    #[test]
    fn references_to_the_root_and_percent_encoded_names_resolve() {
        let input = json!({
            "type": "object",
            "properties": {"self": {"$ref": "#"}, "spaced": {"$ref": "#/definitions/a%20b"}},
            "definitions": {"a b": {"type": "integer"}},
        });
        let actual = declare("t", input, None);
        assert!(actual.contains("self?: TRoot;") && actual.contains("type TRoot = {"), "{actual}");
        assert!(
            actual.contains("spaced?: TAB;") && actual.contains("type TAB = number;"),
            "{actual}"
        );
        for broken in ["#/definitions/a%2", "#/definitions/%ff", "#/missing"] {
            let input = json!({"type": "object", "properties": {"x": {"$ref": broken}}});
            assert!(declare("t", input, None).contains("x?: unknown;"), "{broken}");
        }
    }

    #[test]
    fn empty_and_boolean_schemas_have_types() {
        let input = json!({
            "type": "object",
            "properties": {
                "none": {"enum": []},
                "kinds": {"type": []},
                "anything": true,
                "nothing": false,
                "bare": {},
                "list": {"type": "array"},
                "open": {"type": "object"},
                "no_choices": {"anyOf": []},
            },
        });
        let actual = declare("t", input, None);
        for expected in [
            "none?: never;",
            "kinds?: unknown;",
            "anything?: unknown;",
            "nothing?: never;",
            "bare?: unknown;",
            "list?: Array<unknown>;",
            "open?: Record<string, unknown>;",
            "no_choices?: unknown;",
        ] {
            assert!(actual.contains(expected), "missing {expected:?} in {actual}");
        }
    }

    #[test]
    fn nested_objects_are_indented_by_depth() {
        let input = json!({
            "type": "object",
            "required": ["outer"],
            "properties": {
                "outer": {
                    "type": "object",
                    "required": ["rows"],
                    "properties": {
                        "rows": {"type": "array", "items": {"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}},
                    },
                    "additionalProperties": {"type": "string"},
                },
            },
        });
        let expected = "  t(args: {
    outer: {
      rows: Array<{
        id: string;
      }>;
      [key: string]: unknown;
    };
  }): Promise<unknown /* no declared result type */>;
";
        let actual = declare("t", input, None);
        assert!(actual.contains(expected), "{actual}");
    }

    #[test]
    fn every_constraint_is_a_tag_and_comments_stay_closed() {
        let input = json!({
            "type": "object",
            "properties": {
                "n": {"type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 1, "multipleOf": 0.5},
                "s": {"type": "string", "pattern": "a*/b", "format": "date-time", "maxLength": 9},
                "a": {"type": "array", "items": {}, "minItems": 1, "maxItems": 2, "uniqueItems": true},
                "o": {"type": "object", "minProperties": 1, "maxProperties": 3, "default": {"k": "v"}},
                "d": {"type": "string", "deprecated": true, "description": "Old.\n  Use s."},
            },
        });
        let actual = declare("t", input, None);
        for expected in [
            "/** @exclusiveMinimum 0 @exclusiveMaximum 1 @multipleOf 0.5 */",
            "/** @maxLength 9 @pattern a* /b @format date-time */",
            "/** @minItems 1 @maxItems 2 @uniqueItems true */",
            r#"/** @minProperties 1 @maxProperties 3 @default {"k":"v"} */"#,
            "/** Old. Use s. @deprecated true */",
        ] {
            assert!(actual.contains(expected), "missing {expected:?} in {actual}");
        }
    }

    #[test]
    fn a_definition_first_used_deep_down_is_declared_in_full() {
        let mut deep = json!({"$ref": "#/definitions/leaf"});
        for _ in 0..30 {
            deep = json!({"type": "array", "items": deep});
        }
        let leaf = json!({"type": "object", "required": ["value"], "properties": {"value": {"type": "array", "items": {"type": "array", "items": {"type": "string"}}}}});
        let input = json!({"type": "object", "properties": {"deep": deep, "shallow": {"$ref": "#/definitions/leaf"}}, "definitions": {"leaf": leaf}});
        let actual = declare("t", input, None);
        assert!(actual.contains("type TLeaf = {\n  value: Array<Array<string>>;\n};"), "{actual}");
        assert!(actual.contains("shallow?: TLeaf;"), "{actual}");
    }
}
