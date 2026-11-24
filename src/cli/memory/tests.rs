use super::*;

async fn store_with(entries: &[(&str, u8, &str, &str)]) -> std::sync::Arc<MemoryStore> {
    let store = MemoryStore::for_test().await.expect("store");
    for (name, priority, description, body) in entries {
        store
            .write(WriteRequest {
                name: name.to_string(),
                description: Some(description.to_string()),
                tags: Some(vec!["infra".to_string()]),
                body: Some(body.to_string()),
                priority: Some(*priority),
                ..WriteRequest::default()
            })
            .await
            .expect("write");
    }
    store
}

/// `add --force` without `--body` is a metadata edit. Reading the absent flag as "clear it"
/// would make the CLI the one door that destroys a note's contents on a call about its
/// description, which is exactly the defect the tool's omit-to-keep rule exists to prevent.
#[tokio::test]
async fn add_force_without_a_body_keeps_the_existing_one() {
    let store = store_with(&[("note", 5, "original", "contents worth keeping")]).await;
    run_add(&store, AddArgs {
        name: "note",
        description: "reworded",
        priority: None,
        tags: &[],
        body: None,
        from_file: None,
        load: None,

        references: &[],

        source: None,

        expires: None,

        verified: false,

        force: true,

        project: None,
    })
    .await
    .expect("force add");

    let entry = store
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("present");
    assert_eq!(entry.description, "reworded");
    assert_eq!(entry.body.as_deref(), Some("contents worth keeping"));
    assert_eq!(entry.tags, ["infra"], "an unmentioned tag list is kept");
}

/// The CLI stores a one-line description, as the other two write doors do.
///
/// `PUT /v1/memories/{name}` normalized and this did not, so a description written here kept
/// its newlines, and `meka memory export` normalizes on the way out, which made the round trip
/// change the stored text for the door most likely to be handed a multi-line shell string.
#[tokio::test]
async fn add_stores_a_one_line_description() {
    let store = MemoryStore::for_test().await.expect("store");
    run_add(&store, AddArgs {
        name: "note",
        description: "first line\nsecond   line",
        priority: None,
        tags: &[],
        body: None,
        from_file: None,
        load: None,

        references: &[],

        source: None,

        expires: None,

        verified: false,

        force: false,

        project: None,
    })
    .await
    .expect("add");
    assert_eq!(
        store
            .get("note", &MemoryView::All)
            .await
            .expect("get")
            .expect("present")
            .description,
        "first line second line",
        "the description must be stored as the export would write it"
    );
}

/// Without `--force`, an existing name is refused rather than overwritten.
#[tokio::test]
async fn add_refuses_an_existing_name_without_force() {
    let store = store_with(&[("note", 5, "original", "body")]).await;
    let error = run_add(&store, AddArgs {
        name: "note",
        description: "different",
        priority: None,
        tags: &[],
        body: None,
        from_file: None,
        load: None,

        references: &[],

        source: None,

        expires: None,

        verified: false,

        force: false,

        project: None,
    })
    .await
    .expect_err("must refuse");
    assert!(error.to_string().contains("--force"), "{error}");
    assert_eq!(
        store
            .get("note", &MemoryView::All)
            .await
            .expect("get")
            .map(|entry| entry.description),
        Some("original".to_string())
    );
}

