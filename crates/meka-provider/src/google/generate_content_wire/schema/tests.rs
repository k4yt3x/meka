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
/// one already a string of digits goes as the number it spells, and one that is no whole number, or
/// past what an int64 holds, is left out.
#[test]
fn a_size_limit_goes_as_a_decimal_string() {
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "minProperties": 1,
            "maxProperties": 4,
            "properties": {
                "name": {"type": "string", "minLength": 2, "maxLength": "64"},
                "tags": {"type": "array", "items": {}, "minItems": 0, "maxItems": 8.5},
                "note": {"type": "string", "minLength": "a few", "maxLength": -1},
                "long": {
                    "type": "string",
                    "minLength": 9_223_372_036_854_775_807_u64,
                    "maxLength": 9_223_372_036_854_775_808_u64,
                },
                "longer": {"type": "string", "maxLength": "18446744073709551615"},
                "spelled": {"type": "string", "minLength": "007", "maxLength": "+5"},
            },
        })),
        json!({
            "type": "OBJECT",
            "minProperties": "1",
            "maxProperties": "4",
            "properties": {
                "name": {"type": "STRING", "minLength": "2", "maxLength": "64"},
                "tags": {"type": "ARRAY", "items": {}, "minItems": "0"},
                "note": {"type": "STRING"},
                "long": {"type": "STRING", "minLength": "9223372036854775807"},
                "longer": {"type": "STRING"},
                "spelled": {"type": "STRING", "minLength": "7", "maxLength": "5"},
            },
        })
    );
}

/// A list of one type and `null` is that type, nullable; a constant is a one-value enum, listed as
/// the message lists every value, a string; `oneOf` goes in the one field the message has for
/// alternatives.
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
        json!({"anyOf": [{"type": "BOOLEAN"}, {"enum": ["1"]}]})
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

/// Several types are alternatives, one of each: the key the endpoint ties to one type goes with the
/// alternative of that type, and what says the same of them all stays beside the list. `tool_load`
/// names its tools this way, a name or a list of names, and the endpoint rejects `items` beside the
/// type of a string. A `null` among the types makes the whole nullable, and alternatives the schema
/// states itself stand in place of its types. Beside a reference, the types stand over the type and
/// the alternatives of the definition.
#[test]
fn several_types_are_alternatives_each_with_the_keys_of_its_type() {
    assert_eq!(
        gemini_schema(&json!({
            "type": ["string", "array"],
            "items": {"type": "string"},
            "description": "A name, or a list of names.",
        })),
        json!({
            "description": "A name, or a list of names.",
            "anyOf": [
                {"type": "STRING"},
                {"type": "ARRAY", "items": {"type": "STRING"}},
            ],
        })
    );
    assert_eq!(
        gemini_schema(&json!({
            "type": ["object", "array", "integer", "null", "object"],
            "properties": {"a": {"type": "string"}, "b": {"type": "boolean"}},
            "required": ["a"],
            "minimum": 1,
            "default": 3,
        })),
        json!({
            "nullable": true,
            "minimum": 1,
            "default": 3,
            "anyOf": [
                {
                    "type": "OBJECT",
                    "properties": {"a": {"type": "STRING"}, "b": {"type": "BOOLEAN"}},
                    "required": ["a"],
                },
                {"type": "ARRAY", "items": {}},
                {"type": "INTEGER"},
            ],
        })
    );
    assert_eq!(
        gemini_schema(&json!({
            "type": ["string", "array"],
            "items": {"type": "string"},
            "anyOf": [{"minLength": 1}, {"minItems": 1}],
        })),
        json!({"anyOf": [{"minLength": "1"}, {"minItems": "1"}]})
    );
    assert_eq!(
        gemini_schema(&json!({"type": ["string", "integer"], "anyOf": 5, "oneOf": "none"})),
        json!({"anyOf": [{"type": "STRING"}, {"type": "INTEGER"}]})
    );
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "properties": {
                "point": {"$ref": "#/$defs/point", "type": ["object", "string"]},
                "either": {"$ref": "#/$defs/either", "type": ["integer", "boolean"]},
            },
            "$defs": {
                "point": {
                    "type": "object",
                    "description": "A point.",
                    "properties": {"x": {"type": "number"}},
                    "required": ["x"],
                },
                "either": {"anyOf": [{"type": "string"}, {"type": "array"}]},
            },
        })),
        json!({
            "type": "OBJECT",
            "properties": {
                "point": {
                    "description": "A point.",
                    "anyOf": [
                        {
                            "type": "OBJECT",
                            "properties": {"x": {"type": "NUMBER"}},
                            "required": ["x"],
                        },
                        {"type": "STRING"},
                    ],
                },
                "either": {"anyOf": [{"type": "INTEGER"}, {"type": "BOOLEAN"}]},
            },
        })
    );
}

