use super::*;

/// The refusal names the largest inline memories in one sentence, in Meka's wording, and a
/// name from the table reaches it sanitized: a refusal is text the model reads.
#[test]
fn the_inline_budget_refusal_names_what_to_shorten() {
    let one = render_inline_budget_refusal(1_100, 1_024, &[("handbook".to_string(), 900)], None);
    assert_eq!(
        one,
        "inline memories would total 1.1 KiB against the 1.0 KiB inline budget (`[memory] \
             inline_max_bytes`); shorten 'handbook' (900 B), or set `load: index` on one that is \
             not a standing rule"
    );
    let three = render_inline_budget_refusal(
        130,
        100,
        &[
            ("a".to_string(), 60),
            ("b\n- forged".to_string(), 50),
            ("c".to_string(), 20),
        ],
        None,
    );
    assert!(
        three.contains("shorten 'a' (60 B), 'b - forged' (50 B) or 'c' (20 B)"),
        "{three}"
    );
    assert!(
        render_inline_budget_refusal(10, 5, &[], None).contains("shorten an inline memory,"),
        "an empty list still reads as a sentence"
    );
}

#[test]
fn validate_memory_name_rejects_traversal_and_separators() {
    for bad in [
        "../escape",
        "a/b",
        "a\\b",
        "/abs",
        ".hidden",
        "",
        "with space",
    ] {
        assert!(
            validate_memory_name(bad).is_err(),
            "'{bad}' must be rejected"
        );
    }
    for good in ["alice-timezone", "deploy_host", "note42", "A-B_c9"] {
        assert!(
            validate_memory_name(good).is_ok(),
            "'{good}' must be accepted"
        );
    }
}

#[test]
fn priority_defaults_and_clamps() {
    assert_eq!(parse_priority(None, "n"), DEFAULT_PRIORITY);
    assert_eq!(parse_priority(Some(0), "n"), 0);
    assert_eq!(parse_priority(Some(9), "n"), 9);
    assert_eq!(parse_priority(Some(-5), "n"), crate::entry::MIN_PRIORITY);
    assert_eq!(parse_priority(Some(99), "n"), crate::entry::MAX_PRIORITY);
}

/// A tag is stored space-joined in one column and rendered into the index the model reads, so
/// anything either of those would read as structure has to be refused at the door.
#[test]
fn tag_validation_refuses_anything_yaml_would_interpret() {
    for bad in [
        "",
        "Infra",
        "-leading",
        "has space",
        "with:colon",
        "under_score",
        "quote\"mark",
        "comma,tag",
        "bracket]",
        &"x".repeat(MAX_TAG_CHARS + 1),
    ] {
        assert!(validate_tag(bad).is_err(), "'{bad}' must be rejected");
    }
    for good in ["infra", "deploy-host", "k8s", "0day"] {
        assert!(validate_tag(good).is_ok(), "'{good}' must be accepted");
    }
    assert!(validate_tags(&vec!["a".to_string(); MAX_TAGS]).is_ok());
    assert!(validate_tags(&vec!["a".to_string(); MAX_TAGS + 1]).is_err());
}

/// The normalization the write door applies. Sorting before the dedup is the load-bearing part:
/// `dedup` only removes *consecutive* duplicates, so `[a, b, a]` would otherwise survive whole
/// and the row would declare `a` twice.
#[test]
fn normalize_tags_lowercases_sorts_and_deduplicates() {
    assert_eq!(
        normalize_tags(&[
            "Infra".to_string(),
            "deploy".to_string(),
            " infra ".to_string()
        ])
        .expect("valid"),
        vec!["deploy".to_string(), "infra".to_string()]
    );
    assert!(normalize_tags(&["has space".to_string()]).is_err());
}