/// An edit must return everything the editor did not touch, byte for byte.
///
/// A store that sanitizes on read makes `meka memory edit` a data-loss door: it reads a
/// stripped body, hands that to `$EDITOR` and writes the result back, destroying every format
/// character in the note on an edit to one unrelated word. `meka memory show` then displayed
/// the stripped text, so nothing revealed the loss. Measured: a Persian ZWNJ, the ZWJ holding
/// an emoji sequence together, and a carriage return all vanished.
#[tokio::test]
async fn an_edit_does_not_strip_what_the_editor_left_alone() {
    let store = MemoryStore::for_test().await.expect("store");
    let body =
        "\u{645}\u{6cc}\u{200c}\u{631}\u{648}\u{62f} and \u{1f469}\u{200d}\u{1f4bb} and a\rb keep";
    store
        .write(WriteRequest {
            name: "note".to_string(),
            description: Some("a note".to_string()),
            tags: None,
            body: Some(body.to_string()),
            priority: None,
            ..WriteRequest::default()
        })
        .await
        .expect("write");

    // What `run_edit` hands to the editor is `entry.body` from this same read.
    let handed = require_memory(&store, "note", &MemoryView::All)
        .await
        .expect("get")
        .body
        .expect("body");
    assert_eq!(
        handed, body,
        "the editor must be given the stored bytes, not a rendering"
    );
    for (name, needle) in [
        ("ZWNJ", "\u{200c}"),
        ("ZWJ", "\u{200d}"),
        ("carriage return", "\r"),
    ] {
        assert!(
            handed.contains(needle),
            "{name} was stripped before $EDITOR"
        );
    }

    // And writing back what the editor returned keeps them.
    store
        .write(WriteRequest {
            name: "note".to_string(),
            description: Some("a note".to_string()),
            tags: None,
            body: Some(handed.replace("keep", "kept")),
            priority: None,
            ..WriteRequest::default()
        })
        .await
        .expect("rewrite");
    let after = store
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("present")
        .body
        .expect("body");
    assert!(after.contains("kept"), "the edit landed");
    assert!(
        after.contains("\u{200c}") && after.contains("\u{200d}") && after.contains('\r'),
        "an edit must not destroy characters it never touched: {after:?}"
    );
}

/// Points `$EDITOR` at `path` for the life of the value, and puts both editor variables back
/// however the test ends.
///
/// `$VISUAL` is cleared as well as set, because `meka_base::entry::editor_command` prefers it: a
/// developer with `VISUAL=nvim` exported ran these tests against their own editor, which failed
/// the assertions or blocked on an interactive process. And the restore is in `Drop` rather
/// than at the end of the test body, because `tokio::sync::Mutex` does not poison, so an
/// assertion failure would leave `$EDITOR` pointing into a deleted temp directory for every
/// test that ran afterwards. Gated with the tests that use it: every consumer is
/// `#[cfg(unix)]`, because they drive a real `$EDITOR` through a shell script. Leaving the
/// helper ungated made the Windows build warn about three items nothing there can reach.
#[cfg(unix)]
struct EditorEnv {
    editor: Option<std::ffi::OsString>,
    visual: Option<std::ffi::OsString>,
}

#[cfg(unix)]
impl EditorEnv {
    fn pointing_at(path: &Path) -> Self {
        let saved = Self {
            editor: std::env::var_os("EDITOR"),
            visual: std::env::var_os("VISUAL"),
        };
        // SAFETY: both variables are process-global; `EDITOR_ENV_LOCK`, which every caller
        // holds for longer than this value lives, serializes the tests that touch them.
        unsafe {
            std::env::set_var("EDITOR", path);
            std::env::remove_var("VISUAL");
        }
        saved
    }
}

#[cfg(unix)]
impl Drop for EditorEnv {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe {
            match &self.editor {
                Some(value) => std::env::set_var("EDITOR", value),
                None => std::env::remove_var("EDITOR"),
            }
            match &self.visual {
                Some(value) => std::env::set_var("VISUAL", value),
                None => std::env::remove_var("VISUAL"),
            }
        }
    }
}

