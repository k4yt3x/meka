//! The converter is held to the Antigravity CLI 1.6.1's own tools: the JSON Schema each is defined
//! by, as the client's conversation database holds it, against the `parameters` the first generate
//! request of the session captured on 2026-12-20 (`007`) declared it with.

use serde_json::json;

use super::*;

/// `send_message`, `manage_task` and `ask_question` convert to what the client sent for them: a
/// length limit as a string, an enum kept, nested arrays of objects, and the keys the message has
/// no field for (`$schema`, `additionalProperties`) left out.
#[test]
fn the_client_s_own_tools_convert_to_what_it_sent() {
    let send_message = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "properties": {
            "Recipient": {
                "type": "string",
                "minLength": 1,
                "description": "Conversation ID of the agent to message.",
            },
            "Message": {
                "type": "string",
                "minLength": 1,
                "description": "Content of the message.",
            },
        },
        "additionalProperties": false,
        "type": "object",
        "required": ["Recipient", "Message"],
    });
    assert_eq!(
        gemini_schema(&send_message),
        json!({
            "type": "OBJECT",
            "properties": {
                "Message": {
                    "type": "STRING",
                    "description": "Content of the message.",
                    "minLength": "1",
                },
                "Recipient": {
                    "type": "STRING",
                    "description": "Conversation ID of the agent to message.",
                    "minLength": "1",
                },
            },
            "required": ["Recipient", "Message"],
        })
    );

    let manage_task = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "properties": {
            "Action": {
                "type": "string",
                "enum": ["list", "kill", "status", "send_input"],
                "description": "'list' reports the running tasks; the other actions operate on \
                                the task named in TaskId.",
            },
            "TaskId": {
                "type": "string",
                "description": "Task to manage, as reported by 'list'. Required for 'kill', \
                                'status' and 'send_input'.",
            },
            "Input": {
                "type": "string",
                "description": "Input to deliver to the task. Required for 'send_input'.",
            },
        },
        "additionalProperties": false,
        "type": "object",
        "required": ["Action"],
    });
    assert_eq!(
        gemini_schema(&manage_task),
        json!({
            "type": "OBJECT",
            "properties": {
                "Action": {
                    "type": "STRING",
                    "description": "'list' reports the running tasks; the other actions operate \
                                    on the task named in TaskId.",
                    "enum": ["list", "kill", "status", "send_input"],
                },
                "Input": {
                    "type": "STRING",
                    "description": "Input to deliver to the task. Required for 'send_input'.",
                },
                "TaskId": {
                    "type": "STRING",
                    "description": "Task to manage, as reported by 'list'. Required for 'kill', \
                                    'status' and 'send_input'.",
                },
            },
            "required": ["Action"],
        })
    );

    let ask_question = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "properties": {
            "questions": {
                "items": {
                    "properties": {
                        "question": {
                            "type": "string",
                            "minLength": 1,
                            "description": "The question, without 'select all that apply' or \
                                            similar; the UI adds that.",
                        },
                        "options": {
                            "items": {"type": "string"},
                            "type": "array",
                            "minItems": 2,
                            "description": "Answers to choose from, unnumbered and without an \
                                            'Other' option; the UI adds both. Put a recommended \
                                            answer first, prefixed with '(Recommended)'.",
                        },
                        "is_multi_select": {
                            "type": "boolean",
                            "description": "Whether the user can select several options.",
                        },
                    },
                    "additionalProperties": false,
                    "type": "object",
                    "required": ["question", "options"],
                },
                "type": "array",
                "minItems": 1,
            },
        },
        "additionalProperties": false,
        "type": "object",
        "required": ["questions"],
    });
    assert_eq!(
        gemini_schema(&ask_question),
        json!({
            "type": "OBJECT",
            "properties": {
                "questions": {
                    "type": "ARRAY",
                    "items": {
                        "type": "OBJECT",
                        "properties": {
                            "is_multi_select": {
                                "type": "BOOLEAN",
                                "description": "Whether the user can select several options.",
                            },
                            "options": {
                                "type": "ARRAY",
                                "description": "Answers to choose from, unnumbered and without \
                                                an 'Other' option; the UI adds both. Put a \
                                                recommended answer first, prefixed with \
                                                '(Recommended)'.",
                                "items": {"type": "STRING"},
                                "minItems": "2",
                            },
                            "question": {
                                "type": "STRING",
                                "description": "The question, without 'select all that apply' \
                                                or similar; the UI adds that.",
                                "minLength": "1",
                            },
                        },
                        "required": ["question", "options"],
                    },
                    "minItems": "1",
                },
            },
            "required": ["questions"],
        })
    );
}

