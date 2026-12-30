//! The description a code tool gives the model: how scripts run and their limits, the globals they
//! have, and each tool as a TypeScript declaration generated from its JSON Schemas (draft 2020-12,
//! or the draft `$schema` names). Property descriptions, and constraints TypeScript cannot express
//! such as bounds and patterns, become `//` comments above the properties.
//!
//! A declared type takes every value its schema does, and has every property the schema requires.
//! Where TypeScript cannot say what a schema does, the type is wider. A schema with `properties` or
//! `required` and no `type` is read as an object's, although it takes any other value too.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Arc;

use harness_core::DynTool;
use harness_core::Image;
use harness_core::ToolOutput;
use serde_json::Value;

use crate::MAX_SAFE_INTEGER;
use crate::VmLimits;

/// Deeper schemas are declared `unknown`, so a pathological schema cannot blow up the
/// description.
const MAX_DEPTH: usize = 32;

/// The longest argument or result type, in bytes with its aliases, before it is written without
/// constraint tags, and then as `unknown`.
const MAX_TYPE_BYTES: usize = 16_000;

/// The longest constraint tag; longer ones, such as large defaults and long patterns, are left
/// out.
const MAX_TAG_CHARS: usize = 80;

/// How `$schema` names the drafts in which nothing beside a `$ref` applies.
const DRAFTS_WITH_LONE_REFERENCES: &[&str] = &["draft-03", "draft-04", "draft-06", "draft-07"];

/// Keywords shown as constraint tags, in this order. Of the bounds, only the tightest of a
/// property and its non-null variant is shown.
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
    "minProperties",
    "maxProperties",
];
const LOWER_BOUNDS: &[&str] =
    &["minimum", "exclusiveMinimum", "minLength", "minItems", "minProperties"];
const UPPER_BOUNDS: &[&str] =
    &["maximum", "exclusiveMaximum", "maxLength", "maxItems", "maxProperties"];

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

const INTRO: &str = "Run JavaScript that calls other tools. `source` runs as the body of an \
async function in a QuickJS sandbox, so top-level `await` and `return` work. There is no file \
system, network, timers, or state between runs.
- `await tools.<name>(args)` resolves to the result its declaration gives. If the tool fails, \
the call rejects with an Error whose `value`, if set, is the tool's failure value. A tool whose \
name is not an identifier is `tools[\"name\"]`. Run independent calls at once with `Promise.all` or \
`Promise.allSettled`. Calls still running when the script ends are cancelled. Calls that finished \
keep their effects even if the script fails.";

const GLOBALS: &str = "Globals:
- `text(value)`, `image(image)`, `console.log(...)`, and top-level `return` add output; `exit()` \
ends the script. Strings are added as they are, other values as JSON, except that a returned \
`NativeImage` is added as an image. A return value holding a `NativeImage` anywhere else fails \
the script; add images with `image()`. With several text items, each starts with a \
`==> text N/M <==` line, and `console` lines follow the other output in one `<console_output>` \
block.
- `image()` takes a `NativeImage` such as tools return, an image block \
`{ type: \"image\", data, mimeType }`, a base64 `data:` URL, or `{ image_url }` holding one. The \
data must be a PNG, JPEG, GIF, or WebP image.
- `callTool(name, args)` is `tools[name](args)`.

```ts
type NativeImage = { type: \"image\"; media_type: string; data: string };
```";

/// What a code tool over `tools`, running within `limits`, tells the model: how scripts run,
/// their limits and globals, and a section for each tool.
pub(crate) fn description(tools: &[Arc<dyn DynTool>], limits: &VmLimits) -> String {
    let mut aliases = Aliases::default();
    let limits = format!(
        "- A script makes at most {} tool calls and runs for at most {} seconds, or `timeout_ms` \
         if less. At most {} calls run at once; calls beyond that wait to start until one \
         finishes.",
        limits.max_calls,
        limits.max_timeout.as_secs_f64(),
        limits.max_in_flight
    );
    let mut description = format!("{INTRO}\n{limits}\n\n{GLOBALS}");
    if !tools.is_empty() {
        description.push_str("\n\nNested tools:");
    }
    for tool in tools {
        description.push_str("\n\n");
        description.push_str(&section(tool.as_ref(), &mut aliases));
    }
    description
}

/// A tool's heading, its description, and its declaration with the aliases it uses.
fn section(tool: &dyn DynTool, aliases: &mut Aliases) -> String {
    let spec = tool.spec();
    let prefix = pascal_case(&spec.name);
    let input = bounded_type(&spec.input_schema, &spec.name, "input", &prefix, aliases);
    let schema = tool.output_schema();
    let output = if schema == <Image as ToolOutput>::schema() {
        "NativeImage".into()
    } else {
        bounded_type(&schema, &spec.name, "output", &prefix, aliases)
    };
    let mut declaration = String::new();
    for name in std::mem::take(&mut aliases.created) {
        let body = aliases.bodies[&name].as_deref().unwrap_or("unknown");
        let _ = writeln!(declaration, "type {name} ={};", spaced(body));
    }
    let optional = if takes_no_arguments(&spec.input_schema) { "?" } else { "" };
    let _ = write!(
        declaration,
        "declare const tools: {{\n  {}(args{optional}:{}): Promise<{output}>;\n}};",
        property_name(&spec.name),
        spaced(&input)
    );
    let heading = tool_expression(&spec.name);
    format!("### {heading}\n{}\n\n```ts\n{declaration}\n```", spec.description.trim())
}

/// How a program names the tool `name`: `tools.name`, or `tools["name"]` when the name is not an
/// identifier.
pub(crate) fn tool_expression(name: &str) -> String {
    let property = property_name(name);
    if property == name { format!("tools.{name}") } else { format!("tools[{property}]") }
}

/// Whether `schema` takes `{}`, which a program passes when it calls a tool with no arguments:
/// an object schema, or one without a type, with no required properties, references,
/// combinations or literal values.
fn takes_no_arguments(schema: &Value) -> bool {
    let Some(fields) = schema.as_object() else { return false };
    let object = fields.get("type").is_none_or(|kind| kind == "object");
    let required = fields.get("required").and_then(Value::as_array).is_some_and(|r| !r.is_empty());
    let combined = ["$ref", "allOf", "anyOf", "oneOf", "not", "enum", "const"]
        .iter()
        .any(|keyword| fields.contains_key(*keyword));
    object && !required && !combined
}

/// The type `schema` describes, the `which` (input or output) of `tool`: with constraint tags if it
/// fits [`MAX_TYPE_BYTES`], without them if that fits, and `unknown` otherwise.
fn bounded_type(
    schema: &Value,
    tool: &str,
    which: &str,
    prefix: &str,
    aliases: &mut Aliases,
) -> String {
    for tags in [true, false] {
        let before = aliases.clone();
        if let Some(ty) = Printer::new(schema, tool, which, prefix, aliases, tags).render() {
            return ty;
        }
        *aliases = before;
    }
    "unknown".into()
}

/// The type aliases of every tool's definitions.
#[derive(Clone, Default)]
struct Aliases {
    /// Each alias's name, by the schema it was found in and the reference to it.
    names: HashMap<(String, String), String>,
    /// Each alias's body by name, `None` until it is rendered.
    bodies: HashMap<String, Option<String>>,
    /// The aliases not yet declared, in the order they were created.
    created: Vec<String>,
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

/// A TypeScript type as it is written.
struct Type {
    text: String,
    /// The operator that joins its parts, `|` or `&`, if it is not a single one.
    joined: Option<char>,
}

impl Type {
    fn single(text: impl Into<String>) -> Self {
        Self { text: text.into(), joined: None }
    }

    fn unknown() -> Self {
        Self::single("unknown")
    }

    fn is_unknown(&self) -> bool {
        self.text == "unknown"
    }

    /// `types` joined with `operator`, or the only one as it is. A part that is itself joined is
    /// put in parentheses, except a union within a union.
    fn join(mut types: Vec<Self>, operator: char) -> Self {
        match types.len() {
            0 => return Self::unknown(),
            1 => return types.remove(0),
            _ => {}
        }
        let part = |ty: Self| if operator == '|' { ty.member() } else { ty.operand() };
        let parts: Vec<String> = types.into_iter().map(part).collect();
        Self { text: parts.join(&format!(" {operator} ")), joined: Some(operator) }
    }