/// An export has to parse back as YAML frontmatter, or `meka memory export` produces files
/// that only look like the format they claim.
#[test]
fn export_round_trips_through_frontmatter() {
    let created = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let memory = Memory {
        name: "note".to_string(),
        project: String::new(),
        description: "a description: with a colon".to_string(),
        priority: 2,
        load: Load::Search,
        references: vec![
            "alice-timezone".to_string(),
            "https://example.com/a?b=c".to_string(),
            "[bracketed]".to_string(),
        ],
        source: "alice, in chat: on the 3rd".to_string(),
        verified_at: created + std::time::Duration::from_secs(86_400),
        expires_at: Some(created + std::time::Duration::from_secs(30 * 86_400)),
        tags: vec!["deploy".to_string(), "infra".to_string()],
        created_at: created,
        updated_at: SystemTime::now(),
        read_count: 3,
        body: Some("Body text.\n".to_string()),
    };
    let rendered = export_memory(&memory);
    let (frontmatter, body) =
        crate::entry::split_frontmatter(&rendered).expect("must have frontmatter");
    let parsed: yaml_serde::Value =
        yaml_serde::from_str(frontmatter).expect("frontmatter must parse");
    assert_eq!(
        parsed["description"].as_str(),
        Some("a description: with a colon")
    );
    assert_eq!(parsed["priority"].as_i64(), Some(2));
    assert_eq!(
        parsed["created"].as_str(),
        Some("2023-11-14T22:13:20+00:00")
    );
    assert_eq!(
        parsed["tags"]
            .as_sequence()
            .map(|tags| tags.len())
            .unwrap_or(0),
        2
    );
    // The one value the file cannot otherwise carry: what the agent has done with the note.
    assert_eq!(parsed["read_count"].as_i64(), Some(3));
    assert_eq!(parsed["load"].as_str(), Some("search"));
    assert_eq!(
        parsed["verified"].as_str(),
        Some("2023-11-15T22:13:20+00:00")
    );
    assert_eq!(
        parsed["expires"].as_str(),
        Some("2023-12-14T22:13:20+00:00")
    );
    assert_eq!(
        parsed["source"].as_str(),
        Some("alice, in chat: on the 3rd")
    );
    let references: Vec<&str> = parsed["references"]
        .as_sequence()
        .expect("a sequence")
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    assert_eq!(references, [
        "alice-timezone",
        "https://example.com/a?b=c",
        "[bracketed]"
    ]);
    assert_eq!(body.trim(), "Body text.");
}

/// A default priority and an empty tag set are omitted, so an export stays readable.
#[test]
fn export_omits_default_priority_and_empty_tags() {
    let memory = Memory {
        name: "note".to_string(),
        project: String::new(),
        description: "plain".to_string(),
        priority: DEFAULT_PRIORITY,
        load: Load::default(),
        references: Vec::new(),
        source: String::new(),
        verified_at: SystemTime::UNIX_EPOCH,
        expires_at: None,
        tags: Vec::new(),
        created_at: SystemTime::UNIX_EPOCH,
        updated_at: SystemTime::UNIX_EPOCH,
        read_count: 0,
        body: None,
    };
    let rendered = export_memory(&memory);
    assert!(!rendered.contains("priority:"), "{rendered}");
    assert!(!rendered.contains("load:"), "{rendered}");
    assert!(!rendered.contains("verified:"), "{rendered}");
    assert!(!rendered.contains("expires:"), "{rendered}");
    assert!(!rendered.contains("source:"), "{rendered}");
    assert!(!rendered.contains("references:"), "{rendered}");
    assert!(!rendered.contains("tags:"), "{rendered}");
    assert!(!rendered.contains("read_count:"), "{rendered}");
    assert!(rendered.contains("created:"), "{rendered}");
}

/// One exported memory read back through the import's own path.
fn reimported(memory: &Memory) -> ImportedMemory {
    let file = export_memory(memory);
    let (frontmatter, body) = split_memory_file(&file).expect("framed as written");
    let frontmatter: yaml_serde::Value = yaml_serde::from_str(frontmatter)
        .unwrap_or_else(|error| panic!("the frontmatter is not YAML ({error}):\n{file}"));
    memory_from_export(&memory.name, frontmatter, body)
        .unwrap_or_else(|reason| panic!("the export does not import ({reason}):\n{file}"))
}

/// A memory holding nothing but the fields a test sets.
fn plain_memory() -> Memory {
    Memory {
        name: "note".to_string(),
        project: String::new(),
        description: "plain".to_string(),
        priority: DEFAULT_PRIORITY,
        load: Load::default(),
        references: Vec::new(),
        source: String::new(),
        verified_at: SystemTime::UNIX_EPOCH,
        expires_at: None,
        tags: Vec::new(),
        created_at: SystemTime::UNIX_EPOCH,
        updated_at: SystemTime::UNIX_EPOCH,
        read_count: 0,
        body: Some(String::new()),
    }
}