/// Every type is named in upper case, and the keys the message has a field for go as they are.
#[test]
fn a_type_is_named_in_upper_case_and_the_message_s_keys_are_kept() {
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "title": "Reading",
            "properties": {
                "count": {"type": "integer", "minimum": 1, "maximum": 9, "default": 3},
                "ratio": {"type": "number", "format": "double", "example": 0.5},
                "name": {"type": "string", "pattern": "^[a-z]+$", "nullable": true},
                "tags": {"type": "array", "items": {"type": "string"}},
                "strict": {"type": "boolean"},
            },
        })),
        json!({
            "type": "OBJECT",
            "title": "Reading",
            "properties": {
                "count": {"type": "INTEGER", "minimum": 1, "maximum": 9, "default": 3},
                "ratio": {"type": "NUMBER", "format": "double", "example": 0.5},
                "name": {"type": "STRING", "pattern": "^[a-z]+$", "nullable": true},
                "tags": {"type": "ARRAY", "items": {"type": "STRING"}},
                "strict": {"type": "BOOLEAN"},
            },
        })
    );
}

/// The six size limits are int64 fields, which the message's JSON form writes as decimal strings;
/// one already a string goes as it is, and one that is neither is left out.
#[test]
fn a_size_limit_goes_as_a_decimal_string() {
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "minProperties": 1,
            "maxProperties": 4,
            "properties": {
                "name": {"type": "string", "minLength": 2, "maxLength": "64"},
                "tags": {"type": "array", "minItems": 0, "maxItems": 8.5},
            },
        })),
        json!({
            "type": "OBJECT",
            "minProperties": "1",
            "maxProperties": "4",
            "properties": {
                "name": {"type": "STRING", "minLength": "2", "maxLength": "64"},
                "tags": {"type": "ARRAY", "minItems": "0"},
            },
        })
    );
}

/// A list of types is the one that is not `null`, nullable when `null` is listed; a constant is a
/// one-value enum; `oneOf` goes in the one field the message has for alternatives.
#[test]
fn what_the_message_spells_another_way_is_respelled() {
    assert_eq!(
        gemini_schema(&json!({"type": ["string", "null"], "description": "A name."})),
        json!({"type": "STRING", "nullable": true, "description": "A name."})
    );
    assert_eq!(
        gemini_schema(&json!({"type": ["integer"]})),
        json!({"type": "INTEGER"})
    );
    assert_eq!(
        gemini_schema(&json!({"type": "string", "const": "fixed"})),
        json!({"type": "STRING", "enum": ["fixed"]})
    );
    assert_eq!(
        gemini_schema(&json!({"oneOf": [{"type": "string"}, {"type": "integer"}]})),
        json!({"anyOf": [{"type": "STRING"}, {"type": "INTEGER"}]})
    );
    assert_eq!(
        gemini_schema(&json!({"anyOf": [{"type": "boolean"}, {"const": 1}]})),
        json!({"anyOf": [{"type": "BOOLEAN"}, {"enum": [1]}]})
    );
}

/// A schema that names no type and lists properties is an object.
#[test]
fn a_schema_with_properties_and_no_type_is_an_object() {
    assert_eq!(
        gemini_schema(&json!({"properties": {"name": {"type": "string"}}})),
        json!({"type": "OBJECT", "properties": {"name": {"type": "STRING"}}})
    );
    assert_eq!(
        gemini_schema(&json!({"description": "Anything."})),
        json!({"description": "Anything."})
    );
}

