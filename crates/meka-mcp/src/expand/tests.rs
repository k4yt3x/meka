use super::*;

fn fixed<'a>(map: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |name: &str| {
        map.iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    }
}

#[test]
fn a_set_variable_expands_in_place() {
    let expansion = expand_env_vars("hello ${FOO} world", fixed(&[("FOO", "bar")]));
    assert_eq!(expansion.text, "hello bar world");
    assert!(expansion.missing.is_empty() && expansion.malformed.is_empty());
}

#[test]
fn a_missing_variable_takes_its_default() {
    let expansion = expand_env_vars("${MISSING:-fallback}", fixed(&[]));
    assert_eq!(expansion.text, "fallback");
    assert!(expansion.missing.is_empty() && expansion.malformed.is_empty());
}

#[test]
fn keeps_literal_when_missing_and_no_default() {
    let expansion = expand_env_vars("x${MISSING}y", fixed(&[]));
    assert_eq!(expansion.text, "x${MISSING}y");
    assert_eq!(expansion.missing, vec!["MISSING".to_string()]);
    assert!(expansion.malformed.is_empty());
}

#[test]
fn preserves_colon_dash_in_default() {
    let expansion = expand_env_vars("${MISSING:-a:-b:-c}", fixed(&[]));
    assert_eq!(expansion.text, "a:-b:-c");
    assert!(expansion.missing.is_empty() && expansion.malformed.is_empty());
}

/// Left as written and reported as malformed rather than missing: nothing the environment
/// could supply satisfies it, and a caller that fails closed on a miss must fail closed on this
/// too, or a dropped `}` turns a credential's placeholder into the credential sent.
#[test]
fn an_unterminated_reference_is_malformed() {
    let expansion = expand_env_vars("tail ${ENDLESS", fixed(&[]));
    assert_eq!(expansion.text, "tail ${ENDLESS");
    assert!(expansion.missing.is_empty());
    assert_eq!(expansion.malformed, vec!["${ENDLESS".to_string()]);
}

/// A default that opens another reference is refused rather than cut at the inner `}`: read
/// as `${A:-${B}` plus a literal `}`, the text would expand to `${B}` with `B` never reported.
#[test]
fn a_default_that_opens_another_reference_is_malformed() {
    let expansion = expand_env_vars("${A:-${B}}", fixed(&[]));
    assert_eq!(expansion.text, "${A:-${B}}");
    assert!(expansion.missing.is_empty());
    assert_eq!(expansion.malformed, vec!["${A:-${B}".to_string()]);
}

#[test]
fn dollar_without_brace_is_passthrough() {
    let expansion = expand_env_vars("$FOO", fixed(&[("FOO", "bar")]));
    assert_eq!(expansion.text, "$FOO");
    assert!(expansion.missing.is_empty() && expansion.malformed.is_empty());
}

#[test]
fn empty_braces_are_malformed() {
    let expansion = expand_env_vars("${}", fixed(&[]));
    assert_eq!(expansion.text, "${}");
    assert_eq!(expansion.malformed, vec!["${}".to_string()]);
}

#[test]
fn multiple_vars_same_missing_dedup() {
    let expansion = expand_env_vars("${X} ${X} ${Y}", fixed(&[]));
    // Not deduped at this layer; the caller dedupes across fields.
    assert_eq!(expansion.missing, vec![
        "X".to_string(),
        "X".to_string(),
        "Y".to_string()
    ]);
}

#[test]
fn preserves_multibyte_utf8_outside_placeholders() {
    let expansion = expand_env_vars("café=${FOO} 日本語🦀", fixed(&[("FOO", "bar")]));
    assert_eq!(expansion.text, "café=bar 日本語🦀");
    assert!(expansion.missing.is_empty());
}

#[test]
fn preserves_multibyte_utf8_with_missing_var() {
    let expansion = expand_env_vars("ümlaut ${M} 末", fixed(&[]));
    assert_eq!(expansion.text, "ümlaut ${M} 末");
    assert_eq!(expansion.missing, vec!["M".to_string()]);
}

/// The walk over a whole server, rather than the substitution itself.
///
/// Uses names that are never set and the `:-default` form, so it exercises both directions
/// without touching the process environment, which the rest of the suite shares.
#[test]
fn the_walk_expands_every_field_and_reports_what_it_could_not_resolve() {
    let mut config: McpServerConfig = toml::from_str(
        r#"
name = "api"
transport = "http"
url = "https://${MEKA_TEST_UNSET_HOST:-example.test}/mcp"
headers = { X-Tenant = "${MEKA_TEST_UNSET_TENANT}", X-Fixed = "plain" }
"#,
    )
    .expect("the fixture parses");

    let missing = expand_server_config(&mut config);

    assert_eq!(
        config.url.as_deref(),
        Some("https://example.test/mcp"),
        "a default must be applied"
    );
    let headers = config.headers.as_ref().expect("headers");
    assert_eq!(
        headers.get("X-Tenant").map(String::as_str),
        Some("${MEKA_TEST_UNSET_TENANT}"),
        "an unresolvable name is left literal rather than blanked"
    );
    assert_eq!(headers.get("X-Fixed").map(String::as_str), Some("plain"));
    assert_eq!(
        missing.names,
        vec!["MEKA_TEST_UNSET_TENANT".to_string()],
        "only the one with no default is reported, and the warning depends on this list"
    );
    assert!(
        missing.in_secret_bearing_fields,
        "a header is where a credential lives, so the server is refused rather than connected"
    );
}