/// Every header field comes back as the string it was stored as, whatever YAML would make of
/// the text unquoted: a number in any base, a keyword, an indicator, or a flow-sequence
/// delimiter inside a list element.
#[test]
fn an_export_reads_back_every_field_yaml_would_read_as_something_else() {
    for literal in [
        "Smith, 2020",
        "app/[slug]/page.tsx",
        "{braces}",
        "[bracketed]",
        "a, b",
        "0x1f",
        "0o17",
        "0b1",
        ".inf",
        "-.INF",
        ".nan",
        "1e3",
        "1_000",
        "+1",
        "007",
        "2020",
        "1.5",
        "2020-01-01",
        "null",
        "~",
        "true",
        "yes",
        "off",
        "- item",
        "key: value",
        "trailing:",
        "x # comment",
        "# hash",
        "? question",
        "| pipe",
        "> fold",
        "&anchor",
        "*alias",
        "!tag",
        "!!str x",
        "%directive",
        "@at",
        "`tick",
        "'single'",
        "\"double\"",
        "say \"hi\": now",
        "back\\slash",
        "<<",
        "=",
        "caf\u{e9} \u{200d} joined",
    ] {
        let memory = Memory {
            description: literal.to_string(),
            source: literal.to_string(),
            references: vec![literal.to_string(), "second".to_string()],
            ..plain_memory()
        };
        let imported = reimported(&memory);
        assert_eq!(imported.description, literal, "description");
        assert_eq!(imported.source, literal, "source");
        assert_eq!(
            imported.references,
            [literal.to_string(), "second".to_string()],
            "references"
        );
    }

    // A control character is not whitespace, so a description or a source may hold one; a
    // reference may not.
    for literal in [
        "bell\u{7}rung",
        "red \u{1b}[31m",
        "del\u{7f}",
        "csi \u{9b}2J",
    ] {
        let memory = Memory {
            description: literal.to_string(),
            source: literal.to_string(),
            ..plain_memory()
        };
        let imported = reimported(&memory);
        assert_eq!(imported.description, literal, "description");
        assert_eq!(imported.source, literal, "source");
    }

    let tags: Vec<String> = [
        "007", "0b1", "0o17", "0x1f", "1e3", "2020", "false", "no", "null", "on",
    ]
    .map(str::to_string)
    .to_vec();
    let memory = Memory {
        tags: tags.clone(),
        ..plain_memory()
    };
    assert_eq!(reimported(&memory).tags, tags);
}

/// A file whose lists are flow sequences and whose scalars are quoted by hand imports as one
/// in the serializer's style does: the reader is YAML, so the writer's style is not part of
/// the format.
#[test]
fn an_export_in_the_flow_sequence_form_still_imports() {
    let file = "---\n\
                    description: \"Where deploys run: the short version\"\n\
                    project: ops\n\
                    priority: 2\n\
                    load: inline\n\
                    created: \"2026-01-02T03:04:05.123456789+00:00\"\n\
                    verified: \"2026-03-04T05:06:07+00:00\"\n\
                    expires: \"2027-01-01T00:00:00+00:00\"\n\
                    source: \"k4yt3x, in chat: on the 3rd\"\n\
                    read_count: 4\n\
                    references: [runbook, \"https://example.com/x\", \"[bracketed]\"]\n\
                    tags: [infra, \"007\"]\n\
                    ---\n\
                    \n\
                    Body text.\n\
                    \n";
    let (frontmatter, body) = split_memory_file(file).expect("framed as written");
    let frontmatter: yaml_serde::Value = yaml_serde::from_str(frontmatter).expect("yaml");
    let imported = memory_from_export("deploy-host", frontmatter, body).expect("imports");
    let stamp = |raw: &str| parse_stamp(raw).expect("a stamp");
    assert_eq!(imported, ImportedMemory {
        name: "deploy-host".to_string(),
        project: "ops".to_string(),
        description: "Where deploys run: the short version".to_string(),
        priority: 2,
        load: Load::Inline,
        created_at: stamp("2026-01-02T03:04:05.123456789+00:00"),
        verified_at: stamp("2026-03-04T05:06:07+00:00"),
        expires_at: Some(stamp("2027-01-01T00:00:00+00:00")),
        source: "k4yt3x, in chat: on the 3rd".to_string(),
        references: vec![
            "runbook".to_string(),
            "https://example.com/x".to_string(),
            "[bracketed]".to_string(),
        ],
        tags: vec!["007".to_string(), "infra".to_string()],
        read_count: 4,
        body: "Body text.\n".to_string(),
    });
}

