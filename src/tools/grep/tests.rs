use tokio_util::sync::CancellationToken;

use super::*;

/// `file_search` below `unrestricted` refuses a `path` inside Meka's own directories, and a
/// walk from a root above them neither enters them nor follows a symlink into them. `meka.db`
/// holds a NUL, so a search would skip it as binary, but not the text beside it: a pattern
/// for a key prefix would pull a value out of `config.toml`.
#[tokio::test]
async fn search_contents_steps_around_meka_s_own_directories_below_unrestricted() {
    use meka_base::permission::{EnabledPermissions, Permission, SharedPermission};

    let home = tempfile::tempdir().expect("tempdir");
    let config_dir = home.path().join("meka-config");
    std::fs::create_dir(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "token = \"sk-secret-value\"\n",
    )
    .expect("write config.toml");
    std::fs::write(home.path().join("notes.txt"), "sk-public-value\n").expect("write notes");
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        config_dir.join("config.toml"),
        home.path().join("link.toml"),
    )
    .expect("symlink into the store");
    let directories = meka_base::paths::Directories::new(Some(config_dir.clone()), None);

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test())
            .with_permission(SharedPermission::new(
                Permission::Read,
                EnabledPermissions::ALL,
            ))
            .with_read_boundary(meka_base::workspace::ReadBoundary::unconfined(&directories)),
    };
    let named = tool
        .execute(
            serde_json::json!({
                "pattern": "sk-",
                "path": config_dir.to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let walked = tool
        .execute(
            serde_json::json!({
                "pattern": "sk-",
                "path": home.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;

    let error = named.expect_err("a root inside the store is refused");
    assert!(error.to_string().contains("Meka's own"), "{error}");
    let walked = walked.expect("a root above it is searched").text_content();
    assert!(walked.contains("sk-public-value"), "{walked}");
    assert!(
        !walked.contains("sk-secret-value"),
        "neither the directory nor the symlink into it is read: {walked}"
    );
}

/// A file the search cannot open is counted with the directories it cannot read, so the
/// result says the answer may be incomplete instead of a definitive "No matches found.".
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_file_is_reported_not_skipped() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let hidden = temp_dir.path().join("hidden.txt");
    std::fs::write(&hidden, "needle\n").expect("write");
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::read(&hidden).is_ok() {
        // Running as root, where the mode is not a boundary; there is nothing to observe.
        return;
    }

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the search completes");
    let text = result.text_content();
    assert!(text.contains("No matches found."), "{text}");
    assert!(
        text.contains("1 file(s) or director(ies) could not be read"),
        "the unreadable file must be disclosed: {text}"
    );
}

#[tokio::test]
async fn search_contents_returns_every_matching_line() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    std::fs::write(
        temp_dir.path().join("test.txt"),
        "hello world\nfoo bar\nhello again\n",
    )
    .expect("failed");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "pattern": "hello",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    assert!(result.text_content().contains("hello world"));
    assert!(result.text_content().contains("hello again"));
}

/// The counterpart to `file_find`' nested-root test, pinning why the two tools use different
/// root sets. `file_search` descends, so `search_roots` pruning `cwd` in favor of an
/// ancestor genuinely loses nothing here. If that ever stops holding, this fails rather than
/// the tool quietly reporting a file in `cwd` as absent.
#[tokio::test]
async fn search_contents_reaches_cwd_through_an_ancestor_root() {
    let top = tempfile::tempdir().expect("tempdir");
    let nested = top.path().join("main");
    std::fs::create_dir(&nested).expect("mkdir");
    std::fs::write(nested.join("README.md"), "needle here\n").expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(nested.clone()))
            .with_roots(meka_base::workspace::SharedRoots::new(vec![
                top.path().to_path_buf(),
            ])),
    };
    let result = tool
        .execute(
            serde_json::json!({ "pattern": "needle" }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        text.contains("needle here"),
        "a descending walk from the ancestor must still reach cwd; got: {text}",
    );
    assert_eq!(
        text.matches("README.md").count(),
        1,
        "and must not report it twice; got: {text}",
    );
}

#[tokio::test]
async fn search_contents_deeply_nested_tree() {
    // Exercises the iterative work-stack traversal: a file buried many directory levels deep
    // must still be found. A recursive walk would recurse once per level; the iterative version
    // uses a heap stack.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let mut deep = temp_dir.path().to_path_buf();
    for _ in 0..300 {
        deep.push("d");
    }
    std::fs::create_dir_all(&deep).expect("create nested tree");
    std::fs::write(deep.join("buried.txt"), "needle here\n").expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    assert!(result.text_content().contains("needle here"));
}

#[tokio::test]
async fn search_contents_inline_capped_at_100() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    // One file with 150 matching lines.
    let content = (0..150).map(|_| "match\n").collect::<String>();
    std::fs::write(temp_dir.path().join("many.txt"), content).expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "pattern": "match",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(
        result
            .text_content()
            .contains("truncated, showing first 100")
    );
}

/// `limit` lowers the inline cap and never raises it: the cap is the schema's declared
/// maximum, and a value past it is clamped rather than refused, as `memory_search` does.
#[tokio::test]
async fn a_limit_lowers_the_inline_cap_and_is_clamped_to_it() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let content = (0..150).map(|_| "match\n").collect::<String>();
    std::fs::write(temp_dir.path().join("many.txt"), content).expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    for (limit, shown) in [(10, 10), (1_000, MAX_INLINE_MATCHES)] {
        let result = tool
            .execute(
                serde_json::json!({
                    "pattern": "match",
                    "path": temp_dir.path().to_str().expect("path"),
                    "limit": limit,
                }),
                crate::tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("should succeed");
        let text = result.text_content();
        assert!(
            text.contains(&format!("truncated, showing first {shown} matches")),
            "limit {limit}: got {text}"
        );
        let match_lines = text.lines().filter(|line| line.contains(":match")).count();
        assert_eq!(match_lines, shown, "limit {limit}: got {text}");
    }
}

/// An explicit `limit` beats the unbounded default `scratchpad` would otherwise apply, the
/// precedence `file_find` documents for its own `limit`.
#[tokio::test]
async fn an_explicit_limit_beats_the_scratchpad_lift() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let content = (0..150).map(|_| "match\n").collect::<String>();
    std::fs::write(temp_dir.path().join("many.txt"), content).expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "pattern": "match",
                "path": temp_dir.path().to_str().expect("path"),
                "scratchpad": "matches",
                "limit": 10,
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");
    let text = result.text_content();
    assert!(
        text.contains("truncated, showing first 10 matches"),
        "got: {text}"
    );
}