/// A refused save keeps what the user typed, and says where it is.
///
/// The one test that drives `run_edit` itself; the sibling above re-implements what it believes
/// the function does. Removing the scratch directory *before* the write would make a save
/// refused because the memory moved underneath destroy the user's text and tell them to
/// "re-apply your change" to something that exists nowhere. `edit_in` waits for the editor to
/// exit, so there is no buffer to recover from either.
// `multi_thread`, because `edit_in` blocks on `Command::status`. On the default single-threaded
// runtime that call freezes the whole runtime, so the "concurrent" write below only landed
// *after* the editor exited and the conflict this test exists to create never happened, and
// the test passed a save it should have refused.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_that_cannot_save_keeps_what_the_user_typed() {
    use std::os::unix::fs::PermissionsExt as _;

    let _guard = meka_base::entry::EDITOR_ENV_LOCK.lock().await;
    let store = store_with(&[("race", 5, "d", "ORIGINAL")]).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let editor = temp.path().join("editor.sh");
    // Appends, then dawdles, so the test can move the store underneath while it "edits".
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf ' plus the human' >> \"$1\"\nsleep 1\n",
    )
    .expect("write the editor");
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let _editor_env = EditorEnv::pointing_at(&editor);

    let edit = tokio::spawn({
        let store = store.clone();
        async move { run_edit(&store, "race", None).await }
    });
    // The agent, while the editor is open.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    store
        .write(WriteRequest {
            name: "race".to_string(),
            description: Some("d".to_string()),
            tags: None,
            body: Some("WHAT THE AGENT LEARNED".to_string()),
            priority: None,
            ..WriteRequest::default()
        })
        .await
        .expect("the agent writes mid-edit");

    let error = edit
        .await
        .expect("join")
        .expect_err("saving over a moved body must be refused");
    let message = error.to_string();
    assert!(
        message.contains("was rewritten while the editor was open"),
        "{message}"
    );

    // The whole point: the text the user typed still exists, and the message says where.
    let kept = message
        .rsplit("it is in ")
        .next()
        .map(std::path::PathBuf::from)
        .expect("the message must name the file");
    assert!(kept.is_file(), "the user's text must survive: {message}");
    let text = std::fs::read_to_string(&kept).expect("read it back");
    assert_eq!(text, "ORIGINAL plus the human", "and be what they typed");
    assert_eq!(
        std::fs::metadata(&kept).expect("stat").permissions().mode() & 0o777,
        0o600,
        "kept as privately as it was written"
    );
    assert_eq!(
        store
            .get("race", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .body
            .as_deref(),
        Some("WHAT THE AGENT LEARNED"),
        "and the write it would have discarded is still there"
    );
    if let Some(directory) = kept.parent() {
        std::fs::remove_dir_all(directory).expect("clean up the kept scratch");
    }
}

/// The editor door is held to the inline budget like every other, and a save it refuses for
/// that reason keeps the user's text the way a save refused for a moved body does.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_past_the_inline_budget_is_refused_and_keeps_what_the_user_typed() {
    use std::os::unix::fs::PermissionsExt as _;

    let _guard = meka_base::entry::EDITOR_ENV_LOCK.lock().await;
    let store = MemoryStore::for_test()
        .await
        .expect("store")
        .with_inline_max_bytes_for_test(16);
    store
        .write(WriteRequest {
            name: "rule".to_string(),
            description: Some("d".to_string()),
            body: Some("ORIGINAL".to_string()),
            load: Some(memory::Load::Inline),
            ..WriteRequest::default()
        })
        .await
        .expect("8 of 16");
    let temp = tempfile::tempdir().expect("tempdir");
    let editor = temp.path().join("editor.sh");
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf ' plus a long addition' >> \"$1\"\n",
    )
    .expect("write the editor");
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let _editor_env = EditorEnv::pointing_at(&editor);

    let error = run_edit(&store, "rule", None)
        .await
        .expect_err("29 of 16 must be refused");
    let message = error.to_string();
    assert!(
        message.contains("inline memories would total 29 B against the 16 B inline budget"),
        "{message}"
    );
    let kept = message
        .rsplit("it is in ")
        .next()
        .map(std::path::PathBuf::from)
        .expect("the message must name the file");
    assert_eq!(
        std::fs::read_to_string(&kept).expect("read it back"),
        "ORIGINAL plus a long addition"
    );
    assert_eq!(
        store
            .get("rule", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .body
            .as_deref(),
        Some("ORIGINAL"),
        "nothing of the refused save lands"
    );
    if let Some(directory) = kept.parent() {
        std::fs::remove_dir_all(directory).expect("clean up the kept scratch");
    }
}

/// A successful edit leaves nothing behind, which is what makes keeping it on failure a signal.
#[cfg(unix)]
#[tokio::test]
async fn a_saved_edit_removes_its_scratch_directory() {
    use std::os::unix::fs::PermissionsExt as _;

    let _guard = meka_base::entry::EDITOR_ENV_LOCK.lock().await;
    let store = store_with(&[("note", 5, "d", "ORIGINAL")]).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let editor = temp.path().join("editor.sh");
    std::fs::write(&editor, "#!/bin/sh\nprintf ' edited' >> \"$1\"\n").expect("write");
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let before = scratch_directory_count();
    let _editor_env = EditorEnv::pointing_at(&editor);

    run_edit(&store, "note", None)
        .await
        .expect("the edit saves");
    assert_eq!(
        store
            .get("note", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .body
            .as_deref(),
        Some("ORIGINAL edited")
    );
    assert_eq!(
        scratch_directory_count(),
        before,
        "a saved edit must not leave a memory body in the temp directory"
    );
}

/// How many `meka memory edit` scratch directories are sitting in the temp directory.
#[cfg(unix)]
fn scratch_directory_count() -> usize {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("meka-memory-edit-")
        })
        .count()
}

