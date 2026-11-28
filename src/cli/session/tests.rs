use meka_base::conversation;
use meka_store::Store;

use super::*;

/// A timestamp that will not parse is still a cell, not a license to draw.
///
/// `import_sessions` copies `created_at` out of an archive verbatim, so this branch prints
/// bytes an attacker chose. Unsanitized it erases the line above it and writes a second `id:`
/// line, which is a forged answer from the command whose whole job is printing that id.
#[test]
fn an_unparseable_timestamp_cannot_draw_over_the_line_above_it() {
    let forged = "\u{1b}[7mCREATED\u{1b}[0m\rid:          00000000-0000-0000-0000-000000000000";
    let rendered = format_stored_timestamp(forged, Precision::Seconds);
    assert!(
        !rendered.contains('\u{1b}') && !rendered.contains('\r'),
        "no escape or carriage return may survive: {rendered:?}"
    );
    assert!(
        meka_base::text::display_width(&rendered) <= Precision::Seconds.width(),
        "and it stays inside the column a timestamp occupies: {rendered:?}"
    );
    let instant = chrono::DateTime::parse_from_rfc3339("2026-09-02T22:57:28Z")
        .expect("a valid instant")
        .with_timezone(&chrono::Utc);
    assert_eq!(
        format_stored_timestamp("2026-09-02T22:57:28Z", Precision::Seconds),
        meka_base::text::format_timestamp(instant, Precision::Seconds),
        "a real timestamp is rendered, not sanitized"
    );
}

/// The rows as their own resolution universe, for tests about layout rather than about the
/// store the ids came from.
fn ids_of(sessions: &[Listed]) -> Vec<String> {
    sessions
        .iter()
        .filter_map(|listed| listed.record.id())
        .map(|id| id.to_string())
        .collect()
}

/// A process made for a command over `store`, as `main` makes one, on an installation with no
/// `config.toml`; the directory lives as long as the process is used.
fn commands_runtime(store: &Store) -> (Runtime, tempfile::TempDir) {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let config = meka_base::config::ResolvedConfig::resolve(
        meka_base::config::CliOverrides::default(),
        &meka_base::config::Environment::default(),
        &meka_base::paths::Directories::new(Some(directory.path().to_path_buf()), None),
    );
    (Runtime::for_commands(config, store.clone()), directory)
}

/// The first ten sessions `store` lists, as the catalog lists them.
async fn listed(store: &Store) -> Vec<Listed> {
    let (runtime, _directory) = commands_runtime(store);
    runtime
        .catalog()
        .list(SessionFilter::default(), Page {
            limit: NonZeroU32::new(10),
            ..Page::default()
        })
        .await
        .expect("list")
        .sessions
}
/// Neither authored cell in `meka session list` can forge a row or carry an escape.
///
/// The preview is the first line of a first message: a model composed it, or an API caller sent
/// it through `POST /v1/sessions`. Sent to the terminal raw and uncapped while the provider
/// beside it is sanitized, it is the shape of gap that a test asserting on the helper rather
/// than on the row would not find, since the helper is not the part that breaks.
///
/// Capped in terminal columns rather than characters, so a preview of CJK cannot be twice as
/// wide as the cap applied to it.
#[tokio::test]
async fn no_session_row_can_be_forged_by_its_own_preview() {
    let manager = Store::for_test().await;
    let id = manager
        .create_session(None, "prof\u{1b}[31m\nffffffff  x  y  z".to_string())
        .await
        .expect("create");
    manager
        .save_event_marking_inbox(
            id,
            &conversation::Event::Append(meka_base::conversation::Message::user(
                "hello\u{1b}[31m\nffffffff-0000-0000-0000-000000000000  2026-01-01 00:00:00  \
                     other  harmless",
            )),
            &[],
            None,
        )
        .await
        .expect("seed a first message");

    let sessions = listed(&manager).await;
    let table = meka_base::text::format_table(
        &session_columns(false),
        &session_rows(&sessions, &ids_of(&sessions), false),
    );
    assert_eq!(table.lines().count(), 2, "one session, one row: {table}");
    for line in table.lines() {
        assert!(
            !line.contains('\u{1b}'),
            "a line reaches a terminal verbatim, so an escape may not survive: {line:?}"
        );
        assert!(
            meka_base::text::display_width(line) <= meka_base::text::TABLE_WIDTH,
            "and the preview is capped in columns: {line:?}"
        );
    }
}
/// A pinned session's title carries the mark, and a search row shows the title and the words
/// the session was found by.
#[tokio::test]
async fn a_pinned_session_is_marked_and_a_match_shows_its_words() {
    let store = Store::for_test().await;
    let pinned = store
        .create_session(None, "prof".to_string())
        .await
        .expect("create");
    store
        .save_event_marking_inbox(
            pinned,
            &conversation::Event::Append(meka_base::conversation::Message::user("kept words")),
            &[],
            None,
        )
        .await
        .expect("seed");
    store
        .update_session(pinned, meka_store::SessionPatch {
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("pin");
    let plain = store
        .create_session(None, "prof".to_string())
        .await
        .expect("create");
    store
        .save_event_marking_inbox(
            plain,
            &conversation::Event::Append(meka_base::conversation::Message::user(
                "plain words about herons",
            )),
            &[],
            None,
        )
        .await
        .expect("seed");

    let sessions = listed(&store).await;
    let rows = session_rows(&sessions, &ids_of(&sessions), false);
    assert_eq!(rows[0][3], "* kept words");
    assert_eq!(rows[1][3], "plain words about herons");

    let (runtime, _directory) = commands_runtime(&store);
    let found = runtime
        .catalog()
        .search(
            "herons",
            SessionFilter {
                include_children: false,
                ..Default::default()
            },
            10,
        )
        .await
        .expect("search");
    let ids: Vec<String> = found
        .iter()
        .filter_map(|hit| hit.session.record.id())
        .map(|id| id.to_string())
        .collect();
    let rows = search_rows(&found, &ids);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][2], "plain words about herons");
    assert_eq!(rows[0][3], "plain words about herons");
}