/// A local reference is replaced by what it names, from either table a schema keeps its definitions
/// in, and what is written beside the reference stands over the definition's own.
#[test]
fn a_local_reference_is_inlined() {
    let point = json!({
        "type": "object",
        "description": "A point.",
        "properties": {"x": {"type": "number"}},
    });
    for table in ["$defs", "definitions"] {
        let schema = json!({
            "type": "object",
            "properties": {
                "from": {"$ref": format!("#/{table}/Point")},
                "to": {"$ref": format!("#/{table}/Point"), "description": "Where it ends."},
            },
            table: {"Point": point},
        });
        let inlined = |description: &str| {
            json!({
                "type": "OBJECT",
                "description": description,
                "properties": {"x": {"type": "NUMBER"}},
            })
        };
        assert_eq!(
            gemini_schema(&schema),
            json!({
                "type": "OBJECT",
                "properties": {"from": inlined("A point."), "to": inlined("Where it ends.")},
            }),
            "{table}"
        );
    }
    // A reference to anywhere else names nothing Meka holds, and is left out like any key the
    // message has no field for.
    assert_eq!(
        gemini_schema(&json!({"$ref": "https://example.com/point.json", "title": "Point"})),
        json!({"title": "Point"})
    );
    assert_eq!(
        gemini_schema(&json!({"$ref": "#/$defs/Missing"})),
        json!({})
    );
}

/// A definition that contains itself has no finite form: the cycle ends at an object that says
/// nothing of its properties, and the conversion still ends.
#[test]
fn a_reference_cycle_ends_at_an_empty_object() {
    let schema = json!({
        "type": "object",
        "properties": {"root": {"$ref": "#/$defs/Node"}},
        "$defs": {
            "Node": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                },
            },
        },
    });
    assert_eq!(
        gemini_schema(&schema),
        json!({
            "type": "OBJECT",
            "properties": {"root": {
                "type": "OBJECT",
                "properties": {
                    "name": {"type": "STRING"},
                    "children": {"type": "ARRAY", "items": {"type": "OBJECT"}},
                },
            }},
        })
    );
}

/// The conversion is total: every key the message has no field for is left out at every depth, and
/// a schema that is no object is one that says nothing.
#[test]
fn what_the_message_has_no_field_for_is_left_out() {
    assert_eq!(
        gemini_schema(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "urn:tool",
            "type": "object",
            "additionalProperties": false,
            "patternProperties": {"^x-": {"type": "string"}},
            "not": {"type": "null"},
            "if": {"required": ["a"]},
            "then": {"required": ["b"]},
            "allOf": [{"required": ["a"]}],
            "properties": {
                "a": {"type": "string", "examples": ["x"], "readOnly": true},
                "b": true,
                "c": {"type": "array", "items": [{"type": "string"}], "uniqueItems": true},
            },
        })),
        json!({
            "type": "OBJECT",
            "properties": {
                "a": {"type": "STRING"},
                "b": {},
                "c": {"type": "ARRAY"},
            },
        })
    );
    assert_eq!(gemini_schema(&json!(true)), json!({}));
    assert_eq!(gemini_schema(&json!(null)), json!({}));
}

/// Definitions that each name the next twice are written once for every reference, so twelve of
/// them over one long description would copy it four thousand times. What the conversion writes in
/// place of references stays within its bound in bytes, and the rest is left unfollowed, as a cycle
/// is.
#[test]
fn a_fan_of_references_over_a_large_definition_stays_small() {
    let mut definitions = serde_json::Map::new();
    for level in 0..12 {
        let next = json!({"$ref": format!("#/$defs/a{}", level + 1)});
        definitions.insert(
            format!("a{level}"),
            json!({"type": "object", "properties": {"left": next, "right": next}}),
        );
    }
    definitions.insert(
        "a12".to_string(),
        json!({"type": "string", "description": "d".repeat(16 * 1024)}),
    );
    let schema = json!({
        "type": "object",
        "properties": {"root": {"$ref": "#/$defs/a0"}},
        "$defs": definitions,
    });
    let given = schema.to_string().len();
    assert!(given < 20 * 1024, "{given}");

    let started = std::time::Instant::now();
    let converted = gemini_schema(&schema);
    let took = started.elapsed();

    let written = converted.to_string().len();
    assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    assert!(
        written <= given + inlined_bound(given),
        "{given} bytes in, {written} bytes out, in {took:?}"
    );
    // The part within the bound is converted as ever.
    assert_eq!(
        converted["properties"]["root"]["properties"]["left"]["type"],
        "OBJECT"
    );
}