    /// It as written beside an operator that binds tighter than `|`, such as `&`, `?` or `[]`.
    fn operand(self) -> String {
        if self.joined.is_some() { format!("({})", self.text) } else { self.text }
    }

    /// It as written as a member of a union. One written one member per line starts with `|`, which
    /// cannot follow another.
    fn member(self) -> String {
        let plain = self.joined != Some('&') && !self.text.starts_with('\n');
        if plain { self.text } else { self.operand() }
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
    /// Whether property comments include constraint tags.
    tags: bool,
    /// The aliases whose bodies are not rendered yet, with the definitions they stand for. One is
    /// rendered after another, not inside it, so a long chain of definitions takes no more stack
    /// than a short one.
    pending: VecDeque<(String, &'a Value)>,
}

impl<'a> Printer<'a> {
    fn new(
        root: &'a Value,
        tool: &str,
        which: &str,
        prefix: &'a str,
        aliases: &'a mut Aliases,
        tags: bool,
    ) -> Self {
        let pending = VecDeque::new();
        Self { root, scope: format!("{tool}\0{which}"), prefix, aliases, tags, pending }
    }

    /// The type of the whole schema, as a tool's argument or result, with every alias it needs
    /// added; or `None` if they are longer than [`MAX_TYPE_BYTES`] together.
    fn render(mut self) -> Option<String> {
        let ty = self.ty(self.root, 1, 0).text;
        let mut size = ty.len();
        while size <= MAX_TYPE_BYTES {
            let Some((name, definition)) = self.pending.pop_front() else { return Some(ty) };
            let body = self.ty(definition, 0, 0).text;
            size += body.len();
            self.aliases.bodies.insert(name, Some(body));
        }
        None
    }

    /// The TypeScript type of `schema`, written at nesting `indent`.
    fn ty(&mut self, schema: &Value, indent: usize, depth: usize) -> Type {
        self.applied(schema, indent, depth, None)
    }

    /// [`ty`](Self::ty) of a schema that is part of others, of which `typed` is the closest that
    /// has a `type`.
    fn applied(
        &mut self,
        schema: &Value,
        indent: usize,
        depth: usize,
        typed: Option<&Value>,
    ) -> Type {
        let Some(fields) = schema.as_object() else {
            return Type::single(if schema == &Value::Bool(false) { "never" } else { "unknown" });
        };
        if depth > MAX_DEPTH {
            return Type::unknown();
        }
        let reference = fields.get("$ref").and_then(Value::as_str);
        let reference = reference.map(|reference| Type::single(self.reference(reference)));
        let ty = match reference {
            Some(reference) if self.references_stand_alone() => reference,
            reference => {
                let own = self.own(schema, indent, depth, typed);
                let typed = if fields.contains_key("type") { Some(schema) } else { typed };
                let list = |keyword: &str| {
                    fields.get(keyword).and_then(Value::as_array).map_or(&[][..], Vec::as_slice)
                };
                let mut types: Vec<Type> = reference.into_iter().collect();
                for schema in list("allOf") {
                    types.push(self.applied(schema, indent, depth + 1, typed));
                }
                for keyword in ["anyOf", "oneOf"] {
                    types.push(self.union(list(keyword), indent, depth, typed));
                }
                types.retain(|ty| !ty.is_unknown());
                if types.is_empty() || says_more_than_kinds(fields, &own) {
                    types.insert(0, own);
                }
                Type::join(types, '&')
            }
        };
        if fields.get("nullable") == Some(&Value::Bool(true)) {
            return Type::join(vec![ty, Type::single("null")], '|');
        }
        ty
    }

    /// Whether the schema is of a draft in which nothing beside a `$ref` applies.
    fn references_stand_alone(&self) -> bool {
        let draft = self.root.get("$schema").and_then(Value::as_str).unwrap_or_default();
        DRAFTS_WITH_LONE_REFERENCES.iter().any(|name| draft.contains(name))
    }

    /// The type of what `schema` says of a value itself, without the schemas it refers to or
    /// combines. Without a `type` it takes the kinds of value that `typed` does.
    fn own(&mut self, schema: &Value, indent: usize, depth: usize, typed: Option<&Value>) -> Type {
        if let Some(value) = schema.get("const") {
            return Type::single(literal(value));
        }
        if let Some(values) = schema.get("enum").and_then(Value::as_array) {
            if values.is_empty() {
                return Type::single("never");
            }
            return Type::join(values.iter().map(|v| Type::single(literal(v))).collect(), '|');
        }
        if schema.get("type").is_some() {
            let kinds = kinds(schema).map(|kind| self.of_type(kind, schema, indent, depth));
            return Type::join(kinds.collect(), '|');
        }
        if schema.get("properties").or(schema.get("required")).is_none() {
            return Type::unknown();
        }
        let Some(typed) = typed else { return self.object(schema, indent, depth) };
        let kinds = kinds(typed).map(|kind| match kind {
            "object" => self.object(schema, indent, depth),
            "array" => Type::single("Array<unknown>"),
            kind => self.of_type(kind, typed, indent, depth),
        });
        Type::join(kinds.collect(), '|')
    }

    fn of_type(&mut self, kind: &str, schema: &Value, indent: usize, depth: usize) -> Type {
        match kind {
            "integer" if may_exceed_number(schema) => {
                Type::join(vec![Type::single("number"), Type::single("bigint")], '|')
            }
            "integer" => Type::single("number"),
            "string" | "number" | "boolean" | "null" => Type::single(kind),
            "array" => self.array(schema, indent, depth),
            "object" => self.object(schema, indent, depth),
            _ => Type::unknown(),
        }
    }

    /// A union type: on one line when no member has a description, and otherwise one member per
    /// line, each below its description. A tagged enum's tag is each member's first property.
    fn union(
        &mut self,
        schemas: &[Value],
        indent: usize,
        depth: usize,
        typed: Option<&Value>,
    ) -> Type {
        let descriptions: Vec<Vec<String>> = schemas.iter().map(description_lines).collect();
        let described = descriptions.iter().any(|lines| !lines.is_empty());
        let indent = if described { indent + 1 } else { indent };
        let tag = tag_property(schemas);
        let types: Vec<Type> = schemas
            .iter()
            .map(|schema| match tag.and_then(|tag| tag_first(schema, tag)) {
                Some(reordered) => self.applied(&reordered, indent, depth + 1, typed),
                None => self.applied(schema, indent, depth + 1, typed),
            })
            .collect();
        if types.iter().all(Type::is_unknown) {
            return Type::unknown();
        }
        if !described {
            return Type::join(types, '|');
        }
        let pad = "  ".repeat(indent);
        let mut union = String::new();
        for (lines, ty) in descriptions.iter().zip(types) {
            for line in lines {
                let _ = write!(union, "\n{pad}// {line}");
            }
            let _ = write!(union, "\n{pad}| {}", ty.member());
        }
        Type { text: union, joined: Some('|') }
    }

    /// An array type, or a tuple type for a schema that gives the first items one by one, with a
    /// `?` after each that may be missing.
    fn array(&mut self, schema: &Value, indent: usize, depth: usize) -> Type {
        let items = schema.get("items");
        let (first, rest) = match (schema.get("prefixItems"), items) {
            (Some(Value::Array(first)), _) => (first.as_slice(), items),
            (_, Some(Value::Array(first))) => (first.as_slice(), schema.get("additionalItems")),
            _ => (&[][..], items),
        };
        let bound = |keyword: &str| schema.get(keyword).and_then(Value::as_u64);
        let (least, most) = (bound("minItems").unwrap_or(0), bound("maxItems"));
        let ends = rest == Some(&Value::Bool(false))
            || !first.is_empty() && most.is_some_and(|most| most <= first.len() as u64);
        let rest = (!ends)
            .then(|| rest.map_or_else(Type::unknown, |rest| self.ty(rest, indent, depth + 1)));
        let rest = match rest {
            Some(rest) if first.is_empty() => {
                return Type::single(format!("Array<{}>", rest.text));
            }
            rest => rest,
        };
        let mut tuple = String::from("[");
        for (i, item) in (0..).zip(first) {
            let ty = self.ty(item, indent, depth + 1);
            let ty = if i < least { ty.text } else { format!("{}?", ty.operand()) };
            tuple.push_str(&if i == 0 { ty } else { format!(",{}", spaced(&ty)) });
        }
        if let Some(rest) = rest {
            // TypeScript refuses `...Array<T>` where `T` leads back to an alias of this type.
            let _ = write!(tuple, ", ...{}[]", rest.operand());
        }
        Type::single(tuple + "]")
    }

    /// An object type: on one line when no property has a comment, and otherwise one property
    /// per line, each below its comment.
    fn object(&mut self, schema: &Value, indent: usize, depth: usize) -> Type {
        let none = serde_json::Map::new();
        let properties = schema.get("properties").and_then(Value::as_object).unwrap_or(&none);
        let extra = schema.get("additionalProperties");
        let required = schema.get("required").and_then(Value::as_array);
        let required: Vec<&str> =
            required.into_iter().flatten().filter_map(Value::as_str).collect();
        let mut members = Vec::new();
        for (name, property) in properties {
            let optional = if required.contains(&name.as_str()) { "" } else { "?" };
            let ty = self.ty(property, indent + 1, depth + 1).text;
            let member = format!("{}{optional}:{};", property_name(name), spaced(&ty));
            members.push((self.comment(property), member));
        }
        for (i, name) in required.iter().enumerate() {
            if !properties.contains_key(*name) && !required[..i].contains(name) {
                members.push((Vec::new(), format!("{}: unknown;", property_name(name))));
            }
        }
        if properties.is_empty() {
            // The properties that match a pattern are not among the additional ones.
            let patterns = schema.get("patternProperties").and_then(Value::as_object);
            let record = match extra.filter(|_| patterns.is_none_or(|p| p.is_empty())) {
                Some(Value::Bool(false)) => "{}".into(),
                Some(extra @ Value::Object(_)) => {
                    // TypeScript refuses `Record<string, T>` where `T` leads back to an alias of
                    // this type.
                    let ty = self.ty(extra, indent + 1, depth + 1).text;
                    braced(vec![(Vec::new(), format!("[key: string]:{};", spaced(&ty)))], indent)
                }
                _ => ANY_OBJECT.into(),
            };
            let record = Type::single(record);
            if members.is_empty() {
                return record;
            }
            let object = Type::single(braced(members, indent));
            let types = if is_open(&record) { vec![object] } else { vec![object, record] };
            return Type::join(types, '&');
        }
        if matches!(extra, Some(Value::Object(_))) {
            // Every property must fit an index signature, so it cannot be narrower.
            members.push((Vec::new(), "[key: string]: unknown;".into()));
        }
        Type::single(braced(members, indent))
    }

    /// The lines of a property's comment: its description, then its constraint tags.
    fn comment(&self, property: &Value) -> Vec<String> {
        let mut lines = description_lines(property);
        let tags = if self.tags { tags(property) } else { String::new() };
        if !tags.is_empty() {
            lines.push(tags);
        }
        lines
    }

    /// The alias for the definition `reference` points to. Only references within the schema
    /// resolve.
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
        self.aliases.created.push(name.clone());
        self.pending.push_back((name.clone(), target));
        name
    }
}

/// The object type of `members`, each with the lines of its comment.
fn braced(members: Vec<(Vec<String>, String)>, indent: usize) -> String {
    if members.iter().all(|(comment, member)| comment.is_empty() && !member.contains('\n')) {
        let members: Vec<&str> = members.iter().map(|(_, member)| member.as_str()).collect();
        return format!("{{ {} }}", members.join(" "));
    }
    let pad = "  ".repeat(indent + 1);
    let mut body = String::from("{\n");
    for (comment, member) in members {
        for line in comment {
            let _ = writeln!(body, "{pad}// {line}");
        }
        let _ = writeln!(body, "{pad}{member}");
    }
    let _ = write!(body, "{}}}", "  ".repeat(indent));
    body
}

/// The type of an object with any properties.
const ANY_OBJECT: &str = "{ [key: string]: unknown; }";

/// Whether `ty` says nothing about an object's properties.
fn is_open(ty: &Type) -> bool {
    matches!(ty.text.as_str(), "{}" | ANY_OBJECT)
}

/// The kinds of value the `type` of `schema` names.
fn kinds(schema: &Value) -> impl Iterator<Item = &str> {
    let kinds = match &schema["type"] {
        Value::Array(kinds) => kinds.as_slice(),
        kind => std::slice::from_ref(kind),
    };
    kinds.iter().filter_map(Value::as_str)
}

/// Whether `own`, the type of what a schema of `fields` says itself, says more than which kinds of
/// value it takes. The schemas beside it in the same schema mostly repeat those.
fn says_more_than_kinds(fields: &serde_json::Map<String, Value>, own: &Type) -> bool {
    let detailed = ["const", "enum", "properties", "required", "additionalProperties"]
        .iter()
        .chain(&["items", "prefixItems"])
        .any(|keyword| fields.contains_key(*keyword));
    detailed && !own.is_unknown() && !is_open(own)
}

/// The type of `value` alone. An integer a JavaScript number may not hold is a `bigint`.
fn literal(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            format!("[{}]", items.iter().map(literal).collect::<Vec<_>>().join(","))
        }
        Value::Object(fields) => {
            let field = |(name, value): (&String, &Value)| {
                format!("{}:{}", Value::from(name.as_str()), literal(value))
            };
            format!("{{{}}}", fields.iter().map(field).collect::<Vec<_>>().join(","))
        }
        Value::Number(number) => {
            let size = number.as_u64().or(number.as_i64().map(i64::unsigned_abs));
            let exceeds = size.is_some_and(|size| size > MAX_SAFE_INTEGER);
            if exceeds { format!("{number}n") } else { number.to_string() }
        }
        _ => value.to_string(),
    }
}

