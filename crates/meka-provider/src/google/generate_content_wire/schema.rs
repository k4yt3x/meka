//! A tool's parameters as `generateContent` declares them: Gemini's `Schema` message in its JSON
//! form, which is not JSON Schema.
//!
//! A tool's definition holds JSON Schema. The message names its types in upper case, holds its size
//! limits as int64 fields, which JSON writes as decimal strings, lists the values of an `enum` as
//! strings whatever their type, has one field where JSON Schema has `anyOf` and `oneOf`, and has no
//! field for a reference, a constant, a list of types or an `allOf`. The conversion is total:
//! whatever the message has no field for is left out, never refused, since a tool an MCP server
//! defines is not Meka's to refuse.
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

/// The document a schema's references point into, with what each schema named so far comes to,
/// worked out once however often it is named: a server may name one schema from as many
/// references as it likes, and the conversion runs on every request.
struct Definitions<'a> {
    root: &'a serde_json::Value,
    /// Each named schema's size in bytes as the server sent it, by its [`address`].
    sizes: std::collections::HashMap<usize, usize>,
    /// [`unfollowed`] of each named schema a pass left unfollowed, by its [`address`].
    unfollowed: std::collections::HashMap<usize, serde_json::Map<String, serde_json::Value>>,
}

impl<'a> Definitions<'a> {
    /// The schema a local reference names. The reference's fragment, its percent-encoding undone,
    /// is a JSON Pointer (RFC 6901), which reaches any schema the document holds, a property's as
    /// much as a definition's; the empty one is the document. A reference to another document
    /// names nothing Meka holds, and neither does a fragment that is no pointer.
    fn named(&self, reference: &str) -> Option<&'a serde_json::Value> {
        let pointer = percent_decoded(reference.strip_prefix('#')?)?;
        self.root.pointer(&pointer)
    }

    /// The size in bytes of `definition`, a schema of the document, as the server sent it.
    fn size(&mut self, definition: &serde_json::Value) -> usize {
        *self
            .sizes
            .entry(address(definition))
            .or_insert_with(|| json_bytes(definition))
    }

    /// [`unfollowed`] of `definition`, a schema of the document.
    fn unfollowed(
        &mut self,
        definition: &serde_json::Value,
    ) -> serde_json::Map<String, serde_json::Value> {
        self.unfollowed
            .entry(address(definition))
            .or_insert_with(|| unfollowed(definition))
            .clone()
    }
}

/// Where a schema of the document is, which tells it from every other: one schema is one however
/// a reference spells the way to it, and a pointer's text spells some ways twice (a `~` no digit
/// follows stands for itself, as `~0` does).
fn address(schema: &serde_json::Value) -> usize {
    std::ptr::from_ref(schema).addr()
}

