use tokio_util::sync::CancellationToken;

use super::*;

#[tokio::test]
async fn find_files_matches_a_glob_under_a_directory() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    std::fs::write(temp_dir.path().join("a.txt"), "").expect("failed");
    std::fs::write(temp_dir.path().join("b.txt"), "").expect("failed");
    std::fs::write(temp_dir.path().join("c.rs"), "").expect("failed");

    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "glob": "*.txt",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    assert!(result.text_content().contains("a.txt"));
    assert!(result.text_content().contains("b.txt"));
    assert!(!result.text_content().contains("c.rs"));
}

/// End-to-end guard for the root set `execute` picks. [`meka_base::workspace::search_roots`] and
/// [`meka_base::workspace::glob_roots`] have identical signatures, so swapping one for the other
/// still compiles and the `run_walk` tests (which take patterns, not roots) stay green.
/// Only a tool-level search of a workspace whose roots nest catches it.
#[tokio::test]
async fn find_files_sweeps_cwd_when_an_additional_root_contains_it() {
    let top = tempfile::tempdir().expect("tempdir");
    let nested = top.path().join("main");
    std::fs::create_dir(&nested).expect("mkdir");
    std::fs::write(nested.join("README.md"), "").expect("write");
    std::fs::write(top.path().join("top.md"), "").expect("write");

    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(nested.clone()))
            .with_roots(meka_base::workspace::SharedRoots::new(vec![
                top.path().to_path_buf(),
            ])),
    };
    let result = tool
        .execute(
            serde_json::json!({ "glob": "*.md" }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        text.contains("README.md"),
        "a file in cwd must be found even when the workspace also names cwd's parent; got: {text}",
    );
    assert!(text.contains("top.md"), "got: {text}");
}

#[tokio::test]
async fn find_files_inline_default_cap_reports_total() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    for i in 0..600 {
        std::fs::write(temp_dir.path().join(format!("f{i}.txt")), "").expect("write");
    }

    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "glob": "*.txt",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        text.contains("showed first 500 of 600 matches"),
        "expected real total in truncation message, got: {text:.300}",
    );
}

#[tokio::test]
async fn find_files_limit_overrides_default() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    for i in 0..600 {
        std::fs::write(temp_dir.path().join(format!("f{i}.txt")), "").expect("write");
    }

    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "glob": "*.txt",
                "path": temp_dir.path().to_str().expect("path"),
                "limit": 100
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(text.contains("showed first 100 of 600 matches"));
    // 100 entries plus the trailing truncation line.
    let path_lines = text.lines().filter(|line| line.ends_with(".txt")).count();
    assert_eq!(path_lines, 100);
}

#[tokio::test]
async fn find_files_scratchpad_lifts_cap() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    for i in 0..600 {
        std::fs::write(temp_dir.path().join(format!("f{i}.txt")), "").expect("write");
    }

    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "glob": "*.txt",
                "path": temp_dir.path().to_str().expect("path"),
                "scratchpad": "paths"
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        !text.contains("showed first"),
        "expected no truncation marker when scratchpad set, got: {text:.200}...",
    );
    let line_count = text.lines().filter(|l| l.ends_with(".txt")).count();
    assert!(
        line_count >= 600,
        "expected >= 600 entries, got {line_count}"
    );
}

#[tokio::test]
async fn find_files_explicit_limit_with_scratchpad_caps() {
    // An explicit `limit` beats the scratchpad "unbounded" default: the agent may want a
    // bounded scratchpad collection.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    for i in 0..600 {
        std::fs::write(temp_dir.path().join(format!("f{i}.txt")), "").expect("write");
    }

    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "glob": "*.txt",
                "path": temp_dir.path().to_str().expect("path"),
                "scratchpad": "paths",
                "limit": 50
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(text.contains("showed first 50 of 600 matches"));
}