/// `ty` as written after `:`, `=` or `,`: after a space, unless it is a union written one member
/// per line, which starts on the next line.
fn spaced(ty: &str) -> String {
    if ty.starts_with('\n') { ty.into() } else { format!(" {ty}") }
}

/// The non-empty lines of a schema's description.
fn description_lines(schema: &Value) -> Vec<String> {
    let description = schema.get("description").and_then(Value::as_str).unwrap_or_default();
    description
        .split(is_line_terminator)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect()
}

/// The tag of a union that is a tagged enum: the first property of the first member that every
/// member is an object with, fixed to one value.
fn tag_property(members: &[Value]) -> Option<&str> {
    let fixed = |member: &Value, name: &str| {
        member.get("properties").and_then(|properties| properties.get(name)).is_some_and(
            |property| {
                property.get("const").is_some()
                    || property.get("enum").and_then(Value::as_array).is_some_and(|v| v.len() == 1)
            },
        )
    };
    let first = members.first()?.get("properties")?.as_object()?;
    first.keys().map(String::as_str).find(|name| members.iter().all(|member| fixed(member, name)))
}

/// `member` with its property `tag` moved first, or `None` if it is first already.
fn tag_first(member: &Value, tag: &str) -> Option<Value> {
    let properties = member.get("properties")?.as_object()?;
    if properties.keys().next().is_some_and(|first| first == tag) {
        return None;
    }
    let mut reordered = serde_json::Map::new();
    reordered.insert(tag.into(), properties.get(tag)?.clone());
    for (name, property) in properties.iter().filter(|(name, _)| *name != tag) {
        reordered.insert(name.clone(), property.clone());
    }
    let mut member = member.clone();
    member["properties"] = Value::Object(reordered);
    Some(member)
}