/// `fragment` with each `%XX` read as the byte it spells, as a URI fragment writes a character it
/// cannot hold; `None` where the bytes are no UTF-8. A `%` that no two hex digits follow stands
/// for itself.
fn percent_decoded(fragment: &str) -> Option<String> {
    let bytes = fragment.as_bytes();
    let hex = |at: usize| {
        bytes
            .get(at)
            .and_then(|digit| char::from(*digit).to_digit(16))
            .and_then(|digit| u8::try_from(digit).ok())
    };
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        match (byte, hex(at + 1), hex(at + 2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push(high * 16 + low);
                at += 3;
            }
            _ => {
                decoded.push(*byte);
                at += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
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

/// What `schema` is written as where the conversion stops following it: the type it is of and
/// nothing under it, or nothing at all where it is of no one type. Never an object whatever it is:
/// declared as one, a string or a list the schema allows would contradict its declaration.
fn unfollowed(schema: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    let mut written = serde_json::Map::new();
    if let Some(object) = schema.as_object() {
        let (types, nullable) = own_types(object);
        if let [kind] = types.as_slice() {
            written.insert("type".into(), Value::String((*kind).to_string()));
            if nullable {
                written.insert("nullable".into(), Value::Bool(true));
            }
        }
    }
    written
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
        unfollowed: std::collections::HashMap::new(),
    };
    let bound = inlined_bound(json_bytes(schema));
    let mut following = |levels: usize, inlined: usize, deepest: usize| {
        let mut pass = Pass {
            definitions: &mut definitions,
            resolving: Vec::new(),
            budget: Budget {
                depth: MAX_DEPTH,
                levels,
                inlined,
                deepest,
                short: false,
            },
        };
        let converted = pass.convert(schema);
        (converted, pass.budget)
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

/// One pass over a schema: the document its references point into, the [`address`] of each schema
/// a reference is being followed into now, by which one that leads back to itself is found, and
/// what the pass may still write.
struct Pass<'document, 'pass> {
    definitions: &'pass mut Definitions<'document>,
    resolving: Vec<usize>,
    budget: Budget,
}

impl Pass<'_, '_> {
    /// `schema` converted within the pass's budget. Past the depth the schema is left unfollowed,
    /// as a cycle is, and so is everything a pass meets once it has come up short.
    fn convert(&mut self, schema: &serde_json::Value) -> serde_json::Value {
        let mut converted = self.convert_unsettled(schema);
        settle(&mut converted);
        serde_json::Value::Object(converted)
    }

    /// [`Self::convert`] ahead of [`settle`], which is what a schema joins others as, and what its
    /// properties and its items are until it is settled: a key tied to a type may be held to the
    /// type of the schema it joins, and a name may be required of a property that schema declares.
    fn convert_unsettled(
        &mut self,
        schema: &serde_json::Value,
    ) -> serde_json::Map<String, serde_json::Value> {
        if self.budget.depth == 0 || self.budget.short {
            return unfollowed(schema);
        }
        self.budget.depth -= 1;
        let converted = self.convert_one(schema);
        self.budget.depth += 1;
        converted
    }

    /// What `reference` is written as within the budget: the definition it names converted, ahead
    /// of [`settle`] as anything that joins others is, or, where the definition is not followed,
    /// [`unfollowed`]. `None` for a reference that names nothing Meka holds.
    fn referenced(
        &mut self,
        reference: &str,
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        let definition = self.definitions.named(reference)?;
        // A definition that contains itself has no finite form here, and one past the levels this
        // pass follows is not its to write.
        let level = self.resolving.len() + 1;
        if self.resolving.contains(&address(definition)) || level > self.budget.levels {
            return Some(self.definitions.unfollowed(definition));
        }
        // A definition is written whole or not at all, out of what its level has left.
        let size = self.definitions.size(definition);
        let deepest = level == self.budget.levels;
        let left = if deepest {
            &mut self.budget.deepest
        } else {
            &mut self.budget.inlined
        };
        if size > *left {
            self.budget.short = !deepest;
            return Some(self.definitions.unfollowed(definition));
        }
        *left -= size;
        self.resolving.push(address(definition));
        let converted = self.convert_unsettled(definition);
        self.resolving.pop();
        Some(converted)
    }
}

/// What a schema converted ahead of [`settle`] says of null: whether a value may be it, where the
/// schema says. A type and a list of values each say so, by what they leave out: one that states
/// either and no `nullable` says no, and one that states neither says nothing.
fn says_null(schema: &serde_json::Map<String, serde_json::Value>) -> Option<bool> {
    schema
        .get("nullable")
        .and_then(serde_json::Value::as_bool)
        .or_else(|| (schema.contains_key("type") || schema.contains_key("enum")).then_some(false))
}

/// A bound as the message holds one: a number, or the decimal string of a size limit.
fn bound(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(digits) => digits.parse().ok(),
        _ => None,
    }
}

/// `schemas`, converted ahead of [`settle`], as the one schema a value of all of them is of. JSON
/// Schema applies the keys beside a `$ref` with the definition's, every member of an `allOf`, and a
/// schema's own keys with both, all at once, so what they say of one thing is held together where
/// the message can say it:
///
/// - a property several name is what they say of it joined by this rule, and so are the items;
/// - the names any requires are required, each listed once when the schema is settled;
/// - of several lists of values, the values all of them list; of several bounds, the tightest;
/// - null is allowed only where none says no, which a list of several types without it does not say
///   here, since it is a list of alternatives by now.
///
/// The message has one field for each other key, where the last to state it stands.
///
/// What is said of one property is gathered and joined once: joined as each schema came, a property
/// that many of them refine would be read again for every one, on every request that declares the
/// tool.
fn joined(
    schemas: Vec<serde_json::Map<String, serde_json::Value>>,
) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::{Map, Value};
    let mut whole = Map::new();
    let mut nullable = None;
    let mut says_no = false;
    // What the schemas after the first say of the property it declares, and of its items.
    let mut refined: std::collections::HashMap<String, Vec<Map<String, Value>>> =
        std::collections::HashMap::new();
    let mut refined_items = Vec::new();
    for schema in schemas {
        nullable = match (nullable, says_null(&schema)) {
            (Some(held), Some(later)) => Some(held && later),
            (held, later) => held.or(later),
        };
        says_no |= schema.get("nullable") == Some(&Value::Bool(false));
        for (key, value) in schema {
            match (whole.get_mut(&key), value) {
                (Some(Value::Object(held)), Value::Object(later)) if key == "properties" => {
                    for (name, property) in later {
                        match property {
                            Value::Object(property) if held.contains_key(&name) => {
                                refined.entry(name).or_default().push(property);
                            }
                            property => {
                                held.insert(name, property);
                            }
                        }
                    }
                }
                (Some(Value::Object(_)), Value::Object(later)) if key == "items" => {
                    refined_items.push(later);
                }
                (Some(Value::Array(held)), Value::Array(later)) if key == "required" => {
                    held.extend(later);
                }
                (Some(Value::Array(held)), Value::Array(later)) if key == "enum" => {
                    let listed: std::collections::HashSet<&str> =
                        later.iter().filter_map(Value::as_str).collect();
                    held.retain(|value| value.as_str().is_some_and(|value| listed.contains(value)));
                }
                (Some(held), later)
                    if (NUMBERS.contains(&key.as_str()) || LIMITS.contains(&key.as_str()))
                        && bound(held).is_some() =>
                {
                    // A lower bound is tighter the higher it is, an upper one the lower.
                    let tighter = match (bound(held), bound(&later)) {
                        (Some(held), Some(later)) if key.starts_with("min") => later > held,
                        (Some(held), Some(later)) => later < held,
                        _ => false,
                    };
                    if tighter {
                        *held = later;
                    }
                }
                (_, value) => {
                    whole.insert(key, value);
                }
            }
        }
    }
    let join_to = |held: &mut Value, later: Vec<Map<String, Value>>| {
        if let Value::Object(first) = held.take() {
            *held = Value::Object(joined(std::iter::once(first).chain(later).collect()));
        }
    };
    if let Some(Value::Object(properties)) = whole.get_mut("properties") {
        for (name, later) in refined {
            if let Some(property) = properties.get_mut(&name) {
                join_to(property, later);
            }
        }
    }
    if !refined_items.is_empty()
        && let Some(items) = whole.get_mut("items")
    {
        join_to(items, refined_items);
    }
    // Values no two lists share are no list the message can state.
    if whole
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        whole.remove("enum");
    }
    match nullable {
        Some(nullable) if nullable || says_no => {
            whole.insert("nullable".into(), Value::Bool(nullable));
        }
        _ => {
            whole.remove("nullable");
        }
    }
    whole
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

/// The type the keys of a schema that states none make it: an object where it lists properties and
/// an array where it describes items.
fn implied_type(object: &serde_json::Map<String, serde_json::Value>) -> Option<&'static str> {
    if object.contains_key("properties") {
        Some("OBJECT")
    } else if object.contains_key("items") {
        Some("ARRAY")
    } else {
        None
    }
}

/// The types a schema is of: the ones it states, or, stating none, the one its keys make it. And
/// whether it may be null beside them.
fn own_types(object: &serde_json::Map<String, serde_json::Value>) -> (Vec<&'static str>, bool) {
    let (mut types, nullable) = stated_types(object);
    if types.is_empty() {
        types.extend(implied_type(object));
    }
    (types, nullable)
}

/// The values of an `enum` as the message lists them, which is as strings: a string as it is, and a
/// number or a boolean as its JSON text, the way the message's own documentation lists the values
/// of an integer. Anything else is no value the message can list, and neither is the empty string,
/// which the endpoint rejects as one. A list left with none is not written. Each value is listed
/// once: a repeat allows nothing more, and a list held with its repeats is read whole again by
/// every schema [`joined`] narrows it with.
fn enum_values(members: &[serde_json::Value]) -> Option<serde_json::Value> {
    use serde_json::Value;
    let mut listed = std::collections::HashSet::new();
    let values: Vec<Value> = members
        .iter()
        .filter_map(|member| match member {
            Value::String(text) => Some(text.clone()),
            Value::Number(_) | Value::Bool(_) => Some(member.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty() && listed.insert(value.clone()))
        .map(Value::String)
        .collect();
    (!values.is_empty()).then_some(Value::Array(values))
}

/// Finish `schema`, once all that applies with it has joined it, as the schema that is written: of
/// the type its keys make it where nothing stated one, and held to what the endpoint requires of
/// the keys it ties to a type. `items` stand on an array alone, and on every array, where one that
/// says nothing of its items takes any; `properties` and `required` on an object alone, every
/// required name one of a property it declares and listed once. Its properties and its items are
/// finished with it, since what is said of them joins as it does; its alternatives join nothing,
/// and were finished as they were converted.
fn settle(schema: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    if !schema.contains_key("type")
        && let Some(kind) = implied_type(schema)
    {
        schema.insert("type".into(), Value::String(kind.to_string()));
    }
    let kind = schema.get("type").and_then(Value::as_str);
    let (array, object) = (kind == Some("ARRAY"), kind == Some("OBJECT"));
    if array {
        let items = schema
            .entry("items")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Value::Object(items) = items {
            settle(items);
        }
    } else {
        schema.remove("items");
    }
    if !object {
        schema.remove("properties");
    }
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        for property in properties.values_mut() {
            if let Value::Object(property) = property {
                settle(property);
            }
        }
    }
    let declared: Vec<Value> = match (schema.get("required"), schema.get("properties")) {
        (Some(Value::Array(required)), Some(Value::Object(properties))) if object => {
            // Each name once, by a set of the ones listed: what joins a schema adds its names to
            // the list as they come, and looking each up in the list would cost its length again.
            let mut listed = std::collections::HashSet::new();
            required
                .iter()
                .filter(|name| {
                    name.as_str()
                        .is_some_and(|name| properties.contains_key(name) && listed.insert(name))
                })
                .cloned()
                .collect()
        }
        _ => Vec::new(),
    };
    if declared.is_empty() {
        schema.remove("required");
    } else {
        schema.insert("required".into(), Value::Array(declared));
    }
}

impl Pass<'_, '_> {
    /// One schema converted, with its nested ones, ahead of [`settle`]. The budget of bytes is
    /// spent on a reference followed alone ([`Self::referenced`]), so a pass that does not come up
    /// short writes a schema that holds no reference whole, whatever stands before it, down to the
    /// depth: a schema at the deepest level is written without its properties, the names it
    /// requires, its alternatives and the members of its `allOf`.
    fn convert_one(
        &mut self,
        schema: &serde_json::Value,
    ) -> serde_json::Map<String, serde_json::Value> {
        use serde_json::Value;
        let Some(object) = schema.as_object() else {
            return serde_json::Map::new();
        };

        // Everything that applies together: what a reference names, the members of an `allOf` in
        // the order listed, and the schema's own keys last, which stand where one field cannot hold
        // both. A reference that is not followed still states its type, and what stands beside it
        // is written all the same.
        let mut together: Vec<serde_json::Map<String, Value>> = object
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| self.referenced(reference))
            .into_iter()
            .collect();
        if let Some(members) = object.get("allOf").and_then(Value::as_array)
            && self.budget.depth > 0
            && !self.budget.short
        {
            for member in members {
                together.push(self.convert_unsettled(member));
            }
        }

        // A type the schema does not state but its keys make it is left to [`settle`], since
        // written here it would stand over a type stated beside it, and rule null out. At the
        // deepest level it is written here, where the properties that make it are not.
        let (types, nullable) = if self.budget.depth == 0 {
            own_types(object)
        } else {
            stated_types(object)
        };
        let mut own = serde_json::Map::new();
        if let [kind] = types.as_slice() {
            own.insert("type".into(), Value::String((*kind).to_string()));
        }
        if nullable {
            own.insert("nullable".into(), Value::Bool(true));
        }

        for (key, value) in object {
            match key.as_str() {
                // Where the schemas under this one would each be left unfollowed, a list of them is
                // not written: each would state its type alone, which can be more than a small
                // property or alternative was as it was sent, so the list could be larger than what
                // the server sent. The names it requires go with the properties they name. A pass
                // that has come up short is not kept and writes none either.
                "properties" | "required" | "anyOf" | "oneOf"
                    if self.budget.depth == 0 || self.budget.short => {}
                key if STRINGS.contains(&key) => {
                    if value.is_string() {
                        own.insert(key.to_string(), value.clone());
                    }
                }
                key if NUMBERS.contains(&key) => {
                    if value.is_number() {
                        own.insert(key.to_string(), value.clone());
                    }
                }
                key if VALUES.contains(&key) => {
                    own.insert(key.to_string(), value.clone());
                }
                "nullable" => {
                    if value.is_boolean() {
                        own.insert(key.clone(), value.clone());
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
                        own.insert(key.to_string(), Value::String(limit.to_string()));
                    }
                }
                // The message lists no `null` among an `enum`'s values, and says a value may be
                // null in a field of its own. A `null` among them allows one only where the schema
                // states no type, and never against its own word; a definition's type says so for
                // itself.
                "enum" | "const" => {
                    let members = match value {
                        Value::Array(members) if key == "enum" => members.as_slice(),
                        _ if key == "const" => std::slice::from_ref(value),
                        _ => &[],
                    };
                    if let Some(values) = enum_values(members) {
                        own.insert("enum".into(), values);
                    }
                    if types.is_empty() && members.iter().any(Value::is_null) {
                        own.entry("nullable").or_insert(Value::Bool(true));
                    }
                }
                "required" => {
                    if value.is_array() {
                        own.insert(key.clone(), value.clone());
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
                                    Value::Object(self.convert_unsettled(property)),
                                )
                            })
                            .collect();
                        own.insert("properties".into(), Value::Object(properties));
                    }
                }
                // Items described in a form the message has none for are any, of an array still.
                "items" => {
                    let items = self.convert_unsettled(value);
                    own.insert("items".into(), Value::Object(items));
                }
                "anyOf" | "oneOf" => {
                    if let Some(alternatives) = value.as_array() {
                        let alternatives = alternatives
                            .iter()
                            .map(|alternative| self.convert(alternative))
                            .collect();
                        own.insert("anyOf".into(), Value::Array(alternatives));
                    }
                }
                _ => {}
            }
        }
        together.push(own);
        let mut converted = joined(together);

        // Several types are alternatives, one of each type, which is how the message holds a value
        // of more than one. A key tied to a type goes with the alternative of that type, and the
        // rest, which say the same of every alternative, stay beside the list. They stand over the
        // type and the alternatives of a definition the schema refers to. Alternatives the schema
        // states itself stand in their place, and a schema at the deepest level is written without
        // any.
        if types.len() > 1 {
            converted.remove("type");
            let states_alternatives = ["anyOf", "oneOf"]
                .iter()
                .any(|key| object.get(*key).is_some_and(Value::is_array));
            if !states_alternatives && self.budget.depth > 0 && !self.budget.short {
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
            for key in TIED {
                converted.remove(key);
            }
        }
        converted
    }
}

#[cfg(test)]
mod tests;
