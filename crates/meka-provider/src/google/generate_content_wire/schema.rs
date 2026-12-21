//! A tool's parameters as `generateContent` declares them: Gemini's `Schema` message in its JSON
//! form, which is not JSON Schema.
//!
//! A tool's definition holds JSON Schema. The message names its types in upper case, holds its size
//! limits as int64 fields, which JSON writes as decimal strings, has one field where JSON Schema
//! has `anyOf` and `oneOf`, and has no field for a reference, a constant or a list of types. The
//! conversion is total: whatever the message has no field for is left out, never refused, since a
//! tool an MCP server defines is not Meka's to refuse and the endpoint judges what it is sent.

/// The keys the message has a field of the same name and form for, which go as they are.
const KEPT: [&str; 11] = [
    "description",
    "title",
    "format",
    "enum",
    "required",
    "nullable",
    "minimum",
    "maximum",
    "pattern",
    "default",
    "example",
];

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

    // A list of types is one type that may also be null; a schema that names none and lists
    // properties is an object.
    let listed = object.get("type").and_then(Value::as_array);
    let named = match object.get("type") {
        Some(Value::String(name)) => Some(name.as_str()),
        _ => listed
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|name| *name != "null"),
    }
    .or_else(|| object.contains_key("properties").then_some("object"));
    if let Some(named) = named {
        converted.insert("type".into(), Value::String(named.to_ascii_uppercase()));
    }
    if listed.is_some_and(|names| names.iter().any(|name| name == "null")) {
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
            key if KEPT.contains(&key) => {
                converted.insert(key.to_string(), value.clone());
            }
            key if LIMITS.contains(&key) => {
                let limit = match value {
                    Value::Number(limit) => limit.as_u64().map(|limit| limit.to_string()),
                    Value::String(limit) => Some(limit.clone()),
                    _ => None,
                };
                if let Some(limit) = limit {
                    converted.insert(key.to_string(), Value::String(limit));
                }
            }
            "const" => {
                converted.insert("enum".into(), Value::Array(vec![value.clone()]));
            }
            "properties" => {
                if let Some(properties) = value.as_object() {
                    let properties = properties
                        .iter()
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
    Value::Object(converted)
}

#[cfg(test)]
mod tests;