/// An array describes its items, which the endpoint requires of every array: one that says nothing
/// of them, or lists them by position, takes any. A schema that describes items and states no type
/// is an array.
#[test]
fn an_array_always_describes_its_items() {
    assert_eq!(
        gemini_schema(&json!({"type": "array"})),
        json!({"type": "ARRAY", "items": {}})
    );
    assert_eq!(
        gemini_schema(&json!({"type": ["array", "null"], "items": [{"type": "string"}]})),
        json!({"type": "ARRAY", "nullable": true, "items": {}})
    );
    assert_eq!(
        gemini_schema(&json!({"items": {"type": "integer"}, "description": "Numbers."})),
        json!({"type": "ARRAY", "items": {"type": "INTEGER"}, "description": "Numbers."})
    );
    assert_eq!(
        gemini_schema(&json!({"type": "array", "items": {"type": "array"}})),
        json!({"type": "ARRAY", "items": {"type": "ARRAY", "items": {}}})
    );
}

/// A key the endpoint ties to a type is written on that type alone: `items` on an array,
/// `properties` and `required` on an object. A required name is one of a property the object
/// declares, and a property with no name is not declared.
#[test]
fn a_key_tied_to_a_type_is_written_on_that_type_alone() {
    assert_eq!(
        gemini_schema(&json!({
            "type": "string",
            "items": {"type": "string"},
            "properties": {"a": {"type": "string"}},
            "required": ["a"],
            "pattern": "^a",
        })),
        json!({"type": "STRING", "pattern": "^a"})
    );
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "items": {"type": "string"},
            "properties": {"a": {"type": "string"}, "": {"type": "string"}},
            "required": ["a", "", "missing", 7],
        })),
        json!({
            "type": "OBJECT",
            "properties": {"a": {"type": "STRING"}},
            "required": ["a"],
        })
    );
    assert_eq!(
        gemini_schema(&json!({"type": "object", "required": ["a"]})),
        json!({"type": "OBJECT"})
    );
    assert_eq!(
        gemini_schema(&json!({"required": ["a"], "description": "No properties."})),
        json!({"description": "No properties."})
    );
    // A type beside a reference stands over the definition's, and takes none of the keys tied to
    // the type it replaces.
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "properties": {"point": {"$ref": "#/$defs/point", "type": "array"}},
            "$defs": {
                "point": {
                    "type": "object",
                    "properties": {"x": {"type": "number"}},
                    "required": ["x"],
                },
            },
        })),
        json!({
            "type": "OBJECT",
            "properties": {"point": {"type": "ARRAY", "items": {}}},
        })
    );
}

