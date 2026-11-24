use base64::Engine;
use image::ImageFormat;
use meka_base::image::{MAX_IMAGE_RAW_BYTES, testing::synthesize_image_bytes};

use super::*;

#[test]
fn truncate_string_cuts_only_what_exceeds_the_limit() {
    assert_eq!(truncate_string("hello", 10), "hello");
    assert_eq!(truncate_string("hello world", 5), "hello");
}

#[test]
fn compile_user_regex_rejects_oversized() {
    // Pattern that compiles to a gigantic automaton; must be rejected by the size limit rather
    // than consume host memory.
    let result = compile_user_regex("a{10000000}", "tool_for_test");
    assert!(result.is_err(), "oversized pattern should be rejected");
}

#[test]
fn compile_user_regex_accepts_normal_pattern() {
    let re = compile_user_regex(r"\d+", "tool_for_test").expect("normal pattern compiles");
    assert!(re.is_match("abc 123"));
}

#[test]
fn compile_user_regex_rejects_invalid_syntax() {
    let result = compile_user_regex("[invalid", "tool_for_test");
    assert!(result.is_err());
}

#[tokio::test]
async fn canonicalize_for_tool_resolves_existing() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("a.txt");
    std::fs::write(&file_path, "x").expect("write");

    let canonical = canonicalize_for_tool("tool_for_test", &file_path)
        .await
        .expect("canonicalize");
    assert_eq!(
        canonical,
        meka_base::workspace::canonical_for_test(&file_path)
    );
    // And specifically not the raw spelling: every other door in the tree normalizes, so one
    // that did not would hand back a key nothing else could match.
    assert!(
        !canonical.to_string_lossy().starts_with(r"\\?\"),
        "the verbatim prefix must not survive: {}",
        canonical.display()
    );
}

#[tokio::test]
async fn canonicalize_for_tool_errors_on_missing() {
    let result = canonicalize_for_tool(
        "tool_for_test",
        std::path::Path::new("/this/path/definitely/does/not/exist-xyzzy"),
    )
    .await;
    let error = result.expect_err("missing path should error");
    let message = error.to_string();
    assert!(
        message.contains("failed to resolve path"),
        "unexpected error message: {message}",
    );
}

#[test]
fn walk_budget_allows_work_within_budget() {
    let budget = WalkBudget::new(CancellationToken::new());
    assert!(budget.check().is_none());
}

#[test]
fn walk_budget_stops_on_expired_deadline() {
    let budget = WalkBudget::with_budget(CancellationToken::new(), Duration::from_secs(0));
    assert_eq!(budget.check(), Some(WalkStop::TimedOut));
}

#[test]
fn walk_budget_reports_cancellation_before_timeout() {
    // Both conditions hold; cancellation is the more specific answer and maps to
    // `MekaError::Interrupted` rather than a partial result.
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let budget = WalkBudget::with_budget(cancellation, Duration::from_secs(0));
    assert_eq!(budget.check(), Some(WalkStop::Canceled));
}

#[test]
fn walk_budget_reports_its_own_budget() {
    let budget = WalkBudget::with_budget(CancellationToken::new(), Duration::from_secs(5));
    assert_eq!(budget.budget_secs(), 5);
}

/// A boolean parameter is `true`, `false` or not given; a string spelling one is refused by
/// name rather than read as false.
#[test]
fn a_boolean_parameter_is_a_boolean_or_nothing() {
    let input = serde_json::json!({"yes": true, "no": false, "spelled": "true", "gone": null});
    assert_eq!(
        optional_bool(&input, "yes", "a_tool").expect("a bool"),
        Some(true)
    );
    assert_eq!(
        optional_bool(&input, "no", "a_tool").expect("a bool"),
        Some(false)
    );
    assert_eq!(
        optional_bool(&input, "gone", "a_tool").expect("not given"),
        None
    );
    assert_eq!(
        optional_bool(&input, "missing", "a_tool").expect("not given"),
        None
    );
    let refused = optional_bool(&input, "spelled", "a_tool").expect_err("a string");
    assert!(
        refused
            .to_string()
            .contains("'spelled' must be true or false"),
        "{refused}"
    );
}