#[tokio::test]
async fn search_contents_invalid_glob_errors() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp_dir.path().join("a.txt"), "match").expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({
                "pattern": "match",
                "path": temp_dir.path().to_str().expect("path"),
                "glob": "[unclosed",
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("invalid glob must be rejected, not silently scan everything");
    let message = format!("{error}");
    assert!(
        message.contains("invalid glob pattern"),
        "unexpected error: {message}"
    );
}

#[tokio::test]
async fn search_contents_scratchpad_lifts_cap() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let content = (0..150).map(|_| "match\n").collect::<String>();
    std::fs::write(temp_dir.path().join("many.txt"), content).expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "pattern": "match",
                "path": temp_dir.path().to_str().expect("path"),
                "scratchpad": "matches"
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        !text.contains("truncated"),
        "expected no truncation marker when scratchpad set"
    );
    let match_lines = text.lines().filter(|l| l.contains("match")).count();
    assert!(
        match_lines >= 150,
        "expected >= 150 match lines, got {match_lines}"
    );
}

#[tokio::test]
async fn search_contents_canceled_search_is_interrupted() {
    // An ignored cancellation token leaves a search rooted high in the tree running to
    // completion no matter what the user does.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    for i in 0..50 {
        std::fs::write(temp_dir.path().join(format!("f{i}.txt")), "match\n").expect("write");
    }

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = tool
        .execute(
            serde_json::json!({
                "pattern": "match",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(cancellation),
        )
        .await
        .expect_err("a canceled turn must not run the search to completion");
    assert!(matches!(error, MekaError::Interrupted), "got: {error}");
}

/// A subdirectory the walk cannot open is not "no matches here", it is a part of the tree
/// nobody looked at. Folding the two together turns a permissions error into a confident
/// negative the model then answers from, which is the failure every other disclosure in this
/// tool exists to prevent.
#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_read_is_disclosed_not_counted_as_no_match() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let sealed = temp_dir.path().join("sealed");
    std::fs::create_dir(&sealed).expect("mkdir");
    std::fs::write(sealed.join("hit.txt"), "needle\n").expect("write");
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).expect("seal");
    if std::fs::read_dir(&sealed).is_ok() {
        // Running as root, where the mode is advisory. Nothing to assert.
        return;
    }

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    // Restore the mode so the temp dir can be torn down.
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).expect("unseal");

    let text = result.text_content();
    assert!(
        text.contains("could not be read"),
        "the unreadable directory must be named as unsearched, got: {text}"
    );
}

