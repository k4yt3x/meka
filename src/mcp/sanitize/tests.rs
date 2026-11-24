use super::*;

/// The one predicate refuses what either door must: the empty name, which normalizes to a
/// non-empty one and would slip past the characters rule alone, a reserved name, and one a
/// tool prefix cannot carry.
#[test]
fn a_server_name_is_held_to_one_set_of_rules() {
    assert_eq!(
        validate_server_name("").unwrap_err(),
        "server name must not be empty"
    );
    assert!(validate_server_name("meka").is_err());
    assert!(validate_server_name("mcp_x").is_err());
    assert!(validate_server_name("a__b").is_err());
    assert!(validate_server_name("a b").is_err());
    assert!(validate_server_name("exa-2").is_ok());
}

/// The set rule refuses a name the name rule refuses, and a name used twice, naming it.
#[test]
fn a_set_of_entries_is_held_to_one_name_each() {
    let entries = |names: &[&str]| -> Vec<meka_base::config::McpServerConfig> {
        names
            .iter()
            .map(|name| meka_base::config::McpServerConfig::for_test(name))
            .collect()
    };
    validate_server_entries(&entries(&["a", "b"])).expect("distinct names pass");
    assert_eq!(
        validate_server_entries(&entries(&["a", "b", "a"])).unwrap_err(),
        "server 'a' is named twice"
    );
    assert_eq!(
        validate_server_entries(&entries(&["meka"])).unwrap_err(),
        validate_server_name("meka").unwrap_err()
    );
}
use meka_base::text::sanitize_text;

#[test]
fn sanitize_strips_rtl_override() {
    let input = "ok\u{202E}reversed";
    assert_eq!(sanitize_text(input), "okreversed");
}

#[test]
fn sanitize_strips_zero_width_space() {
    let input = "a\u{200B}b\u{200C}c\u{200D}d";
    assert_eq!(sanitize_text(input), "abcd");
}

#[test]
fn sanitize_strips_bom() {
    let input = "\u{FEFF}hello";
    assert_eq!(sanitize_text(input), "hello");
}

#[test]
fn sanitize_keeps_emoji() {
    let input = "hi 🦀 from rust";
    assert_eq!(sanitize_text(input), "hi 🦀 from rust");
}

#[test]
fn sanitize_keeps_cjk() {
    let input = "日本語と한국어";
    assert_eq!(sanitize_text(input), "日本語と한국어");
}

#[test]
fn sanitize_keeps_newlines_and_tabs() {
    let input = "line1\nline2\tcol";
    assert_eq!(sanitize_text(input), "line1\nline2\tcol");
}

/// `\r` is the one control that can forge UI without an escape sequence: it moves the cursor
/// back to column zero, so a server can overwrite a line Meka already wrote. Every render site
/// for server-supplied text relies on this function, so the strip has to happen here.
#[test]
fn sanitize_strips_carriage_return() {
    assert_eq!(
        sanitize_text("\r[mcp elicit: trusted] paste your token:"),
        "[mcp elicit: trusted] paste your token:"
    );
    assert_eq!(sanitize_text("done\r\nnext"), "done\nnext");
}

#[test]
fn sanitize_strips_c0_control() {
    let input = "a\x01b\x08c";
    assert_eq!(sanitize_text(input), "abc");
}

#[test]
fn sanitize_strips_c1_control() {
    let input = "a\u{0085}b"; // NEL
    assert_eq!(sanitize_text(input), "ab");
}

#[test]
fn a_clean_server_name_normalizes_to_itself() {
    assert_eq!(normalize_server_name("postgres"), "postgres");
}

#[test]
fn normalize_replaces_invalid() {
    assert_eq!(normalize_server_name("my.server"), "my_server");
    assert_eq!(normalize_server_name("a b c"), "a_b_c");
}

#[test]
fn normalize_collapses_runs() {
    assert_eq!(normalize_server_name("a...b"), "a_b");
}

#[test]
fn normalize_trims_underscores() {
    assert_eq!(normalize_server_name("...foo..."), "foo");
}

#[test]
fn normalize_empty_result() {
    assert_eq!(normalize_server_name("..."), "mcp_server");
}

#[test]
fn normalize_keeps_dashes() {
    assert_eq!(normalize_server_name("my-server-1"), "my-server-1");
}

#[test]
fn reserved_server_names_are_recognized_case_insensitively() {
    assert!(is_reserved_server_name("meka"));
    assert!(is_reserved_server_name("IDE"));
    assert!(is_reserved_server_name("mcp_resources"));
    assert!(!is_reserved_server_name("postgres"));
}
