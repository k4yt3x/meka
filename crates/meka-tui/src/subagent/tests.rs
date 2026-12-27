use super::*;

const CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n";

/// A runtime over a temporary installation that serves nothing: what the store holds is all it
/// lists.
async fn runtime_for_test() -> (tempfile::TempDir, Runtime) {
    super::super::model::rows::runtime_for_test(
        CONFIG,
        meka_base::clock::Clock::system(),
        meka_runtime::process::Serves::Nothing,
        None,
        Vec::new(),
    )
    .await
}

/// A sub-agent of `parent` in `runtime`'s store, given `task` as its first words.
async fn spawned_for_test(runtime: &Runtime, parent: Uuid, task: &str) -> Uuid {
    crate::tests::stored_subagent(&runtime.store_for_test(), parent, task).await
}

/// The words of `line`.
fn said(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// A session's sub-agents are listed with their own under each, the newest first among those one
/// session spawned, each by the first words of its task, on one line and with nothing in them
/// a terminal would act on; another session's are not among them.
#[tokio::test]
async fn a_session_s_sub_agents_are_listed_with_their_own_under_each() {
    let (_root, runtime) = runtime_for_test().await;
    let store = runtime.store_for_test();
    let session = store
        .create_session(None, "mock".to_string())
        .await
        .expect("a session");
    let other = store
        .create_session(None, "mock".to_string())
        .await
        .expect("another session");
    let older = spawned_for_test(&runtime, session, "OLDER_TASK").await;
    // A task as a model may write it: over two lines, a character that reorders text among it.
    let nested = spawned_for_test(&runtime, older, "NESTED_TASK\nits \u{202e}second line").await;
    spawned_for_test(&runtime, other, "ANOTHER_SESSION_S").await;
    let newer = spawned_for_test(&runtime, session, "NEWER_TASK").await;
    let found = listed(&runtime, session).await.expect("listed");
    let rows: Vec<(Uuid, usize, &str, bool)> = found
        .iter()
        .map(|subagent| {
            (
                subagent.id,
                subagent.depth,
                subagent.task.as_str(),
                subagent.running,
            )
        })
        .collect();
    assert_eq!(rows, vec![
        (newer, 0, "NEWER_TASK", false),
        (older, 0, "OLDER_TASK", false),
        (nested, 1, "NESTED_TASK its second line", false),
    ]);
    for subagent in &found {
        assert_eq!(
            subagent.short_id,
            subagent.id.to_string()[..meka_base::text::ID_PREFIX],
            "its id as far as it names it apart"
        );
    }
    assert_eq!(
        listed(&runtime, nested).await.expect("listed"),
        Vec::<Subagent>::new(),
        "one that spawned nothing has none"
    );
}

/// Rows whose parents name each other in a circle, as only a store edited by hand holds, are
/// each listed once: the walk ends where it meets a session again.
#[tokio::test]
async fn sub_agents_whose_parents_name_each_other_are_each_listed_once() {
    let (_root, runtime) = runtime_for_test().await;
    let store = runtime.store_for_test();
    let session = store
        .create_session(None, "mock".to_string())
        .await
        .expect("a session");
    let first = spawned_for_test(&runtime, session, "FIRST").await;
    let second = spawned_for_test(&runtime, first, "SECOND").await;
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET parent_session_id = '{second}' WHERE id = '{session}'"
        ))
        .await;
    let found = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        listed(&runtime, session),
    )
    .await
    .expect("the walk ends")
    .expect("listed");
    let ids: Vec<Uuid> = found.iter().map(|subagent| subagent.id).collect();
    assert_eq!(ids, [first, second]);
}

/// A sub-agent with the id `id`, and nothing else said of it.
fn subagent_for_test(id: &str) -> Subagent {
    Subagent {
        id: id.parse().expect("an id"),
        short_id: String::new(),
        depth: 0,
        task: String::new(),
        running: false,
        directory: PathBuf::new(),
    }
}

/// The ids a list shows are as long as it takes to name each apart from every stored session, a
/// sub-agent's or not, since that is what an id typed after `show` is found among.
#[test]
fn the_ids_shown_name_each_sub_agent_apart_from_every_stored_session() {
    let shown = [
        subagent_for_test("7f3a1c22-0000-4000-8000-000000000001"),
        subagent_for_test("90000000-0000-4000-8000-000000000002"),
    ];
    let alone: Vec<String> = shown
        .iter()
        .map(|subagent| subagent.id.to_string())
        .collect();
    assert_eq!(id_width(&shown, &alone), meka_base::text::ID_PREFIX);
    // A session the list does not show begins as the first sub-agent's id does.
    let mut crowded = alone.clone();
    crowded.push("7f3a1c22-0000-4000-9000-000000000003".to_string());
    assert_eq!(id_width(&shown, &crowded), "7f3a1c22-0000-4000-8".len());
}