/// The constraints of a property its type cannot express, as tags such as
/// `@integer @minimum 1 @maximum 100 @default 20`, or nothing.
fn tags(property: &Value) -> String {
    let Some(fields) = property.as_object() else { return String::new() };
    // An optional field, such as an `Option<u32>`, keeps its constraints in its non-null variant,
    // and they hold together with the property's own.
    let variants = fields.get("anyOf").or(fields.get("oneOf")).and_then(Value::as_array);
    let non_null: Vec<&Value> = variants
        .into_iter()
        .flatten()
        .filter(|variant| variant.get("type").and_then(Value::as_str) != Some("null"))
        .collect();
    let mut schemas = vec![property];
    if let [variant] = non_null[..] {
        schemas.push(variant);
    }
    let mut tags = Vec::new();
    let integer = |schema: &&Value| match &schema["type"] {
        Value::String(kind) => kind == "integer",
        Value::Array(kinds) => kinds.iter().any(|kind| kind == "integer"),
        _ => false,
    };
    if schemas.iter().any(integer) {
        tags.push("@integer".to_string());
    }
    // A tuple's type gives how many of its first items there may be.
    let first_items = schemas.iter().find_map(|schema| {
        schema.get("prefixItems").or(schema.get("items")).and_then(Value::as_array).map(Vec::len)
    });
    for keyword in TAGS {
        let within = |schema: &&Value| {
            first_items >= schema[*keyword].as_u64().and_then(|n| usize::try_from(n).ok())
        };
        if first_items.is_some()
            && matches!(*keyword, "minItems" | "maxItems")
            && schemas.iter().all(within)
        {
            continue;
        }
        let values: Vec<&Value> =
            schemas.iter().filter_map(|schema| bound(schema, keyword)).collect();
        let tightest = |pick: fn(f64, f64) -> bool| {
            values.iter().copied().filter(|v| v.is_number()).reduce(|best, v| {
                if pick(v.as_f64().unwrap_or(0.0), best.as_f64().unwrap_or(0.0)) { v } else { best }
            })
        };
        let shown = if LOWER_BOUNDS.contains(keyword) {
            tightest(|a, b| a > b).into_iter().collect()
        } else if UPPER_BOUNDS.contains(keyword) {
            tightest(|a, b| a < b).into_iter().collect()
        } else {
            let mut unique: Vec<&Value> = Vec::new();
            for value in values {
                if !unique.contains(&value) {
                    unique.push(value);
                }
            }
            unique
        };
        for value in shown {
            let value = match value {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => continue,
            };
            // Numeric formats such as `uint32` repeat what `@integer` and the type say.
            if *keyword == "format" && is_numeric_format(&value) {
                continue;
            }
            tags.push(format!("@{keyword} {value}"));
        }
    }
    if schemas.iter().any(|schema| schema["uniqueItems"] == true) {
        tags.push("@uniqueItems".into());
    }
    if let Some(default) = fields.get("default").filter(|value| !value.is_null()) {
        tags.push(format!("@default {default}"));
    }
    if fields.get("deprecated") == Some(&Value::Bool(true)) {
        tags.push("@deprecated".into());
    }
    let tags: Vec<String> =
        tags.into_iter()
            .filter(|tag| tag.chars().count() <= MAX_TAG_CHARS)
            .map(|tag| {
                tag.chars()
                    .map(|c| {
                        if is_line_terminator(c) {
                            format!("\\u{:04x}", c as u32)
                        } else {
                            c.into()
                        }
                    })
                    .collect()
            })
            .collect();
    tags.join(" ")
}

/// The value of `keyword` in `schema`, reading draft 4's boolean `exclusiveMinimum` and
/// `exclusiveMaximum` as making `minimum` and `maximum` exclusive.
fn bound<'v>(schema: &'v Value, keyword: &str) -> Option<&'v Value> {
    let exclusive = |flag: &str| schema[flag] == true;
    match keyword {
        "minimum" if exclusive("exclusiveMinimum") => None,
        "maximum" if exclusive("exclusiveMaximum") => None,
        "exclusiveMinimum" if exclusive(keyword) => schema.get("minimum"),
        "exclusiveMaximum" if exclusive(keyword) => schema.get("maximum"),
        _ => schema.get(keyword),
    }
}

/// Whether `schema`, of an integer, says that it can be too large for a JavaScript number: its
/// format is of 64 bits or more, or of a pointer's size, and its bounds, if any, leave room.
fn may_exceed_number(schema: &Value) -> bool {
    let wide = ["int", "uint", "int64", "uint64", "int128", "uint128"];
    let wide = schema["format"].as_str().is_some_and(|format| wide.contains(&format));
    let bounded = ["minimum", "maximum"].iter().all(|keyword| {
        schema[keyword].as_f64().is_some_and(|bound| bound.abs() <= MAX_SAFE_INTEGER as f64)
    });
    wide && !bounded
}

fn is_numeric_format(format: &str) -> bool {
    ["int", "uint", "float", "double"].iter().any(|prefix| format.starts_with(prefix))
}