/// An editor that changed nothing leaves no copy of the note in the temp directory.
///
/// The other side of keeping a failed edit, and the one a naive "does the scratch file exist"
/// test gets wrong: `edit_in` writes the file *before* launching the editor, so it exists even
/// when `$EDITOR` was a typo or the user quit with `:cq`. Judging on existence left a permanent
/// plaintext copy of a private note in `/tmp` on every such attempt, and claimed an edit had
/// been lost that was never made.
#[cfg(unix)]
#[tokio::test]
async fn an_editor_that_changed_nothing_leaves_no_copy_behind() {
    let _guard = meka_base::entry::EDITOR_ENV_LOCK.lock().await;
    let store = store_with(&[("private", 5, "d", "a private note")]).await;
    let before = scratch_directory_count();
    // Exits non-zero without touching the file, as `:cq` or a refused editor does.
    let _editor_env = EditorEnv::pointing_at(Path::new("/bin/false"));

    let error = run_edit(&store, "private", None)
        .await
        .expect_err("a failed editor is a failed edit");
    let message = error.to_string();
    assert!(
        !message.contains("it is in"),
        "nothing was typed, so there is nothing to point at: {message}"
    );
    assert_eq!(
        scratch_directory_count(),
        before,
        "and no copy of the note may be left in the temp directory"
    );
}

/// An editor that saved the work under a different name keeps the directory, and says so.
///
/// `:saveas other.md` then `:q!` is an ordinary thing to do and leaves the scratch file gone
/// with the user's writing beside it. Judging on the scratch file's existence read that as
/// "nothing to keep" and deleted the lot.
#[cfg(unix)]
#[tokio::test]
async fn an_editor_that_renamed_the_file_keeps_what_it_left() {
    use std::os::unix::fs::PermissionsExt as _;

    let _guard = meka_base::entry::EDITOR_ENV_LOCK.lock().await;
    let store = store_with(&[("note", 5, "d", "the stored body")]).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let editor = temp.path().join("saveas.sh");
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf 'AN HOUR OF WRITING' > \"$(dirname \"$1\")/other.md\"\nrm -f \"$1\"\n",
    )
    .expect("write the editor");
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let _editor_env = EditorEnv::pointing_at(&editor);

    let message = run_edit(&store, "note", None)
        .await
        .expect_err("reading the body back must fail")
        .to_string();
    let kept = message
        .rsplit("it is in ")
        .next()
        .map(std::path::PathBuf::from)
        .expect("the message must name where the work is");
    assert!(
        kept.is_dir(),
        "with the scratch file gone it must name the directory: {message}"
    );
    assert_eq!(
        std::fs::read_to_string(kept.join("other.md")).expect("the renamed file"),
        "AN HOUR OF WRITING",
        "and the user's work must still be there"
    );
    std::fs::remove_dir_all(&kept).expect("clean up");
}

/// An editor that saved elsewhere and left the body alone still keeps what it wrote.
///
/// The `edited == original` branch, which is reached when the scratch file comes back
/// byte-identical: `:saveas other.md` then `:wq` is exactly that, since vim writes the buffer
/// to the new name and never touches the original. Discarding unconditionally on that branch
/// while its sibling keeps the directory is one exit covered and not the other: exit 0,
/// nothing printed, the user's writing deleted.
#[cfg(unix)]
#[tokio::test]
async fn an_editor_that_saved_elsewhere_without_touching_the_body_keeps_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let _guard = meka_base::entry::EDITOR_ENV_LOCK.lock().await;
    let store = store_with(&[("note", 5, "d", "the stored body")]).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let editor = temp.path().join("saveas.sh");
    // Writes beside the scratch file and leaves it exactly as found, then exits 0.
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf 'AN HOUR OF WRITING' > \"$(dirname \"$1\")/other.md\"\n",
    )
    .expect("write the editor");
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let _editor_env = EditorEnv::pointing_at(&editor);

    run_edit(&store, "note", None)
        .await
        .expect("the body is unchanged, which is not an error");

    let kept: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .expect("temp dir")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("meka-memory-edit-"))
        })
        .collect();
    let holding = kept
        .iter()
        .find(|directory| directory.join("other.md").is_file())
        .expect("the directory holding the user's writing must survive");
    assert_eq!(
        std::fs::read_to_string(holding.join("other.md")).expect("read"),
        "AN HOUR OF WRITING"
    );
    std::fs::remove_dir_all(holding).expect("clean up");
}