/// A value the message's field cannot hold is left out, since the endpoint rejects the whole
/// request over one: a description that is no string, a bound that is no number, a type the message
/// has no name for. An `enum` lists its values as strings, a number or a boolean as its JSON text,
/// and what is neither is no value it can list, as the empty string is not. A `null` among them
/// makes the schema nullable where it has no type, its own or its definition's, and never against
/// the schema's own word.
#[test]
fn a_value_the_message_cannot_hold_is_left_out() {
    assert_eq!(
        gemini_schema(&json!({
            "type": "any",
            "description": 5,
            "title": {"en": "Thing"},
            "format": ["uri"],
            "pattern": 1,
            "minimum": "one",
            "maximum": null,
            "nullable": "yes",
            "default": {"kept": [1, null]},
        })),
        json!({"default": {"kept": [1, null]}})
    );
    assert_eq!(
        gemini_schema(&json!({"type": "String", "description": "Typed in another case."})),
        json!({"type": "STRING", "description": "Typed in another case."})
    );
    assert_eq!(
        gemini_schema(&json!({"type": ["text", "null"]})),
        json!({"nullable": true})
    );
    assert_eq!(
        gemini_schema(
            &json!({"type": "integer", "enum": [1, 2.5, "three", "", true, null, {}, [4]]})
        ),
        json!({"type": "INTEGER", "enum": ["1", "2.5", "three", "true"]})
    );
    assert_eq!(
        gemini_schema(&json!({"type": ["string", "null"], "enum": ["auto", "screen", null]})),
        json!({"type": "STRING", "nullable": true, "enum": ["auto", "screen"]})
    );
    assert_eq!(
        gemini_schema(&json!({"enum": [null], "description": "Nothing to list."})),
        json!({"nullable": true, "description": "Nothing to list."})
    );
    assert_eq!(gemini_schema(&json!({"enum": "a"})), json!({}));
    assert_eq!(
        gemini_schema(&json!({"const": false})),
        json!({"enum": ["false"]})
    );
    assert_eq!(
        gemini_schema(&json!({"enum": ["a", "b"]})),
        json!({"enum": ["a", "b"]})
    );
    // A value listed twice, in whatever form, is listed once.
    assert_eq!(
        gemini_schema(&json!({"enum": ["a", 1, "a", "1", "b"]})),
        json!({"enum": ["a", "1", "b"]})
    );
    assert_eq!(
        gemini_schema(&json!({"enum": ["a", null]})),
        json!({"enum": ["a"], "nullable": true})
    );
    for schema in [
        json!({"nullable": false, "enum": ["a", null]}),
        json!({"enum": ["a", null], "nullable": false}),
    ] {
        assert_eq!(
            gemini_schema(&schema).get("nullable"),
            Some(&json!(false)),
            "{schema}"
        );
    }
    // A definition's type rules a null out as a stated one does.
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "properties": {"e": {"$ref": "#/$defs/e", "enum": ["b", null]}},
            "$defs": {"e": {"type": "string", "enum": ["a", "b"]}},
        })),
        json!({"type": "OBJECT", "properties": {"e": {"type": "STRING", "enum": ["b"]}}})
    );
    assert_eq!(
        gemini_schema(&json!({"const": null})),
        json!({"nullable": true})
    );
    assert_eq!(gemini_schema(&json!({"const": ""})), json!({}));
    assert_eq!(gemini_schema(&json!({"const": {"a": 1}})), json!({}));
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
    // A reference to another document names nothing Meka holds, and is left out like any key the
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