/// cwd is always root #1, so a busy cwd filling the cap would otherwise starve every other
/// root while the output said only "truncated", which reads as "the other folders had
/// nothing".
#[test]
fn search_discloses_roots_left_unsearched_when_the_cap_fills() {
    let busy = tempfile::tempdir().expect("tempdir");
    let other = tempfile::tempdir().expect("tempdir");
    // More matches than the cap, all in the first root.
    let body = (0..MAX_INLINE_MATCHES + 20)
        .map(|_| "needle\n")
        .collect::<String>();
    std::fs::write(busy.path().join("busy.txt"), body).expect("write");
    std::fs::write(other.path().join("other.txt"), "needle\n").expect("write");

    let budget = WalkBudget::new(CancellationToken::new());
    let output = search_with_grep(
        "needle",
        &[busy.path().to_path_buf(), other.path().to_path_buf()],
        None,
        MAX_INLINE_MATCHES,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
    )
    .expect("search should return, not error");

    assert!(output.contains("truncated"), "got: {output}");
    assert!(
        output.contains("1 workspace root(s) were not searched"),
        "an unsearched root must be disclosed, not implied by absence; got: {output}"
    );
    // The note is prose the model reads and acts on, so pin it as prose: a `\`-continued string
    // literal that loses its leading-whitespace escape silently ships a run of spaces
    // mid-sentence, which no substring assertion would notice.
    assert!(
        !output.contains("  "),
        "the disclosure must not contain runs of whitespace; got: {output}"
    );
}

/// A root that no longer exists must not be counted into the cap-filled disclosure. It was not
/// skipped because the cap filled, and telling the model to `path`-search it directly buys a
/// round trip that can only answer "does not exist".
#[test]
fn search_does_not_blame_the_cap_for_a_stale_root() {
    let busy = tempfile::tempdir().expect("tempdir");
    let body = (0..MAX_INLINE_MATCHES + 20)
        .map(|_| "needle\n")
        .collect::<String>();
    std::fs::write(busy.path().join("busy.txt"), body).expect("write");

    let budget = WalkBudget::new(CancellationToken::new());
    let output = search_with_grep(
        "needle",
        &[
            busy.path().to_path_buf(),
            std::path::PathBuf::from("/nonexistent-workspace-root"),
        ],
        None,
        MAX_INLINE_MATCHES,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
    )
    .expect("search should return, not error");

    assert!(output.contains("truncated"), "got: {output}");
    assert!(
        !output.contains("not searched"),
        "a stale root is not a root the cap starved; got: {output}"
    );
}

/// A budget that expired before any root was examined says nothing about whether the path
/// exists, so it must not report "does not exist", a definitive answer the model acts on.
#[test]
fn expired_budget_reports_timeout_not_missing_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp.path().join("a.txt"), "needle\n").expect("write");

    let budget =
        WalkBudget::with_budget(CancellationToken::new(), std::time::Duration::from_secs(0));
    let output = search_with_grep(
        "needle",
        &[temp.path().to_path_buf()],
        None,
        MAX_INLINE_MATCHES,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
    )
    .expect("an expired budget must not be reported as a missing path");
    assert!(output.contains("still running"), "got: {output}");
}

#[test]
fn search_with_grep_discloses_timeout_with_no_matches() {
    // The dangerous shape: the budget expires before anything is found, and reporting a bare
    // "No matches found." would present an unfinished search as a definitive answer.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp_dir.path().join("a.txt"), "needle\n").expect("write");

    let budget =
        WalkBudget::with_budget(CancellationToken::new(), std::time::Duration::from_secs(0));
    let output = search_with_grep(
        "needle",
        &[temp_dir.path().to_path_buf()],
        None,
        MAX_INLINE_MATCHES,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
    )
    .expect("search should return, not error");

    assert!(output.contains("No matches found."), "got: {output}");
    assert!(output.contains("incomplete"), "got: {output}");
}