/// The profile column takes what real names need, and the preview spends what is left.
///
/// Profile names are descriptive in practice (`openrouter-anthropic-messages` is 29 columns),
/// and one cut short enough to stop distinguishing two profiles is worse than a shorter
/// preview. Reserving the ceiling instead would spend that width even on an installation with
/// one four-character name.
#[tokio::test]
async fn the_provider_column_takes_what_it_needs_and_the_preview_takes_the_rest() {
    async fn table(providers: &[&str]) -> String {
        let manager = Store::for_test().await;
        for provider in providers {
            let id = manager
                .create_session(None, (*provider).to_string())
                .await
                .expect("create");
            manager
                .save_event_marking_inbox(
                    id,
                    &conversation::Event::Append(meka_base::conversation::Message::user(
                        "word ".repeat(40),
                    )),
                    &[],
                    None,
                )
                .await
                .expect("seed");
        }
        let sessions = listed(&manager).await;
        meka_base::text::format_table(
            &session_columns(false),
            &session_rows(&sessions, &ids_of(&sessions), false),
        )
    }
    let preview_of = |table: &str| {
        table
            .lines()
            .nth(1)
            .and_then(|row| row.find("word"))
            .map(|start| {
                meka_base::text::display_width(&table.lines().nth(1).expect("row")[start..])
            })
            .expect("a row with a preview")
    };

    let short = table(&["stub"]).await;
    let long = table(&["openrouter-anthropic-messages", "claude-max"]).await;
    assert!(
        long.contains("openrouter-anthropic-messages  word"),
        "a real profile name is shown in full, not cut to a fixed ceiling: {long}"
    );
    assert!(
        preview_of(&long) < preview_of(&short),
        "and the preview pays for it:\n{long}\n{short}"
    );
    for table in [&short, &long] {
        for row in table.lines().skip(1) {
            assert_eq!(
                meka_base::text::display_width(row),
                meka_base::text::TABLE_WIDTH,
                "every combination spends the budget exactly: {row}"
            );
        }
    }
}

/// Zero days means "not updated since this instant", i.e. everything. Easy to type when you
/// meant "today's", and unrecoverable, so it is refused rather than run.
#[tokio::test]
async fn delete_older_than_zero_days_is_refused() {
    let (runtime, _directory) = commands_runtime(&Store::for_test().await);
    let error = delete_sessions(&runtime, &[], false, Some(0))
        .await
        .expect_err("zero must be refused");
    assert!(error.to_string().contains("--all"), "{error}");
}

/// The flag has to reach `delete_expired_sessions(days)` and nothing else: routing it to
/// `delete_all_sessions` would pass every error-path test in this file while wiping the DB.
#[tokio::test]
async fn delete_older_than_days_deletes_only_the_old() {
    let manager = Store::for_test().await;
    let old = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create old");
    let recent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create recent");
    let backdated = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    manager
        .set_session_updated_at_for_test(old, &backdated)
        .await
        .expect("backdate");

    let (runtime, _directory) = commands_runtime(&manager);
    delete_sessions(&runtime, &[], false, Some(30))
        .await
        .expect("sweep");

    assert!(!manager.session_exists(old).await.expect("exists"));
    assert!(manager.session_exists(recent).await.expect("exists"));
}

/// No selector at all should say what the options are, not silently do nothing.
#[tokio::test]
async fn delete_with_no_selector_explains_itself() {
    let (runtime, _directory) = commands_runtime(&Store::for_test().await);
    let error = delete_sessions(&runtime, &[], false, None)
        .await
        .expect_err("no selector must be an error");
    let text = error.to_string();
    assert!(text.contains("--older-than-days"), "{text}");
    assert!(text.contains("--all"), "{text}");
}

/// One id being refused must not cost the user the rest of the list.
///
/// Each id on the command line is a separate request, and a session another Meka has open is a
/// refusal about that one. Returning at the first refusal would skip every id after it and
/// swallow the count of what had been deleted on the way.
#[tokio::test]
async fn a_refused_session_does_not_abandon_the_rest_of_the_list() {
    let manager = Store::for_test().await;
    let held = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let after = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let _lock = manager
        .lock_session(held)
        .expect("another process holds it");

    let (runtime, _directory) = commands_runtime(&manager);
    let outcome = delete_sessions(&runtime, &[held, after], false, None).await;

    assert!(
        outcome.is_err(),
        "a refusal the user named has to reach the exit code"
    );
    assert!(
        manager.session_exists(held).await.expect("exists"),
        "the conversation somebody is having survives"
    );
    assert!(
        !manager.session_exists(after).await.expect("exists"),
        "and the id listed after it is still deleted rather than skipped"
    );
}