/// A number parameter is an integer of its type or not given, `2.0` being the integer JSON
/// Schema says it is: a quoted number, a fraction, or a negative where only a count makes sense
/// is refused naming the field rather than read as absent, since absent is the default the call
/// did not ask for.
#[test]
fn a_number_parameter_is_an_integer_or_nothing() {
    let input = serde_json::json!({
        "zero": 0,
        "negative": -1,
        "quoted": "0",
        "fraction": 2.5,
        "integral": 2.0,
        "gone": null,
    });
    assert_eq!(
        optional_u64(&input, "zero", "a_tool").expect("a count"),
        Some(0)
    );
    assert_eq!(
        optional_u64(&input, "integral", "a_tool").expect("2.0 is the integer 2"),
        Some(2)
    );
    assert_eq!(
        optional_i64(&input, "integral", "a_tool").expect("2.0 is the integer 2"),
        Some(2)
    );
    assert_eq!(
        optional_count(&input, "zero", "a_tool").expect("a count"),
        Some(0)
    );
    assert_eq!(
        optional_i64(&input, "negative", "a_tool").expect("signed"),
        Some(-1)
    );
    for key in ["gone", "missing"] {
        assert_eq!(
            optional_u64(&input, key, "a_tool").expect("not given"),
            None
        );
        assert_eq!(
            optional_i64(&input, key, "a_tool").expect("not given"),
            None
        );
    }
    for key in ["negative", "quoted", "fraction"] {
        let refused = optional_u64(&input, key, "a_tool").expect_err("not a count");
        assert!(
            refused.to_string().contains(&format!("'{key}'")),
            "{refused}"
        );
    }
    for key in ["quoted", "fraction"] {
        let refused = optional_i64(&input, key, "a_tool").expect_err("not an integer");
        assert!(
            refused.to_string().contains(&format!("'{key}'")),
            "{refused}"
        );
    }
}

/// Every string parameter is read by one rule: absent, `null` and blank are "not given",
/// which is missing for a required field and omitted for an optional one; a value of another
/// type is refused naming the field, never read as absent, since for a restriction absent is
/// the dangerous direction (`permission: 0` would inherit the parent's level). The value comes
/// back as sent, and only the fields that opt out by name keep a blank.
#[test]
fn string_parameters_are_read_by_one_rule() {
    let input = serde_json::json!({
        "number": 0,
        "flag": true,
        "good": " read ",
        "blank": "   ",
        "empty": "",
        "explicit_null": null,
    });
    for key in ["number", "flag"] {
        for error in [
            optional_str(&input, key, "a_tool").expect_err("a non-string is refused"),
            optional_str_allowing_empty(&input, key, "a_tool").expect_err("refused"),
            require_str(&input, key, "a_tool").expect_err("refused"),
            require_str_allowing_empty(&input, key, "a_tool").expect_err("refused"),
        ] {
            assert!(error.to_string().contains(key), "{error}");
            assert!(error.to_string().contains("must be a string"), "{error}");
        }
    }
    assert_eq!(
        optional_str(&input, "good", "a_tool").expect("a string"),
        Some(" read "),
        "the value is handed back as sent"
    );
    assert_eq!(
        require_str(&input, "good", "a_tool").expect("a string"),
        " read "
    );
    for key in ["missing", "blank", "empty", "explicit_null"] {
        assert_eq!(
            optional_str(&input, key, "a_tool").expect("not given"),
            None
        );
        let error = require_str(&input, key, "a_tool").expect_err("missing");
        assert!(error.to_string().contains("missing or blank"), "{error}");
    }
    assert_eq!(
        optional_str_allowing_empty(&input, "empty", "a_tool").expect("a value"),
        Some(""),
        "a field that opts out keeps its blank"
    );
    assert_eq!(
        require_str_allowing_empty(&input, "empty", "a_tool").expect("a value"),
        ""
    );
    assert_eq!(
        optional_str_allowing_empty(&input, "explicit_null", "a_tool").expect("not given"),
        None
    );
}