/// A local reference is a JSON Pointer into the document, so it names any schema the document
/// holds and not a definition alone: the TypeScript MCP SDK with zod 3 writes a schema used twice
/// as a reference to the property that held it first. `~1` and `~0` spell a `/` and a `~` in a
/// name, a fragment's percent-encoding is undone first, and `#` is the document itself.
#[test]
fn a_local_reference_names_any_schema_of_the_document() {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": {
            "from": {
                "type": "object",
                "properties": {
                    "x": {"type": "number", "description": "Column."},
                    "y": {"type": "number", "description": "Row."},
                },
                "required": ["x", "y"],
                "additionalProperties": false,
                "description": "Where it starts.",
            },
            "to": {
                "type": "object",
                "properties": {
                    "x": {"$ref": "#/properties/from/properties/x"},
                    "y": {"$ref": "#/properties/from/properties/y"},
                },
                "required": ["x", "y"],
                "additionalProperties": false,
            },
            "period": {"type": "string", "enum": ["day", "week", "month"]},
            "compare_with": {"$ref": "#/properties/period"},
        },
        "required": ["from", "to", "period", "compare_with"],
        "additionalProperties": false,
    });
    let converted = gemini_schema(&schema);
    assert_eq!(
        converted["properties"]["compare_with"],
        json!({"type": "STRING", "enum": ["day", "week", "month"]})
    );
    assert_eq!(
        converted["properties"]["to"],
        json!({
            "type": "OBJECT",
            "properties": {
                "x": {"type": "NUMBER", "description": "Column."},
                "y": {"type": "NUMBER", "description": "Row."},
            },
            "required": ["x", "y"],
        })
    );

    let named = |reference: &str| {
        gemini_schema(&json!({
            "type": "object",
            "properties": {"it": {"$ref": reference}},
            "$defs": {
                "A": {"type": "object", "properties": {"x": {"type": "integer"}}},
                "a/b": {"type": "boolean"},
                "m~n": {"type": "number"},
                "my type": {"type": "string"},
            },
        }))["properties"]["it"]
            .clone()
    };
    for (reference, kind) in [
        ("#/$defs/A/properties/x", "INTEGER"),
        ("#/$defs/a~1b", "BOOLEAN"),
        ("#/$defs/m~0n", "NUMBER"),
        ("#/$defs/my%20type", "STRING"),
        ("#/%24defs/A/properties/x", "INTEGER"),
    ] {
        assert_eq!(named(reference), json!({"type": kind}), "{reference}");
    }
    // A fragment that is no pointer, a pointer to nothing and one whose bytes are no text name
    // nothing.
    for reference in ["#A", "#/$defs/a/b", "#/$defs/my%2", "#/$defs/%FF"] {
        assert_eq!(named(reference), json!({}), "{reference}");
    }

    // One schema is one however a reference spells the way to it: a cycle closes where its schema
    // repeats, under a percent-encoding and under a `~` that no digit follows, which stands for
    // itself as `~0` does.
    for (key, first, again) in [
        ("Node", "#/$defs/Node", "#/%24defs/Node"),
        ("a~b", "#/$defs/a~0b", "#/$defs/a~b"),
    ] {
        let spelled_twice = json!({
            "type": "object",
            "properties": {"root": {"$ref": first}},
            "$defs": {key: {
                "type": "object",
                "properties": {"next": {"$ref": again}},
            }},
        });
        assert_eq!(
            gemini_schema(&spelled_twice)["properties"]["root"],
            json!({"type": "OBJECT", "properties": {"next": {"type": "OBJECT"}}}),
            "{again}"
        );
    }

    // A schema that holds itself is followed once and ends where the cycle closes.
    let tree = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "children": {"type": "array", "items": {"$ref": "#"}},
        },
    });
    assert_eq!(
        gemini_schema(&tree),
        json!({
            "type": "OBJECT",
            "properties": {
                "name": {"type": "STRING"},
                "children": {"type": "ARRAY", "items": {
                    "type": "OBJECT",
                    "properties": {
                        "name": {"type": "STRING"},
                        "children": {"type": "ARRAY", "items": {"type": "OBJECT"}},
                    },
                }},
            },
        })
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

/// A reference that is not followed is written as the type its definition states, never as an
/// object whatever it is, with the keys beside it: a recursive JSON value's items are of no one
/// type, and the description beside a reference that closes a cycle stays.
#[test]
fn a_reference_that_is_not_followed_keeps_its_type_and_the_keys_beside_it() {
    let schema = json!({
        "type": "object",
        "properties": {
            "value": {"$ref": "#/$defs/Json"},
            "tree": {"$ref": "#/$defs/Node"},
            "names": {"$ref": "#/$defs/Names"},
        },
        "$defs": {
            "Json": {"anyOf": [
                {"type": "string"},
                {"type": "number"},
                {"type": "array", "items": {"$ref": "#/$defs/Json"}},
            ]},
            "Node": {
                // An object by its properties alone, which is the type the cycle closes on.
                "properties": {
                    "left": {"$ref": "#/$defs/Node", "description": "Left child."},
                },
            },
            "Names": {
                "type": ["array", "null"],
                "items": {"anyOf": [{"type": "string"}, {"$ref": "#/$defs/Names"}]},
            },
        },
    });
    assert_eq!(
        gemini_schema(&schema)["properties"],
        json!({
            "value": {"anyOf": [
                {"type": "STRING"},
                {"type": "NUMBER"},
                {"type": "ARRAY", "items": {}},
            ]},
            "tree": {
                "type": "OBJECT",
                "properties": {
                    "left": {"type": "OBJECT", "description": "Left child."},
                },
            },
            "names": {
                "type": "ARRAY",
                "nullable": true,
                "items": {"anyOf": [
                    {"type": "STRING"},
                    {"type": "ARRAY", "nullable": true, "items": {}},
                ]},
            },
        })
    );
}

/// Every member of an `allOf` applies, which is what the keys of one schema do, so the members are
/// folded into the schema that lists them: their properties by name, what they require together,
/// a description or a default standing over the one before it, and the schema's own keys over them
/// all. zod writes an intersection so, and Pydantic a field of a model's type that has a default.
#[test]
fn the_members_of_an_all_of_are_folded_into_the_schema() {
    assert_eq!(
        gemini_schema(&json!({"allOf": [
            {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
            {"type": "object", "properties": {"b": {"type": "number"}}, "required": ["b"]},
        ]})),
        json!({
            "type": "OBJECT",
            "properties": {"a": {"type": "STRING"}, "b": {"type": "NUMBER"}},
            "required": ["a", "b"],
        })
    );
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "properties": {"color": {
                "allOf": [{"$ref": "#/$defs/Color"}],
                "default": "red",
                "description": "Mine.",
            }},
            "$defs": {"Color": {
                "type": "string",
                "enum": ["red", "green"],
                "description": "Theirs.",
            }},
        })),
        json!({
            "type": "OBJECT",
            "properties": {"color": {
                "type": "STRING",
                "enum": ["red", "green"],
                "default": "red",
                "description": "Mine.",
            }},
        })
    );
    // A member may require a property the schema itself declares.
    assert_eq!(
        gemini_schema(&json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "allOf": [{"required": ["a"]}, {"required": ["missing"]}],
        })),
        json!({
            "type": "OBJECT",
            "properties": {"a": {"type": "STRING"}, "b": {"type": "STRING"}},
            "required": ["a"],
        })
    );
    // Members that are no schema fold nothing in.
    assert_eq!(
        gemini_schema(&json!({"type": "string", "allOf": [true, 7, {"minLength": 2}]})),
        json!({"type": "STRING", "minLength": "2"})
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
            "dependentRequired": {"a": ["b"]},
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
                "c": {"type": "ARRAY", "items": {}},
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
/// properties past those state its type alone.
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
    assert_eq!(converted["properties"]["p2999"], json!({"type": "STRING"}));
}