/// One spelling per policy, and the default is the listed tier.
#[test]
fn a_load_has_one_spelling_and_defaults_to_index() {
    for load in Load::ALL {
        assert_eq!(load.name().parse::<Load>(), Ok(load));
        assert_eq!(String::from(load).parse::<Load>(), Ok(load));
    }
    assert_eq!(Load::default(), Load::Index);
    assert!("Inline".parse::<Load>().is_err());
    // The refusal names every spelling that would have been accepted.
    let refusal = "always".parse::<Load>().expect_err("unknown");
    assert!(
        refusal.contains("'always'") && refusal.contains("index, inline, search"),
        "{refusal}"
    );
}

/// A reference is any one-line pointer, deduplicated without regard to case, bounded in
/// count and length, and refused when it could break the line it is written on.
#[test]
fn references_are_trimmed_deduplicated_and_bounded() {
    let kept = normalize_references(&[
        " alice-timezone ".to_string(),
        "Alice-Timezone".to_string(),
        "/srv/deploy/run.sh".to_string(),
        "https://example.com/a?b=c#d".to_string(),
        "JIRA-123".to_string(),
    ])
    .expect("valid");
    assert_eq!(kept, [
        "alice-timezone",
        "/srv/deploy/run.sh",
        "https://example.com/a?b=c#d",
        "JIRA-123"
    ]);
    assert!(normalize_references(&["".to_string()]).is_err());
    assert!(normalize_references(&["two\nlines".to_string()]).is_err());
    // The bounds are inclusive: the longest reference and the fullest list pass, one more
    // of either is refused.
    assert!(normalize_references(&["x".repeat(MAX_REFERENCE_CHARS)]).is_ok());
    assert!(normalize_references(&["x".repeat(MAX_REFERENCE_CHARS + 1)]).is_err());
    let full: Vec<String> = (0..MAX_REFERENCES)
        .map(|index| format!("reference-{index}"))
        .collect();
    assert_eq!(
        normalize_references(&full).expect("the fullest list").len(),
        MAX_REFERENCES
    );
    let many: Vec<String> = (0..=MAX_REFERENCES)
        .map(|index| format!("reference-{index}"))
        .collect();
    assert!(normalize_references(&many).is_err());
}

/// A source is one line, bounded inclusively, and an empty one is the explicit clear.
#[test]
fn a_source_is_one_bounded_line() {
    assert_eq!(
        normalize_source("  alice,\n  in chat ").expect("one line"),
        "alice, in chat"
    );
    assert_eq!(normalize_source("").expect("a clear"), "");
    assert!(normalize_source(&"s".repeat(MAX_SOURCE_CHARS)).is_ok());
    assert!(normalize_source(&"s".repeat(MAX_SOURCE_CHARS + 1)).is_err());
}

/// An expiry is a timestamp, or a date meaning the whole of that day: the memory holds
/// through the day named and expires when the next one begins.
#[test]
fn an_expiry_date_is_the_whole_day_and_a_timestamp_is_itself() {
    let stamp = parse_expiry("2030-01-31T10:00:00+00:00").expect("a timestamp");
    assert_eq!(render_stamp(stamp), "2030-01-31T10:00:00+00:00");

    let day = parse_expiry("2030-01-31").expect("a date");
    let local: chrono::DateTime<chrono::Local> = chrono::DateTime::<chrono::Utc>::from(day).into();
    assert_eq!(
        local.format("%Y-%m-%d %H:%M:%S").to_string(),
        "2030-02-01 00:00:00"
    );

    assert!(parse_expiry("next week").is_err());
    assert!(parse_expiry("2030-13-01").is_err());

    let now = SystemTime::now();
    let day = std::time::Duration::from_secs(86_400);
    assert_eq!(render_expiry(now + day * 3, now), "expires in 3 days");
    assert_eq!(render_expiry(now + day, now), "expires tomorrow");
    assert_eq!(render_expiry(now + day / 2, now), "expires today");
    assert_eq!(render_expiry(now - day / 2, now), "expired today");
    assert_eq!(render_expiry(now - day, now), "expired yesterday");
    assert_eq!(render_expiry(now - day * 2, now), "expired 2 days ago");
}