/// A list field takes a list, one bare string, or nothing, and blank is nothing here too, as
/// a field and as an entry; an entry of another type is refused rather than dropped, and an
/// empty list stays a list.
#[test]
fn a_list_field_takes_a_list_a_string_or_nothing() {
    let input = serde_json::json!({
        "list": ["a", " ", "b"],
        "one": "a",
        "blank": " ",
        "none": [],
        "mixed": ["a", 1],
        "number": 1,
    });
    assert_eq!(
        string_or_list(&input, "list", "a_tool").expect("a list"),
        Some(vec!["a".to_string(), "b".to_string()])
    );
    assert_eq!(
        string_or_list(&input, "one", "a_tool").expect("one"),
        Some(vec!["a".to_string()])
    );
    assert_eq!(
        string_or_list(&input, "none", "a_tool").expect("an empty list"),
        Some(Vec::new())
    );
    for key in ["blank", "missing"] {
        assert_eq!(
            string_or_list(&input, key, "a_tool").expect("nothing"),
            None
        );
    }
    for key in ["mixed", "number"] {
        let error = string_or_list(&input, key, "a_tool").expect_err("refused");
        assert!(error.to_string().contains(key), "{error}");
    }
}

#[test]
fn redirects_to_scratchpad_needs_a_non_empty_scratchpad_name() {
    assert!(redirects_to_scratchpad(
        &serde_json::json!({ "scratchpad": "img" })
    ));
    assert!(!redirects_to_scratchpad(
        &serde_json::json!({ "scratchpad": "" })
    ));
    assert!(!redirects_to_scratchpad(
        &serde_json::json!({ "scratchpad": "  " })
    ));
    assert!(!redirects_to_scratchpad(&serde_json::json!({})));
    assert!(!redirects_to_scratchpad(
        &serde_json::json!({ "from_scratchpad": "img" })
    ));
}

/// A blank string names nothing, so it is refused the way a missing field is. Two copies of
/// this function disagreed on it, and the lenient one let `file_edit` accept an empty
/// `old_string`.
#[test]
fn a_blank_string_is_a_missing_parameter() {
    let input = serde_json::json!({"path": "  ", "content": ""});
    assert!(require_str(&input, "path", "t").is_err());
    assert!(require_str(&input, "absent", "t").is_err());
    assert_eq!(
        require_str_allowing_empty(&input, "content", "t").expect("empty content is content"),
        ""
    );
}

#[test]
fn build_image_tool_output_pass_through_png() {
    let png = synthesize_image_bytes(ImageFormat::Png);
    let output = build_image_tool_output(
        "Image fetched from https://example.com/a.png",
        ImageHandling::PassThrough(ImageFormat::Png),
        &png,
    );
    assert!(!output.is_error);
    assert_eq!(output.content.len(), 2);
    match &output.content[0] {
        ToolResultContent::ImageCaption { caption } => {
            assert!(caption.contains("https://example.com/a.png"));
        }
        _ => panic!("first block should be the caption"),
    }
    match &output.content[1] {
        ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(source.base64_data().expect("inline bytes"))
                .expect("valid base64");
            assert_eq!(decoded, png);
        }
        _ => panic!("second block should be Image"),
    }
}

#[test]
fn build_image_tool_output_oversized_returns_error() {
    let bytes = vec![0u8; MAX_IMAGE_RAW_BYTES + 1];
    let output = build_image_tool_output(
        "Image fetched from https://example.com/big.png",
        ImageHandling::PassThrough(ImageFormat::Png),
        &bytes,
    );
    assert!(output.is_error);
    let text = match &output.content[0] {
        ToolResultContent::Text { text } => text.clone(),
        _ => panic!("expected Text block"),
    };
    assert!(text.contains("too large"));
    assert!(text.contains("big.png"));
}

#[test]
fn build_image_tool_output_converts_tiff_to_png() {
    let tiff = synthesize_image_bytes(ImageFormat::Tiff);
    let output = build_image_tool_output(
        "rendered image",
        ImageHandling::Convert(ImageFormat::Tiff),
        &tiff,
    );
    assert!(!output.is_error);
    match &output.content[1] {
        ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
        }
        _ => panic!("expected Image block"),
    }
}