/// Many properties that name one definition with a long `enum` would copy it once each. The
/// definition is followed for as many of them as the bound has room for it whole, and the
/// properties past those are plain objects.
#[test]
fn many_properties_naming_one_large_definition_stay_small() {
    let choices: Vec<String> = (0..64).map(|choice| format!("{choice:0>255}")).collect();
    let choice = json!({"type": "string", "enum": choices});
    let mut properties = serde_json::Map::new();
    for index in 0..3000 {
        properties.insert(format!("p{index}"), json!({"$ref": "#/$defs/choice"}));
    }
    let schema = json!({
        "type": "object",
        "properties": properties,
        "$defs": {"choice": choice},
    });
    let given = schema.to_string().len();
    assert!(given < 128 * 1024, "{given}");

    let converted = gemini_schema(&schema);

    let written = converted.to_string().len();
    assert!(
        written <= given + inlined_bound(given),
        "{given} bytes in, {written} bytes out"
    );
    let followed = converted["properties"]
        .as_object()
        .expect("the properties are written")
        .values()
        .filter(|property| property["enum"].is_array())
        .count();
    assert_eq!(followed, inlined_bound(given) / json_bytes(&choice));
    assert_eq!(converted["properties"]["p2999"], json!({"type": "OBJECT"}));
}

/// A definition is written whole or not at all: sixteen references to one of 4096 bytes spend to
/// the byte what a small schema has and are all followed, the seventeenth is a plain object, and
/// the plain property after it keeps its type.
#[test]
fn a_definition_is_followed_while_the_bound_has_room_for_it_whole() {
    let description = "d".repeat(4062);
    let definition = json!({"type": "string", "description": description});
    assert_eq!(json_bytes(&definition), 4096);
    let mut properties = serde_json::Map::new();
    for index in 0..17 {
        properties.insert(format!("p{index:02}"), json!({"$ref": "#/$defs/long"}));
    }
    properties.insert("plain".to_string(), json!({"type": "integer"}));
    let schema = json!({
        "type": "object",
        "properties": properties,
        "$defs": {"long": definition},
    });
    assert_eq!(inlined_bound(json_bytes(&schema)), 16 * 4096);

    let converted = gemini_schema(&schema);

    for index in 0..16 {
        assert_eq!(
            converted["properties"][format!("p{index:02}")],
            json!({"type": "STRING", "description": description}),
            "{index}"
        );
    }
    assert_eq!(converted["properties"]["p16"], json!({"type": "OBJECT"}));
    assert_eq!(converted["properties"]["plain"], json!({"type": "INTEGER"}));
}

/// A small schema that names its definitions often converts whole: thirty properties that each name
/// a model of a kibibyte, which names two enumerations in turn.
#[test]
fn a_small_schema_that_names_one_model_from_thirty_properties_converts_whole() {
    let units = [
        "celsius",
        "fahrenheit",
        "kelvin",
        "rankine",
        "delisle",
        "newton",
        "reaumur",
        "romer",
    ];
    let modes = [
        "instant",
        "hourly",
        "daily",
        "weekly",
        "monthly",
        "quarterly",
        "yearly",
        "decadal",
    ];
    let field = |name: &str| {
        json!({
            "type": "number",
            "description": format!("The {name} of the reading, as the station reported it, before any correction is applied."),
            "minimum": 0,
        })
    };
    let fields = [
        "altitude",
        "pressure",
        "humidity",
        "visibility",
        "windSpeed",
        "dewPoint",
        "cloudBase",
        "rainfall",
    ];
    let model = |unit: serde_json::Value, mode: serde_json::Value, object: &str| {
        let mut properties = serde_json::Map::new();
        for name in fields {
            let mut field = field(name);
            if object == "OBJECT" {
                field["type"] = json!("NUMBER");
            }
            properties.insert(name.to_string(), field);
        }
        properties.insert("unit".to_string(), unit);
        properties.insert("mode".to_string(), mode);
        json!({
            "type": object,
            "description": "One reading of a weather station.",
            "properties": properties,
            "required": ["unit", "mode"],
        })
    };
    let reading = model(
        json!({"$ref": "#/$defs/unit"}),
        json!({"$ref": "#/$defs/mode"}),
        "object",
    );
    assert!(json_bytes(&reading) >= 1024, "{}", json_bytes(&reading));
    let mut properties = serde_json::Map::new();
    for index in 0..30 {
        properties.insert(
            format!("reading{index}"),
            json!({"$ref": "#/$defs/reading"}),
        );
    }
    let schema = json!({
        "type": "object",
        "properties": properties,
        "$defs": {
            "reading": reading,
            "unit": {"type": "string", "enum": units},
            "mode": {"type": "string", "enum": modes},
        },
    });
    // Its own size allows it a fraction of what it writes: the floor is what it converts within.
    assert!(
        json_bytes(&schema) * INLINED_BYTES_PER_BYTE_SENT
            < 30 * json_bytes(&schema["$defs"]["reading"])
    );

    let converted = gemini_schema(&schema);

    let whole = model(
        json!({"type": "STRING", "enum": units}),
        json!({"type": "STRING", "enum": modes}),
        "OBJECT",
    );
    for index in 0..30 {
        assert_eq!(
            converted["properties"][format!("reading{index}")],
            whole,
            "{index}"
        );
    }
}