/// An id or a prefix of one names the one sub-agent of the list it begins, whatever its case;
/// one that begins none, or nothing a printed id could begin with, names none, and one that
/// begins several is refused as ambiguous, with how many.
#[test]
fn a_prefix_names_the_one_sub_agent_it_begins() {
    let listed = [
        subagent_for_test("7f3a1c22-0000-4000-8000-000000000001"),
        subagent_for_test("7f3a9999-0000-4000-8000-000000000002"),
        subagent_for_test("90000000-0000-4000-8000-000000000003"),
    ];
    let id_of = |prefix| named(&listed, prefix).map(|subagent| subagent.id.to_string());
    for prefix in ["7f3a1", "7F3A1C22", "7f3a1c22-0000-4000-8000-000000000001"] {
        assert_eq!(
            id_of(prefix).as_deref(),
            Ok("7f3a1c22-0000-4000-8000-000000000001"),
            "{prefix}"
        );
    }
    assert_eq!(
        id_of("9").as_deref(),
        Ok("90000000-0000-4000-8000-000000000003")
    );
    for prefix in ["a", "zz", "", "7f3a1c22-0000-4000-8000-000000000009"] {
        assert_eq!(
            id_of(prefix),
            Err(format!("No sub-agent matching '{prefix}'")),
            "{prefix}"
        );
    }
    assert_eq!(
        id_of("7f3a"),
        Err("Sub-agent id '7f3a' is ambiguous; it matches 2 sub-agents".to_string())
    );
}

/// The settings of the screen a view under test opens on.
fn settings_for_test() -> Settings {
    Settings {
        show_session_id_on_create: true,
        turn_end_summary: Vec::new(),
        fold_steps: false,
        expand_streaming_thinking: false,
        prompt_padding: meka_base::config::PromptPadding::Half,
    }
}

/// The view's last row names the sub-agent by its short id, says whether it runs, and names the
/// keys; the first words of its task are cut to the room left, and give way on a narrow row.
#[tokio::test]
async fn the_view_s_last_row_names_the_sub_agent_and_the_keys() {
    let (_root, runtime) = runtime_for_test().await;
    let session = runtime
        .store_for_test()
        .create_session(None, "mock".to_string())
        .await
        .expect("a session");
    let id = spawned_for_test(&runtime, session, "unused").await;
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let settings = settings_for_test();
    let view = View::open(
        Subagent {
            id,
            short_id: "7f3a1c22".to_string(),
            depth: 0,
            task: "Read the store crate and report every defect found in it".to_string(),
            running: true,
            directory: PathBuf::new(),
        },
        1,
        &settings,
        &runtime,
        &sender,
    );
    assert_eq!(
        said(&view.last_row(100)),
        "  7f3a1c22 · running · Read the store crate and…  PgUp/PgDn to scroll · Esc to go back · \
         q to close"
    );
    assert_eq!(
        said(&view.last_row(76)),
        "  7f3a1c22 · running  PgUp/PgDn to scroll · Esc to go back · q to close"
    );
    for width in [100, 76, 64, 30, 8] {
        assert!(
            view.last_row(width).width() < width,
            "a column short of the right edge at {width}"
        );
    }
}

/// Open the view of sub-agent `id` in `runtime`, watched from now on; the view, and the channel
/// its watch tells the screen on, which nothing else holds open.
fn watched_for_test(
    runtime: &Runtime,
    id: Uuid,
) -> (View, tokio::sync::mpsc::UnboundedReceiver<UiEvent>) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let subagent = Subagent {
        id,
        ..subagent_for_test("7f3a1c22-0000-4000-8000-000000000001")
    };
    let view = View::open(subagent, 1, &settings_for_test(), runtime, &sender);
    (view, receiver)
}

/// What the watch tells next, given up on after half a minute.
async fn told_next(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>) -> Option<Told> {
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(30), receiver.recv())
            .await
            .expect("the watch tells, or ends, in time")
        {
            Some(UiEvent::Subagent { told, .. }) => return Some(told),
            Some(_) => {}
            None => return None,
        }
    }
}

/// The watch of a view ends with the view: once the view is dropped, nothing holds the channel
/// the watch told the screen on.
#[tokio::test]
async fn the_watch_of_a_view_ends_with_the_view() {
    let (_root, runtime) = runtime_for_test().await;
    let session = runtime
        .store_for_test()
        .create_session(None, "mock".to_string())
        .await
        .expect("a session");
    let id = spawned_for_test(&runtime, session, "CHILD_TASK").await;
    let (view, mut receiver) = watched_for_test(&runtime, id);
    assert!(
        matches!(told_next(&mut receiver).await, Some(Told::Idle { .. })),
        "it watches: the sub-agent does not run"
    );
    drop(view);
    while told_next(&mut receiver).await.is_some() {}
}

/// The watch says how it ended. A sub-agent removed is gone, found so as the watch attaches or
/// as it reads where the log ends; a log that cannot be read is why the watch failed.
#[tokio::test]
async fn the_watch_says_whether_its_sub_agent_is_gone_or_cannot_be_read() {
    let (_root, runtime) = runtime_for_test().await;
    let store = runtime.store_for_test();
    let session = store
        .create_session(None, "mock".to_string())
        .await
        .expect("a session");
    let removed = spawned_for_test(&runtime, session, "REMOVED_TASK").await;
    runtime
        .catalog()
        .delete(removed)
        .await
        .expect("the sub-agent is removed");
    let (_view, mut receiver) = watched_for_test(&runtime, removed);
    assert!(
        matches!(
            told_next(&mut receiver).await,
            Some(Told::Ended(Ended::Gone))
        ),
        "removed before the watch attached"
    );
    assert!(
        matches!(
            log_end(&runtime, removed).await.map_err(Ended::from),
            Err(Ended::Gone)
        ),
        "removed before the watch read where its log ends"
    );

    let unreadable = spawned_for_test(&runtime, session, "CHILD_TASK").await;
    store
        .run_sql_for_test("ALTER TABLE messages RENAME TO messages_out_of_reach")
        .await;
    let (_view, mut receiver) = watched_for_test(&runtime, unreadable);
    let told = told_next(&mut receiver).await;
    assert!(
        matches!(told, Some(Told::Ended(Ended::Failed(_)))),
        "{told:?}"
    );
}
