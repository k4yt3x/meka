//! A tool's parameters as `generateContent` declares them: Gemini's `Schema` message in its JSON
//! form, which is not JSON Schema.
//!
//! A tool's definition holds JSON Schema. The message names its types in upper case, holds its size
//! limits as int64 fields, which JSON writes as decimal strings, lists the values of an `enum` as
//! strings whatever their type, has one field where JSON Schema has `anyOf` and `oneOf`, and has no
//! field for a reference, a constant or a list of types. The conversion is total: whatever the
//! message has no field for is left out, never refused, since a tool an MCP server defines is not
//! Meka's to refuse.
//!
//! What it writes is held to what the endpoint's validator requires of a declaration, since the
//! endpoint rejects the whole request over one declaration it faults, and one tool's schema would
//! fail every turn of a session that declares the tool. The validator faults a value of another
//! JSON type than its field's, a type it has no name for, `items` on anything but an array and an
//! array without them, `properties` and `required` on anything but an object, a required name no
//! property declares, a property with no name, an `enum` value that is the empty string, and a size
//! limit past an int64: each as Google's `generateContent` answered when asked on 2026-12-21. So a
//! value its field cannot hold is left out, and the keys tied to a type are written on that type
//! alone ([`settle`]). Nesting alone is not held to the endpoint's bound, 64 message levels, which
//! a schema reaches some thirty objects deep.

/// The message's types, under the names JSON Schema gives them.
const TYPES: [(&str, &str); 7] = [
    ("string", "STRING"),
    ("number", "NUMBER"),
    ("integer", "INTEGER"),
    ("boolean", "BOOLEAN"),
    ("array", "ARRAY"),
    ("object", "OBJECT"),
    ("null", "NULL"),
];

/// The keys the message has a string field of the same name for.
const STRINGS: [&str; 4] = ["description", "title", "format", "pattern"];

/// The keys the message has a number field of the same name for.
const NUMBERS: [&str; 2] = ["minimum", "maximum"];

/// The keys the message has a field of the same name for that holds any value.
const VALUES: [&str; 2] = ["default", "example"];

/// The keys the endpoint ties to one type: `items` to an array, the other two to an object.
const TIED: [&str; 3] = ["items", "properties", "required"];

/// The size limits, which the message holds as int64 and its JSON form writes as strings.
const LIMITS: [&str; 6] = [
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "minProperties",
    "maxProperties",
];

/// The deepest a converted schema nests, a reference followed counting as a level. An MCP server
/// defines the schema, and a chain of definitions that each hold the next would otherwise be
/// followed until the stack ran out.
const MAX_DEPTH: usize = 64;

/// The bytes of definitions a conversion may write in place of the references that name them, each
/// definition counted as the server sent it, whatever the schema's size;
/// [`INLINED_BYTES_PER_BYTE_SENT`] allows a large schema more. A definition is written once for
/// every reference to it, so definitions that each name the next twice double the output at every
/// level, and a long description named from every property is written once for each. A small schema
/// that names its definitions often is within it and converts whole: thirty properties that each
/// name a model of a kibibyte, which names two enumerations in turn.
const MIN_INLINED_BYTES: usize = 64 * 1024;

/// The bytes of definitions a conversion may write for each byte of the schema as the server sent
/// it, where that comes to more than [`MIN_INLINED_BYTES`]. A large schema may write each of its
/// definitions four times over, which one that names every definition from four properties does,
/// and what a server makes Meka send stays in proportion to what it sent.
const INLINED_BYTES_PER_BYTE_SENT: usize = 4;

/// The bytes of definitions the conversion of a schema of `sent` bytes may write.
fn inlined_bound(sent: usize) -> usize {
    sent.saturating_mul(INLINED_BYTES_PER_BYTE_SENT)
        .max(MIN_INLINED_BYTES)
}

/// What one pass over a schema may still write.
struct Budget {
    /// How much deeper it may nest.
    depth: usize,
    /// How many references deep it follows.
    levels: usize,
    /// The bytes of definitions it may still write above the deepest of those levels.
    inlined: usize,
    /// The bytes of definitions it may still write at the deepest of those levels.
    deepest: usize,
    /// Whether a definition above the deepest level found no room. Such a pass follows too deep to
    /// be kept, and writes nothing more.
    short: bool,
}

/// The document a schema's references point into, with the size of each definition named so far as
/// the server sent it, measured once however often it is named.
struct Definitions<'a> {
    root: &'a serde_json::Value,
    sizes: std::collections::HashMap<String, usize>,
}