#[tokio::test]
async fn find_files_canceled_walk_is_interrupted() {
    // An ignored cancellation token leaves an over-broad walk unstoppable by Ctrl+C, by ACP
    // `session/cancel`, or by anything else.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    for i in 0..50 {
        std::fs::write(temp_dir.path().join(format!("f{i}.txt")), "").expect("write");
    }

    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_roots(meka_base::workspace::roots_for_test()),
    };
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = tool
        .execute(
            serde_json::json!({
                "glob": "*.txt",
                "path": temp_dir.path().to_str().expect("path")
            }),
            crate::tools::ToolContext::for_test(cancellation),
        )
        .await
        .expect_err("a canceled turn must not run the walk to completion");
    assert!(matches!(error, MekaError::Interrupted), "got: {error}");
}

#[test]
fn run_walk_stops_on_exhausted_budget() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    for i in 0..50 {
        std::fs::write(temp_dir.path().join(format!("f{i}.txt")), "").expect("write");
    }
    let pattern = format!("{}/*.txt", temp_dir.path().to_string_lossy());

    let budget =
        WalkBudget::with_budget(CancellationToken::new(), std::time::Duration::from_secs(0));
    let outcome = run_walk(
        &[pattern],
        500,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
        &Mutex::default(),
    )
    .expect("walk should return, not error");
    assert!(outcome.timed_out, "expired budget must stop the walk");
}

/// The call answers at the budget's deadline with what the walk has found, while the walk sits
/// between two entries where it does not check the budget: `glob` reads directories inside
/// `next()`, and a walk that matches little spends nearly all its time there. Virtual time, so
/// a race that never answered fails here at once instead of hanging the test.
#[tokio::test(start_paused = true)]
async fn the_call_answers_at_the_deadline_with_what_the_walk_has_found() {
    let found = Mutex::new(Found::default());
    {
        let mut found = meka_base::sync::lock(&found);
        found.matches = vec!["/work/a.md".to_string(), "/work/b.md".to_string()];
        found.total = 2;
    }
    let budget =
        WalkBudget::with_budget(CancellationToken::new(), std::time::Duration::from_secs(0));
    let held_open = std::future::pending::<Result<FindOutcome>>();

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        answer_by_the_deadline(held_open, &found, &budget, &CancellationToken::new()),
    )
    .await
    .expect("the call answers by its deadline")
    .expect("a deadline is an answer, not an error");
    let rendered = render_outcome(&outcome, DEFAULT_INLINE_RESULTS);
    assert!(rendered.contains("/work/a.md\n/work/b.md"), "{rendered}");
    assert!(rendered.contains("incomplete"), "{rendered}");
}

/// A malformed `pattern` is the caller's mistake and must surface as an error. Returning
/// "no files found" instead would read as a definitive answer to a search that never ran.
#[test]
fn run_walk_errors_on_a_malformed_caller_pattern() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pattern = format!(
        "{}/{}",
        glob::Pattern::escape(temp.path().to_string_lossy().trim_end_matches('/')),
        "[unterminated",
    );
    let budget = WalkBudget::new(CancellationToken::new());
    let Err(error) = run_walk(
        &[pattern],
        500,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
        &Mutex::default(),
    ) else {
        panic!("a malformed caller pattern must not be swallowed");
    };
    assert!(
        format!("{error}").contains("invalid glob pattern"),
        "got: {error}"
    );
}

/// A root is a literal directory. Without escaping, one named `notes[1]` would be read as a
/// character class and match a sibling named `notes1` instead of the root the client asked for.
///
/// Brackets rather than `*`: Windows reserves `*` in filenames, so the fixture could not even
/// be created there, and a root containing one is unreachable on that platform anyway.
/// Brackets are legal on both, so this keeps the escaping covered everywhere CI runs.
#[test]
fn glob_metacharacters_in_a_root_are_literal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let literal = temp.path().join("notes[1]");
    let decoy = temp.path().join("notes1");
    std::fs::create_dir_all(&literal).expect("mkdir literal");
    std::fs::create_dir_all(&decoy).expect("mkdir decoy");
    std::fs::write(literal.join("a.txt"), "").expect("write");
    std::fs::write(decoy.join("b.txt"), "").expect("write");

    let pattern = format!(
        "{}/{}",
        glob::Pattern::escape(literal.to_string_lossy().trim_end_matches('/')),
        "*.txt",
    );
    let budget = WalkBudget::new(CancellationToken::new());
    let outcome = run_walk(
        &[pattern],
        500,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
        &Mutex::default(),
    )
    .expect("walk");

    assert_eq!(outcome.total, 1, "must not match the decoy directory");
    assert!(outcome.matches[0].ends_with("a.txt"));
}