/// A name the store holds but a filesystem cannot take stops the export before it writes.
///
/// Anything writing straight to the column can land a name `validate_entry_name` would have
/// refused, such as `nul.md`; `meka memory export` then wrote some files, hit that row, and
/// aborted, and the retry answered "directory is not empty", naming neither the cause nor
/// the remedy. Checked as a set, before anything is written.
#[tokio::test]
async fn an_unexportable_name_stops_the_export_before_it_writes_anything() {
    let store = MemoryStore::for_test().await.expect("store");
    // Past the CLI door, as a hand-edited database would.
    for name in ["aaa", "nul", "zzz"] {
        store
            .write(WriteRequest {
                name: name.to_string(),
                description: Some("a note".to_string()),
                tags: None,
                body: Some("body".to_string()),
                priority: None,
                ..WriteRequest::default()
            })
            .await
            .expect("write");
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("export");
    let error = run_export(&store, &directory, None)
        .await
        .expect_err("must refuse");
    let message = error.to_string();
    assert!(
        message.contains("nul"),
        "it must name the offender: {message}"
    );
    assert!(
        message.contains("nothing exported"),
        "and say the export did not happen: {message}"
    );
    assert!(
        std::fs::read_dir(&directory).is_err()
            || std::fs::read_dir(&directory)
                .expect("read")
                .next()
                .is_none(),
        "no partial export may be left behind for the retry to trip over"
    );
}

/// A project a filesystem cannot take as a directory stops the export as such a name does:
/// the column is written only through doors that check it, and the export is where it
/// becomes a path.
#[tokio::test]
async fn an_unexportable_project_stops_the_export_before_it_writes_anything() {
    let store = MemoryStore::for_test().await.expect("store");
    for project in ["fine", "../escape"] {
        store
            .write(WriteRequest {
                name: "note".to_string(),
                description: Some("a note".to_string()),
                view: MemoryView::All,
                project: Some(project.to_string()),
                ..WriteRequest::default()
            })
            .await
            .expect("write");
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("export");
    let error = run_export(&store, &directory, None)
        .await
        .expect_err("must refuse");
    let message = error.to_string();
    assert!(
        message.contains("escape") && message.contains("nothing exported"),
        "{message}"
    );
    assert!(
        !temp.path().join("escape").exists() && std::fs::read_dir(&directory).is_err(),
        "nothing may be written"
    );
}

/// An export is readable only by its owner, as the store it came from is.
///
/// `std::fs::write` and `create_dir_all` take the umask, which at the default 022 published
/// every memory body at 0644 inside a 0755 directory. The database is 0600, and `run_edit` two
/// functions above goes to the trouble of 0700/0600 for a scratch file that exists for the
/// length of an editing session, while the command whose whole job is to be a backup
/// published the lot.
#[cfg(unix)]
#[tokio::test]
async fn an_export_is_readable_only_by_its_owner() {
    use std::os::unix::fs::PermissionsExt as _;

    let store = store_with(&[("alpha", 2, "first note", "private")]).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("export");
    run_export(&store, &directory, None).await.expect("export");

    let directory_mode = std::fs::metadata(&directory)
        .expect("stat the directory")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        directory_mode, 0o700,
        "the export directory must be private"
    );
    let file_mode = std::fs::metadata(directory.join("alpha.md"))
        .expect("stat the file")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600, "and so must every memory in it");
}

