use super::*;

/// `meka.db` holds every provider credential, so with no data directory there is no store at
/// all, neither one under the working directory nor a guess at the platform's; a data
/// directory is used verbatim. A relative `MEKA_DATA_DIR` never reaches here:
/// [`meka_base::paths::Directories::from_environment`] refuses it.
#[test]
fn a_store_needs_a_data_directory_and_takes_it_verbatim() {
    let absolute_dir = std::env::temp_dir().join("meka-data-dir-test");
    let none = store_path(&meka_base::paths::Directories::new(None, None));
    let absolute = store_path(&meka_base::paths::Directories::new(
        None,
        Some(absolute_dir.clone()),
    ));

    assert!(
        none.is_err(),
        "no data directory resolves no store, neither one under the cwd nor the platform's \
             real one: {none:?}",
    );
    assert_eq!(
        absolute.expect("a data directory is honored"),
        absolute_dir.join("meka.db"),
        "and it is used verbatim",
    );
}

/// Both directives exist to stop a retried MCP connect from repeating itself on the user's
/// prompt. `RUST_LOG` must still win outright, or there is no way to see them when debugging.
#[test]
fn log_filter_quiets_rmcp_retry_noise() {
    let filter = build_log_filter(None, "warn").to_string();
    assert!(
        filter.contains("rmcp::transport::worker=off"),
        "the per-attempt transport error must be silenced: {filter}"
    );
    assert!(
        filter.contains("rmcp::transport::common::client_side_sse=error"),
        "the per-reconnect sse warning must be floored: {filter}"
    );

    let overridden = build_log_filter(Some("rmcp=debug"), "warn").to_string();
    assert!(
        !overridden.contains("rmcp::transport::worker=off"),
        "RUST_LOG must replace the defaults wholesale: {overridden}"
    );
}

/// The clipboard hand-off warning fires on every copy where no clipboard manager answers and
/// says nothing about the copy the terminal's own clipboard took; `RUST_LOG` still reaches it.
#[test]
fn log_filter_quiets_the_clipboard_hand_off() {
    let filter = build_log_filter(None, "warn").to_string();
    assert!(
        filter.contains("arboard=error"),
        "the hand-off warning must be floored: {filter}"
    );
    let overridden = build_log_filter(Some("arboard=debug"), "warn").to_string();
    assert!(
        !overridden.contains("arboard=error"),
        "RUST_LOG must replace the defaults wholesale: {overridden}"
    );
}

// -- log filter --

/// The default filter (no `RUST_LOG`) floors rmcp's SSE-reconnect module at `error`.
#[test]
fn default_log_filter_downgrades_rmcp_sse_warns() {
    let rendered = format!("{}", build_log_filter(None, "warn"));
    assert!(
        rendered.contains("rmcp::transport::common::client_side_sse=error"),
        "expected SSE-reconnect target to be floored at `error` in the default \
             filter, got: {rendered}"
    );
}

/// `RUST_LOG` is honored verbatim, or there is no way to see rmcp's internals when debugging.
#[test]
fn explicit_rust_log_is_not_overridden() {
    let rendered = format!("{}", build_log_filter(Some("rmcp=debug"), "warn"));
    assert!(
        !rendered.contains("rmcp::transport::common::client_side_sse=error"),
        "explicit RUST_LOG must not be augmented; got: {rendered}"
    );
    assert!(
        rendered.contains("rmcp=debug"),
        "user's RUST_LOG should pass through unchanged; got: {rendered}"
    );
}