/// A large schema may write each of its definitions four times over: two hundred definitions, each
/// named from four properties, convert whole though together they come to more than a small schema
/// may write.
#[test]
fn a_large_schema_that_names_every_definition_from_four_properties_converts_whole() {
    let mut definitions = serde_json::Map::new();
    for index in 0..200 {
        definitions.insert(
            format!("d{index:03}"),
            json!({"type": "string", "description": format!("{index:03}").repeat(140)}),
        );
    }
    let mut properties = serde_json::Map::new();
    for index in 0..800 {
        properties.insert(
            format!("p{index:03}"),
            json!({"$ref": format!("#/$defs/d{:03}", index % 200)}),
        );
    }
    let schema = json!({
        "type": "object",
        "properties": properties,
        "$defs": definitions,
    });
    assert!(4 * json_bytes(&schema["$defs"]) > MIN_INLINED_BYTES);

    let converted = gemini_schema(&schema);

    for index in 0..800 {
        assert_eq!(
            converted["properties"][format!("p{index:03}")],
            json!({"type": "STRING", "description": format!("{:03}", index % 200).repeat(140)}),
            "{index}"
        );
    }
}

/// Six kinds of node that each hold children of any kind, the shape a filter or a syntax tree has.
fn kinds_that_hold_each_other() -> (
    Vec<serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
) {
    let kinds = ["and", "or", "not", "equals", "range", "exists"];
    let any_kind: Vec<serde_json::Value> = kinds
        .iter()
        .map(|kind| json!({"$ref": format!("#/$defs/{kind}")}))
        .collect();
    let mut definitions = serde_json::Map::new();
    for kind in kinds {
        definitions.insert(
            kind.to_string(),
            json!({
                "type": "object",
                "properties": {
                    "kind": {"const": kind},
                    "children": {"type": "array", "items": {"anyOf": any_kind}},
                },
            }),
        );
    }
    (any_kind, definitions)
}