/// Multi-root walks accumulate into one outcome rather than reporting only the last root.
#[test]
fn run_walk_accumulates_across_roots() {
    let first = tempfile::tempdir().expect("tempdir");
    let second = tempfile::tempdir().expect("tempdir");
    std::fs::write(first.path().join("a.txt"), "").expect("write");
    std::fs::write(second.path().join("b.txt"), "").expect("write");
    let patterns = vec![
        format!("{}/*.txt", first.path().to_string_lossy()),
        format!("{}/*.txt", second.path().to_string_lossy()),
    ];

    let budget = WalkBudget::new(CancellationToken::new());
    let outcome = run_walk(
        &patterns,
        500,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
        &Mutex::default(),
    )
    .expect("walk should return, not error");

    assert_eq!(outcome.total, 2, "both roots must be searched");
    assert!(outcome.matches.iter().any(|m| m.ends_with("a.txt")));
    assert!(outcome.matches.iter().any(|m| m.ends_with("b.txt")));
    assert!(!outcome.timed_out);
}

/// A file under `cwd` must still be found when the workspace also names an ancestor of `cwd`.
/// `file_find` anchors the caller's pattern at each root and a glob's `*` does not cross `/`,
/// so pruning the nested root (which is right for a descending walk, and what `search_roots`
/// does) would answer `*.md` from the ancestor alone and report the file as missing.
#[test]
fn run_walk_finds_files_under_a_root_nested_in_another() {
    let top = tempfile::tempdir().expect("tempdir");
    let nested = top.path().join("main");
    std::fs::create_dir(&nested).expect("mkdir");
    std::fs::write(top.path().join("top.md"), "").expect("write");
    std::fs::write(nested.join("README.md"), "").expect("write");

    // The order `glob_roots` produces for cwd = <top>/main with an additional root of <top>.
    let patterns = vec![
        format!("{}/*.md", nested.to_string_lossy()),
        format!("{}/*.md", top.path().to_string_lossy()),
    ];
    let budget = WalkBudget::new(CancellationToken::new());
    let outcome = run_walk(
        &patterns,
        500,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
        &Mutex::default(),
    )
    .expect("walk should return, not error");

    assert!(
        outcome.matches.iter().any(|m| m.ends_with("README.md")),
        "the file under the nested root must be found; got: {:?}",
        outcome.matches,
    );
    assert!(outcome.matches.iter().any(|m| m.ends_with("top.md")));
    assert_eq!(outcome.total, 2);
}

/// Keeping nested roots means a directory-crossing pattern can match one file from two of them.
/// The dedupe is what makes that safe; without it the file is listed twice and burns two slots
/// of the result cap.
#[test]
fn run_walk_reports_a_doubly_matched_file_once() {
    let top = tempfile::tempdir().expect("tempdir");
    let nested = top.path().join("main");
    std::fs::create_dir(&nested).expect("mkdir");
    std::fs::write(nested.join("README.md"), "").expect("write");

    let patterns = vec![
        format!("{}/**/*.md", top.path().to_string_lossy()),
        format!("{}/**/*.md", nested.to_string_lossy()),
    ];
    let budget = WalkBudget::new(CancellationToken::new());
    let outcome = run_walk(
        &patterns,
        500,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
        &Mutex::default(),
    )
    .expect("walk should return, not error");

    assert_eq!(
        outcome.matches.len(),
        1,
        "a file reachable from two roots must be listed once; got: {:?}",
        outcome.matches,
    );
    assert_eq!(outcome.total, 1, "and must not be double-counted");
}