/// A definition is written whole or not at all: sixteen references to one of 4096 bytes spend to
/// the byte what a small schema has and are all followed, the seventeenth states the definition's
/// type alone, and the plain property after it keeps its type.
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
    assert_eq!(converted["properties"]["p16"], json!({"type": "STRING"}));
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

/// The keys beside a reference apply with the definition's, as JSON Schema applies both: its
/// properties join the definition's by name, what either requires is required, and a name the
/// definition requires may be one declared beside the reference alone. Every other key stands over
/// the definition's: a description, a type, which rules null out where the definition's does.
#[test]
fn the_keys_beside_a_reference_apply_with_the_definition_s() {
    let schema = json!({
        "type": "object",
        "properties": {
            "point": {
                "$ref": "#/$defs/point",
                "description": "Mine.",
                "properties": {"z": {"type": "boolean"}, "y": {"type": "integer"}},
                "required": ["z", "x"],
            },
            "count": {"$ref": "#/$defs/count", "type": ["string", "null"]},
        },
        "$defs": {
            "point": {
                "type": "object",
                "description": "Theirs.",
                "properties": {"x": {"type": "number"}, "y": {"type": "number"}},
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
                    "properties": {
                        "x": {"type": "NUMBER"},
                        "y": {"type": "INTEGER"},
                        "z": {"type": "BOOLEAN"},
                    },
                    "required": ["x", "z"],
                },
                "count": {"type": "STRING", "minimum": 1},
            },
        })
    );
    assert_eq!(
        gemini_schema(&json!({
            "$ref": "#/$defs/needs",
            "properties": {"a": {"type": "string"}},
            "$defs": {"needs": {"required": ["a"]}},
        })),
        json!({
            "type": "OBJECT",
            "properties": {"a": {"type": "STRING"}},
            "required": ["a"],
        })
    );
}