impl<'a> Definitions<'a> {
    /// The definition a local reference names, `#/$defs/<name>` or `#/definitions/<name>`, and its
    /// size in bytes. A reference to anywhere else names nothing Meka holds.
    fn named(&mut self, reference: &str) -> Option<(&'a serde_json::Value, usize)> {
        let (table, name) = reference.strip_prefix("#/")?.split_once('/')?;
        if !["$defs", "definitions"].contains(&table) {
            return None;
        }
        let definition = self.root.get(table)?.get(name)?;
        let size = match self.sizes.get(reference) {
            Some(size) => *size,
            None => {
                let size = json_bytes(definition);
                self.sizes.insert(reference.to_string(), size);
                size
            }
        };
        Some((definition, size))
    }
}

/// The bytes `value` takes as JSON, counted and not kept.
fn json_bytes(value: &serde_json::Value) -> usize {
    struct Counted(usize);
    impl std::io::Write for Counted {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counted = Counted(0);
    // A value that does not serialize is counted as larger than any bound.
    match serde_json::to_writer(&mut counted, value) {
        Ok(()) => counted.0,
        Err(_) => usize::MAX,
    }
}

/// What a schema is written as where the conversion stops following it: an object that says nothing
/// of its properties.
fn unfollowed() -> serde_json::Value {
    serde_json::json!({"type": "OBJECT"})
}

/// `schema`, a tool's JSON Schema, as Gemini's `Schema`.
///
/// Every reference is followed where [`inlined_bound`] has room for that, in one pass. Where it has
/// not, the references are followed nearest first: every one down to the deepest level the bound
/// has room for whole, and of the level below it as many as the rest has room for, in the order
/// they stand. What a reference names is so written ahead of anything a reference deeper than it
/// names, whatever stands before it, and every alternative of a shape that holds itself is written
/// down to that level at least. That level is found in at most six passes, each of which stops
/// where it comes up short, and one more writes the schema.
pub(super) fn gemini_schema(schema: &serde_json::Value) -> serde_json::Value {
    let mut definitions = Definitions {
        root: schema,
        sizes: std::collections::HashMap::new(),
    };
    let bound = inlined_bound(json_bytes(schema));
    let mut following = |levels: usize, inlined: usize, deepest: usize| {
        let mut budget = Budget {
            depth: MAX_DEPTH,
            levels,
            inlined,
            deepest,
            short: false,
        };
        let converted = convert(schema, &mut definitions, &mut Vec::new(), &mut budget);
        (converted, budget)
    };
    // Every reference followed: the deepest level of this pass is one past the depth, which nothing
    // reaches, so all of them draw on the whole bound.
    let (converted, budget) = following(MAX_DEPTH + 1, bound, 0);
    if !budget.short {
        return converted;
    }
    // The deepest level the bound has room for whole, between one that fits and one that does not,
    // and what the bound has left past it. A pass given nothing for its deepest level follows the
    // levels above it alone.
    let (mut whole, mut over, mut left) = (0, MAX_DEPTH, bound);
    while over - whole > 1 {
        let levels = whole + (over - whole) / 2;
        let (_, budget) = following(levels + 1, bound, 0);
        if budget.short {
            over = levels;
        } else {
            whole = levels;
            left = budget.inlined;
        }
    }
    following(whole + 1, bound - left, left).0
}

/// `schema` converted within `budget`, with `definitions` what its references name and `resolving`
/// the references being followed now, by which one that leads back to itself is found. Past the
/// depth the schema is left unfollowed, as a cycle is, and so is everything a pass meets once it
/// has come up short.
fn convert(
    schema: &serde_json::Value,
    definitions: &mut Definitions<'_>,
    resolving: &mut Vec<String>,
    budget: &mut Budget,
) -> serde_json::Value {
    if budget.depth == 0 || budget.short {
        return unfollowed();
    }
    budget.depth -= 1;
    let converted = convert_one(schema, definitions, resolving, budget);
    budget.depth += 1;
    converted
}

/// The message's name for the type JSON Schema calls `name`, in whatever case; `None` for a name
/// the message has no type for.
fn message_type(name: &str) -> Option<&'static str> {
    TYPES
        .iter()
        .find(|(json, _)| json.eq_ignore_ascii_case(name))
        .map(|(_, message)| *message)
}