/// The budget spans the whole call rather than resetting per root. A budget already spent when
/// the walk begins must stop it at the first root, not grant each root a fresh deadline: that
/// is what would silently multiply the 60s ceiling by the workspace's root count.
#[test]
fn run_walk_shares_one_budget_across_roots() {
    let first = tempfile::tempdir().expect("tempdir");
    let second = tempfile::tempdir().expect("tempdir");
    std::fs::write(first.path().join("a.txt"), "").expect("write");
    std::fs::write(second.path().join("b.txt"), "").expect("write");
    let patterns = vec![
        format!("{}/*.txt", first.path().to_string_lossy()),
        format!("{}/*.txt", second.path().to_string_lossy()),
    ];

    let budget =
        WalkBudget::with_budget(CancellationToken::new(), std::time::Duration::from_secs(0));
    let outcome = run_walk(
        &patterns,
        500,
        &budget,
        &meka_base::workspace::ReadFence::at(
            meka_base::permission::Permission::Unrestricted,
            &meka_base::paths::Directories::new(None, None),
        ),
        &Mutex::default(),
    )
    .expect("walk should return, not error");

    assert!(outcome.timed_out, "expired budget must stop the walk");
    assert_eq!(
        outcome.total, 0,
        "an expired budget must not let a later root start a fresh deadline"
    );
}

#[test]
fn render_outcome_discloses_timeout_with_no_matches() {
    // The dangerous shape: a walk that was cut short found nothing, and saying only "No files
    // found" would report that as a definitive answer.
    let outcome = FindOutcome {
        matches: Vec::new(),
        total: 0,
        unreadable: 3,
        timed_out: true,
        budget_secs: 60,
    };
    let rendered = render_outcome(&outcome, DEFAULT_INLINE_RESULTS);
    assert!(rendered.contains("No files found"), "got: {rendered}");
    assert!(rendered.contains("incomplete"), "got: {rendered}");
    assert!(rendered.contains("after 60s"), "got: {rendered}");
    assert!(
        rendered.contains("3 path(s) could not be read"),
        "got: {rendered}"
    );
}

#[test]
fn render_outcome_clean_walk_has_no_notes() {
    let outcome = FindOutcome {
        matches: vec!["/tmp/a.txt".to_string()],
        total: 1,
        unreadable: 0,
        timed_out: false,
        budget_secs: 60,
    };
    assert_eq!(
        render_outcome(&outcome, DEFAULT_INLINE_RESULTS),
        "/tmp/a.txt"
    );
}

/// With reads confined, a base outside the roots is refused by name, and a walk inside them
/// lists nothing a symlink reaches outside.
#[cfg(unix)]
#[tokio::test]
async fn a_confined_find_refuses_a_base_outside_the_roots_and_hides_a_link_out() {
    use meka_base::permission::{EnabledPermissions, Permission, SharedPermission};
    let temp = tempfile::tempdir().expect("tempdir");
    let work = meka_base::workspace::canonical_for_test(temp.path()).join("work");
    let elsewhere = meka_base::workspace::canonical_for_test(temp.path()).join("elsewhere");
    std::fs::create_dir_all(work.join("sub")).expect("mkdir");
    std::fs::create_dir_all(&elsewhere).expect("mkdir");
    std::fs::write(work.join("sub/inside.txt"), "").expect("write");
    std::fs::write(elsewhere.join("secret.txt"), "").expect("write");
    std::os::unix::fs::symlink(&elsewhere, work.join("link")).expect("link");
    let tool = FindFilesTool {
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(work.clone()))
            .with_permission(SharedPermission::new(
                Permission::Read,
                EnabledPermissions::ALL,
            ))
            .with_read_boundary(meka_base::workspace::ReadBoundary {
                confined: true,
                base: Vec::new(),
                directories: meka_base::paths::Directories::new(None, None),
            }),
    };
    let refused = tool
        .execute(
            serde_json::json!({"glob": "*.txt", "path": elsewhere.to_str().expect("path")}),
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
    let listed = tool
        .execute(
            serde_json::json!({"glob": "**/*.txt"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a walk inside the roots")
        .text_content();
    assert!(listed.contains("inside.txt"), "{listed}");
    assert!(
        !listed.contains("secret.txt"),
        "the link out is stepped around: {listed}"
    );
}