/// A description the import would refuse stops the export, rather than writing a snapshot
/// that cannot be read back.
///
/// A control character is not whitespace, so the store takes `\u{1}` as a description, and the
/// import refuses a file whose description says nothing once rendered: a snapshot holding one
/// would not restore.
#[tokio::test]
async fn a_description_the_import_would_refuse_stops_the_export() {
    let store = MemoryStore::for_test().await.expect("store");
    for (name, description) in [("fine", "an ordinary note"), ("blank", "\u{1}\u{200b}")] {
        store
            .write(WriteRequest {
                name: name.to_string(),
                description: Some(description.to_string()),
                tags: None,
                body: Some("body".to_string()),
                priority: None,
                ..WriteRequest::default()
            })
            .await
            .expect("write");
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("export");
    let error = run_export(&store, &directory, None)
        .await
        .expect_err("must refuse");
    let message = error.to_string();
    assert!(
        message.contains("blank"),
        "it must name the offender: {message}"
    );
    assert!(
        message.contains("would not read back"),
        "and say what would go wrong: {message}"
    );
    assert!(
        std::fs::read_dir(&directory).is_err(),
        "and no file may be written, not even the exportable one"
    );
}

/// An export that cannot create its directory says so, and creates nothing.
///
/// The reachable half of the failure path. A mid-loop write failure cannot be arranged
/// deterministically (the directory has to be empty for the export to start, so there is
/// nothing to plant that would fail on the second file rather than the first), which is why
/// the cleanup itself is unit-tested in
/// [`a_partial_export_is_removed_without_touching_what_it_did_not_write`] instead.
#[cfg(unix)]
#[tokio::test]
async fn an_export_that_cannot_create_its_directory_creates_nothing() {
    use std::os::unix::fs::PermissionsExt as _;

    let store = store_with(&[("alpha", 2, "first", "a"), ("beta", 2, "second", "b")]).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let parent = temp.path().join("readonly");
    std::fs::create_dir(&parent).expect("create");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o500))
        .expect("make read-only");

    // Running as root ignores the mode bits, so the failure this test needs cannot be
    // arranged. Probed rather than assumed, so the test never claims to have checked something
    // it did not.
    if std::fs::create_dir(parent.join(".probe")).is_ok() {
        std::fs::remove_dir(parent.join(".probe")).expect("remove the probe");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).expect("restore");
        return;
    }

    let directory = parent.join("export");
    let error = run_export(&store, &directory, None)
        .await
        .expect_err("must fail");
    assert!(error.to_string().contains("failed to create"), "{error}");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).expect("restore");
    assert!(
        !directory.exists(),
        "a failed export must not leave a directory a restore could mistake for a snapshot"
    );
}

/// The cleanup removes what the export wrote and nothing else.
///
/// Unit-tested directly because a mid-loop I/O failure cannot be arranged deterministically:
/// the directory has to be empty for the export to start, so there is nothing to plant that
/// would fail on the second file rather than the first.
#[test]
fn a_partial_export_is_removed_without_touching_what_it_did_not_write() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("export");
    std::fs::create_dir(&directory).expect("create");
    let ours = directory.join("alpha.md");
    let theirs = directory.join("not-ours.txt");
    std::fs::write(&ours, "written by this export").expect("write");
    std::fs::write(&theirs, "was here first").expect("write");

    // `created_directory` false: the user pointed at a directory that already existed, so it is
    // theirs to keep even once it is empty again.
    let remaining = remove_partial_export(std::slice::from_ref(&ours), &[], &directory, false);
    assert_eq!(remaining, 0, "everything it wrote must come back out");
    assert!(!ours.exists(), "the export's own file is gone");
    assert!(theirs.exists(), "and a file it never wrote is untouched");
    assert!(directory.exists(), "as is a directory it did not create");

    // And one it did create is taken away with its contents, the project directories it made
    // under it included, since the root cannot go while they stand.
    let owned = temp.path().join("owned");
    let project = owned.join("webdev");
    std::fs::create_dir_all(&project).expect("create");
    let file = owned.join("beta.md");
    let filed = project.join("beta.md");
    std::fs::write(&file, "x").expect("write");
    std::fs::write(&filed, "y").expect("write");
    assert_eq!(
        remove_partial_export(&[file, filed], std::slice::from_ref(&project), &owned, true),
        0
    );
    assert!(
        !owned.exists(),
        "a directory this run created is removed with its project directories"
    );
}