/// Whether `c` ends a `//` comment.
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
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
    use std::collections::HashMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use harness_core::Cx;
    use harness_core::DynTool;
    use harness_core::Image;
    use harness_core::ToolError;
    use harness_core::ToolOutput;
    use harness_core::ToolSpec;
    use harness_core::ToolValue;
    use hegel::generators as gs;
    use serde_json::Value;
    use serde_json::json;

    use super::description;
    use crate::VmLimits;

    /// A tool with the given name, input schema, and output schema, a string's by default.
    struct Schemas(&'static str, Value, Option<Value>);

    #[async_trait]
    impl DynTool for Schemas {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: "Look up a fixture.\n".into(),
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

    fn declare(name: &'static str, input: Value, output: Option<Value>) -> String {
        description(&[Arc::new(Schemas(name, input, output))], &VmLimits::default())
    }

    fn declare_all(tools: Vec<(&'static str, Value, Option<Value>)>) -> String {
        let tools: Vec<Arc<dyn DynTool>> = tools
            .into_iter()
            .map(|(name, input, output)| Arc::new(Schemas(name, input, output)) as Arc<dyn DynTool>)
            .collect();
        description(&tools, &VmLimits::default())
    }

    /// An object schema with one required property `p` of `property`, and `definitions`.
    fn with(property: Value, definitions: Value) -> Value {
        json!({"type": "object", "required": ["p"], "properties": {"p": property}, "definitions": definitions})
    }

    #[test]
    fn each_tool_has_a_section_with_its_description_and_declaration() {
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
        let expected = r#"

Nested tools:

### tools.search
Look up a fixture.

```ts
declare const tools: {
  search(args: {
    // What to find.
    // @minLength 1
    query: string;
    // @integer @minimum 1 @maximum 50 @default 10
    limit?: number | null;
    "my-flag"?: boolean;
  }): Promise<Array<string>>;
};
```"#;
        assert!(actual.ends_with(expected), "{actual}");
        assert!(actual.starts_with("Run JavaScript that calls other tools."), "{actual}");
        assert!(actual.contains("\n\nGlobals:\n- `text(value)`"), "{actual}");
        assert!(!description(&[], &VmLimits::default()).contains("Nested tools"));
    }

    #[test]
    fn an_image_result_is_a_native_image() {
        let input = json!({"type": "object", "properties": {}});
        let actual = declare("shot", input, Some(<Image as ToolOutput>::schema()));
        assert!(
            actual.contains("shot(args?: { [key: string]: unknown; }): Promise<NativeImage>;"),
            "{actual}"
        );
    }

    #[test]
    fn the_description_states_the_limits_of_a_run() {
        let limits = VmLimits {
            max_calls: 40,
            max_in_flight: 5,
            max_timeout: std::time::Duration::from_millis(90_500),
            ..Default::default()
        };
        let actual = description(&[], &limits);
        let expected = "\n- A script makes at most 40 tool calls and runs for at most 90.5 seconds, \
                        or `timeout_ms` if less. At most 5 calls run at once; calls beyond that \
                        wait to start until one finishes.\n\nGlobals:";
        assert!(actual.contains(expected), "{actual}");
    }

    #[test]
    fn arguments_are_optional_when_the_schema_takes_an_empty_object() {
        for (input, optional) in [
            (json!({}), true),
            (json!({"type": "object"}), true),
            (json!({"type": "object", "properties": {"a": {"type": "string"}}}), true),
            (json!({"type": "object", "required": [], "properties": {}}), true),
            (json!({"type": "object", "required": ["a"], "properties": {"a": {}}}), false),
            (json!({"type": "object", "oneOf": [{"required": ["a"]}, {"required": ["b"]}]}), false),
            (json!({"$ref": "#/definitions/d", "definitions": {"d": {"type": "object"}}}), false),
            (json!({"type": "string"}), false),
        ] {
            let actual = declare("t", input.clone(), None);
            let args = if optional { "t(args?: " } else { "t(args: " };
            assert!(actual.contains(args), "{input}: {actual}");
        }
    }

    #[test]
    fn sections_are_titled_as_programs_call_their_tools() {
        let input = json!({"type": "object"});
        assert!(declare("look_up", input.clone(), None).contains("\n### tools.look_up\n"));
        assert!(declare("look-up", input, None).contains("\n### tools[\"look-up\"]\n"));
    }

    #[test]
    fn union_members_keep_their_descriptions_and_a_tag_comes_first() {
        let input = json!({
            "type": "object",
            "required": ["edit", "order"],
            "properties": {
                "edit": {"oneOf": [
                    {"type": "object", "required": ["op", "sku", "qty"], "description": "Add qty units.", "properties": {
                        "sku": {"type": "string"},
                        "qty": {"type": "integer", "minimum": 0},
                        "op": {"type": "string", "const": "add"},
                    }},
                    {"type": "object", "required": ["op", "sku"], "description": "Remove the sku.\nAll of it.", "properties": {
                        "sku": {"type": "string"},
                        "op": {"type": "string", "enum": ["remove"]},
                    }},
                ]},
                "order": {"anyOf": [
                    {"oneOf": [
                        {"type": "string", "const": "asc", "description": "Smallest first."},
                        {"type": "string", "const": "desc"},
                    ]},
                    {"type": "null"},
                ]},
                "plain": {"oneOf": [
                    {"type": "object", "properties": {"b": {"type": "number"}, "kind": {"const": "b"}}},
                    {"type": "object", "properties": {"kind": {"const": "a"}}},
                ]},
                "nested": {"anyOf": [
                    {"type": "string"},
                    {"oneOf": [{"const": 1, "description": "One."}, {"const": 2}]},
                ]},
            },
        });
        let actual = declare("t", input, None);
        let expected = "  t(args: {
    edit:
      // Add qty units.
      | {
        op: \"add\";
        sku: string;
        // @integer @minimum 0
        qty: number;
      }
      // Remove the sku.
      // All of it.
      | { op: \"remove\"; sku: string; };
    order: (
      // Smallest first.
      | \"asc\"
      | \"desc\") | null;
    plain?: { kind?: \"b\"; b?: number; } | { kind?: \"a\"; };
    nested?: string | (
      // One.
      | 1
      | 2);
  }): Promise<string>;";
        assert!(actual.contains(expected), "{actual}");
        assert!(!actual.lines().any(|line| line.ends_with(' ')), "{actual}");
    }

    #[test]
    fn unions_intersections_literals_and_tuples() {
        let input = json!({
            "type": "object",
            "required": ["mode", "pair", "both"],
            "properties": {
                "mode": {"oneOf": [{"const": "fast"}, {"enum": ["slow", 3]}]},
                "pair": {"type": "array", "items": [{"type": "string"}, {"type": "number"}], "minItems": 2, "maxItems": 2},
                "both": {"allOf": [{"anyOf": [{"type": "string"}, {"type": "null"}]}, {"nullable": true, "type": "string"}]},
                "map": {"type": "object", "additionalProperties": {"type": "integer"}},
                "closed": {"type": "object", "additionalProperties": false},
            },
        });
        let actual = declare("t", input, None);
        let expected = r#"t(args: { mode: "fast" | "slow" | 3; pair: [string, number]; both: (string | null) & (string | null); map?: { [key: string]: number; }; closed?: {}; }): Promise<string>;"#;
        assert!(actual.contains(expected), "{actual}");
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
        let expected = "```ts\ntype TreeWalkNode = { children: Array<TreeWalkNode>; };\n\
                        declare const tools: {\n  \"tree-walk\"(args: { root: TreeWalkNode; }): Promise<string>;\n};\n```";
        assert!(actual.contains(expected), "{actual}");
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

    #[test]
    fn an_integer_a_number_may_not_hold_is_declared_as_a_bigint_too() {
        let integer = |more: Value| {
            let mut schema = json!({"type": ["integer", "null"], "format": "int64"});
            schema.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            let input = json!({"type": "object", "required": ["n"], "properties": {"n": schema}});
            let declared = declare("t", input, None);
            declared.contains("n: number | bigint | null;")
        };
        assert!(integer(json!({})));
        assert!(integer(json!({"format": "uint64", "minimum": 0})));
        assert!(integer(json!({"minimum": 0, "maximum": 9007199254740992_u64})));
        assert!(!integer(json!({"minimum": 0, "maximum": 9007199254740991_u64})));
        assert!(!integer(json!({"format": "uint32"})));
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
        assert!(actual.contains("type TFooBar = string;\ntype TFooBar2 = number;\n"), "{actual}");
        assert!(actual.contains("{ a: TFooBar; b: TFooBar2; }"), "{actual}");
    }

    #[test]
    fn each_schema_of_each_tool_has_its_own_aliases_declared_in_its_section() {
        let string =
            with(json!({"$ref": "#/definitions/node"}), json!({"node": {"type": "string"}}));
        let number =
            with(json!({"$ref": "#/definitions/node"}), json!({"node": {"type": "number"}}));
        let actual = declare_all(vec![
            ("a-b", string.clone(), Some(number.clone())),
            ("aB", number, Some(string)),
        ]);
        for expected in [
            "type ABNode = string;\ntype ABNode2 = number;\ndeclare const tools: {\n  \"a-b\"(args: { p: ABNode; }): Promise<{ p: ABNode2; }>;",
            "type ABNode3 = number;\ntype ABNode4 = string;\ndeclare const tools: {\n  aB(args: { p: ABNode3; }): Promise<{ p: ABNode4; }>;",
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
        assert!(actual.contains("type TRoot = { self?: TRoot; spaced?: TAB; };"), "{actual}");
        assert!(actual.contains("type TAB = number;"), "{actual}");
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
            "open?: { [key: string]: unknown; };",
            "no_choices?: unknown;",
        ] {
            assert!(actual.contains(expected), "missing {expected:?} in {actual}");
        }
    }

    #[test]
    fn objects_with_comments_are_written_one_property_per_line_indented_by_depth() {
        let input = json!({
            "type": "object",
            "required": ["outer"],
            "properties": {
                "outer": {
                    "type": "object",
                    "required": ["rows"],
                    "properties": {
                        "rows": {"type": "array", "items": {"type": "object", "required": ["id"], "properties": {"id": {"type": "string", "description": "The row."}}}},
                        "flat": {"type": "object", "properties": {"x": {"type": "string"}}},
                    },
                    "additionalProperties": {"type": "string"},
                },
            },
        });
        let expected = "  t(args: {
    outer: {
      rows: Array<{
        // The row.
        id: string;
      }>;
      flat?: { x?: string; };
      [key: string]: unknown;
    };
  }): Promise<string>;
";
        let actual = declare("t", input, None);
        assert!(actual.contains(expected), "{actual}");
    }

    #[test]
    fn descriptions_keep_their_lines_and_constraints_become_tags() {
        let long = "x".repeat(80);
        let input = json!({
            "type": "object",
            "properties": {
                "n": {"type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 1, "multipleOf": 0.5},
                "s": {"type": "string", "pattern": "a\nb", "format": "date-time", "maxLength": 9},
                "a": {"type": "array", "items": {}, "minItems": 1, "maxItems": 2, "uniqueItems": true},
                "o": {"type": "object", "minProperties": 1, "maxProperties": 3, "default": {"k": "v"}},
                "d": {"type": "string", "deprecated": true, "description": "Old.\n\n  Use s.\u{2028}Really. */"},
                "old": {"type": "integer", "minimum": 1, "exclusiveMinimum": true, "maximum": 9, "exclusiveMaximum": true},
                "opt": {"anyOf": [{"type": "integer", "minimum": 5, "maximum": 10}, {"type": "null"}], "minimum": 3, "maximum": 20, "default": null},
                "long": {"type": "string", "pattern": long, "default": "ok"},
                "pair": {"type": "array", "items": [{"type": "string"}, {"type": "number"}], "minItems": 2, "maxItems": 2},
            },
        });
        let actual = declare("t", input, None);
        for expected in [
            "    // @exclusiveMinimum 0 @exclusiveMaximum 1 @multipleOf 0.5\n    n?: number;",
            "    // @maxLength 9 @pattern a\\u000ab @format date-time\n    s?: string;",
            "    // @minItems 1 @maxItems 2 @uniqueItems\n    a?: Array<unknown>;",
            "    // @minProperties 1 @maxProperties 3 @default {\"k\":\"v\"}\n    o?: { [key: string]: unknown; };",
            "    // Old.\n    // Use s.\n    // Really. */\n    // @deprecated\n    d?: string;",
            "    // @integer @exclusiveMinimum 1 @exclusiveMaximum 9\n    old?: number;",
            "    // @integer @minimum 5 @maximum 10\n    opt?: number | null;",
            "    // @default \"ok\"\n    long?: string;\n    pair?: [string, number];",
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
        assert!(actual.contains("type TLeaf = { value: Array<Array<string>>; };"), "{actual}");
        assert!(actual.contains("shallow?: TLeaf;"), "{actual}");
    }

    #[test]
    fn a_large_argument_type_drops_its_tags_and_then_becomes_unknown() {
        let property = |pattern: &str| json!({"type": "string", "pattern": pattern});
        let tagged: serde_json::Map<String, Value> =
            (0..400).map(|i| (format!("p{i}"), property(&"x".repeat(30)))).collect();
        let actual = declare("t", json!({"type": "object", "properties": tagged}), None);
        assert!(actual.contains("{ p0?: string; p1?: string;") && !actual.contains("@pattern"));

        let definition = json!({"type": "object", "properties": {"p": {"type": "string"}}});
        let huge: serde_json::Map<String, Value> = (0..2000)
            .map(|i| (format!("property{i}"), json!({"$ref": "#/definitions/d"})))
            .collect();
        let input = json!({"type": "object", "properties": huge, "definitions": {"d": definition}});
        let actual = declare_all(vec![
            ("big", input, None),
            (
                "next",
                with(json!({"$ref": "#/definitions/d"}), json!({"d": {"type": "string"}})),
                None,
            ),
        ]);
        assert!(actual.contains("big(args?: unknown): Promise<string>;"), "{actual}");
        // The aliases of the rejected attempts are neither declared nor take names.
        assert!(!actual.contains("type BigD"), "{actual}");
        assert!(actual.contains("type NextD = string;"), "{actual}");
    }

    #[test]
    fn a_long_chain_of_definitions_does_not_overflow_the_stack() {
        for (len, declared) in [(100, true), (100_000, false)] {
            let mut definitions = json!({});
            for i in 0..len {
                let next = json!({"$ref": format!("#/definitions/d{}", i + 1)});
                definitions[format!("d{i}")] = json!({"type": "array", "items": next});
            }
            definitions[format!("d{len}")] = json!({"type": "string"});
            let schema = with(json!({"$ref": "#/definitions/d0"}), definitions);
            let actual = declare("t", schema.clone(), Some(schema));
            let types =
                if declared { ("{ p: TD0; }", "{ p: TD02; }") } else { ("unknown", "unknown") };
            let call = format!("  t(args: {}): Promise<{}>;", types.0, types.1);
            assert!(actual.contains(&call), "{}", &actual[actual.len() - 500..]);
            assert_eq!(actual.contains("type TD99 = Array<TD100>;"), declared);
        }
    }

    #[test]
    fn a_large_result_type_becomes_unknown() {
        let huge: serde_json::Map<String, Value> =
            (0..2000).map(|i| (format!("property{i}"), json!({"type": "string"}))).collect();
        let output = json!({"type": "object", "properties": huge});
        let actual = declare("t", json!({"type": "object"}), Some(output));
        assert!(
            actual.contains("  t(args?: { [key: string]: unknown; }): Promise<unknown>;"),
            "{actual}"
        );
    }

    /// The type of property `p` in the declaration of a tool that takes `schema` there.
    fn declared(schema: Value, definitions: Value) -> String {
        let actual = declare("t", with(schema, definitions), None);
        let (_, actual) = actual.rsplit_once("t(args: { p: ").unwrap();
        actual.strip_suffix("; }): Promise<string>;\n};\n```").unwrap().into()
    }

    #[test]
    fn everything_beside_a_combination_or_a_reference_is_declared() {
        let object = |more: Value| {
            let mut schema = json!({"type": "object", "properties": {"id": {"type": "string"}, "n": {"type": ["number", "null"]}}});
            schema.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            schema
        };
        let reference = |more: Value| {
            let mut schema = json!({"$ref": "#/definitions/r"});
            schema.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            schema
        };
        for (schema, expected) in [
            (
                object(json!({"anyOf": [{"required": ["id"]}, {"required": ["n"]}]})),
                "{ id?: string; n?: number | null; } & ({ id: unknown; } | { n: unknown; })",
            ),
            (
                object(json!({"type": ["object", "null"], "oneOf": [{"required": ["id"]}]})),
                "({ id?: string; n?: number | null; } | null) & ({ id: unknown; } | null)",
            ),
            (
                json!({"type": ["array", "string", "object"], "anyOf": [{"required": ["id"]}]}),
                "Array<unknown> | string | { id: unknown; }",
            ),
            (
                object(json!({"allOf": [{"$ref": "#/definitions/r"}, {"required": ["id"]}]})),
                "{ id?: string; n?: number | null; } & TR & { id: unknown; }",
            ),
            (
                object(json!({"allOf": [{"minProperties": 1}], "nullable": true})),
                "{ id?: string; n?: number | null; } | null",
            ),
            (
                json!({"anyOf": [{"type": "string"}, {"const": 1}], "oneOf": [{"type": "null"}], "enum": ["a", null]}),
                "(\"a\" | null) & (string | 1) & null",
            ),
            (json!({"type": "string", "anyOf": [{"const": "a"}, {"const": "b"}]}), "\"a\" | \"b\""),
            (json!({"type": "string", "anyOf": [{"minLength": 9}, {"pattern": "x"}]}), "string"),
            (json!({"type": "object", "required": ["id"]}), "{ id: unknown; }"),
            (reference(json!({"nullable": true})), "TR | null"),
            (reference(json!({"type": "object", "additionalProperties": false})), "TR"),
            (reference(json!({"unevaluatedProperties": false})), "TR"),
            (
                reference(json!({"type": "object", "additionalProperties": {"type": "string"}})),
                "{ [key: string]: string; } & TR",
            ),
            (
                json!({"oneOf": [reference(json!({"properties": {"k": {"const": 1}}, "required": ["k"]})), {"type": "null"}]}),
                "({ k: 1; } & TR) | null",
            ),
            (
                json!({"type": "array", "items": {"allOf": [{"$ref": "#/definitions/r"}, {"nullable": true, "type": "object", "properties": {"k": {}}}]}}),
                "Array<TR & ({ k?: unknown; } | null)>",
            ),
        ] {
            let definitions = json!({"r": {"type": "object", "properties": {"r": {}}}});
            assert_eq!(declared(schema.clone(), definitions), expected, "{schema}");
        }
    }

    #[test]
    fn nothing_beside_a_reference_applies_in_older_drafts() {
        let property = json!({"$ref": "#/definitions/r", "type": "object", "required": ["k"]});
        let mut input = with(property, json!({"r": {"type": "object"}}));
        for (draft, expected) in [
            ("http://json-schema.org/draft-07/schema#", "{ p: TR; }"),
            ("https://json-schema.org/draft/2020-12/schema", "{ p: { k: unknown; } & TR; }"),
        ] {
            input["$schema"] = json!(draft);
            let actual = declare("t", input.clone(), None);
            assert!(actual.contains(expected), "{draft}: {actual}");
        }
    }

    #[test]
    fn a_tuple_type_says_which_items_may_be_missing_and_what_may_follow() {
        for (more, expected) in [
            (json!({"minItems": 2, "maxItems": 2}), "[string, number | null]"),
            (json!({"minItems": 1, "items": false}), "[string, (number | null)?]"),
            (json!({"minItems": 2}), "[string, number | null, ...unknown[]]"),
            (json!({"items": {"type": "null"}}), "[string?, (number | null)?, ...null[]]"),
        ] {
            let mut schema = json!({"type": "array", "prefixItems": [{"type": "string"}, {"type": ["number", "null"]}]});
            schema.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            let actual = declare("t", with(schema, json!({})), None);
            assert!(actual.contains(&format!("p: {expected};")), "{more}: {actual}");
        }
        let four = json!({"type": "array", "prefixItems": [{}], "minItems": 1, "maxItems": 4});
        let actual = declare("t", with(four, json!({})), None);
        assert!(actual.contains("// @maxItems 4\n    p: [unknown, ...unknown[]]"), "{actual}");
    }

    #[test]
    fn a_literal_integer_a_number_may_not_hold_is_a_bigint() {
        let schema = json!({"enum": [9007199254740991_i64, i64::MIN, {"id": [u64::MAX]}]});
        let expected =
            r#"9007199254740991 | -9223372036854775808n | {"id":[18446744073709551615n]}"#;
        assert_eq!(declared(schema, json!({})), expected);
    }

    #[test]
    fn a_property_that_matches_a_pattern_need_not_be_as_additional_ones() {
        let schema = json!({
            "type": "object",
            "patternProperties": {"^x-": {}},
            "additionalProperties": {"type": "string"},
        });
        assert_eq!(declared(schema, json!({})), "{ [key: string]: unknown; }");
    }

    /// A schema up to `depth` levels deep that may refer to the definitions `a`, `b` and `c`.
    fn schema(tc: &hegel::TestCase, depth: usize) -> Value {
        let kinds = ["string", "ref", "bad ref", "enum", "false"];
        let nested = ["array", "tuple", "object", "record", "allOf", "anyOf"];
        let nested = if depth > 0 { nested.as_slice() } else { &[] };
        let kind = tc.draw(gs::sampled_from([kinds.as_slice(), nested].concat()));
        let two = || json!([schema(tc, depth - 1), schema(tc, depth - 1)]);
        let mut schema = match kind {
            "string" => json!({"type": ["string", "null"], "maxLength": 3}),
            "ref" => {
                let name = tc.draw(gs::sampled_from(vec!["a", "b", "c"]));
                json!({"$ref": format!("#/definitions/{name}")})
            }
            "bad ref" => json!({"$ref": "#/definitions/none"}),
            "enum" => json!({"enum": ["// x", 1, null]}),
            "false" => return json!(false),
            "array" => json!({"type": "array", "items": two()[0]}),
            "tuple" => json!({"type": "array", "items": two()}),
            "object" => json!({"properties": {"x": two()[0], "y z": two()[1]}, "required": ["x"]}),
            "record" => json!({"type": "object", "additionalProperties": two()[0]}),
            union => json!({union: two()}),
        };
        if tc.draw(gs::booleans()) {
            schema["description"] = json!("Two\nlines.");
        }
        schema
    }

    #[hegel::test(test_cases = 500)]
    fn each_alias_a_declaration_uses_is_declared_once(tc: hegel::TestCase) {
        let definitions = json!({"a": schema(&tc, 2), "b": schema(&tc, 2), "c": schema(&tc, 2)});
        let input = with(schema(&tc, 2), definitions.clone());
        let output = with(schema(&tc, 2), definitions);
        let actual = declare("t", input, Some(output));
        let declarations = &actual[actual.rfind("```ts").unwrap()..];
        let count = |text: &str| declarations.matches(text).count();
        for name in ["TA", "TB", "TC", "TA2", "TB2", "TC2"] {
            let word = |c: char| c.is_ascii_alphanumeric();
            let uses = declarations.split(|c| !word(c)).filter(|w| *w == name).count();
            assert_eq!(count(&format!("type {name} =")), uses.min(1), "{name} in {declarations}");
        }
        for (open, close) in [("{", "}"), ("(", ")"), ("[", "]"), ("<", ">")] {
            assert_eq!(count(open), count(close), "{open}{close} in {declarations}");
        }
    }
    /// A type of the TypeScript that declarations are written in.
    #[derive(Debug)]
    enum Ts {
        Named(String),
        Literal(Value),
        Array(Box<Ts>),
        /// The items, each with whether it may be missing, and the type of those that follow.
        Tuple(Vec<(Ts, bool)>, Option<Box<Ts>>),
        /// The properties, each with whether it may be missing, and the type of every property.
        Object(Vec<(String, bool, Ts)>, Box<Ts>),
        Union(Vec<Ts>),
        All(Vec<Ts>),
    }

    /// Parses types, in which `&` binds tighter than `|`.
    struct Parser<'a>(&'a str);

    impl Parser<'_> {
        fn eat(&mut self, token: &str) -> bool {
            self.0 = self.0.trim_start();
            let rest = self.0.strip_prefix(token);
            self.0 = rest.unwrap_or(self.0);
            rest.is_some()
        }

        fn expect(&mut self, token: &str) {
            assert!(self.eat(token), "expected `{token}` at `{}`", self.0);
        }

        /// A string or a number, if there is one here.
        fn literal(&mut self) -> Option<Value> {
            let end = match self.0.chars().next()? {
                '"' => self.0[1..].find('"')? + 2,
                _ => self.0.find(|c: char| !c.is_ascii_digit())?,
            };
            let value = serde_json::from_str(&self.0[..end]).ok()?;
            self.0 = &self.0[end..];
            Some(value)
        }

        fn word(&mut self) -> String {
            let end = self.0.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(self.0.len());
            let (word, rest) = self.0.split_at(end);
            assert!(!word.is_empty(), "expected a name at `{}`", self.0);
            self.0 = rest;
            word.into()
        }

        fn ty(&mut self) -> Ts {
            self.eat("|");
            let mut members = Vec::new();
            loop {
                let mut parts = vec![self.part()];
                while self.eat("&") {
                    parts.push(self.part());
                }
                members.push(Ts::All(parts));
                if !self.eat("|") {
                    return Ts::Union(members);
                }
            }
        }

        fn part(&mut self) -> Ts {
            if self.eat("(") {
                let ty = self.ty();
                self.expect(")");
                return ty;
            }
            if self.eat("[") {
                let (mut items, mut rest) = (Vec::new(), None);
                while !self.eat("]") {
                    if self.eat("...") {
                        rest = Some(Box::new(self.part()));
                        self.expect("[]");
                    } else {
                        let item = self.ty();
                        items.push((item, self.eat("?")));
                    }
                    self.eat(",");
                }
                return Ts::Tuple(items, rest);
            }
            if self.eat("{") {
                let mut properties = Vec::new();
                let mut rest = Ts::Named("unknown".into());
                while !self.eat("}") {
                    if self.eat("[key: string]:") {
                        rest = self.ty();
                        self.eat(";");
                        continue;
                    }
                    let name = match self.literal() {
                        Some(name) => name.as_str().unwrap().into(),
                        None => self.word(),
                    };
                    let optional = self.eat("?");
                    self.expect(":");
                    properties.push((name, optional, self.ty()));
                    let _ = self.eat(";") || self.eat(",");
                }
                return Ts::Object(properties, Box::new(rest));
            }
            self.eat("");
            if let Some(value) = self.literal() {
                return Ts::Literal(value);
            }
            match self.word().as_str() {
                "Array" => {
                    self.expect("<");
                    let item = self.ty();
                    self.expect(">");
                    Ts::Array(Box::new(item))
                }
                name => Ts::Named(name.into()),
            }
        }
    }

    impl Ts {
        fn takes(&self, value: &Value, aliases: &HashMap<String, Ts>) -> bool {
            let all = |ty: &Ts, values: &[Value]| values.iter().all(|v| ty.takes(v, aliases));
            match self {
                Ts::Named(name) => match name.as_str() {
                    "unknown" => true,
                    "never" => false,
                    "null" => value.is_null(),
                    "string" => value.is_string(),
                    "number" => value.is_number(),
                    alias => aliases[alias].takes(value, aliases),
                },
                Ts::Literal(literal) => literal == value,
                Ts::Array(item) => value.as_array().is_some_and(|items| all(item, items)),
                Ts::Tuple(first, rest) => value.as_array().is_some_and(|items| {
                    let given = |(i, (ty, optional)): (usize, &(Ts, bool))| {
                        items.get(i).map_or(*optional, |item| ty.takes(item, aliases))
                    };
                    let more = items.get(first.len()..).unwrap_or_default();
                    first.iter().enumerate().all(given)
                        && rest.as_ref().map_or(more.is_empty(), |ty| all(ty, more))
                }),
                Ts::Object(properties, every) => value.as_object().is_some_and(|fields| {
                    properties.iter().all(|(name, optional, ty)| {
                        fields.get(name).map_or(*optional, |v| ty.takes(v, aliases))
                    }) && fields.values().all(|v| every.takes(v, aliases))
                }),
                Ts::Union(types) => types.iter().any(|ty| ty.takes(value, aliases)),
                Ts::All(types) => types.iter().all(|ty| ty.takes(value, aliases)),
            }
        }
    }

    /// Whether `value` fits `schema`. If not `exact`, only what a declaration must show counts:
    /// kinds of value where nothing is combined, literals, required properties, and the items of a
    /// schema with a type.
    fn fits(schema: &Value, value: &Value, definitions: &Value, exact: bool) -> bool {
        let Some(fields) = schema.as_object() else { return schema == true };
        let fits = |schema: &Value, value: &Value| fits(schema, value, definitions, exact);
        if value.is_null() && fields.contains_key("nullable") {
            return true;
        }
        let list = |keyword: &str| fields.get(keyword).and_then(Value::as_array);
        let count = |keyword| list(keyword).map(|l| l.iter().filter(|s| fits(s, value)).count());
        let referred = fields.get("$ref").map(|r| {
            fits(&definitions[r.as_str().unwrap().trim_start_matches("#/definitions/")], value)
        });
        let combined = ["$ref", "allOf", "anyOf", "oneOf"].iter().any(|k| fields.contains_key(*k));
        let kind = match value {
            Value::Null => "null",
            Value::String(_) => "string",
            Value::Number(_) => "number",
            Value::Array(_) => "array",
            _ => "object",
        };
        let kinds: Vec<&str> = super::kinds(schema).collect();
        let bound = |keyword: &str| fields.get(keyword).and_then(Value::as_u64);
        referred != Some(false)
            && count("allOf").is_none_or(|n| n == list("allOf").unwrap().len())
            && count("anyOf").is_none_or(|n| n > 0)
            && count("oneOf").is_none_or(|n| if exact { n == 1 } else { n > 0 })
            && list("enum").is_none_or(|literals| {
                // An object type takes objects with other properties too.
                let within = |fields: &serde_json::Map<String, Value>| {
                    !exact && fields.iter().all(|(name, field)| value.get(name) == Some(field))
                };
                literals.iter().any(|l| l == value || l.as_object().is_some_and(within))
            })
            && (kinds.is_empty() || kinds.contains(&kind) || !exact && combined)
            && value.as_array().filter(|_| exact || kinds.contains(&"array")).is_none_or(|items| {
                let first = list("prefixItems").map_or(&[][..], Vec::as_slice);
                let rest = fields.get("items").unwrap_or(&Value::Bool(true));
                let schemas = first.iter().chain(std::iter::repeat(rest));
                items.iter().zip(schemas).all(|(item, schema)| fits(schema, item))
                    && bound("minItems").is_none_or(|n| !exact || items.len() as u64 >= n)
                    && bound("maxItems").is_none_or(|n| !exact || items.len() as u64 <= n)
            })
            && value.as_object().is_none_or(|given| {
                let extra = fields.get("additionalProperties").unwrap_or(&Value::Bool(true));
                let required = list("required").map_or(&[][..], Vec::as_slice);
                required.iter().all(|name| given.contains_key(name.as_str().unwrap()))
                    && given.iter().all(|(name, value)| {
                        let property = fields.get("properties").and_then(|p| p.get(name));
                        property.map_or(!exact || fits(extra, value), |p| fits(p, value))
                    })
            })
    }

    /// A schema up to `depth` levels deep, of an object if it says anything about properties and
    /// neither it nor, if `typed`, one it is part of has a type.
    fn combined(tc: &hegel::TestCase, depth: usize, typed: bool, references: &[&str]) -> Value {
        let mut fields = serde_json::Map::new();
        let flip = || tc.draw(gs::booleans());
        if depth == 0 || tc.draw(gs::sampled_from(vec![true, false, false, false])) {
            return tc.draw_silent(gs::sampled_from(vec![
                json!(true),
                json!(false),
                json!({"type": "string"}),
                json!({"type": ["number", "null"]}),
                json!({"enum": ["x", null]}),
                json!({"enum": [{"a": 1}, ["x"], 1]}),
            ]));
        }
        let nested = || combined(tc, depth - 1, false, references);
        let type_of = vec![
            None,
            Some(json!("object")),
            Some(json!(["object", "null"])),
            Some(json!(["array", "string", "object"])),
            Some(json!("array")),
        ];
        let kind = tc.draw_silent(gs::sampled_from(type_of));
        let typed = typed || kind.is_some();
        if let Some(kind) = kind {
            fields.insert("type".into(), kind);
        }
        if typed && flip() {
            let names = ["a", "b"].into_iter().filter(|_| flip());
            fields.insert("properties".into(), names.map(|name| (name, nested())).collect());
        }
        if typed && flip() {
            fields.insert("required".into(), ["a", "b"].into_iter().filter(|_| flip()).collect());
        }
        if flip() {
            fields.insert("additionalProperties".into(), nested());
        }
        if flip() {
            fields.insert("items".into(), nested());
            if flip() {
                fields.insert("prefixItems".into(), json!([nested(), nested()]));
                fields
                    .insert("minItems".into(), json!(tc.draw(gs::sampled_from(vec![0, 1, 2, 3]))));
                fields.insert("maxItems".into(), json!(tc.draw(gs::sampled_from(vec![2, 3]))));
            }
        }
        if !references.is_empty() && flip() {
            let name = tc.draw(gs::sampled_from(references.to_vec()));
            fields.insert("$ref".into(), json!(format!("#/definitions/{name}")));
        }
        for keyword in ["allOf", "anyOf", "oneOf"] {
            if tc.draw(gs::sampled_from(vec![true, false, false])) {
                let part = || {
                    let mut part = combined(tc, depth - 1, typed, references);
                    if part.is_object() && flip() {
                        part["description"] = json!("A part, of | & many (.");
                    }
                    part
                };
                fields.insert(keyword.into(), json!([part(), part()]));
            }
        }
        if tc.draw(gs::sampled_from(vec![true, false, false])) {
            fields.insert("nullable".into(), json!(true));
        }
        Value::Object(fields)
    }

    /// JSON values that differ in kind, items and the properties `a`, `b` and `c`.
    fn values() -> Vec<Value> {
        let plain = [json!(null), json!("x"), json!("y"), json!(1)];
        let mut values = plain.to_vec();
        for a in std::iter::once(None).chain(plain.iter().map(Some)) {
            for b in std::iter::once(None).chain(plain.iter().map(Some)) {
                values.push(json!(a.iter().chain(b.iter()).collect::<Vec<_>>()));
                let fields = [("a", a), ("b", b)];
                values
                    .push(fields.into_iter().filter_map(|(n, v)| Some((n, v?.clone()))).collect());
            }
        }
        let flat = values.clone();
        for value in flat {
            values.push(json!({"a": value}));
            values.push(json!({"a": "x", "b": value}));
            values.push(json!({"a": 1, "c": value}));
            values.push(json!([value]));
            values.push(json!(["x", 1, value]));
        }
        values
    }

    /// A declared type takes every value its schema does, and none that lacks a required property.
    #[hegel::test(test_cases = 500)]
    fn a_declared_type_is_as_wide_as_its_schema_and_shows_what_is_required(tc: hegel::TestCase) {
        let mut definitions = json!({"a": combined(&tc, 2, false, &[])});
        definitions["b"] = combined(&tc, 2, false, &["a"]);
        let schema = combined(&tc, 3, false, &["a", "b"]);
        let actual = declare("t", with(schema.clone(), definitions.clone()), None);
        let (_, declaration) = actual.rsplit_once("```ts\n").unwrap();
        let lines = declaration.lines().filter(|line| !line.trim_start().starts_with("//"));
        let declaration = lines.collect::<Vec<_>>().join("\n");
        let mut parser = Parser(&declaration);
        let mut aliases = HashMap::new();
        while parser.eat("type ") {
            let name = parser.word();
            parser.expect("=");
            aliases.insert(name, parser.ty());
            parser.expect(";");
        }
        parser.expect("declare const tools: {\n  t(args:");
        let ty = parser.ty();
        parser.expect("): Promise<string>;");
        for value in values() {
            let takes = ty.takes(&json!({"p": value}), &aliases);
            let fits = |exact| fits(&schema, &value, &definitions, exact);
            assert!(takes || !fits(true), "{value} is left out of {declaration}\n{schema}");
            assert!(!takes || fits(false), "{value} lacks a property in {declaration}\n{schema}");
        }
    }
}