/// A name unresolved in `url` or `args` bars the server as one in `headers` does: a key in a
/// query string or a token on a command line is as much a credential, and the literal would
/// reach the other side.
#[test]
fn an_unresolved_name_in_the_url_or_the_arguments_bars_the_server() {
    let mut config: McpServerConfig = toml::from_str(
        "name = \"api\"\ntransport = \"http\"\nurl = \"https://example.test/sse?key=${MEKA_TEST_UNSET_KEY}\"\n",
    )
    .expect("the fixture parses");
    let unresolved = expand_server_config(&mut config);
    assert_eq!(unresolved.names, vec!["MEKA_TEST_UNSET_KEY".to_string()]);
    assert!(
        unresolved.in_secret_bearing_fields,
        "a query-string key is a credential"
    );

    let mut config: McpServerConfig = toml::from_str(
        "name = \"cli\"\ntransport = \"stdio\"\ncommand = \"tool\"\nargs = [\"--token\", \"${MEKA_TEST_UNSET_TOKEN}\"]\n",
    )
    .expect("the fixture parses");
    let unresolved = expand_server_config(&mut config);
    assert_eq!(unresolved.names, vec!["MEKA_TEST_UNSET_TOKEN".to_string()]);
    assert!(
        unresolved.in_secret_bearing_fields,
        "a token on a command line is a credential"
    );
}

/// A malformed reference in a field that reaches the other side bars the server as an unset
/// name does: `Bearer ${TOKEN` with a dropped brace is not a credential, and would be sent as
/// one.
#[test]
fn a_malformed_reference_in_the_headers_bars_the_server() {
    let mut config: McpServerConfig = toml::from_str(
        "name = \"api\"\ntransport = \"http\"\nurl = \"https://example.test/mcp\"\n\
             headers = { Authorization = \"Bearer ${MEKA_TEST_UNSET_TOKEN\" }\n",
    )
    .expect("the fixture parses");
    let unresolved = expand_server_config(&mut config);
    assert!(unresolved.names.is_empty(), "{unresolved:?}");
    assert_eq!(unresolved.malformed, vec![
        "${MEKA_TEST_UNSET_TOKEN".to_string()
    ]);
    assert!(unresolved.in_secret_bearing_fields);
    assert!(
        unresolved.describe().contains("${MEKA_TEST_UNSET_TOKEN"),
        "{}",
        unresolved.describe()
    );
}

/// A name unresolved in `command` is reported but does not bar the server: it names a program
/// that will not be found, and the spawn fails on its own without sending anything anywhere.
#[test]
fn an_unresolved_name_in_the_command_does_not_bar_the_server() {
    let mut config: McpServerConfig = toml::from_str(
        "name = \"api\"\ntransport = \"stdio\"\ncommand = \"${MEKA_TEST_UNSET_BIN}\"\n",
    )
    .expect("the fixture parses");
    let unresolved = expand_server_config(&mut config);
    assert_eq!(unresolved.names, vec!["MEKA_TEST_UNSET_BIN".to_string()]);
    assert!(!unresolved.in_secret_bearing_fields);
}

/// `headers_helper` is a command line like `command`, and the walk expands it as it does the rest.
#[test]
fn the_headers_helper_is_expanded_too() {
    let mut config: McpServerConfig = toml::from_str(
        "name = \"api\"\ntransport = \"http\"\nurl = \"https://example.test/mcp\"\nheaders_helper = \"${MEKA_TEST_UNSET_HELPER:-helpers/token.sh}\"\n",
    )
    .expect("the fixture parses");
    let unresolved = expand_server_config(&mut config);
    assert!(unresolved.names.is_empty(), "{unresolved:?}");
    assert_eq!(config.headers_helper.as_deref(), Some("helpers/token.sh"));
}

/// A server with nothing to expand reports nothing, so startup is silent.
#[test]
fn the_walk_reports_nothing_when_there_is_nothing_to_resolve() {
    let mut config: McpServerConfig = toml::from_str(
        "name = \"api\"\ntransport = \"http\"\nurl = \"https://example.test/mcp\"\n",
    )
    .expect("the fixture parses");
    assert!(expand_server_config(&mut config).names.is_empty());
}