/// What two schemas that apply together say of one thing is held together, since both apply: a
/// property both name keeps what each says of it, however deep, of two lists of values the ones
/// both list stand, of two bounds the tighter, and null is allowed only where neither rules it
/// out. The order of an `allOf`'s members, which means nothing, decides none of it.
#[test]
fn what_two_schemas_say_of_one_property_is_held_together() {
    let order = json!({
        "type": "object",
        "properties": {
            "status": {"type": "string", "enum": ["open", "closed"]},
            "name": {"type": "string", "minLength": 1},
            "tags": {"type": "array", "items": {"type": "string"}},
            "address": {"type": "object", "properties": {"city": {"type": "string"}}},
            "lines": {
                "type": "array",
                "items": {"type": "object", "properties": {"sku": {"type": "string"}}},
            },
        },
    });
    // A member that only describes, requires or retypes an inherited property refines it.
    let refined = gemini_schema(&json!({
        "allOf": [
            {"$ref": "#/$defs/Order"},
            {
                "properties": {
                    "status": {"description": "Where it stands."},
                    "name": {},
                    "tags": {"type": "array"},
                    "address": {"required": ["city"]},
                    "lines": {"items": {"required": ["sku"]}},
                },
                "required": ["name"],
            },
        ],
        "$defs": {"Order": order},
    }));
    assert_eq!(
        refined,
        json!({
            "type": "OBJECT",
            "properties": {
                "status": {
                    "type": "STRING",
                    "enum": ["open", "closed"],
                    "description": "Where it stands.",
                },
                "name": {"type": "STRING", "minLength": "1"},
                "tags": {"type": "ARRAY", "items": {"type": "STRING"}},
                "address": {
                    "type": "OBJECT",
                    "properties": {"city": {"type": "STRING"}},
                    "required": ["city"],
                },
                "lines": {
                    "type": "ARRAY",
                    "items": {
                        "type": "OBJECT",
                        "properties": {"sku": {"type": "STRING"}},
                        "required": ["sku"],
                    },
                },
            },
            "required": ["name"],
        })
    );
    // The same keys beside the reference, in place of a member.
    assert_eq!(
        gemini_schema(&json!({
            "$ref": "#/$defs/Order",
            "properties": {"name": {}},
            "required": ["name"],
            "$defs": {"Order": order},
        }))["properties"]["name"],
        json!({"type": "STRING", "minLength": "1"})
    );

    // A tag's one value stays the tag's whichever member states it first.
    let base = json!({
        "type": "object",
        "properties": {"kind": {"type": "string", "enum": ["a", "b", "c"]}},
    });
    for members in [
        json!([{"properties": {"kind": {"const": "a"}}}, {"$ref": "#/$defs/Base"}]),
        json!([{"$ref": "#/$defs/Base"}, {"properties": {"kind": {"const": "a"}}}]),
    ] {
        assert_eq!(
            gemini_schema(&json!({"allOf": members, "$defs": {"Base": base}}))["properties"]["kind"],
            json!({"type": "STRING", "enum": ["a"]}),
            "{members}"
        );
    }
    // Values no two lists share make no list.
    assert_eq!(
        gemini_schema(&json!({"allOf": [{"enum": ["a"]}, {"enum": ["b"]}]})),
        json!({})
    );
    // A property whose type the later schema changes keeps no key of the type it had.
    assert_eq!(
        gemini_schema(&json!({"allOf": [
            {"properties": {"tags": {"type": "array", "items": {"type": "string"}}}},
            {"properties": {"tags": {"type": "string"}}},
        ]})),
        json!({"type": "OBJECT", "properties": {"tags": {"type": "STRING"}}})
    );

    // The tighter bound stands, whichever comes first.
    for members in [
        json!([
            {"type": "integer", "minimum": 5, "maximum": 20, "minLength": 2, "maxItems": 9},
            {"type": "integer", "minimum": 0, "maximum": 10, "minLength": 5, "maxItems": 3},
        ]),
        json!([
            {"type": "integer", "minimum": 0, "maximum": 10, "minLength": 5, "maxItems": 3},
            {"type": "integer", "minimum": 5, "maximum": 20, "minLength": 2, "maxItems": 9},
        ]),
    ] {
        assert_eq!(
            gemini_schema(&json!({"allOf": members})),
            json!({
                "type": "INTEGER",
                "minimum": 5,
                "maximum": 10,
                "minLength": "5",
                "maxItems": "3",
            }),
            "{members}"
        );
    }

    // Null is allowed where both allow it. A schema that states no type says nothing of it, though
    // its keys make it an object, and one that lists its values says whether null is among them.
    let nullable = |members: serde_json::Value| {
        gemini_schema(&json!({"allOf": members}))
            .get("nullable")
            .cloned()
    };
    assert_eq!(
        nullable(json!([{"type": ["string", "null"]}, {"type": "string"}])),
        None
    );
    assert_eq!(
        nullable(json!([{"type": "string"}, {"type": ["string", "null"]}])),
        None
    );
    assert_eq!(
        nullable(json!([{"type": ["string", "null"]}, {"type": ["string", "null"]}])),
        Some(json!(true))
    );
    assert_eq!(
        nullable(json!([{"type": ["string", "null"]}, {"description": "A name."}])),
        Some(json!(true))
    );
    assert_eq!(
        nullable(json!([{"type": ["object", "null"]}, {"properties": {"a": {}}}])),
        Some(json!(true))
    );
    assert_eq!(
        nullable(json!([{"type": ["string", "null"]}, {"enum": ["a"]}])),
        None
    );
    assert_eq!(
        nullable(json!([{"type": ["string", "null"]}, {"enum": ["a", null]}])),
        Some(json!(true))
    );
}

