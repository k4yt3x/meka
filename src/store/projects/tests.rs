use super::*;

/// A project is added once: the same name, a case variant and a name the entry rule refuses
/// are all turned away, and a name no project has is refused with the ones that exist.
#[tokio::test]
async fn a_project_is_added_once_and_an_unknown_name_is_refused_with_the_known() {
    let store = Store::for_test().await;
    store.add_project("webdev").await.expect("added");
    let again = store.add_project("webdev").await.expect_err("taken");
    assert!(again.to_string().contains("already exists"), "{again}");
    let cased = store.add_project("Webdev").await.expect_err("case");
    assert!(cased.to_string().contains("differ only by case"), "{cased}");
    let spaced = store.add_project("web dev").await.expect_err("rule");
    assert!(spaced.to_string().contains("project name"), "{spaced}");
    assert_eq!(store.project_names().await.expect("names"), ["webdev"]);
    store.require_project("webdev").await.expect("known");
    let unknown = store.require_project("movie").await.expect_err("unknown");
    assert!(
        matches!(&unknown, MekaError::UnknownProject { name, known } if name == "movie" && known == &["webdev"]),
        "{unknown:?}"
    );
    let listed = store.list_projects().await.expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "webdev");
    assert_eq!((listed[0].memories, listed[0].sessions), (0, 0));
    assert!(
        chrono::DateTime::parse_from_rfc3339(&listed[0].created_at).is_ok(),
        "{}",
        listed[0].created_at
    );
}

/// A rename moves the project and every session and memory on it in one step, and the counts
/// a listing shows follow; a rename onto a taken name, or of a name no project has, moves
/// nothing. A case-only rename is a rename of the one project.
#[tokio::test]
async fn a_rename_moves_every_row_on_the_project_and_the_counts_follow() {
    let store = Store::for_test().await;
    store.add_project("webdev").await.expect("added");
    store.add_project("movie").await.expect("added");
    let root = store
        .create_session_in_project_for_test(None, "profile", "webdev")
        .await
        .expect("a session on webdev");
    let (_child, _lock) = store
        .create_child_session(
            root,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "profile".to_string(),
            "webdev".to_string(),
        )
        .await
        .expect("a sub-agent of it");
    let memories = store.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    memories
        .write(crate::store::memory::WriteRequest {
            name: "note".to_string(),
            description: Some("d".to_string()),
            view: crate::store::memory::MemoryView::Session("webdev".to_string()),
            ..Default::default()
        })
        .await
        .expect("a webdev memory");
    let counts = |store: Store| async move {
        store
            .list_projects()
            .await
            .expect("list")
            .into_iter()
            .map(|project| (project.name, project.memories, project.sessions))
            .collect::<Vec<_>>()
    };
    assert_eq!(counts(store.clone()).await, [
        ("movie".to_string(), 0, 0),
        ("webdev".to_string(), 1, 1)
    ]);

    let onto_taken = store
        .rename_project("webdev", "Movie")
        .await
        .expect_err("taken under case folding");
    assert!(
        onto_taken.to_string().contains("differ only by case"),
        "{onto_taken}"
    );
    let of_unknown = store
        .rename_project("ghost", "web")
        .await
        .expect_err("unknown");
    assert!(
        matches!(of_unknown, MekaError::UnknownProject { .. }),
        "{of_unknown}"
    );

    let renamed = store.rename_project("webdev", "web").await.expect("rename");
    assert_eq!(
        (renamed.sessions.len(), renamed.memories_moved),
        (2, 1),
        "the root and its sub-agent, plus the one memory"
    );
    assert_eq!(
        (
            renamed.project.name.as_str(),
            renamed.project.memories,
            renamed.project.sessions
        ),
        ("web", 1, 1),
        "the row under its new name, counting the root alone"
    );
    assert_eq!(
        store.recorded_project(root).await.expect("row"),
        Some("web".to_string())
    );
    assert_eq!(counts(store.clone()).await, [
        ("movie".to_string(), 0, 0),
        ("web".to_string(), 1, 1)
    ]);
    store.rename_project("web", "Web").await.expect("case only");
    assert_eq!(store.project_names().await.expect("names"), [
        "Web", "movie"
    ]);
}

/// A removal refuses, with the counts, while a memory or a root session is on the project,
/// and goes through once nothing is.
#[tokio::test]
async fn a_removal_refuses_while_rows_name_the_project() {
    let store = Store::for_test().await;
    store.add_project("webdev").await.expect("added");
    let session = store
        .create_session_in_project_for_test(None, "profile", "webdev")
        .await
        .expect("a session on webdev");
    let memories = store.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    memories
        .write(crate::store::memory::WriteRequest {
            name: "note".to_string(),
            description: Some("d".to_string()),
            view: crate::store::memory::MemoryView::Session("webdev".to_string()),
            ..Default::default()
        })
        .await
        .expect("a webdev memory");
    let refused = store.remove_project("webdev").await.expect_err("in use");
    assert_eq!(
        refused.to_string(),
        "project 'webdev' has 1 memory and 1 session; move or remove them first"
    );
    assert_eq!(store.project_names().await.expect("names"), ["webdev"]);

    store
        .update_session(session, crate::store::SessionPatch {
            project: Some(String::new()),
            ..Default::default()
        })
        .await
        .expect("moved off");
    memories
        .delete("note", &crate::store::memory::MemoryView::All)
        .await
        .expect("deleted");
    store.remove_project("webdev").await.expect("removed");
    assert!(store.project_names().await.expect("names").is_empty());
    let gone = store.remove_project("webdev").await.expect_err("gone");
    assert!(matches!(gone, MekaError::UnknownProject { .. }), "{gone}");
}

/// A sub-agent's row that still names a project its root has left does not hold the project
/// in place, and once the project goes it names none, so an export of the tree imports.
#[tokio::test]
async fn a_removal_leaves_a_sub_agent_on_none_rather_than_on_the_removed_project() {
    let store = Store::for_test().await;
    store.add_project("webdev").await.expect("added");
    let root = store
        .create_session_in_project_for_test(None, "profile", "webdev")
        .await
        .expect("a root on webdev");
    let (child, _lock) = store
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "profile".to_string(),
        )
        .await
        .expect("a child");
    store
        .update_session(child, crate::store::SessionPatch {
            project: Some("webdev".to_string()),
            ..Default::default()
        })
        .await
        .expect("the child ran under webdev");
    store
        .update_session(root, crate::store::SessionPatch {
            project: Some(String::new()),
            ..Default::default()
        })
        .await
        .expect("the root moved off");

    store.remove_project("webdev").await.expect("removed");
    assert_eq!(
        store.recorded_project(child).await.expect("read"),
        Some(String::new())
    );
}

/// A moved row whose id is not one Meka wrote fails the rename rather than going unannounced:
/// the ids answered are the rows moved.
#[tokio::test]
async fn a_rename_refuses_a_session_row_whose_id_is_not_an_id() {
    let store = Store::for_test().await;
    store.add_project("webdev").await.expect("added");
    let root = store
        .create_session_in_project_for_test(None, "profile", "webdev")
        .await
        .expect("a session on webdev");
    store
        .connection
        .call(move |connection| {
            connection.execute("UPDATE sessions SET id = 'not-an-id' WHERE id = ?1", [
                root.to_string()
            ])
        })
        .await
        .expect("a hand edit");
    let error = store
        .rename_project("webdev", "web")
        .await
        .expect_err("the row cannot be announced");
    assert!(error.to_string().contains("failed to rename"), "{error}");
    assert_eq!(
        store.project_names().await.expect("names"),
        ["webdev"],
        "nothing moved"
    );
}