/// The export is what replaced the store being a directory of files, so it has to round-trip:
/// every memory becomes one parseable `<name>.md` carrying its metadata and body.
#[tokio::test]
async fn export_writes_one_parseable_file_per_memory() {
    let store = store_with(&[
        ("alpha", 2, "first note", "alpha body"),
        ("beta", 5, "second note", "beta body"),
    ])
    .await;
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("export");
    run_export(&store, &directory, None).await.expect("export");

    let alpha = std::fs::read_to_string(directory.join("alpha.md")).expect("alpha");
    let (frontmatter, body) =
        meka_base::entry::split_frontmatter(&alpha).expect("must have frontmatter");
    let parsed: yaml_serde::Value = yaml_serde::from_str(frontmatter).expect("parses");
    assert_eq!(parsed["description"].as_str(), Some("first note"));
    assert_eq!(parsed["priority"].as_i64(), Some(2));
    assert_eq!(parsed["tags"][0].as_str(), Some("infra"));
    assert!(parsed["created"].as_str().is_some(), "{frontmatter}");
    assert_eq!(body.trim(), "alpha body");
    assert!(directory.join("beta.md").is_file());

    // A second export into the same directory is refused: a snapshot that merges would keep a
    // stale file for a memory since deleted, and never quite match the store.
    let error = run_export(&store, &directory, None)
        .await
        .expect_err("must refuse a non-empty directory");
    assert!(error.to_string().contains("not empty"), "{error}");
}

/// An export imports back into an empty store as it was: the same memories, bodies, stamps
/// and read counts, project memories under their project. A directory without the manifest,
/// and a manifest at a version this build does not read, are refused before anything moves.
#[tokio::test]
async fn an_export_imports_back_as_it_was() {
    let source_database = crate::store::Store::for_test().await;
    source_database.add_project("ops").await.expect("project");
    let source =
        source_database.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    for (name, project, body) in [("tone", "", "Be brief."), ("deploy", "ops", "Run it.")] {
        source
            .write(WriteRequest {
                name: name.to_string(),
                description: Some(format!("{name} description")),
                tags: Some(vec!["t".to_string()]),
                body: Some(body.to_string()),
                priority: Some(2),
                view: MemoryView::for_operator(Some(project)),
                ..WriteRequest::default()
            })
            .await
            .expect("write");
    }
    source
        .record_read("tone", &MemoryView::Global)
        .await
        .expect("a read");
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("export");
    run_export(&source, &directory, None).await.expect("export");
    assert_eq!(
        std::fs::read_to_string(directory.join(memory::MEMORY_EXPORT_MANIFEST)).expect("manifest"),
        "format_version = 1\n"
    );
    assert!(directory.join("ops").join("deploy.md").is_file());

    let target_database = crate::store::Store::for_test().await;
    target_database.add_project("ops").await.expect("project");
    let target =
        target_database.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    run_import(&target, &directory, false)
        .await
        .expect("import");
    let exported = source.export_all(&MemoryView::All).await.expect("source");
    let imported = target.export_all(&MemoryView::All).await.expect("target");
    let shape = |memories: &[memory::Memory]| {
        memories
            .iter()
            .map(|memory| {
                (
                    memory.name.clone(),
                    memory.project.clone(),
                    memory.description.clone(),
                    memory.body.clone(),
                    memory.tags.clone(),
                    memory.priority,
                    memory.created_at,
                    memory.verified_at,
                    memory.read_count,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shape(&imported), shape(&exported));
    assert_eq!(imported[0].read_count, 1, "the read count rides along");

    let bare = temp.path().join("bare");
    std::fs::create_dir_all(&bare).expect("mkdir");
    std::fs::write(bare.join("tone.md"), "---\ndescription: x\n---\n\n\n").expect("file");
    let refused = run_import(&target, &bare, true)
        .await
        .expect_err("no manifest");
    assert!(
        refused.to_string().contains("is not a memory export"),
        "{refused}"
    );
    std::fs::write(
        bare.join(memory::MEMORY_EXPORT_MANIFEST),
        "format_version = 2\n",
    )
    .expect("manifest");
    let refused = run_import(&target, &bare, true)
        .await
        .expect_err("a version this build does not read");
    assert_eq!(
        refused.to_string(),
        "unsupported memory export format_version 2 (this build supports 1)"
    );
    assert!(
        target
            .get("tone", &MemoryView::All)
            .await
            .expect("get")
            .is_some_and(|tone| tone.description == "tone description"),
        "nothing moved"
    );
}