/// What many schemas say together is joined in time that grows with what they say, the names they
/// require and what each says of one property alike: a server may send as many as it likes, and the
/// conversion runs on every request.
#[test]
fn what_many_schemas_say_together_is_joined_in_linear_time() {
    let names: Vec<String> = (0..60_000).map(|number| format!("p{number}")).collect();
    let properties: serde_json::Map<String, serde_json::Value> =
        names.iter().map(|name| (name.clone(), json!({}))).collect();
    let required_twice = json!({
        "type": "object",
        "properties": properties,
        "allOf": [{"required": names}, {"required": names}],
    });
    let refined = |name: &String| {
        json!({"properties": {"a": {
            "type": "object",
            "properties": {(name.as_str()): {}},
            "required": [name],
        }}})
    };
    let refined_by_each = json!({"allOf": names.iter().map(refined).collect::<Vec<_>>()});

    let started = std::time::Instant::now();
    let required_twice = gemini_schema(&required_twice);
    let refined_by_each = gemini_schema(&refined_by_each);
    let took = started.elapsed();

    assert_eq!(required_twice["required"], json!(names));
    assert_eq!(refined_by_each["properties"]["a"]["required"], json!(names));
    assert!(took < std::time::Duration::from_secs(20), "{took:?}");
}

/// What a server says often converts in time that grows with what it sent. A schema that many
/// references name is measured once, and what it is written as where it is not followed is worked
/// out once, however a reference spells the way to it: one definition with a long list of types is
/// named from as many properties, most of which the bound leaves unfollowed, and one large
/// definition sits under a key of tildes that each reference spells its own way, since a `~` no
/// digit follows stands for itself as `~0` does. And a list of values that repeats one is held
/// without its repeats, so the many schemas that narrow it each read a short list.
#[test]
fn what_a_server_says_often_converts_in_linear_time() {
    let named_from = |count: usize, reference: &dyn Fn(usize) -> String| {
        (0..count)
            .map(|number| (format!("p{number}"), json!({"$ref": reference(number)})))
            .collect::<serde_json::Map<String, serde_json::Value>>()
    };
    let listed = json!({
        "type": "object",
        "properties": named_from(40_000, &|_| "#/$defs/listed".to_string()),
        "$defs": {"listed": {"type": vec!["string"; 40_000]}},
    });
    let spelled_its_own_way = |number: usize| {
        let key: String = (0..14)
            .map(|bit| if number >> bit & 1 == 1 { "~0" } else { "~" })
            .collect();
        format!("#/$defs/{key}")
    };
    let description = "x".repeat(1_000_000);
    let spelled = json!({
        "type": "object",
        "properties": named_from(16_000, &spelled_its_own_way),
        "$defs": {"~".repeat(14): {"description": description}},
    });

    let mut narrowed = vec![json!({"enum": vec!["a"; 90_000]})];
    narrowed.resize(30_000, json!({"enum": ["a"]}));
    let narrowed = json!({"allOf": narrowed});

    let started = std::time::Instant::now();
    let listed = gemini_schema(&listed);
    let spelled = gemini_schema(&spelled);
    let narrowed = gemini_schema(&narrowed);
    let took = started.elapsed();

    assert_eq!(narrowed, json!({"enum": ["a"]}));
    // The first reference is followed and the last is not, and each is written as the definition's
    // one type either way.
    for name in ["p0", "p39999"] {
        assert_eq!(
            listed["properties"][name],
            json!({"type": "STRING"}),
            "{name}"
        );
    }
    assert_eq!(
        spelled["properties"]["p0"]["description"],
        json!(description)
    );
    assert_eq!(spelled["properties"]["p15999"], json!({}));
    assert!(took < std::time::Duration::from_secs(20), "{took:?}");
}