/// The types a schema states, as the message names them, and whether it lists `null` beside them: a
/// list that names `null` is its other types made nullable, where `null` stated alone is a type.
fn stated_types(object: &serde_json::Map<String, serde_json::Value>) -> (Vec<&'static str>, bool) {
    match object.get("type") {
        Some(serde_json::Value::String(name)) => (message_type(name).into_iter().collect(), false),
        Some(serde_json::Value::Array(names)) => {
            let mut types = Vec::new();
            let mut nullable = false;
            for kind in names
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter_map(message_type)
            {
                if kind == "NULL" {
                    nullable = true;
                } else if !types.contains(&kind) {
                    types.push(kind);
                }
            }
            (types, nullable)
        }
        _ => (Vec::new(), false),
    }
}

/// The values of an `enum` as the message lists them, which is as strings: a string as it is, and a
/// number or a boolean as its JSON text, the way the message's own documentation lists the values
/// of an integer. Anything else is no value the message can list, and neither is the empty string,
/// which the endpoint rejects as one. A list left with none is not written.
fn enum_values(members: &[serde_json::Value]) -> Option<serde_json::Value> {
    use serde_json::Value;
    let values: Vec<Value> = members
        .iter()
        .filter_map(|member| match member {
            Value::String(text) => Some(text.clone()),
            Value::Number(_) | Value::Bool(_) => Some(member.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .map(Value::String)
        .collect();
    (!values.is_empty()).then_some(Value::Array(values))
}

/// Hold `schema`, a schema as it is written, to what the endpoint requires of the keys it ties to a
/// type: `items` on an array alone, and on every array, where one that says nothing of its items
/// takes any; `properties` and `required` on an object alone, every required name one of a property
/// it declares.
fn settle(schema: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    let kind = schema.get("type").and_then(Value::as_str);
    let (array, object) = (kind == Some("ARRAY"), kind == Some("OBJECT"));
    if array {
        schema
            .entry("items")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
    } else {
        schema.remove("items");
    }
    if !object {
        schema.remove("properties");
    }
    let declared: Vec<Value> = match (schema.get("required"), schema.get("properties")) {
        (Some(Value::Array(required)), Some(Value::Object(properties))) if object => required
            .iter()
            .filter(|name| {
                name.as_str()
                    .is_some_and(|name| properties.contains_key(name))
            })
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    if declared.is_empty() {
        schema.remove("required");
    } else {
        schema.insert("required".into(), Value::Array(declared));
    }
}

/// One schema converted, its nested ones through [`convert`]. The budget of bytes is spent here
/// alone, on a reference followed, so a pass that does not come up short writes a schema that holds
/// no reference whole, whatever stands before it, down to the depth: a schema at the deepest level
/// is written without its properties, the names it requires and its alternatives.
fn convert_one(
    schema: &serde_json::Value,
    definitions: &mut Definitions<'_>,
    resolving: &mut Vec<String>,
    budget: &mut Budget,
) -> serde_json::Value {
    use serde_json::Value;
    let Some(object) = schema.as_object() else {
        return Value::Object(serde_json::Map::new());
    };
    let mut converted = serde_json::Map::new();

    // What a reference names comes first, so the keys written beside it stand over the definition's
    // own, as a description beside a `$ref` is meant to.
    if let Some(reference) = object.get("$ref").and_then(Value::as_str)
        && let Some((definition, size)) = definitions.named(reference)
    {
        // A definition that contains itself has no finite form here, and one past the levels this
        // pass follows is not its to write.
        let level = resolving.len() + 1;
        if resolving.iter().any(|followed| followed == reference) || level > budget.levels {
            return unfollowed();
        }
        // A definition is written whole or not at all, out of what its level has left.
        let deepest = level == budget.levels;
        let left = if deepest {
            &mut budget.deepest
        } else {
            &mut budget.inlined
        };
        if size > *left {
            budget.short = !deepest;
            return unfollowed();
        }
        *left -= size;
        resolving.push(reference.to_string());
        if let Value::Object(resolved) = convert(definition, definitions, resolving, budget) {
            converted = resolved;
        }
        resolving.pop();
    }

    // A schema that states no type is what its keys make it: an object where it lists properties,
    // an array where it describes items.
    let (mut types, nullable) = stated_types(object);
    if types.is_empty() {
        if object.contains_key("properties") {
            types.push("OBJECT");
        } else if object.contains_key("items") {
            types.push("ARRAY");
        }
    }
    if let [kind] = types.as_slice() {
        converted.insert("type".into(), Value::String((*kind).to_string()));
    }
    if nullable {
        converted.insert("nullable".into(), Value::Bool(true));
    }

    for (key, value) in object {
        match key.as_str() {
            // Where the schemas under this one would each be left unfollowed, a list of them is not
            // written: a plain object is larger than a small property or alternative as it was
            // sent, so the list would be larger than what the server sent. The names it requires go
            // with the properties they name. A pass that has come up short is not kept and writes
            // none either.
            "properties" | "required" | "anyOf" | "oneOf" if budget.depth == 0 || budget.short => {}
            key if STRINGS.contains(&key) => {
                if value.is_string() {
                    converted.insert(key.to_string(), value.clone());
                }
            }
            key if NUMBERS.contains(&key) => {
                if value.is_number() {
                    converted.insert(key.to_string(), value.clone());
                }
            }
            key if VALUES.contains(&key) => {
                converted.insert(key.to_string(), value.clone());
            }
            "nullable" => {
                if value.is_boolean() {
                    converted.insert(key.clone(), value.clone());
                }
            }
            key if LIMITS.contains(&key) => {
                // A count, so none below zero, and none past what an int64 holds.
                let limit = match value {
                    Value::Number(limit) => limit.as_u64(),
                    Value::String(limit) => limit.parse::<u64>().ok(),
                    _ => None,
                };
                if let Some(limit) = limit.filter(|limit| i64::try_from(*limit).is_ok()) {
                    converted.insert(key.to_string(), Value::String(limit.to_string()));
                }
            }
            // The message lists no `null` among an `enum`'s values, and says a value may be null in
            // a field of its own. A `null` among them allows one only where the schema has no type,
            // its own or its definition's, and never against the schema's own word.
            "enum" | "const" => {
                let members = match value {
                    Value::Array(members) if key == "enum" => members.as_slice(),
                    _ if key == "const" => std::slice::from_ref(value),
                    _ => &[],
                };
                if let Some(values) = enum_values(members) {
                    converted.insert("enum".into(), values);
                }
                let untyped = types.is_empty() && !converted.contains_key("type");
                if untyped && members.iter().any(Value::is_null) {
                    converted.entry("nullable").or_insert(Value::Bool(true));
                }
            }
            "required" => {
                if value.is_array() {
                    converted.insert(key.clone(), value.clone());
                }
            }
            "properties" => {
                if let Some(properties) = value.as_object() {
                    let properties = properties
                        .iter()
                        .filter(|(name, _)| !name.is_empty())
                        .map(|(name, property)| {
                            (
                                name.clone(),
                                convert(property, definitions, resolving, budget),
                            )
                        })
                        .collect();
                    converted.insert("properties".into(), Value::Object(properties));
                }
            }
            "items" => {
                if value.is_object() {
                    converted.insert(
                        "items".into(),
                        convert(value, definitions, resolving, budget),
                    );
                }
            }
            "anyOf" | "oneOf" => {
                if let Some(alternatives) = value.as_array() {
                    let alternatives = alternatives
                        .iter()
                        .map(|alternative| convert(alternative, definitions, resolving, budget))
                        .collect();
                    converted.insert("anyOf".into(), Value::Array(alternatives));
                }
            }
            _ => {}
        }
    }

    // Several types are alternatives, one of each type, which is how the message holds a value of
    // more than one. A key tied to a type goes with the alternative of that type, and the rest,
    // which say the same of every alternative, stay beside the list. They stand over the type and
    // the alternatives of a definition the schema refers to, as every key beside a reference does.
    // Alternatives the schema states itself stand in their place, and a schema at the deepest level
    // is written without any.
    if types.len() > 1 {
        converted.remove("type");
        let states_alternatives = ["anyOf", "oneOf"]
            .iter()
            .any(|key| object.get(*key).is_some_and(Value::is_array));
        if !states_alternatives && budget.depth > 0 && !budget.short {
            let alternatives = types
                .iter()
                .map(|kind| {
                    let mut alternative = serde_json::Map::new();
                    alternative.insert("type".into(), Value::String((*kind).to_string()));
                    for key in TIED {
                        if let Some(value) = converted.get(key) {
                            alternative.insert(key.to_string(), value.clone());
                        }
                    }
                    settle(&mut alternative);
                    Value::Object(alternative)
                })
                .collect();
            converted.insert("anyOf".into(), Value::Array(alternatives));
        }
    }
    settle(&mut converted);
    Value::Object(converted)
}

#[cfg(test)]
mod tests;