#[test]
fn search_file_stops_collecting_past_the_cap() {
    // A single file can hold millions of matching lines; the cap has to bound collection here
    // and not only at the end of the walk.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let content = (0..5_000).map(|_| "match\n").collect::<String>();
    let file_path = temp_dir.path().join("many.txt");
    std::fs::write(&file_path, content).expect("write");

    let matcher = grep_regex::RegexMatcherBuilder::new()
        .build("match")
        .expect("matcher");
    let mut results = Vec::new();
    let budget = WalkBudget::new(CancellationToken::new());
    search_file(
        &matcher,
        &file_path,
        &mut results,
        10,
        &budget,
        &mut Skipped::default(),
    )
    .expect("search");

    assert_eq!(
        results.len(),
        11,
        "expected the cap plus the one entry that proves more exist"
    );
}

/// A file with a NUL in it is binary: its lines are noise and the longest of them has no
/// bound. It gives nothing to the results, including what matched ahead of the NUL, and the
/// answer says a file was left out and why, so "No matches found." is not read as the whole
/// truth.
#[tokio::test]
async fn a_binary_file_is_skipped_and_said() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp_dir.path().join("text.txt"), "needle in text\n").expect("write");
    std::fs::write(temp_dir.path().join("image.bin"), b"needle\0needle\n").expect("write");
    // Far enough in that the searcher has handed over the first line before it meets the NUL.
    let mut late = b"needle on the first line\n".to_vec();
    late.extend(std::iter::repeat_n(b"filler line\n".as_slice(), 20_000).flatten());
    late.push(0);
    std::fs::write(temp_dir.path().join("late.bin"), late).expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test(),
    };
    let text = tool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the search completes")
        .text_content();
    assert!(text.contains("needle in text"), "{text}");
    assert!(
        !text.contains("image.bin") && !text.contains("late.bin"),
        "a binary file gives no matches: {text}"
    );
    assert!(text.contains("2 file(s) hold binary data"), "{text}");

    let single = tool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": temp_dir.path().join("image.bin").to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the search completes")
        .text_content();
    assert!(
        single.contains("No matches found.") && single.contains("1 file(s) hold binary data"),
        "a binary file named as `path` says why it gave nothing: {single}"
    );
}

/// The searcher holds a line whole, and a run with no line terminator is one line. Past the
/// limit the file is refused and said, where reading it would take as much memory as the run
/// is long; what matched ahead of the run goes with it, so the file is skipped whole.
#[tokio::test]
async fn a_line_longer_than_the_heap_limit_is_refused_and_said() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let mut content = b"needle on the first line\n".to_vec();
    content.resize(SEARCH_HEAP_BYTES + 1024, b'x');
    std::fs::write(temp_dir.path().join("export.json"), content).expect("write");

    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test(),
    };
    let text = tool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the search completes")
        .text_content();
    assert!(text.contains("No matches found."), "{text:.300}");
    assert!(
        text.contains("1 file(s) have a line longer than"),
        "{text:.300}"
    );
}

/// The budget is asked inside a file as well as between files: one large file with nothing
/// to match is otherwise searched to its end however long that takes.
#[test]
fn the_budget_ends_a_search_inside_one_file() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let mut content = "nothing here\n".repeat(100_000);
    content.push_str("needle at the end\n");
    let file_path = temp_dir.path().join("large.log");
    std::fs::write(&file_path, content).expect("write");

    let matcher = grep_regex::RegexMatcherBuilder::new()
        .build("needle")
        .expect("matcher");
    let budget =
        WalkBudget::with_budget(CancellationToken::new(), std::time::Duration::from_secs(0));
    let mut results = Vec::new();
    let timed_out = search_file(
        &matcher,
        &file_path,
        &mut results,
        MAX_INLINE_MATCHES,
        &budget,
        &mut Skipped::default(),
    )
    .expect("a spent budget is a stop, not an error");
    assert!(timed_out, "the spent budget ends the file's search");
    assert!(
        results.is_empty(),
        "the search stopped before the end of the file: {results:?}"
    );

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let canceled = search_file(
        &matcher,
        &file_path,
        &mut results,
        MAX_INLINE_MATCHES,
        &WalkBudget::new(cancellation),
        &mut Skipped::default(),
    );
    assert!(
        matches!(canceled, Err(MekaError::Interrupted)),
        "a stop ends the file's search as the turn's interruption: {canceled:?}"
    );
}