/// What schemars 1.2 writes for an internally tagged enum, which is how rmcp hands a Rust MCP
/// server's tool to a client: each variant is a reference to its struct with the tag beside it. A
/// variant is declared with its struct's fields and the tag, each required as the two say.
#[test]
fn an_internally_tagged_enum_is_declared_with_each_variant_s_fields() {
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Args",
        "type": "object",
        "properties": {"action": {"$ref": "#/$defs/Action"}},
        "required": ["action"],
        "$defs": {
            "Action": {"oneOf": [
                {
                    "$ref": "#/$defs/Move",
                    "type": "object",
                    "properties": {"action": {"const": "Move", "type": "string"}},
                    "required": ["action"],
                },
                {
                    "$ref": "#/$defs/Stop",
                    "type": "object",
                    "properties": {"action": {"const": "Stop", "type": "string"}},
                    "required": ["action"],
                },
            ]},
            "Move": {
                "type": "object",
                "properties": {
                    "speed": {"format": "uint32", "minimum": 0, "type": "integer"},
                    "to": {"description": "Where to.", "type": "string"},
                },
                "required": ["to", "speed"],
            },
            "Stop": {
                "type": "object",
                "properties": {"reason": {"type": "string"}},
                "required": ["reason"],
            },
        },
    });
    assert_eq!(
        gemini_schema(&schema)["properties"]["action"],
        json!({"anyOf": [
            {
                "type": "OBJECT",
                "properties": {
                    "speed": {"type": "INTEGER", "format": "uint32", "minimum": 0},
                    "to": {"type": "STRING", "description": "Where to."},
                    "action": {"type": "STRING", "enum": ["Move"]},
                },
                "required": ["to", "speed", "action"],
            },
            {
                "type": "OBJECT",
                "properties": {
                    "reason": {"type": "STRING"},
                    "action": {"type": "STRING", "enum": ["Stop"]},
                },
                "required": ["reason", "action"],
            },
        ]})
    );
}

/// Nesting that holds no reference is bounded by the same depth as a chain of references is. The
/// array the depth cuts states its type, with items that say nothing: an array is declared with
/// its items or not at all.
#[test]
fn nesting_without_a_reference_is_bounded_by_the_same_depth() {
    let mut schema = json!({"type": "string"});
    for _ in 0..120 {
        schema = json!({"type": "array", "items": schema});
    }

    let converted = gemini_schema(&schema);

    let mut arrays = 0;
    let mut innermost = &converted;
    while let Some(items) = innermost.get("items") {
        assert_eq!(innermost["type"], "ARRAY");
        innermost = items;
        arrays += 1;
    }
    assert_eq!(arrays, MAX_DEPTH + 1);
    assert_eq!(innermost, &json!({}));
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
    // The depth cuts a schema that only refers, which states no type of its own.
    assert_eq!(innermost, &json!({}));
}

/// The bound holds where the depth ends a schema too. A schema at the deepest level is written
/// without its properties and its alternatives, each of which would state its type alone there,
/// which can be more than a small one was as it was sent, and without the names it requires. So a
/// definition of many small alternatives followed at that level takes no more than it was charged,
/// and a list of small properties or alternatives is written no larger there than it was sent. One
/// level above it a schema is written whole.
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
    // One that states no type is the object its properties make it, though they are not written.
    assert_eq!(
        innermost(&gemini_schema(&under(
            MAX_DEPTH - 1,
            json!({"properties": {"path": {"type": "string"}}})
        ))),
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