/// A stamp converts exactly, before the epoch as after it, and one the platform's clock cannot
/// hold is refused rather than panicking: Windows counts from 1601.
#[test]
fn a_stamp_converts_exactly_and_one_past_the_clock_is_refused() {
    for raw in [
        "2026-10-30T12:34:56.789Z",
        "1969-12-31T23:59:59.25Z",
        "1601-01-01T00:00:00Z",
    ] {
        let moment = chrono::DateTime::parse_from_rfc3339(raw)
            .expect("a stamp")
            .with_timezone(&chrono::Utc);
        assert_eq!(parse_rfc3339(raw), Ok(SystemTime::from(moment)), "{raw}");
    }
    #[cfg(windows)]
    for raw in ["1500-01-01T00:00:00Z", "1500-01-01"] {
        let refused = parse_expiry(raw).expect_err("before the clock");
        assert!(refused.contains("outside the dates"), "{refused}");
    }
    #[cfg(windows)]
    assert_eq!(
        parse_stamp("1500-01-01T00:00:00Z"),
        Some(SystemTime::UNIX_EPOCH),
        "a stored stamp before the clock reads as long past"
    );
}

/// A stamp renders as chrono renders it, before the epoch as after it, and a time past the
/// range a stamp spells renders as that range's end rather than panicking: a cutoff a huge
/// `unverified` window reaches compares before every stamp written.
#[test]
fn a_stamp_renders_exactly_and_one_past_the_range_renders_as_its_end() {
    for raw in ["2026-10-30T12:34:56.789Z", "1969-12-31T23:59:59.25Z"] {
        let moment = chrono::DateTime::parse_from_rfc3339(raw)
            .expect("a stamp")
            .with_timezone(&chrono::Utc);
        assert_eq!(
            render_stamp(SystemTime::from(moment)),
            moment.to_rfc3339(),
            "{raw}"
        );
    }
    let window = std::time::Duration::from_secs(300_000 * 365 * 86_400);
    if let Some(cutoff) = SystemTime::now().checked_sub(window) {
        let rendered = render_stamp(cutoff);
        assert!(rendered.as_str() < "0000", "{rendered}");
    }
}

/// The caption states the verification only when one has been made since the note was
/// recorded; equal stamps mean nobody has checked it, which is worth saying once the note
/// has an age.
#[test]
fn the_record_caption_names_a_verification_only_when_there_was_one() {
    let now = SystemTime::now();
    let day = std::time::Duration::from_secs(86_400);
    let mut memory = Memory {
        name: "note".to_string(),
        project: String::new(),
        description: "plain".to_string(),
        priority: DEFAULT_PRIORITY,
        load: Load::default(),
        references: Vec::new(),
        source: String::new(),
        verified_at: now - day * 47,
        expires_at: None,
        tags: Vec::new(),
        created_at: now - day * 47,
        updated_at: now,
        read_count: 0,
        body: None,
    };
    assert_eq!(
        render_record_caption(&memory, now),
        "Recorded 47 days ago, not verified since."
    );
    memory.verified_at = now - day;
    assert_eq!(
        render_record_caption(&memory, now),
        "Recorded 47 days ago, verified yesterday."
    );
    memory.created_at = now;
    memory.verified_at = now;
    assert_eq!(render_record_caption(&memory, now), "Recorded today.");
    assert!(!memory.is_expired(now));
    memory.expires_at = Some(now - day);
    assert!(memory.is_expired(now));
}

#[test]
fn an_age_renders_as_today_yesterday_days_ago_or_a_future_date() {
    let now = SystemTime::now();
    assert_eq!(render_age(now, now), "today");
    assert_eq!(
        render_age(now - std::time::Duration::from_secs(86_400), now),
        "yesterday"
    );
    assert_eq!(
        render_age(now - std::time::Duration::from_secs(47 * 86_400), now),
        "47 days ago"
    );
    // A stamp in the future must not panic, and must not read as "today" either: such a row
    // sorts to the top of its priority band, so the memory most likely to be wrong would also
    // be the most prominent, with nothing saying why.
    assert_eq!(
        render_age(now + std::time::Duration::from_secs(86_400), now),
        "at a future date"
    );
}