/// The budget is asked at every read, not once per file: a stop that arrives while a file is
/// being read ends its search there. The file is a FIFO the test feeds, so the stop is known
/// to land after the search has read from it and before the file ends.
#[cfg(unix)]
#[test]
fn a_stop_that_arrives_mid_file_ends_its_search() {
    use std::io::Write as _;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let fifo = temp_dir.path().join("stream.log");
    let named = std::ffi::CString::new(fifo.to_str().expect("path")).expect("no NUL");
    // SAFETY: `mkfifo(3)` reads a NUL-terminated path, which `named` is.
    assert_eq!(unsafe { libc::mkfifo(named.as_ptr(), 0o600) }, 0, "mkfifo");

    let cancellation = CancellationToken::new();
    let writer = std::thread::spawn({
        let fifo = fifo.clone();
        let cancellation = cancellation.clone();
        move || {
            let mut pipe = std::fs::OpenOptions::new()
                .write(true)
                .open(&fifo)
                .expect("open the FIFO");
            // More than a pipe holds, so this returns only once the search has read from it.
            pipe.write_all("nothing here\n".repeat(100_000).as_bytes())
                .expect("the search reads what is written");
            cancellation.cancel();
            // The search may be waiting in a read it began before the stop; this ends that
            // read, so the one after it meets the stop. A search that has stopped already
            // has closed its end.
            if let Err(error) = pipe.write_all(b"needle\n") {
                assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
            }
        }
    });

    let matcher = grep_regex::RegexMatcherBuilder::new()
        .build("needle")
        .expect("matcher");
    let stopped = search_file(
        &matcher,
        &fifo,
        &mut Vec::new(),
        MAX_INLINE_MATCHES,
        &WalkBudget::new(cancellation),
        &mut Skipped::default(),
    );
    writer.join().expect("the writer");
    assert!(
        matches!(stopped, Err(MekaError::Interrupted)),
        "a read made after the stop ends the search: {stopped:?}"
    );
}

/// With reads confined, a search rooted outside the roots is refused by name, and one inside
/// them finds nothing a symlink reaches outside.
#[cfg(unix)]
#[tokio::test]
async fn a_confined_search_refuses_a_base_outside_the_roots_and_skips_a_link_out() {
    let temp = tempfile::tempdir().expect("tempdir");
    let work = meka_base::workspace::canonical_for_test(temp.path()).join("work");
    let elsewhere = meka_base::workspace::canonical_for_test(temp.path()).join("elsewhere");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&elsewhere).expect("mkdir");
    std::fs::write(work.join("inside.txt"), "needle here").expect("write");
    std::fs::write(elsewhere.join("secret.txt"), "needle there").expect("write");
    std::os::unix::fs::symlink(elsewhere.join("secret.txt"), work.join("link.txt")).expect("link");
    let tool = SearchContentsTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(work.clone()))
            .with_roots(meka_base::workspace::roots_for_test())
            .with_permission(meka_base::permission::SharedPermission::new(
                meka_base::permission::Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ))
            .with_read_boundary(meka_base::workspace::ReadBoundary {
                confined: true,
                base: Vec::new(),
                directories: meka_base::paths::Directories::new(None, None),
            }),
    };
    let refused = tool
        .execute(
            serde_json::json!({"pattern": "needle", "path": elsewhere.to_str().expect("path")}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a base outside the roots");
    assert!(
        refused
            .to_string()
            .contains("outside the readable directories"),
        "{refused}"
    );
    let found = tool
        .execute(
            serde_json::json!({"pattern": "needle"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a search inside the roots")
        .text_content();
    assert!(found.contains("inside.txt"), "{found}");
    assert!(
        !found.contains("link.txt") && !found.contains("there"),
        "{found}"
    );
}