/// Once a heavy property has taken what the bound has room for, the plain properties after it keep
/// their own types, and the heavy one is written evenly: each of its alternatives to the same
/// depth, the nearest levels whole, and no alternative in full while the one beside it is a plain
/// object.
#[test]
fn what_follows_a_heavy_property_keeps_its_type() {
    let (any_kind, definitions) = kinds_that_hold_each_other();
    let schema = json!({
        "type": "object",
        "properties": {
            "filter": {"anyOf": any_kind},
            "path": {"type": "string", "description": "Where to look."},
            "limit": {"type": "integer"},
        },
        "required": ["path"],
        "$defs": definitions,
    });
    assert!(schema.to_string().len() < 4096);

    let converted = gemini_schema(&schema);

    // The filter alone would write more than the bound.
    assert!(converted.to_string().contains(r#"{"type":"OBJECT"}"#));
    assert_eq!(
        converted["properties"]["path"],
        json!({"type": "STRING", "description": "Where to look."})
    );
    assert_eq!(converted["properties"]["limit"], json!({"type": "INTEGER"}));
    // Three levels of the filter are written whole: at each, every alternative says which kind it
    // is but the ones that hold themselves above. Of the fourth level, some are.
    fn described(alternatives: &serde_json::Value, levels: usize) -> usize {
        alternatives
            .as_array()
            .expect("the alternatives")
            .iter()
            .filter(|alternative| alternative["properties"]["kind"]["enum"].is_array())
            .map(|alternative| match levels {
                1 => 1,
                _ => described(
                    &alternative["properties"]["children"]["items"]["anyOf"],
                    levels - 1,
                ),
            })
            .sum()
    }
    let filter = &converted["properties"]["filter"]["anyOf"];
    assert_eq!(
        [
            described(filter, 1),
            described(filter, 2),
            described(filter, 3)
        ],
        [6, 6 * 5, 6 * 5 * 4]
    );
    let fourth = described(filter, 4);
    assert!(0 < fourth && fourth < 6 * 5 * 4 * 3, "{fourth}");
}

/// A property that names a small definition is declared in full though a heavy one stands before
/// it: the references are followed nearest first, and its own is nearer than what the heavy one
/// holds.
#[test]
fn a_reference_after_a_heavy_property_is_followed_ahead_of_what_the_heavy_one_holds() {
    let (any_kind, mut definitions) = kinds_that_hold_each_other();
    definitions.insert(
        "order".to_string(),
        json!({"type": "string", "enum": ["ascending", "descending"]}),
    );
    let schema = json!({
        "type": "object",
        "properties": {
            "filter": {"anyOf": any_kind},
            "order": {"$ref": "#/$defs/order"},
        },
        "$defs": definitions,
    });

    let converted = gemini_schema(&schema);

    assert!(converted.to_string().contains(r#"{"type":"OBJECT"}"#));
    assert_eq!(
        converted["properties"]["order"],
        json!({"type": "STRING", "enum": ["ascending", "descending"]})
    );
}

/// A schema that holds no reference is written whole however many properties it has.
#[test]
fn a_flat_schema_keeps_the_type_of_its_last_property() {
    let mut properties = serde_json::Map::new();
    for index in 0..5000 {
        properties.insert(format!("p{index}"), json!({"type": "string"}));
    }
    let converted = gemini_schema(&json!({"type": "object", "properties": properties}));
    assert_eq!(converted["properties"]["p4999"], json!({"type": "STRING"}));
}

/// Two definitions that name each other end where the cycle closes, and what stands beside the
/// closing reference is converted.
#[test]
fn two_definitions_that_name_each_other_end_where_the_cycle_closes() {
    let schema = json!({
        "type": "object",
        "properties": {"first": {"$ref": "#/$defs/a"}},
        "$defs": {
            "a": {"type": "object", "properties": {"b": {"$ref": "#/$defs/b"}}},
            "b": {
                "type": "object",
                "properties": {"a": {"$ref": "#/$defs/a"}, "count": {"type": "integer"}},
            },
        },
    });
    assert_eq!(
        gemini_schema(&schema),
        json!({
            "type": "OBJECT",
            "properties": {"first": {
                "type": "OBJECT",
                "properties": {"b": {
                    "type": "OBJECT",
                    "properties": {"a": {"type": "OBJECT"}, "count": {"type": "INTEGER"}},
                }},
            }},
        })
    );
}

/// A name both tables hold is read from the table the reference names.
#[test]
fn a_name_in_both_tables_is_read_from_the_table_the_reference_names() {
    let schema = json!({
        "type": "object",
        "properties": {
            "new": {"$ref": "#/$defs/id"},
            "old": {"$ref": "#/definitions/id"},
        },
        "$defs": {"id": {"type": "string"}},
        "definitions": {"id": {"type": "integer"}},
    });
    assert_eq!(
        gemini_schema(&schema),
        json!({
            "type": "OBJECT",
            "properties": {"new": {"type": "STRING"}, "old": {"type": "INTEGER"}},
        })
    );
}

/// Every key beside a reference stands over the definition's: a description, the properties, what
/// is required, and a type.
#[test]
fn every_key_beside_a_reference_stands_over_the_definition_s() {
    let schema = json!({
        "type": "object",
        "properties": {
            "point": {
                "$ref": "#/$defs/point",
                "description": "Mine.",
                "properties": {"z": {"type": "boolean"}},
                "required": ["z"],
            },
            "count": {"$ref": "#/$defs/count", "type": ["string", "null"]},
        },
        "$defs": {
            "point": {
                "type": "object",
                "description": "Theirs.",
                "properties": {"x": {"type": "number"}},
                "required": ["x"],
            },
            "count": {"type": "integer", "minimum": 1},
        },
    });
    assert_eq!(
        gemini_schema(&schema),
        json!({
            "type": "OBJECT",
            "properties": {
                "point": {
                    "type": "OBJECT",
                    "description": "Mine.",
                    "properties": {"z": {"type": "BOOLEAN"}},
                    "required": ["z"],
                },
                "count": {"type": "STRING", "nullable": true, "minimum": 1},
            },
        })
    );
}

/// Nesting that holds no reference is bounded by the same depth as a chain of references is.
#[test]
fn nesting_without_a_reference_is_bounded_by_the_same_depth() {
    let mut schema = json!({"type": "string"});
    for _ in 0..120 {
        schema = json!({"type": "array", "items": schema});
    }

    let converted = gemini_schema(&schema);

    let mut depth = 0;
    let mut innermost = &converted;
    while let Some(items) = innermost.get("items") {
        innermost = items;
        depth += 1;
    }
    assert!(depth <= MAX_DEPTH, "{depth}");
    assert_eq!(innermost, &json!({"type": "OBJECT"}));
}

/// A chain of definitions that each hold the next nests as deep as it is long, and following it to
/// its end would run the stack out. The conversion stops at its depth and leaves the rest
/// unfollowed.
#[test]
fn a_chain_of_references_is_bounded_by_its_depth() {
    let mut definitions = serde_json::Map::new();
    for link in 0..600 {
        definitions.insert(
            format!("link{link}"),
            json!({"type": "array", "items": {"$ref": format!("#/$defs/link{}", link + 1)}}),
        );
    }
    definitions.insert("link600".to_string(), json!({"type": "string"}));
    let schema = json!({"$ref": "#/$defs/link0", "$defs": definitions});

    let converted = gemini_schema(&schema);

    let mut depth = 0;
    let mut innermost = &converted;
    while let Some(items) = innermost.get("items") {
        innermost = items;
        depth += 1;
    }
    assert!(depth <= MAX_DEPTH, "{depth}");
    assert_eq!(innermost, &json!({"type": "OBJECT"}));
}

/// The bound holds where the depth ends a schema too. A schema at the deepest level is written
/// without its properties and its alternatives, each of which would be a plain object there and
/// larger than a small one as it was sent, and without the names it requires. So a definition of
/// many small alternatives followed at that level takes no more than it was charged, and a list of
/// small properties or alternatives is written no larger there than it was sent. One level above it
/// a schema is written whole.
#[test]
fn what_the_depth_cuts_is_written_no_larger_than_it_was_sent() {
    let under = |arrays: usize, mut schema: serde_json::Value| {
        for _ in 0..arrays {
            schema = json!({"type": "array", "items": schema});
        }
        schema
    };
    let innermost = |converted: &serde_json::Value| {
        let mut innermost = converted;
        while let Some(items) = innermost.get("items") {
            innermost = items;
        }
        innermost.clone()
    };
    let wide = json!({"anyOf": vec![json!(1); 4_000]});

    // Six properties that each name the wide definition, one level short of the depth.
    let named: serde_json::Map<String, serde_json::Value> = (0..6)
        .map(|number| (format!("p{number}"), json!({"$ref": "#/$defs/wide"})))
        .collect();
    let mut schema = under(
        MAX_DEPTH - 3,
        json!({"type": "object", "properties": named}),
    );
    schema["$defs"] = json!({"wide": wide});
    let given = schema.to_string().len();
    let written = gemini_schema(&schema).to_string().len();
    assert!(
        written <= given + inlined_bound(given),
        "{given} bytes in, {written} bytes out"
    );

    // Lists with no reference, at the deepest level: either word for alternatives, and properties.
    let properties: serde_json::Map<String, serde_json::Value> = (0..4_000)
        .map(|number| (format!("p{number}"), json!(1)))
        .collect();
    for list in [
        wide,
        json!({"oneOf": vec![json!(1); 4_000]}),
        json!({"properties": properties}),
    ] {
        let schema = under(MAX_DEPTH - 1, list);
        let given = schema.to_string().len();
        let written = gemini_schema(&schema).to_string().len();
        assert!(written <= given, "{given} bytes in, {written} bytes out");
    }

    // A required name goes with the property it names, and both are written one level up.
    let object = json!({
        "type": "object",
        "properties": {"path": {"type": "string"}},
        "required": ["path"],
    });
    assert_eq!(
        innermost(&gemini_schema(&under(MAX_DEPTH - 1, object.clone()))),
        json!({"type": "OBJECT"})
    );
    assert_eq!(
        innermost(&gemini_schema(&under(MAX_DEPTH - 2, object))),
        json!({
            "type": "OBJECT",
            "properties": {"path": {"type": "STRING"}},
            "required": ["path"],
        })
    );
}