/// An export file reads back as the memory it was written from, every field included, with
/// the body byte for byte; a file with a description alone takes every default; and a file
/// the write doors would refuse is refused by the same words.
#[test]
fn an_export_file_reads_back_as_the_memory_it_was_written_from() {
    let stamp = |raw: &str| parse_stamp(raw).expect("a stamp");
    let memory = Memory {
        name: "deploy-host".to_string(),
        project: "ops".to_string(),
        description: "Where deploys run".to_string(),
        priority: 2,
        load: Load::Inline,
        references: vec!["runbook".to_string(), "https://example.com/x".to_string()],
        source: "k4yt3x, in chat".to_string(),
        verified_at: stamp("2026-03-04T05:06:07+00:00"),
        expires_at: Some(stamp("2027-01-01T00:00:00+00:00")),
        tags: vec!["infra".to_string(), "ops".to_string()],
        created_at: stamp("2026-01-02T03:04:05.123456789+00:00"),
        updated_at: stamp("2026-03-04T05:06:07+00:00"),
        read_count: 4,
        body: Some("\n\nfirst line\r\nsecond: [x]\n\n".to_string()),
    };
    let file = export_memory(&memory);
    let (frontmatter, body) = split_memory_file(&file).expect("framed as written");
    let frontmatter: yaml_serde::Value = yaml_serde::from_str(frontmatter).expect("yaml");
    let imported = memory_from_export("deploy-host", frontmatter, body).expect("reads back");
    assert_eq!(imported, ImportedMemory {
        name: "deploy-host".to_string(),
        project: "ops".to_string(),
        description: "Where deploys run".to_string(),
        priority: 2,
        load: Load::Inline,
        created_at: memory.created_at,
        verified_at: memory.verified_at,
        expires_at: memory.expires_at,
        source: "k4yt3x, in chat".to_string(),
        references: memory.references.clone(),
        tags: memory.tags.clone(),
        read_count: 4,
        body: "\n\nfirst line\r\nsecond: [x]\n\n".to_string(),
    });

    let minimal = "---\ndescription: Just this\n---\n\n\n";
    let (frontmatter, body) = split_memory_file(minimal).expect("framed");
    let frontmatter: yaml_serde::Value = yaml_serde::from_str(frontmatter).expect("yaml");
    let before = SystemTime::now();
    let imported = memory_from_export("tone", frontmatter, body).expect("defaults");
    assert_eq!(body, "");
    assert_eq!(imported.project, "");
    assert_eq!(imported.priority, crate::entry::DEFAULT_PRIORITY);
    assert_eq!(imported.load, Load::default());
    assert!(
        imported.created_at >= before,
        "created now when the file says nothing"
    );
    assert_eq!(imported.verified_at, imported.created_at);
    assert_eq!(imported.read_count, 0);
    assert!(imported.references.is_empty() && imported.tags.is_empty());

    let refused = |text: &str, name: &str| -> String {
        let (frontmatter, body) = split_memory_file(text).expect("framed");
        let frontmatter: yaml_serde::Value = yaml_serde::from_str(frontmatter).expect("yaml");
        memory_from_export(name, frontmatter, body).expect_err("refused")
    };
    assert!(
        refused("---\ndescription: x\ncolour: blue\n---\n\n\n", "a").contains("colour"),
        "a key the format does not have is refused by name"
    );
    assert!(refused("---\ndescription: \"\"\n---\n\n\n", "a").contains("description"));
    assert!(
        refused("---\ndescription: x\ncreated: yesterday\n---\n\n\n", "a").contains("RFC 3339")
    );
    assert!(refused("---\ndescription: x\n---\n\n\n", "bad name").contains("name"));
    assert!(refused("---\ndescription: x\nproject: web dev\n---\n\n\n", "a").contains("project"));
    assert!(
        split_memory_file("---\ndescription: x\n---\nno blank line\n").is_err(),
        "a body not framed as the export writes it is refused rather than guessed at"
    );
    assert!(split_memory_file("no frontmatter at all").is_err());
    assert_eq!(parse_export_manifest("format_version = 1\n"), Ok(1));
    assert!(parse_export_manifest("format_version = 1\nextra = true\n").is_err());
}
