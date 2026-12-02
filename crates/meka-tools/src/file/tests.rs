use std::{collections::HashMap, sync::Arc};

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::*;

fn tracker_for_test() -> ReadTracker {
    Arc::new(RwLock::new(HashMap::new()))
}

/// Seed the tracker as though `path` had just been read, stamped with its current state, so an
/// `file_edit` under test passes the freshness gate the way a real read would leave it.
async fn mark_read(tracker: &ReadTracker, path: &std::path::Path) -> std::path::PathBuf {
    let canonical = meka_base::workspace::canonical_for_test(path);
    record_read(tracker, canonical.clone()).await;
    canonical
}

/// A client's files answering with a scripted outcome, so each branch of the routing rule can be
/// driven directly.
///
/// The serving variant models a real editor rather than a fixed reply: it holds a buffer that
/// reads return and writes update. Freshness on this route is judged by comparing what the
/// editor served then against what it serves now, so a fixture that answered the same string
/// forever could not tell a working check from an absent one.
struct ScriptedFiles {
    /// Consulted only when there is no buffer, which is how the failure fixtures answer.
    read: Delegation<String>,
    write: Delegation<()>,
    buffer: std::sync::Mutex<Option<String>>,
    delegated_writes: std::sync::Mutex<Vec<std::path::PathBuf>>,
}

impl ScriptedFiles {
    /// A client that will not serve the path at all, the way an editor answers for files
    /// outside the project it has open.
    fn unservable() -> Self {
        Self {
            read: Delegation::Failed(meka_base::ports::FilesError::unservable_path(
                "fs/read_text_file failed: Resource not found",
            )),
            write: Delegation::Failed(meka_base::ports::FilesError::unservable_path(
                "fs/write_text_file failed: Resource not found",
            )),
            buffer: std::sync::Mutex::new(None),
            delegated_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// A client whose *read* probe failed but which still accepts the write.
    ///
    /// The shape the degraded arm is written for: the path is not disowned, so the write goes
    /// to the client; only `old_text` falls back to disk.
    fn transient_read_only() -> Self {
        Self {
            read: Delegation::Failed(meka_base::ports::FilesError::new(
                "fs/read_text_file failed: Internal error",
            )),
            write: Delegation::Served(()),
            buffer: std::sync::Mutex::new(None),
            delegated_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// A client that owns the path but failed this time round.
    fn transient() -> Self {
        Self {
            read: Delegation::Failed(meka_base::ports::FilesError::new(
                "fs/read_text_file failed: Internal error",
            )),
            write: Delegation::Failed(meka_base::ports::FilesError::new(
                "fs/write_text_file failed: Internal error",
            )),
            buffer: std::sync::Mutex::new(None),
            delegated_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// A client serving its in-buffer view, which differs from the on-disk bytes.
    fn serving(buffer: &str) -> Self {
        Self {
            read: Delegation::Served(buffer.to_string()),
            write: Delegation::Served(()),
            buffer: std::sync::Mutex::new(Some(buffer.to_string())),
            delegated_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// A client that owns the path and was still holding the request when the user pressed
    /// stop, so no answer is coming: the answer to a request the turn's stop cut short.
    fn canceled(buffer: Option<&str>) -> Self {
        Self {
            read: Delegation::Failed(meka_base::ports::FilesError::canceled("fs/read_text_file")),
            write: Delegation::Failed(meka_base::ports::FilesError::canceled("fs/write_text_file")),
            buffer: std::sync::Mutex::new(buffer.map(str::to_string)),
            delegated_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Someone else changes the document: the user typing, or the editor reloading a file that
    /// was rewritten underneath it.
    fn set_buffer(&self, text: &str) {
        *self.buffer.lock().expect("lock") = Some(text.to_string());
    }
}

#[async_trait]
impl meka_base::ports::Files for ScriptedFiles {
    async fn read(
        &self,
        _path: &Path,
        _line: Option<u32>,
        _limit: Option<u32>,
    ) -> Delegation<String> {
        match self.buffer.lock().expect("lock").clone() {
            Some(text) => Delegation::Served(text),
            None => self.read.clone(),
        }
    }

    async fn write(&self, path: &Path, content: &str) -> Delegation<()> {
        self.delegated_writes
            .lock()
            .expect("lock")
            .push(path.to_path_buf());
        let outcome = self.write.clone();
        // An accepted write lands in the document, so later reads see it. Without this the
        // fixture would serve pre-edit text forever and consecutive edits could not be tested.
        if matches!(outcome, Delegation::Served(()))
            && let Some(buffer) = self.buffer.lock().expect("lock").as_mut()
        {
            *buffer = content.to_string();
        }
        outcome
    }

    fn accepts_writes(&self) -> bool {
        !matches!(self.write, Delegation::Local)
    }
}

/// Reports how many tool calls are inside the tool body at once. Every `file_edit` consults
/// the delegate after it has taken the path lock, so a count taken here is a count taken
/// where the lock is supposed to have serialized things. Answers `Delegation::Local`, leaving
/// the edit to read locally exactly as [`meka_base::ports::Unattended`] does.
#[derive(Default)]
struct ConcurrencyProbe {
    inside: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl meka_base::ports::Files for ConcurrencyProbe {
    async fn read(
        &self,
        _path: &Path,
        _line: Option<u32>,
        _limit: Option<u32>,
    ) -> Delegation<String> {
        use std::sync::atomic::Ordering;
        let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        // Long enough that the other call is certainly polled while this one is parked here,
        // so a missing lock shows up as a peak of two rather than as a lost race.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        self.inside.fetch_sub(1, Ordering::SeqCst);
        Delegation::Local
    }

    async fn write(&self, _path: &Path, _content: &str) -> Delegation<()> {
        Delegation::Local
    }

    fn accepts_writes(&self) -> bool {
        false
    }
}

/// The lost-edit test above passes with the path lock removed, because the freshness check
/// catches the interleaving it happens to produce: the first write lands before the second
/// read, so the second edit is refused as stale. The freshness check cannot catch the other
/// one, where both edits read and both pass the gate before either writes: the recorded
/// stamp is the pre-edit one for both, so both are judged fresh and the second write
/// discards the first. Only the lock closes that, so pin the lock rather than the symptom:
/// while one edit is inside the tool body, no second edit may enter it.
#[tokio::test]
async fn one_edit_holds_the_path_until_it_is_done_with_it() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("shared.txt");
    std::fs::write(&file_path, "alpha\nbeta\n").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    let probe = Arc::new(ConcurrencyProbe::default());
    // One scope, as one registry hands its tools; the lock map is what it shares.
    let scope = meka_base::workspace::WriteScope::unconfined();
    let make_tool = || EditFileTool {
        scope: scope.clone(),
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let path_arg = file_path.to_str().expect("path").to_string();

    let tool_one = make_tool();
    let tool_two = make_tool();
    let (first, second) = tokio::join!(
        tool_one.execute(
            serde_json::json!({"path": path_arg, "old_string": "alpha", "new_string": "ALPHA"}),
            crate::ToolContext {
                files: probe.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        ),
        tool_two.execute(
            serde_json::json!({"path": path_arg, "old_string": "beta", "new_string": "BETA"}),
            crate::ToolContext {
                files: probe.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        ),
    );
    first.expect("first edit");
    second.expect("second edit");

    assert_eq!(
        probe.peak.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "two edits on one path were inside the tool body at the same time",
    );
}

/// An editor that takes a read and answers it only when the test says so, as one showing a dialog
/// holds `fs/read_text_file` for as long as the dialog stays open.
#[derive(Default)]
struct StalledEditor {
    reading: tokio::sync::Notify,
    answer: tokio::sync::Notify,
}

#[async_trait]
impl meka_base::ports::Files for StalledEditor {
    async fn read(
        &self,
        _path: &Path,
        _line: Option<u32>,
        _limit: Option<u32>,
    ) -> Delegation<String> {
        self.reading.notify_one();
        self.answer.notified().await;
        Delegation::Local
    }

    async fn write(&self, _path: &Path, _content: &str) -> Delegation<()> {
        Delegation::Local
    }

    fn accepts_writes(&self) -> bool {
        false
    }
}

/// A call waiting for a path's write lock, through any door that takes one, answers its own stop
/// at once while the call holding the lock waits on an editor nobody bounds, and the holder goes on
/// unaffected. The clock is paused so the bound on the wait passes only once nothing else can run.
#[tokio::test(start_paused = true)]
async fn a_stopped_call_waiting_for_a_path_s_lock_returns_and_leaves_the_holder_alone() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("notes.md");
    std::fs::write(&file_path, "alpha\n").expect("write");
    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    let scope = meka_base::workspace::WriteScope::unconfined();
    let site =
        || crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test());
    let path_arg = file_path.to_str().expect("path").to_string();
    let editor = Arc::new(StalledEditor::default());

    let edit = EditFileTool {
        scope: scope.clone(),
        read_tracker: tracker.clone(),
        site: site(),
    };
    let holder = tokio::spawn({
        let input =
            serde_json::json!({"path": path_arg, "old_string": "alpha", "new_string": "ALPHA"});
        let context = crate::ToolContext {
            files: editor.clone(),
            ..crate::ToolContext::for_test(CancellationToken::new())
        };
        async move { edit.execute(input, context).await }
    });
    // The edit holds the path's lock across its read of the editor's buffer.
    editor.reading.notified().await;

    // Every door that takes a path's write lock, each waiting behind the edit. The store follows
    // the paused clock, so a wait on its connection's thread does not pass for idle time.
    let store = meka_store::Store::with_clock_for_test(
        meka_base::clock::Clock::following_tokio_for_test(chrono::Utc::now()),
    )
    .await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    store
        .save_scratchpad_entry(session_id, "draft", "beta\n")
        .await
        .expect("seed the entry");
    let waiters: [(&str, Arc<dyn crate::Tool>, serde_json::Value); 3] = [
        (
            "file_edit",
            Arc::new(EditFileTool {
                scope: scope.clone(),
                read_tracker: tracker.clone(),
                site: site(),
            }),
            serde_json::json!({"path": path_arg, "old_string": "alpha", "new_string": "beta"}),
        ),
        (
            "file_write",
            Arc::new(WriteFileTool {
                scope: scope.clone(),
                read_tracker: tracker.clone(),
                site: site(),
            }),
            serde_json::json!({"path": path_arg, "content": "beta\n", "force": true}),
        ),
        (
            "scratchpad_save_file",
            Arc::new(crate::scratchpad::ScratchpadSaveFileTool {
                scope: scope.clone(),
                store: store.clone(),
                parent_session_id: None,
                inherited_names: Vec::new(),
                read_tracker: tracker.clone(),
                site: site()
                    .with_session_id(crate::session::SharedSessionId::new(Some(session_id))),
            }),
            serde_json::json!({"name": "draft", "path": path_arg, "force": true}),
        ),
    ];
    for (name, tool, input) in waiters {
        let stop = CancellationToken::new();
        let waiter = tokio::spawn({
            let context = crate::ToolContext::for_test(stop.clone());
            async move { tool.execute(input, context).await }
        });
        stop.cancel();
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(60), waiter)
            .await
            .unwrap_or_else(|_| panic!("{name}, stopped, returns while the lock is still held"))
            .expect("join the stopped call");
        assert!(
            matches!(stopped, Err(MekaError::Interrupted)),
            "{name}: {stopped:?}"
        );
    }
    assert!(
        !holder.is_finished(),
        "the holder still waits on its editor"
    );

    editor.answer.notify_one();
    let edited = holder
        .await
        .expect("join the holder")
        .expect("the holder's edit");
    assert!(!edited.is_error, "{}", edited.text_content());
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "ALPHA\n"
    );
}

/// `file_read` at `read` refuses Meka's own config directory; only `unrestricted` reads it. The
/// sandbox and the write fence hold the same rule, and without it in the in-process read tools a
/// prompt-injected turn at `read` could read the credential store and `web_fetch` it out.
#[tokio::test]
async fn read_file_refuses_meka_s_own_directories_below_unrestricted() {
    use meka_base::permission::{EnabledPermissions, Permission, SharedPermission};

    let config_dir = tempfile::tempdir().expect("tempdir");
    let secret = config_dir.path().join("config.toml");
    std::fs::write(
        &secret,
        "[accounts.work]\nheaders = { Authorization = \"Bearer x\" }\n",
    )
    .expect("write config.toml");
    let directories =
        meka_base::paths::Directories::new(Some(config_dir.path().to_path_buf()), None);

    let read_only = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_permission(SharedPermission::new(
                Permission::Read,
                EnabledPermissions::ALL,
            ))
            .with_read_boundary(meka_base::workspace::ReadBoundary::unconfined(&directories)),
    };
    let refused = read_only
        .execute(
            serde_json::json!({"path": secret.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let unrestricted = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_read_boundary(meka_base::workspace::ReadBoundary::unconfined(&directories)),
    };
    let allowed = unrestricted
        .execute(
            serde_json::json!({"path": secret.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;

    let error = refused.expect_err("read refuses the store");
    assert!(
        error.to_string().contains("Meka's own directory"),
        "{error}"
    );
    assert!(
        allowed
            .expect("unrestricted reads it")
            .text_content()
            .contains("Bearer x"),
        "unrestricted reads what it may also write"
    );
}

/// `file_read` at `read` refuses Meka's own directory by the data volume's own path to it too. On
/// macOS every directory firmlinked into the system volume's tree is also reached under
/// `/System/Volumes/Data`, and canonicalization keeps that spelling, so a rule that knew the
/// directory by its usual path alone would read the credential store through the other.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn read_file_refuses_meka_s_own_directories_through_the_data_volume_s_path() {
    use meka_base::permission::{EnabledPermissions, Permission, SharedPermission};

    let config_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        config_dir.path().join("config.toml"),
        "[accounts.work]\nheaders = { Authorization = \"Bearer x\" }\n",
    )
    .expect("write config.toml");
    let usual = meka_base::workspace::canonical_for_test(config_dir.path());
    let through_the_volume = std::path::Path::new("/System/Volumes/Data")
        .join(usual.strip_prefix("/").expect("absolute"))
        .join("config.toml");
    assert!(
        through_the_volume.is_file(),
        "the premise: the data volume's own path reaches the file: {}",
        through_the_volume.display()
    );
    let directories =
        meka_base::paths::Directories::new(Some(config_dir.path().to_path_buf()), None);

    let read_only = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_permission(SharedPermission::new(
                Permission::Read,
                EnabledPermissions::ALL,
            ))
            .with_read_boundary(meka_base::workspace::ReadBoundary::unconfined(&directories)),
    };
    let refused = read_only
        .execute(
            serde_json::json!({"path": through_the_volume.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;

    let error = refused.expect_err("read refuses the store by its other path");
    assert!(
        error.to_string().contains("Meka's own directory"),
        "{error}"
    );
}

#[tokio::test]
async fn read_file_returns_the_whole_file() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("test.txt");
    std::fs::write(&file_path, "line1\nline2\nline3\n").expect("failed to write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    assert!(result.text_content().contains("line1"));
    assert!(result.text_content().contains("line3"));
}

/// A truncated PNG keeps a perfect 8-byte signature, so it sniffs as a clean pass-through;
/// base64'd into the conversation it would fail inside the provider's decoder, in a
/// `tool_result` already committed to the session, and fail every later turn as well. An error
/// here costs the model one tool call and nothing else.
#[tokio::test]
async fn read_file_refuses_an_image_that_does_not_decode() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("truncated.png");
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(64, 64, image::Rgba([9, 9, 9, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode");
    png.truncate(png.len() / 2);
    std::fs::write(&file_path, &png).expect("failed to write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a broken image is a tool error, not a failed turn");

    assert!(result.is_error, "{:?}", result.content);
    let text = result.text_content();
    assert!(text.contains("decode"), "says why: {text}");
    assert!(
        !result
            .content
            .iter()
            .any(|item| matches!(item, ToolResultContent::Image { .. })),
        "and forwards nothing the provider would choke on"
    );
}

#[tokio::test]
async fn read_file_falls_back_when_client_cannot_serve_path() {
    // A delegate failure must not abort the read: editors serve `fs/read_text_file` only for
    // the project they have open, so every skill, prompt, and config file read under ACP would
    // become a hard tool error with the file sitting right there, readable.
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("outside-the-project.md");
    std::fs::write(&file_path, "on-disk contents\n").expect("failed to write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::unservable()),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("a path the client cannot serve must still be readable locally");

    assert!(!result.is_error);
    assert!(result.text_content().contains("on-disk contents"));
}

#[tokio::test]
async fn read_file_surfaces_transient_delegate_failure() {
    // A client that owns the file and merely failed this time may be holding unsaved changes.
    // Reading disk bytes would hand the model a stale view of a file the user is editing.
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("owned-by-the-editor.md");
    std::fs::write(&file_path, "stale on-disk contents\n").expect("failed to write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::transient()),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect_err("a transient delegate failure must not silently read stale bytes");
    assert!(error.to_string().contains("Internal error"), "{}", error);
}

/// The agent dispatches every tool call in one assistant message concurrently, so without
/// serialization two `file_edit` calls on the same file both read the original, both pass the
/// freshness gate against a stamp taken before either wrote, and the second write discards the
/// first, with both results reporting success. Serializing them means the loser sees the
/// winner's content: either it applies on top, or its `old_string` no longer matches and it
/// says so. Silently reporting two successes for one surviving edit is the outcome ruled out.
#[tokio::test]
async fn concurrent_edits_to_one_file_cannot_both_report_success_and_lose_one() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("shared.txt");
    std::fs::write(&file_path, "alpha\nbeta\n").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    // One scope, as one registry hands its tools; the lock map is what it shares.
    let scope = meka_base::workspace::WriteScope::unconfined();
    let make_tool = || EditFileTool {
        scope: scope.clone(),
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let path_arg = file_path.to_str().expect("path").to_string();

    let tool_one = make_tool();
    let tool_two = make_tool();
    let (first, second) = tokio::join!(
        tool_one.execute(
            serde_json::json!({"path": path_arg, "old_string": "alpha", "new_string": "ALPHA"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        ),
        tool_two.execute(
            serde_json::json!({"path": path_arg, "old_string": "beta", "new_string": "BETA"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        ),
    );

    let final_content = std::fs::read_to_string(&file_path).expect("read back");
    let succeeded = [&first, &second]
        .iter()
        .filter(|result| result.as_ref().is_ok_and(|output| !output.is_error))
        .count();
    let applied =
        usize::from(final_content.contains("ALPHA")) + usize::from(final_content.contains("BETA"));

    assert_eq!(
        succeeded, applied,
        "every reported success must be visible on disk; got {succeeded} success(es) but {applied} edit(s) \
             applied in {final_content:?}"
    );
}

/// An empty `old_string` matches everywhere. With `replace_all` it would splice `new_string`
/// between every character of the file and report the edit as a success.
#[tokio::test]
async fn an_empty_old_string_is_refused_before_it_touches_the_file() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("keep.txt");
    std::fs::write(&file_path, "abc\n").expect("write");
    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let outcome = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "",
                "new_string": "X",
                "replace_all": true,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(
        matches!(outcome, Err(MekaError::ToolExecution { ref message, .. }) if message.contains("old_string")),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "abc\n",
        "the file is untouched"
    );
}

#[tokio::test]
async fn edit_file_runs_locally_when_client_cannot_serve_path() {
    // ACP must not be less capable than the terminal: an editor's project boundary should not
    // decide which files the agent is allowed to edit.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("skill.md");
    std::fs::write(&file_path, "before\n").expect("write");

    let client = Arc::new(ScriptedFiles::unservable());
    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "before",
                "new_string": "after",
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("an unservable path must still be editable locally");

    assert!(!result.is_error);
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "after\n"
    );
    // The user has to be told the editor's buffer and undo history do not know about this.
    assert!(
        result
            .text_content()
            .contains("declined to serve this path"),
        "local write must be disclosed, got: {}",
        result.text_content(),
    );
}

#[tokio::test]
async fn edit_file_surfaces_transient_delegate_failure() {
    // The data-loss shape: if the pre-read fell back to disk while the editor held unsaved
    // changes, the edit would be computed from stale bytes and then written through the
    // delegate, overwriting the user's unsaved work.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("owned.md");
    std::fs::write(&file_path, "before\n").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "before",
                "new_string": "after",
            }),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::transient()),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect_err("a transient pre-read failure must not produce a local edit");
    assert!(error.to_string().contains("Internal error"), "{}", error);
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "before\n",
        "the file must be untouched"
    );
}

/// The Zed workflow: a file open with unsaved edits, read through the delegate, then saved by
/// the user before the agent edits it. The save moves the disk stamp while changing nothing the
/// agent had not already been shown, so a disk comparison would refuse the edit and blame a
/// concurrent writer that does not exist.
#[tokio::test]
async fn a_delegated_read_is_not_invalidated_by_the_user_saving() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("open-in-editor.md");
    std::fs::write(&file_path, "saved bytes\n").expect("write");
    let canonical = meka_base::workspace::canonical_for_test(&file_path);

    // Read through the editor, which is holding unsaved changes.
    let client = Arc::new(ScriptedFiles::serving("unsaved buffer\n"));
    let tracker = tracker_for_test();
    record_delegated_read(&tracker, canonical.clone(), "unsaved buffer\n").await;

    // The user hits save: the disk now matches the buffer, and its stamp has moved.
    std::fs::write(&file_path, "unsaved buffer\n").expect("save");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "buffer",
                "new_string": "BUFFER"
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("should return Ok");

    assert!(
        !result.is_error,
        "saving one's own unsaved edits is not a third party overwriting the file: {}",
        result.text_content()
    );
}

/// The same false alarm one step later. The edit itself re-stamps the file, and stamping a
/// delegated write from disk would put the tracker straight back into the state the test above
/// exists to prevent: the write went to the editor's document, so the disk it left behind is
/// still the user's to save whenever they like.
#[tokio::test]
async fn a_delegated_write_is_not_invalidated_by_the_user_saving() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("open-in-editor.md");
    std::fs::write(&file_path, "saved bytes\n").expect("write");
    let canonical = meka_base::workspace::canonical_for_test(&file_path);

    let client = Arc::new(ScriptedFiles::serving("alpha in the buffer\n"));
    let tracker = tracker_for_test();
    record_delegated_read(&tracker, canonical.clone(), "alpha in the buffer\n").await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let first = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "alpha",
                "new_string": "beta"
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("should return Ok");
    assert!(!first.is_error, "{}", first.text_content());

    // The user saves. The document the editor serves is unchanged (it already held the
    // agent's edit), so nothing the agent was shown has moved; only the bytes on disk.
    std::fs::write(&file_path, "something else entirely\n").expect("save");

    let second = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "beta",
                "new_string": "gamma"
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("should return Ok");
    assert!(
        !second.is_error,
        "a delegated write must be stamped in the editor's terms, not the disk's: {}",
        second.text_content()
    );
}

/// A regex read is a read, so it has to leave the tracker in the same terms as any other.
///
/// Routing locally on the grounds that searching has no `fs/*` call of its own breaks the
/// find-then-edit path (grep for the anchor, then edit it) by searching the disk while the
/// edit goes to the buffer, and recording a stamp the freshness check cannot compare against
/// that buffer. The check does not fail loudly in that state; it declines to run.
#[tokio::test]
async fn a_delegated_regex_read_searches_and_stamps_the_editors_copy() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("open-in-editor.md");
    std::fs::write(&file_path, "on disk only\n").expect("write");

    let client = Arc::new(ScriptedFiles::serving("needle in the buffer\n"));
    let tracker = tracker_for_test();
    let read = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let found = read
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "regex": "needle"
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext {
                    files: client.clone(),
                    ..crate::ToolContext::for_test(CancellationToken::new())
                }
            },
        )
        .await
        .expect("should return Ok");
    let text = found.text_content();
    assert!(
        text.contains("needle in the buffer"),
        "a search must run over the document the editor holds: {text}"
    );

    // Someone rewrites the document between the search and the edit.
    client.set_buffer("needle, and a paragraph the agent has never seen\n");

    let edit = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = edit
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "needle",
                "new_string": "pin"
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext {
                    files: client.clone(),
                    ..crate::ToolContext::for_test(CancellationToken::new())
                }
            },
        )
        .await
        .expect("should return Ok");
    assert!(
        result.is_error,
        "a search read must arm the same freshness check every other read does"
    );
    assert!(result.text_content().contains("changed in the editor"));
}

/// The other half: an editor-hosted file whose document changes between the read and the edit
/// must be refused.
///
/// This is the ordinary case, not an exotic one. An editor serves its copy of every file it
/// owns, saved or not, so under ACP essentially every project file is read through the
/// delegate. Exempting that route from freshness checking altogether (which is what comparing
/// it against the disk and then giving up amounts to) switches the protection off for the
/// whole project, and nothing that only tests the no-false-alarm direction can see it.
///
/// The replacement text is still present in the new document, so a `not found` rejection cannot
/// be what fires here.
#[tokio::test]
async fn a_delegated_read_is_invalidated_by_the_document_changing() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("open-in-editor.md");
    std::fs::write(&file_path, "alpha\n").expect("write");
    let canonical = meka_base::workspace::canonical_for_test(&file_path);

    let client = Arc::new(ScriptedFiles::serving("alpha\n"));
    let tracker = tracker_for_test();
    record_delegated_read(&tracker, canonical.clone(), "alpha\n").await;

    // Someone rewrites the document: the user typing into the buffer, or the editor reloading
    // a file that a shell command or another agent rewrote underneath it.
    client.set_buffer("alpha, plus a paragraph the agent has never seen\n");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "alpha",
                "new_string": "beta"
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("should return Ok");

    assert!(
        result.is_error,
        "a document that moved under the agent must be reported, not edited blind"
    );
    let text = result.text_content();
    assert!(text.contains("changed in the editor"), "{text}");
    assert!(!text.contains("must be read before editing"), "{text}");
}

#[tokio::test]
async fn edit_file_writes_back_through_the_route_it_read_from() {
    // Route consistency: the edit was computed from the client's buffer, so it has to be
    // applied there. Writing it to disk instead would drop it the moment the buffer is saved.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("open-in-editor.md");
    std::fs::write(&file_path, "stale disk bytes\n").expect("write");
    let canonical = meka_base::workspace::canonical_for_test(&file_path);

    let client = Arc::new(ScriptedFiles::serving("unsaved buffer\n"));
    let tracker = tracker_for_test();
    record_read(&tracker, canonical.clone()).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "unsaved buffer",
                "new_string": "edited buffer",
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("edit against the client's buffer");

    assert!(!result.is_error);
    assert_eq!(
        client.delegated_writes.lock().expect("lock").as_slice(),
        &[canonical],
        "the edit must be applied where it was read from"
    );
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "stale disk bytes\n",
        "a delegated edit must not also touch the local file"
    );
    assert!(
        !result.text_content().contains("declined to serve"),
        "a delegated write has nothing to disclose"
    );
}

/// A client may advertise `fs.readTextFile` without `fs.writeTextFile`: it reads for Meka but
/// leaves the write to it, and its buffer does not follow what lands on disk. Each edit is
/// computed from disk, where the last one landed, so the second keeps the first, and each
/// result says the editor's buffer now differs.
#[tokio::test]
async fn consecutive_edits_compose_when_the_client_takes_no_writes() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("open.md");
    std::fs::write(&file_path, "one\ntwo\n").expect("write");
    let canonical = meka_base::workspace::canonical_for_test(&file_path);

    let client = Arc::new(ScriptedFiles {
        read: Delegation::Served("one\ntwo\n".to_string()),
        write: Delegation::Local,
        buffer: std::sync::Mutex::new(Some("one\ntwo\n".to_string())),
        delegated_writes: std::sync::Mutex::new(Vec::new()),
    });
    let tracker = tracker_for_test();
    record_read(&tracker, canonical).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    for (old_string, new_string) in [("one", "ONE"), ("two", "TWO")] {
        let result = tool
            .execute(
                serde_json::json!({
                    "path": file_path.to_str().expect("path"),
                    "old_string": old_string,
                    "new_string": new_string,
                }),
                crate::ToolContext {
                    files: client.clone(),
                    ..crate::ToolContext::for_test(CancellationToken::new())
                },
            )
            .await
            .expect("edit applies");
        assert!(!result.is_error, "{}", result.text_content());
        assert!(
            result.text_content().contains("does not accept writes"),
            "divergence from the client's buffer must be disclosed, got: {}",
            result.text_content(),
        );
    }

    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "ONE\nTWO\n"
    );
}

/// On the same client the read is of the disk too, so the whole-file write after it judges
/// freshness against what the read stamped: a change made on disk after the read is refused
/// rather than passed over as a read from another source.
#[tokio::test]
async fn a_write_is_judged_against_disk_when_the_client_takes_no_writes() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("open.md");
    std::fs::write(&file_path, "as read\n").expect("write");
    let tracker = tracker_for_test();
    let client = Arc::new(ScriptedFiles {
        read: Delegation::Served("as read\n".to_string()),
        write: Delegation::Local,
        buffer: std::sync::Mutex::new(Some("as read\n".to_string())),
        delegated_writes: std::sync::Mutex::new(Vec::new()),
    });
    let read = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    }
    .execute(
        serde_json::json!({"path": file_path.to_str().expect("path")}),
        crate::ToolContext {
            files: client.clone(),
            ..crate::ToolContext::for_test(CancellationToken::new())
        },
    )
    .await
    .expect("read");
    assert!(!read.is_error, "{}", read.text_content());
    std::fs::write(&file_path, "changed on disk since\n").expect("write");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "from a stale copy\n",
            }),
            crate::ToolContext {
                files: client,
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("write runs");

    assert!(result.is_error, "{}", result.text_content());
    assert!(result.text_content().contains("changed on disk"));
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "changed on disk since\n"
    );
}

#[tokio::test]
async fn write_file_routes_on_the_read_probe_not_the_write_error() {
    // Zed reports an out-of-project path as `ResourceNotFound` on `read_text_file` but as a
    // generic error on `write_text_file`. Routing on the write's own error code would never
    // recognize the case, so the probe decides and the delegated write is not even attempted.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("skills").join("new-skill.md");
    std::fs::create_dir_all(file_path.parent().expect("parent")).expect("mkdir");

    let client = Arc::new(ScriptedFiles {
        read: Delegation::Failed(meka_base::ports::FilesError::unservable_path(
            "fs/read_text_file failed: Resource not found",
        )),
        // What Zed would answer if we asked: a generic error, not `ResourceNotFound`.
        write: Delegation::Failed(meka_base::ports::FilesError::new(
            "fs/write_text_file failed: invalid path",
        )),
        buffer: std::sync::Mutex::new(None),
        delegated_writes: std::sync::Mutex::new(Vec::new()),
    });
    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "# skill\n",
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("an out-of-project create must succeed under ACP");

    assert!(!result.is_error);
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "# skill\n"
    );
    assert!(
        client.delegated_writes.lock().expect("lock").is_empty(),
        "the write must not be attempted once the probe disowned the path"
    );
    assert!(
        result
            .text_content()
            .contains("declined to serve this path"),
        "local write must be disclosed, got: {}",
        result.text_content(),
    );
}

#[tokio::test]
async fn write_file_falls_back_and_discloses_when_unservable() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("config.toml");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "key = 1\n",
            }),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::unservable()),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect("an unservable path must still be writable locally");

    assert!(!result.is_error);
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "key = 1\n"
    );
    assert!(
        result
            .text_content()
            .contains("declined to serve this path"),
        "local write must be disclosed, got: {}",
        result.text_content(),
    );
}

/// A recorded stamp whose source no longer matches the route is passed, not guessed at.
///
/// The two fingerprints describe different things, so when the editor adopts a file between the
/// read and the write there is no honest comparison to make: a disk stamp cannot speak for a
/// buffer. Both arms are therefore guarded on the *content's* origin rather than the route's,
/// and dropping either guard turns a legitimate write into a refusal the model cannot clear by
/// re-reading, which is the same dead end
/// `a_degraded_pre_read_is_not_reported_as_an_editor_edit` covers from the other direction.
#[tokio::test]
async fn a_record_whose_source_no_longer_matches_the_route_is_passed_rather_than_guessed_at() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("adopted.txt");
    std::fs::write(&file_path, "before\n").expect("seed the file");

    // Read with no delegate, so the stamp is taken from disk.
    let tracker = tracker_for_test();
    let read = ReadFileTool {
        read_tracker: Arc::clone(&tracker),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    read.execute(
        serde_json::json!({"path": file_path.to_str().expect("path")}),
        crate::ToolContext {
            files: Arc::new(ScriptedFiles::serving("in the buffer\n")),
            ..crate::ToolContext::for_test(CancellationToken::new())
        },
    )
    .await
    .expect("the local read must succeed");

    // Something else writes to disk, so the recorded stamp no longer matches it.
    std::fs::write(&file_path, "changed underneath\n").expect("rewrite");

    // The editor has adopted the file by the time the write arrives, so the route and the
    // content are both the delegate's. The disk stamp cannot speak for a buffer, and vice
    // versa, so neither complaint is honest and the write goes through.
    let write = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = write
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "written\n",
            }),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::serving("in the buffer\n")),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await;

    let text = match result {
        Ok(ref output) => output.text_content(),
        Err(ref error) => error.to_string(),
    };
    assert!(
        !text.contains("changed on disk after you read it"),
        "the disk stamp does not describe the buffer being written, so complaining about \
             disk drift blocks a write the model cannot unblock by re-reading: {text}"
    );
}

/// A transient delegate read failure must not become an unfixable staleness refusal: the
/// degraded arm pairs disk bytes with a `Delegated` route, and matching a disk hash against
/// one recorded from the editor's buffer would refuse every write over an unsaved change with
/// advice (re-read) that re-stamps from the buffer and fails identically next time.
#[tokio::test]
async fn a_degraded_pre_read_is_not_reported_as_an_editor_edit() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("owned.txt");
    std::fs::write(&file_path, "on disk\n").expect("seed the file");

    // The read is stamped from the client's buffer, which differs from disk: an ordinary
    // unsaved change.
    let tracker = tracker_for_test();
    let read = ReadFileTool {
        read_tracker: Arc::clone(&tracker),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    read.execute(
        serde_json::json!({"path": file_path.to_str().expect("path")}),
        crate::ToolContext {
            files: Arc::new(ScriptedFiles::serving("in the buffer\n")),
            ..crate::ToolContext {
                files: Arc::new(ScriptedFiles::transient_read_only()),
                ..crate::ToolContext::for_test(CancellationToken::new())
            }
        },
    )
    .await
    .expect("the delegated read must succeed");

    // Now the client's read probe fails transiently. The write still goes to the client.
    let write = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = write
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "written\n",
            }),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::serving("in the buffer\n")),
                ..crate::ToolContext {
                    files: Arc::new(ScriptedFiles::transient_read_only()),
                    ..crate::ToolContext::for_test(CancellationToken::new())
                }
            },
        )
        .await;

    let text = match result {
        Ok(ref output) => output.text_content(),
        Err(ref error) => error.to_string(),
    };
    assert!(
        !text.contains("changed in the editor after you read it"),
        "a failed probe is not an editor edit, and saying so leaves the model no way \
             forward: {text}"
    );
}

#[tokio::test]
async fn write_file_surfaces_transient_delegate_failure() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("owned.txt");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "x\n",
            }),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::transient()),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect_err("a transient write failure must not become a local write");
    assert!(error.to_string().contains("Internal error"), "{}", error);
    assert!(!file_path.exists(), "nothing should have been written");
}

/// Stopping a turn while the editor holds an `fs/*` request must not turn into a local write.
///
/// A session's files answer a write with `Delegation::Local` when no client takes it, which sends
/// it to the disk, so a stop answered that way would make the write anyway, on disk, behind the
/// back of an editor that may hold unsaved changes for the same file.
#[tokio::test]
async fn write_file_canceled_delegate_does_not_fall_back_to_disk() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("owned.txt");
    std::fs::write(&file_path, "on disk\n").expect("seed");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "the model's version\n",
                "force": true,
            }),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::canceled(Some("in buffer\n"))),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect_err("a canceled write must not become a local write");
    assert!(
        matches!(error, MekaError::Interrupted),
        "a stopped turn reads as an interruption, not a client failure: {error}",
    );
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "on disk\n",
        "the file must be untouched",
    );
}

/// The read half: `file_edit`'s pre-read picks the route *and* supplies the text the edit is
/// computed from, so a canceled read that fell through to disk would diff against bytes the
/// editor had already moved past.
#[tokio::test]
async fn edit_file_canceled_delegate_read_stops_the_edit() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("owned.txt");
    std::fs::write(&file_path, "on disk\n").expect("seed");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "on disk",
                "new_string": "edited",
            }),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::canceled(None)),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect_err("a canceled pre-read must stop the edit");
    assert!(
        matches!(error, MekaError::Interrupted),
        "expected an interruption, got: {error}",
    );
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read back"),
        "on disk\n",
        "the file must be untouched",
    );
}

/// `file_read` has the mildest consequence of the three (a stale view rather than a lost
/// edit) and the same rule: a withdrawn question is not answered from somewhere else.
#[tokio::test]
async fn read_file_canceled_delegate_does_not_read_disk() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("owned.txt");
    std::fs::write(&file_path, "on disk\n").expect("seed");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext {
                files: Arc::new(ScriptedFiles::canceled(None)),
                ..crate::ToolContext::for_test(CancellationToken::new())
            },
        )
        .await
        .expect_err("a canceled read must not fall through to disk");
    assert!(
        matches!(error, MekaError::Interrupted),
        "expected an interruption, got: {error}",
    );
}

#[tokio::test]
async fn a_read_returns_the_lines_from_start_to_end_inclusive() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("test.txt");
    std::fs::write(&file_path, "line0\nline1\nline2\nline3\nline4\n").expect("failed to write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "start": 2,
                "end": 3
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    let body = result.text_content();
    // The window's shape, not just its vocabulary: asserting `contains("line1")` and
    // `contains("line2")` separately passes just as happily on `"\nline1line2"`, which is what
    // the separator logic produces when its emptiness check is inverted.
    assert!(
        body.contains("line1\nline2"),
        "the window must keep its line breaks: {body:?}"
    );
    assert!(
        !body.contains("\n\nline1"),
        "and must not gain a leading blank line: {body:?}"
    );
    assert!(!body.contains("line0"));
    assert!(!body.contains("line3"));
}

#[tokio::test]
async fn write_and_read_file() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("output.txt");

    let write_tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let write_result = write_tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "hello world"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");
    assert!(!write_result.is_error);

    let content = std::fs::read_to_string(&file_path).expect("failed to read");
    assert_eq!(content, "hello world");
}

/// `file_write` through a symlink must name the same file `file_read` and `file_edit` name.
///
/// All three canonicalize. Canonicalizing only the parent and re-joining the filename gives a
/// symlinked final component a path the other two never use: the freshness check would look
/// up a tracker key nothing writes, `file_edit` and `file_write` on the one file would take
/// different per-path locks, and the write itself would land on the link rather than through
/// it, replacing a dotfile-managed symlink with a regular file.
#[cfg(unix)]
#[tokio::test]
async fn write_file_follows_a_symlink_to_the_file_it_read() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let real = temp_dir.path().join("real.txt");
    std::fs::write(&real, "original").expect("seed real file");
    let link = temp_dir.path().join("link.txt");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");

    let tracker = tracker_for_test();
    let write_tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: Arc::clone(&tracker),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let output = write_tool
        .execute(
            serde_json::json!({
                "path": link.to_str().expect("path"),
                "content": "rewritten",
                "force": true,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write should succeed");
    assert!(
        !output.is_error,
        "file_write through a symlink must succeed"
    );

    assert_eq!(
        std::fs::read_to_string(&real).expect("read real"),
        "rewritten",
        "the write must land on the file the link points at",
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("link metadata")
            .file_type()
            .is_symlink(),
        "the link itself must survive the write",
    );

    // The stamp lands under the canonical name, which is the name `file_read` and `file_edit`
    // look up. Recorded under the link's name it would be invisible to both.
    let canonical = meka_base::workspace::canonical_for_test(&real);
    assert!(
        tracker.read().await.contains_key(&canonical),
        "the write must stamp the tracker under the canonical path",
    );
}

/// The staleness guard has to fire for a symlinked path too: with `file_read` stamping the
/// canonical name and `file_write` looking up the link's, the write would clobber whatever the
/// user had saved in between.
#[cfg(unix)]
#[tokio::test]
async fn write_file_refuses_a_stale_write_through_a_symlink() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let real = temp_dir.path().join("real.txt");
    std::fs::write(&real, "original").expect("seed real file");
    let link = temp_dir.path().join("link.txt");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");

    let tracker = tracker_for_test();
    mark_read(&tracker, &link).await;

    // The user saves over it between the read and the write.
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    std::fs::write(&real, "the user's edit").expect("user edit");

    let write_tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: Arc::clone(&tracker),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let output = write_tool
        .execute(
            serde_json::json!({
                "path": link.to_str().expect("path"),
                "content": "the model's stale copy",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(output.is_error, "a stale write through a link must refuse");
    assert_eq!(
        std::fs::read_to_string(&real).expect("read real"),
        "the user's edit",
        "the user's change must survive",
    );
}

/// The Windows half of `write_file_follows_a_symlink_to_the_file_it_read`.
///
/// Refusing a symlinked target here would make Windows the one platform where `file_write` and
/// `file_edit` disagree about whether a link can be written at all. The guard still stands one
/// level up, in the canonicalization that resolves the target before the write, which is where
/// a swap is a redirection rather than the user's own indirection.
#[cfg(windows)]
#[tokio::test]
async fn write_file_follows_a_symlink_on_windows() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let real = temp_dir.path().join("real.txt");
    std::fs::write(&real, "original").expect("seed real file");
    let link = temp_dir.path().join("link.txt");
    // Symlink creation needs Developer Mode / SeCreateSymbolicLink; skip rather than fail if
    // the runner can't create one.
    if std::os::windows::fs::symlink_file(&real, &link).is_err() {
        return;
    }

    let write_tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let output = write_tool
        .execute(
            serde_json::json!({
                "path": link.to_str().expect("path"),
                "content": "rewritten",
                "force": true,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write should succeed");
    assert!(
        !output.is_error,
        "file_write through a symlink must succeed"
    );

    assert_eq!(
        std::fs::read_to_string(&real).expect("read real"),
        "rewritten",
        "the write must land on the file the link points at",
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("link metadata")
            .file_type()
            .is_symlink(),
        "the link itself must survive the write",
    );
}

#[tokio::test]
async fn edit_file_after_write_no_force_needed() {
    // `file_write` marks the target as read so a follow-up `file_edit` does not require
    // `force: true`.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("write_then_edit.txt");
    let tracker = tracker_for_test();

    let write_tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    write_tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "hello world"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write should succeed");

    let edit_tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let edit_result = edit_tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("edit should succeed without force");
    assert!(
        !edit_result.is_error,
        "edit after write should succeed without force, got: {}",
        edit_result.text_content()
    );

    let content = std::fs::read_to_string(&file_path).expect("read");
    assert_eq!(content, "hello rust");
}

#[tokio::test]
async fn edit_file_replaces_the_anchor_after_a_read() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "hello world").expect("failed to write");

    let tracker = tracker_for_test();
    // Read the file first to satisfy read-before-edit
    let read_tool = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    read_tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read should succeed");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    let content = std::fs::read_to_string(&file_path).expect("failed to read");
    assert_eq!(content, "hello rust");
}

#[tokio::test]
async fn edit_file_replace_all() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "foo bar foo baz foo").expect("failed to write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "foo",
                "new_string": "qux",
                "replace_all": true,
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    assert!(result.text_content().contains("3 occurrence(s)"));
    let content = std::fs::read_to_string(&file_path).expect("failed to read");
    assert_eq!(content, "qux bar qux baz qux");
}

#[tokio::test]
async fn edit_file_ambiguous_match_without_replace_all_errors() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "foo bar foo baz foo").expect("failed to write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "foo",
                "new_string": "qux",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
    assert!(
        result.text_content().contains("matches 3 times"),
        "got: {}",
        result.text_content()
    );
    // The file must be untouched when an ambiguous edit is rejected.
    let content = std::fs::read_to_string(&file_path).expect("failed to read");
    assert_eq!(content, "foo bar foo baz foo");
}

#[tokio::test]
async fn edit_file_not_found_string() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "hello world").expect("failed to write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "nonexistent",
                "new_string": "replacement",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
    assert!(result.text_content().contains("not found"));
}

#[tokio::test]
async fn edit_without_read_fails() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "hello world").expect("failed to write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
    assert!(
        result
            .text_content()
            .contains("must be read before editing")
    );
}

/// The silent-clobber shape: read, something else writes, edit lands against bytes that are no
/// longer there. A shell `sed -i`, a concurrent agent, or the user's editor all produce it.
#[tokio::test]
async fn edit_refuses_a_file_that_changed_after_the_read() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("raced.txt");
    std::fs::write(&file_path, "hello world").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;

    // Something else rewrites it. Length differs, so the stamp differs even where the
    // filesystem's mtime resolution is coarse.
    std::fs::write(&file_path, "hello world, and then some").expect("rewrite");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(result.is_error);
    let text = result.text_content();
    assert!(text.contains("changed on disk"), "{text}");
    // Must not be the never-read message: the agent's next move differs, and sending it to
    // `file_read` for the wrong reason hides that something else is writing here.
    assert!(!text.contains("must be read before editing"), "{text}");
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read"),
        "hello world, and then some",
        "the other writer's content must survive"
    );
}

/// The same race as above, routed through `file_write` instead of `file_edit`.
///
/// A whole-file rewrite is the *more* destructive of the two: unguarded, the model's stale copy
/// replaces the user's saved edit with no error and no re-read prompt.
#[tokio::test]
async fn a_whole_file_rewrite_cannot_silently_clobber_a_concurrent_edit() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("raced.txt");
    std::fs::write(&file_path, "hello world").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;

    std::fs::write(&file_path, "the user's saved edit").expect("rewrite");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let arguments = serde_json::json!({
        "path": file_path.to_str().expect("path"),
        "content": "what the model still thinks is there",
    });
    let result = tool
        .execute(
            arguments.clone(),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(result.is_error);
    assert!(result.text_content().contains("changed on disk"));
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read"),
        "the user's saved edit",
        "the user's content must survive"
    );

    // `force` is the same escape hatch `file_edit` offers, and it must still write.
    let mut forced = arguments;
    forced["force"] = serde_json::Value::Bool(true);
    let result = tool
        .execute(
            forced,
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");
    assert!(!result.is_error, "{}", result.text_content());
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read"),
        "what the model still thinks is there"
    );
}

/// The model edits what it was shown, so what it is shown has to be what is there. Windowing a
/// whole-file read through `lines()` would rewrite CRLF to LF, and the resulting `old_string`
/// would then match nothing.
#[tokio::test]
async fn a_whole_file_read_preserves_crlf_so_a_later_edit_matches() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("dos.txt");
    std::fs::write(&file_path, "first\r\nsecond\r\nthird\r\n").expect("write");

    let tracker = tracker_for_test();
    let read = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = read
        .execute(
            serde_json::json!({ "path": file_path.to_str().expect("path") }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");
    let shown = result.text_content();
    assert_eq!(shown, "first\r\nsecond\r\nthird\r\n");

    // The round trip that matters: an `old_string` copied out of what was shown must apply.
    let edit = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = edit
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "first\r\nsecond",
                "new_string": "first\r\nSECOND",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");
    assert!(!result.is_error, "{}", result.text_content());
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read"),
        "first\r\nSECOND\r\nthird\r\n"
    );
}

/// A windowed read still normalizes, so the failure it can cause has to be legible.
#[tokio::test]
async fn an_lf_old_string_against_a_crlf_file_names_the_line_endings() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("dos.txt");
    std::fs::write(&file_path, "first\r\nsecond\r\n").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "first\nsecond",
                "new_string": "first\nSECOND",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(result.is_error);
    assert!(
        result.text_content().contains("CRLF"),
        "{}",
        result.text_content()
    );
}

/// A windowed delegated read must disclose the cut and still stamp the whole document.
///
/// Asking the editor for the window directly would return exactly `limit` lines, which is
/// indistinguishable from a file that ends there, a silent truncation; and a stamp of that slice
/// would have the next `file_edit` compare it against the whole buffer and refuse a perfectly
/// good edit with "changed in the editor".
#[tokio::test]
async fn a_windowed_delegated_read_discloses_the_cut_and_stamps_the_whole_document() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("buffered.txt");
    std::fs::write(&file_path, "on disk, not the buffer\n").expect("write");

    let buffer: String = (1..=100).map(|n| format!("line {n}\n")).collect();
    let client = Arc::new(ScriptedFiles::serving(&buffer));
    let tracker = tracker_for_test();

    let read = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = read
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "start": 10,
                "end": 59,
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext {
                    files: client.clone(),
                    ..crate::ToolContext::for_test(CancellationToken::new())
                }
            },
        )
        .await
        .expect("should return Ok");
    let shown = result.text_content();
    assert!(shown.starts_with("line 10\n"), "{shown}");
    assert!(shown.contains("showing lines 10-59 of 100"), "{shown}");

    // The window came from the buffer, not the disk.
    assert!(!shown.contains("on disk"), "{shown}");

    // The stamp has to describe the document, so an edit against a line the window never showed
    // is accepted rather than read as someone else's write.
    let edit = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = edit
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "line 90",
                "new_string": "line ninety",
            }),
            crate::ToolContext {
                files: client.clone(),
                ..crate::ToolContext {
                    files: client.clone(),
                    ..crate::ToolContext::for_test(CancellationToken::new())
                }
            },
        )
        .await
        .expect("should return Ok");
    assert!(!result.is_error, "{}", result.text_content());
}

/// The image path is bounded by the same ceiling the text path is.
///
/// `file_read` picks the image branch on the extension alone, so a large file that merely ends
/// `.tga` must not reach an unbounded `read_to_end` before the byte sniff fails.
/// `shell_execute` spills output past 8 MiB to a capture file and tells the model the whole
/// thing is still reachable with `file_read`, so a residency ceiling applied to the file's size
/// rather than to what a read keeps would break that promise for exactly the files it was
/// written about.
#[tokio::test]
async fn a_capture_past_the_ceiling_is_still_readable_a_window_at_a_time() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let capture = temp_dir.path().join("capture.log");

    // Comfortably past the ceiling, with identifiable lines at a known offset.
    let filler = "x".repeat(1023);
    let mut body = String::with_capacity(MAX_READ_FILE_BYTES + 4096);
    let mut line = 0usize;
    while body.len() <= MAX_READ_FILE_BYTES + 2048 {
        body.push_str(&format!("line {line} {filler}\n"));
        line += 1;
    }
    std::fs::write(&capture, &body).expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": capture.to_str().expect("path"),
                "start": 4,
                "end": 5,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a windowed read of an oversized capture must succeed");

    assert!(!result.is_error, "{}", result.text_content());
    let shown = result.text_content();
    // The two lines have to arrive as two lines: asserting each substring separately says
    // nothing about the separator between them, and inverting the emptiness check that emits
    // it concatenates the whole window into one run-on line.
    assert!(
        shown.contains(&format!("line 3 {filler}\nline 4 {filler}")),
        "the requested window must keep its line breaks: {}",
        shown.chars().take(160).collect::<String>()
    );
    assert!(
        !shown.contains("line 5 "),
        "and only the requested window: {}",
        shown.chars().take(120).collect::<String>()
    );
    assert!(
        shown.contains(&format!("of {line}")),
        "with the file's real line count disclosed: {shown}"
    );
}

/// The window keeps every line it was asked for, blank ones included, and reports how many it
/// holds: a separator pushed only when the window is already non-empty would drop each blank
/// line at the front, and counting the shortened text would then understate the range.
#[tokio::test]
async fn a_windows_leading_blank_lines_survive_and_are_counted() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let path = temp_dir.path().join("blank-led.txt");
    std::fs::write(&path, "\n\nKEEP\nmore\n").expect("write");

    let (window, shown, total, cut) = read_file_window(&path, 0, 3, 64, &CancellationToken::new())
        .await
        .expect("not stopped")
        .expect("read");
    assert_eq!(window, "\n\nKEEP");
    assert_eq!((shown, total, cut), (3, 4, false));
    let rendered = render_windowed_read("blank-led.txt", window, shown, 0, total, cut);
    assert!(
        rendered.ends_with("(showing lines 1-3 of 4; continue from line 4)"),
        "{rendered}"
    );

    // A window that reaches the end still names its range and the count, without a
    // continuation.
    let (window, shown, total, cut) = read_file_window(&path, 3, 5, 64, &CancellationToken::new())
        .await
        .expect("not stopped")
        .expect("read");
    assert_eq!((window.as_str(), shown, total, cut), ("more", 1, 4, false));
    let rendered = render_windowed_read("blank-led.txt", window, shown, 3, total, cut);
    assert_eq!(rendered, "more\n\n... (showing lines 4-4 of 4)");
}

/// A window that ends at the last line is still a window: it ends with the range shown and
/// the file's line count, so the model can tell it from one that ended at `end` and knows the
/// count for its next range. Only a read of the whole file from line 1 is returned bare.
#[tokio::test]
async fn a_window_that_reaches_the_end_still_names_its_range() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("five.txt");
    std::fs::write(&file_path, "one\ntwo\nthree\nfour\nfive\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let read = |input: serde_json::Value| {
        let tool = &tool;
        async move {
            tool.execute(
                input,
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("read")
            .text_content()
        }
    };
    let path = file_path.to_str().expect("path");

    assert_eq!(
        read(serde_json::json!({"path": path, "start": 4})).await,
        "four\nfive\n\n... (showing lines 4-5 of 5)"
    );
    assert_eq!(
        read(serde_json::json!({"path": path, "start": 4, "end": 99})).await,
        "four\nfive\n\n... (showing lines 4-5 of 5)"
    );
    assert_eq!(
        read(serde_json::json!({"path": path, "start": 1, "end": 5})).await,
        "one\ntwo\nthree\nfour\nfive\n",
        "the whole file from line 1 is returned as it is on disk"
    );
}

/// A line larger than the ceiling is counted and passed over when it is outside the window,
/// and cuts the window when it is inside; a `\r\n` ending and a final unterminated line read
/// as `tokio::io::Lines` would have read them.
#[tokio::test]
async fn a_line_past_the_ceiling_is_passed_over_outside_the_window_and_cuts_it_inside() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let path = temp_dir.path().join("long.txt");
    let long = "x".repeat(300);
    std::fs::write(&path, format!("{long}\nshort\r\nlast")).expect("write");

    let (window, shown, total, cut) = read_file_window(&path, 1, 2, 64, &CancellationToken::new())
        .await
        .expect("not stopped")
        .expect("read");
    assert_eq!(window, "short\nlast");
    assert_eq!((shown, total, cut), (2, 3, false));

    let (window, shown, total, cut) = read_file_window(&path, 0, 3, 64, &CancellationToken::new())
        .await
        .expect("not stopped")
        .expect("read");
    assert_eq!(window, "");
    assert_eq!((shown, total, cut), (0, 3, true));
    let rendered = render_windowed_read("long.txt", window, shown, 0, total, cut);
    assert!(
        rendered.starts_with("(no lines: line 1 of 'long.txt' is itself larger"),
        "{rendered}"
    );
}

/// A `\r` goes only with the `\n` that ended its line: one at the end of the file is the
/// file's own last byte, kept as a whole read keeps it.
#[tokio::test]
async fn a_final_carriage_return_without_a_newline_is_kept() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let path = temp_dir.path().join("cr.txt");
    std::fs::write(&path, "first\r\nKEEP\r").expect("write");

    let (window, shown, total, cut) = read_file_window(&path, 0, 2, 64, &CancellationToken::new())
        .await
        .expect("not stopped")
        .expect("read");
    assert_eq!(window, "first\nKEEP\r");
    assert_eq!((shown, total, cut), (2, 2, false));
}

/// The ceiling judges a line as it is kept: a `\r\n` ending is not counted against it, while
/// a line of the ceiling's own length is still refused.
#[tokio::test]
async fn a_crlf_line_that_fits_once_normalized_is_kept() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let fits = temp_dir.path().join("fits.txt");
    std::fs::write(&fits, format!("{}\r\nnext\n", "x".repeat(63))).expect("write");
    let (window, shown, total, cut) = read_file_window(&fits, 0, 1, 64, &CancellationToken::new())
        .await
        .expect("not stopped")
        .expect("read");
    assert_eq!(window, "x".repeat(63));
    assert_eq!((shown, total, cut), (1, 2, false));

    let overflows = temp_dir.path().join("overflows.txt");
    std::fs::write(&overflows, format!("{}\r\nnext\n", "x".repeat(64))).expect("write");
    let (window, shown, total, cut) =
        read_file_window(&overflows, 0, 1, 64, &CancellationToken::new())
            .await
            .expect("not stopped")
            .expect("read");
    assert_eq!(window, "");
    assert_eq!((shown, total, cut), (0, 2, true));
}

/// The other half of the same boundary: a read that asks for the whole of an oversized file
/// still has to refuse, because there is no bounded way to return it.
#[tokio::test]
async fn an_unwindowed_read_of_an_oversized_file_still_refuses_and_says_how_to_proceed() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let huge = temp_dir.path().join("huge.log");
    std::fs::write(&huge, vec![b'x'; MAX_READ_FILE_BYTES + 1]).expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({"path": huge.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a file too large to return whole must be refused");

    let message = error.to_string();
    assert!(
        message.contains("pass start and end"),
        "the refusal must name the route that does work: {message}"
    );
}

#[tokio::test]
async fn read_file_bytes_refuses_a_file_past_the_ceiling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("huge.tga");
    std::fs::write(&path, vec![0u8; MAX_READ_FILE_BYTES + 1]).expect("write");

    let error = read_file_bytes(&path, &CancellationToken::new())
        .await
        .expect("not stopped")
        .expect_err("a file past the ceiling must be refused, not read whole");
    assert!(error.to_string().contains("ceiling"), "{error}");

    // And the boundary itself is still readable.
    let ok = dir.path().join("big.tga");
    std::fs::write(&ok, vec![0u8; MAX_READ_FILE_BYTES]).expect("write");
    assert_eq!(
        read_file_bytes(&ok, &CancellationToken::new())
            .await
            .expect("not stopped")
            .expect("at the ceiling")
            .len(),
        MAX_READ_FILE_BYTES
    );
}

/// A target that exists but cannot be re-read is refused, not overwritten blind.
///
/// The staleness guard runs only on `Some`, so a `local_old_text` that mapped every read
/// failure except `NotFound` to `None` would skip it for a file holding invalid UTF-8, or one
/// past the 16 MiB ceiling. `file_edit` refuses when it cannot verify; this is the same
/// posture, and `force` remains the way through.
#[tokio::test]
async fn write_file_refuses_a_target_it_cannot_re_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("binary.dat");
    std::fs::write(&path, [0xff, 0xfe, 0xff]).expect("write invalid utf-8");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let refused = tool
        .execute(
            serde_json::json!({
                "path": path.to_str().expect("path"),
                "content": "replacement\n",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the tool reports, it does not error");
    assert!(refused.is_error, "an unverifiable target must be refused");
    assert_eq!(
        std::fs::read(&path).expect("read back"),
        [0xff, 0xfe, 0xff],
        "the original bytes must survive the refusal"
    );

    // `force` is the documented way through, and still writes.
    let forced = tool
        .execute(
            serde_json::json!({
                "path": path.to_str().expect("path"),
                "content": "replacement\n",
                "force": true,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("forced write");
    assert!(!forced.is_error, "force must still write");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read back"),
        "replacement\n"
    );
}

/// Carrying the mode across the rename fixes the published file, but the temp file it is
/// renamed from sits in the target's own directory holding the entire plaintext, and is born
/// at `0o666 & ~umask`. Applying the mode only after the write would leave a 0600 secret
/// world-readable on disk for the length of the write plus an fsync, a window nothing else in
/// this suite looks at. Watch the directory during the write instead: no temp file may hold
/// bytes at a wider mode than the target it will replace.
///
/// Under a umask tight enough that the temp file is born narrow (0077, say) there is no
/// window to catch and this passes on any implementation, which is correct rather than
/// vacuous: the failure is unreachable there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewritten_secret_is_never_briefly_world_readable() {
    use std::{
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicBool, Ordering},
    };

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let secret = temp_dir.path().join("secret.txt");
    std::fs::write(&secret, "old\n").expect("write");
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).expect("chmod");

    // Large enough that the write is still running when the watcher first looks.
    let payload = vec![b'x'; 16 * 1024 * 1024];

    let done = Arc::new(AtomicBool::new(false));
    let watcher = tokio::task::spawn_blocking({
        let done = done.clone();
        let watch_dir = temp_dir.path().to_path_buf();
        move || {
            let mut saw_temp = false;
            let mut widest_holding_content = 0u32;
            while !done.load(Ordering::SeqCst) {
                let Ok(entries) = std::fs::read_dir(&watch_dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if !entry.file_name().to_string_lossy().contains(".meka-tmp-") {
                        continue;
                    }
                    saw_temp = true;
                    // A zero-length temp file discloses nothing, and there is always an
                    // instant between creating it and narrowing it. Only bytes matter.
                    if let Ok(metadata) = entry.metadata()
                        && metadata.len() > 0
                    {
                        widest_holding_content |= metadata.permissions().mode() & 0o777;
                    }
                }
            }
            (saw_temp, widest_holding_content)
        }
    });

    write_file_bytes(&secret, &payload).await.expect("write");
    done.store(true, Ordering::SeqCst);
    let (saw_temp, widest_holding_content) = watcher.await.expect("watcher");

    assert!(
        saw_temp,
        "the watcher never caught the temp file, so it proved nothing; raise the payload size"
    );
    assert!(
        widest_holding_content & 0o077 == 0,
        "the temp file held the plaintext at mode {widest_holding_content:o}, readable beyond the owner of the 0600 \
             file it replaces"
    );
}

/// A symlinked ancestor cannot make the fence create directories outside the boundary.
///
/// The escape this guards is deterministic and needs no race: `admit` normalizes `.` and `..`
/// as text while `create_dir_all` hands the path to the kernel, which follows symlinks, so
/// with `<root>/L -> <outside>` a write to `<root>/L/../deep/nested/f.txt` would pass the
/// lexical pre-check and create the whole chain at `<outside>` before the canonical pass
/// refused the file.
///
/// The other symlink test names `work/link/f.txt`, whose parent already exists, so
/// `create_dir_all` is a no-op there and it does not exercise this.
#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_ancestor_cannot_create_directories_outside_the_workspace() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    let outside = base.join("outside");
    std::fs::create_dir(&work).expect("work");
    std::fs::create_dir(&outside).expect("outside");
    std::os::unix::fs::symlink(&outside, work.join("L")).expect("symlink");

    let cwd = meka_base::workspace::SharedCwd::new(work.clone());
    let scope = meka_base::workspace::WriteScope::confined(vec![work.clone()]);

    let refusal = resolve_write_target(
        "file_write",
        &cwd,
        &scope,
        work.join("L/deep/nested/f.txt").to_str().expect("utf-8"),
        &CancellationToken::new(),
    )
    .await
    .expect_err("a write through a symlinked ancestor must be refused");
    assert!(
        format!("{refusal}").contains("outside the workspace"),
        "expected a boundary refusal, got {refusal}"
    );

    assert!(
        !outside.join("deep").exists(),
        "the refusal must not have created directories at the link's target"
    );
    assert!(!work.join("L/deep").exists(), "nor through the link");
}

/// Two names that differ only outside UTF-8 get two temp files, not one.
///
/// A temp name derived from `to_string_lossy` would make `a\xFE.txt` and `a\xFF.txt` both
/// `.a\u{FFFD}.txt.meka-tmp-<pid>`, and nothing upstream catches it: the per-path lock keys on
/// the canonical target, which for these two is genuinely distinct. The payloads here differ
/// in length so a splice cannot pass as either one.
///
/// This guards the outcome, not one line: the faithful `OsString` name and the per-attempt
/// counter each prevent the collision on their own, so dropping either alone still passes, and
/// a single-shot lossy name fails it. Linux, not `unix`: macOS
/// validates filenames as UTF-8 in the kernel and answers `EILSEQ` ("Illegal byte sequence") to
/// a `create` for either of these names, so the collision this guards cannot be built there.
/// What it guards is still compiled on macOS; only the corpus is Linux-shaped.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn concurrent_writes_to_names_differing_outside_utf8_do_not_share_a_temp_file() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let first = temp_dir.path().join(OsStr::from_bytes(b"a\xFE.txt"));
    let second = temp_dir.path().join(OsStr::from_bytes(b"a\xFF.txt"));
    assert_ne!(first, second, "precondition: the two targets are distinct");
    assert_eq!(
        first.to_string_lossy(),
        second.to_string_lossy(),
        "precondition: they are indistinguishable once rendered lossily, which is what the \
             old temp name was built from"
    );

    let long = vec![b'A'; 512 * 1024];
    let short = vec![b'B'; 4 * 1024];
    let (left, right) = tokio::join!(
        write_file_bytes(&first, &long),
        write_file_bytes(&second, &short),
    );
    left.expect("first write");
    right.expect("second write");

    assert_eq!(std::fs::read(&first).expect("read first"), long);
    assert_eq!(std::fs::read(&second).expect("read second"), short);
}

/// A write must not loosen a file's permissions: `rename(2)` replaces the inode, so the mode
/// has to be carried across deliberately.
#[cfg(unix)]
#[tokio::test]
async fn a_write_preserves_the_modes_of_the_file_it_replaces() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("tempdir");

    // A secret at 0600 must not come back world-readable.
    let secret = temp_dir.path().join("credentials");
    std::fs::write(&secret, "token = old\n").expect("write");
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    write_file_bytes(
        &secret,
        b"token = new
",
    )
    .await
    .expect("write succeeds");
    assert_eq!(
        std::fs::metadata(&secret)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "a 0600 secret must not become world-readable"
    );
    assert_eq!(
        std::fs::read_to_string(&secret).expect("read"),
        "token = new
"
    );

    // And an executable script must stay executable.
    let script = temp_dir.path().join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho old\n").expect("write");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    write_file_bytes(&script, b"#!/bin/sh\necho new\n")
        .await
        .expect("write succeeds");
    assert_eq!(
        std::fs::metadata(&script)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "an executable script must stay executable"
    );
}

/// Creating a file has nothing to lose, so the guard must not demand a prior read.
#[tokio::test]
async fn writing_a_new_file_needs_no_prior_read() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("fresh.txt");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "brand new",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error, "{}", result.text_content());
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read"),
        "brand new"
    );
}

#[tokio::test]
async fn edit_accepts_a_file_that_is_unchanged_since_the_read() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("quiet.txt");
    std::fs::write(&file_path, "hello world").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error, "{}", result.text_content());
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read"),
        "hello rust"
    );
}

#[tokio::test]
async fn force_bypasses_the_changed_on_disk_check_too() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("forced.txt");
    std::fs::write(&file_path, "hello world").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    std::fs::write(&file_path, "hello world, changed").expect("rewrite");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error, "{}", result.text_content());
}

/// Editing twice in a row is the common case. Without re-stamping after a write, the second
/// edit would report the agent's own change as somebody else's.
#[tokio::test]
async fn consecutive_edits_do_not_report_a_change() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("twice.txt");
    std::fs::write(&file_path, "alpha beta gamma").expect("write");

    let tracker = tracker_for_test();
    mark_read(&tracker, &file_path).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };

    let edit = |old: &'static str, new: &'static str| {
        let path = file_path.clone();
        let tool = &tool;
        async move {
            tool.execute(
                serde_json::json!({
                    "path": path.to_str().expect("path"),
                    "old_string": old,
                    "new_string": new
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("should return Ok")
        }
    };

    // Length-changing on purpose: an equal-length replacement would leave the stamps equal on a
    // filesystem with coarse mtime resolution, and the test would pass whether or not the
    // re-stamp exists.
    let first = edit("alpha", "ALPHA_EXPANDED").await;
    assert!(!first.is_error, "{}", first.text_content());
    let second = edit("gamma", "GAMMA").await;
    assert!(!second.is_error, "{}", second.text_content());
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read"),
        "ALPHA_EXPANDED beta GAMMA"
    );
}

/// `file_write` records the file it just produced, so an immediately following `file_edit`
/// neither demands a read nor reports a change.
#[tokio::test]
async fn write_then_edit_needs_no_read() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("fresh.txt");
    let tracker = tracker_for_test();

    let writer = WriteFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    writer
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "content": "hello world"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write succeeds");

    let editor = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = editor
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error, "{}", result.text_content());
}

#[tokio::test]
async fn edit_with_force_bypasses_read_check() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "hello world").expect("failed to write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    let content = std::fs::read_to_string(&file_path).expect("failed to read");
    assert_eq!(content, "hello rust");
}

#[tokio::test]
async fn read_then_edit_succeeds() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "hello world").expect("failed to write");

    let tracker = tracker_for_test();

    let read_tool = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    read_tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read should succeed");

    let edit_tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = edit_tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "world",
                "new_string": "rust"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
}

/// `file_edit` must honor the canonical path, not re-interpret the raw argument after the
/// tracker check: the resolved file is read-tracked, then the symlink's target is swapped
/// between read and edit, and the edit must land on the original canonical file, never the
/// new target.
#[cfg(unix)]
#[tokio::test]
async fn edit_file_symlink_swap_lands_on_canonical() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let real_a = temp_dir.path().join("a.txt");
    let real_b = temp_dir.path().join("b.txt");
    let link = temp_dir.path().join("link");
    std::fs::write(&real_a, "value-a").expect("write a");
    std::fs::write(&real_b, "value-b").expect("write b");
    std::os::unix::fs::symlink(&real_a, &link).expect("symlink");

    let tracker = tracker_for_test();

    let read_tool = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    read_tool
        .execute(
            serde_json::json!({"path": link.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");

    // Attacker swaps symlink to point at real_b between read and edit.
    std::fs::remove_file(&link).expect("remove link");
    std::os::unix::fs::symlink(&real_b, &link).expect("swap symlink");

    let edit_tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = edit_tool
        .execute(
            serde_json::json!({
                "path": link.to_str().expect("path"),
                "old_string": "value-a",
                "new_string": "overwritten",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    // Either the tracker rejects the new canonical target (expected, since `real_b` was never
    // read) or the O_NOFOLLOW open hits the swapped symlink and errors. Both outcomes are
    // acceptable; the critical invariant is that neither file is corrupted.
    assert!(
        result.is_error,
        "edit should be rejected after symlink swap, got: {}",
        result.text_content()
    );
    assert_eq!(
        std::fs::read_to_string(&real_a).expect("read a"),
        "value-a",
        "original target must be untouched"
    );
    assert_eq!(
        std::fs::read_to_string(&real_b).expect("read b"),
        "value-b",
        "alternate target must be untouched"
    );
}

#[tokio::test]
async fn read_file_regex_basic() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("rg.txt");
    std::fs::write(&file_path, "alpha\nbravo 42\ncharlie\ndelta 99\necho\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "regex": r"\d+"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("regex search should succeed");

    assert!(!result.is_error);
    let text = result.text_content();
    assert!(text.contains("2:bravo 42"));
    assert!(text.contains("4:delta 99"));
    assert!(!text.contains("alpha"));
    assert!(!text.contains("charlie"));
}

#[tokio::test]
async fn read_file_regex_no_match() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("rg.txt");
    std::fs::write(&file_path, "alpha\nbravo\ncharlie\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "regex": r"xyz\d+"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    assert!(result.text_content().contains("No matches found"));
}

#[tokio::test]
async fn read_file_regex_invalid_pattern_errors() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("rg.txt");
    std::fs::write(&file_path, "anything\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "regex": "[invalid"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let error = result.expect_err("invalid regex must surface as an error");
    assert!(error.to_string().contains("invalid or oversized regex"));
}

#[tokio::test]
async fn read_file_regex_caps_at_max_matches() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("rg.txt");
    let mut body = String::new();
    for i in 0..150 {
        body.push_str(&format!("match-{i}\n"));
    }
    std::fs::write(&file_path, &body).expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "regex": "match-"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        text.contains("showing first 100 of 150 matches"),
        "expected truncation trailer; got: {text}"
    );
}

/// `file_read` reads a file whole, so it needs a ceiling of its own.
///
/// The cancellation race makes `file_read("/dev/zero")` *interruptible*; it does not make it
/// *bounded*, and an unattended `serve` or ACP session has nobody to press stop. The cap turns
/// "the process died" into a tool error the model can act on.
#[tokio::test]
async fn read_file_refuses_a_file_past_the_ceiling() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("huge.txt");
    // One byte over, so the boundary itself is what is being tested.
    std::fs::write(&file_path, vec![b'x'; MAX_READ_FILE_BYTES + 1]).expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a file past the ceiling must be refused");
    let text = error.to_string();
    assert!(
        text.contains("ceiling") && text.contains("shell_execute"),
        "the refusal must name a way forward: {text}",
    );

    // And a file at the ceiling still reads, so the bound is not off by one.
    std::fs::write(&file_path, vec![b'x'; MAX_READ_FILE_BYTES]).expect("rewrite");
    let result = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a file exactly at the ceiling is readable");
    assert!(!result.is_error);
}

/// The line numbers a regex search reports are the line numbers a range read takes: the round
/// trip from a match to the lines around it is the reason both are counted from 1.
#[tokio::test]
async fn a_regex_match_reads_back_by_its_line_number() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("haystack.txt");
    std::fs::write(&file_path, "alpha\nbeta\nneedle here\ndelta\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let found = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path"), "regex": "needle"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search");
    assert_eq!(found.text_content(), "3:needle here");

    let read = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "start": 3,
                "end": 3,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    let shown = read.text_content();
    assert!(
        shown.starts_with("needle here\n\n"),
        "line 3 is the line the search named: {shown}"
    );
    assert!(
        shown.ends_with("(showing lines 3-3 of 4; continue from line 4)"),
        "{shown}"
    );
}

/// A `0` is a model counting from zero, and clamping it would shift every window it asks for
/// by one; a refusal teaches the count. An `end` before the `start` names no lines at all.
#[tokio::test]
async fn a_range_that_is_not_lines_counted_from_one_is_refused() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("short.txt");
    std::fs::write(&file_path, "one\ntwo\nthree\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let zero = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path"), "start": 0}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a start of 0 is refused");
    assert!(
        zero.to_string()
            .contains("'start' must be a line number counted from 1, got 0"),
        "{zero}"
    );

    let backwards = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "start": 3,
                "end": 2,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("an end before the start is refused");
    assert!(
        backwards
            .to_string()
            .contains("'end' (2) is before 'start' (3)"),
        "{backwards}"
    );
}

/// A blank line is a line the window showed. Counting the window by re-reading its joined
/// text would drop a blank line at its end, so the notice would name a range one short and send
/// the model back to a line it had already seen; a window of one blank line would be reported
/// as "lines 2-1".
#[tokio::test]
async fn a_window_ending_in_a_blank_line_counts_it() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("blanks.txt");
    std::fs::write(&file_path, "a\n\nb\n\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let read = |input: serde_json::Value| {
        let tool = &tool;
        async move {
            tool.execute(
                input,
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("read")
            .text_content()
        }
    };
    let path = file_path.to_str().expect("path");

    assert_eq!(
        read(serde_json::json!({"path": path, "start": 2, "end": 2})).await,
        "\n\n... (showing lines 2-2 of 4; continue from line 3)"
    );
    assert_eq!(
        read(serde_json::json!({"path": path, "start": 1, "end": 2})).await,
        "a\n\n\n... (showing lines 1-2 of 4; continue from line 3)"
    );
    assert_eq!(
        read(serde_json::json!({"path": path, "start": 3})).await,
        "b\n\n\n... (showing lines 3-4 of 4)"
    );
}

/// A start past the end of the file returns nothing, and nothing is indistinguishable from an
/// empty file, a different fact, and the one the model goes on to act on.
#[tokio::test]
async fn read_file_past_the_end_says_so_rather_than_returning_nothing() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("short.txt");
    std::fs::write(&file_path, "one\ntwo\nthree\n").expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": file_path.to_str().expect("path"), "start": 100}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(!result.is_error, "a past-the-end read is not an error");
    assert!(
        text.contains("past the end") && text.contains("3 lines"),
        "the notice must name the real length: {text}",
    );
}

/// The reported total has to be the real one. A file where every line matches cannot show a
/// double count (lines and matches coincide), which is the file the cap test above writes; a
/// sparse file separates them: 100 hits shown out of 100, which a count resumed by skipping
/// `matches.len()` lines would report as 150.
#[tokio::test]
async fn read_file_regex_reports_the_real_total_on_a_sparse_file() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("sparse.txt");
    let mut body = String::new();
    for line in 0..200 {
        if line % 2 == 0 {
            body.push_str(&format!("match-{line}\n"));
        } else {
            body.push_str("quiet\n");
        }
    }
    std::fs::write(&file_path, &body).expect("write");

    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "regex": "match-"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        !text.contains("showing first"),
        "all 100 matches fit under the cap, so nothing was withheld; got: {text}",
    );
    assert_eq!(
        text.lines().count(),
        100,
        "every match on an even line, and nothing else",
    );
}

#[tokio::test]
async fn edit_file_insert_before() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "anchor line\n").expect("write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "anchor",
                "insert_before": "prefix-",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error, "got: {}", result.text_content());
    let content = std::fs::read_to_string(&file_path).expect("read");
    assert_eq!(content, "prefix-anchor line\n");
}

#[tokio::test]
async fn edit_file_insert_after() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "anchor line\n").expect("write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "anchor",
                "insert_after": "-suffix",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error, "got: {}", result.text_content());
    let content = std::fs::read_to_string(&file_path).expect("read");
    assert_eq!(content, "anchor-suffix line\n");
}

#[tokio::test]
async fn edit_file_rejects_replace_and_insert_combined() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "anchor\n").expect("write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "anchor",
                "new_string": "replaced",
                "insert_after": "tail",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
    assert!(result.text_content().contains("mutually exclusive"));
}

#[tokio::test]
async fn edit_file_rejects_both_insert_directions() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "anchor\n").expect("write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "anchor",
                "insert_before": "head",
                "insert_after": "tail",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
    assert!(result.text_content().contains("mutually exclusive"));
}

#[tokio::test]
async fn edit_file_rejects_no_mode() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "anchor\n").expect("write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "anchor",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
    assert!(
        result.text_content().contains("provide one of"),
        "got: {}",
        result.text_content()
    );
}

#[tokio::test]
async fn edit_file_success_includes_context_snippet() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("edit.txt");
    let body = (1..=10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&file_path, body).expect("write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "line 5",
                "new_string": "FIVE",
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    let text = result.text_content();
    assert!(text.contains("Successfully edited"));
    // Context snippet shows the edited line plus ±3 around it.
    assert!(text.contains("FIVE"));
    assert!(text.contains("line 2"));
    assert!(text.contains("line 8"));
    assert!(!text.contains("line 1\n"));
    assert!(!text.contains("line 9\n"));
}

#[tokio::test]
async fn edit_file_multi_match_trailer() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_path = temp_dir.path().join("edit.txt");
    std::fs::write(&file_path, "x\nx\nx\n").expect("write");

    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = tool
        .execute(
            serde_json::json!({
                "path": file_path.to_str().expect("path"),
                "old_string": "x",
                "new_string": "y",
                "replace_all": true,
                "force": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    let text = result.text_content();
    assert!(text.contains("3 occurrence(s)"));
    assert!(text.contains("first of 3 occurrences"));
}

#[tokio::test]
async fn read_file_a_edit_file_b_fails() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let file_a = temp_dir.path().join("a.txt");
    let file_b = temp_dir.path().join("b.txt");
    std::fs::write(&file_a, "content a").expect("failed to write");
    std::fs::write(&file_b, "content b").expect("failed to write");

    let tracker = tracker_for_test();

    let read_tool = ReadFileTool {
        read_tracker: tracker.clone(),
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    read_tool
        .execute(
            serde_json::json!({"path": file_a.to_str().expect("path")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read should succeed");

    let edit_tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let result = edit_tool
        .execute(
            serde_json::json!({
                "path": file_b.to_str().expect("path"),
                "old_string": "content",
                "new_string": "modified"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
    assert!(
        result
            .text_content()
            .contains("must be read before editing")
    );
}

/// A `file_write` naming a path outside every root is refused.
#[tokio::test]
async fn a_write_outside_the_workspace_is_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");

    let cwd = meka_base::workspace::SharedCwd::new(work.clone());
    let scope = meka_base::workspace::WriteScope::confined(vec![work.clone()]);

    resolve_write_target(
        "file_write",
        &cwd,
        &scope,
        work.join("in.txt").to_str().unwrap(),
        &CancellationToken::new(),
    )
    .await
    .expect("a write inside the root is admitted");

    let refused = resolve_write_target(
        "file_write",
        &cwd,
        &scope,
        base.join("out.txt").to_str().unwrap(),
        &CancellationToken::new(),
    )
    .await
    .expect_err("a write outside every root must be refused");
    assert!(refused.to_string().contains("outside the workspace"));
}

/// The refusal must land *before* `create_dir_all`.
///
/// Reached only after canonicalization, the check would run after the parents are already made.
/// A refused write to a deep path outside the boundary would then have created that whole chain
/// of directories on its way to being refused, which is the enforcing code performing the write
/// it exists to prevent.
#[tokio::test]
async fn a_refused_write_creates_no_directories() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");

    let cwd = meka_base::workspace::SharedCwd::new(work.clone());
    let scope = meka_base::workspace::WriteScope::confined(vec![work]);
    let outside = base.join("nope/deeper/still");

    resolve_write_target(
        "file_write",
        &cwd,
        &scope,
        outside.join("f.txt").to_str().unwrap(),
        &CancellationToken::new(),
    )
    .await
    .expect_err("refused");

    assert!(
        !base.join("nope").exists(),
        "a refused write must not have created its parents on the way out"
    );
}

/// A `..` escape is caught by the lexical pass, before anything exists to canonicalize.
#[tokio::test]
async fn a_parent_traversal_out_of_the_workspace_is_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");

    let cwd = meka_base::workspace::SharedCwd::new(work.clone());
    let scope = meka_base::workspace::WriteScope::confined(vec![work]);

    let refused = resolve_write_target(
        "file_write",
        &cwd,
        &scope,
        "../escaped.txt",
        &CancellationToken::new(),
    )
    .await
    .expect_err("`..` must not leave the workspace");
    assert!(refused.to_string().contains("outside the workspace"));
    // The message alone is an assertion a fence that refused *everything* would also satisfy.
    // Two more: the escape left no trace on disk, and the sibling path one component
    // shallower is still accepted, so the refusal is about the boundary and not about `..`.
    assert!(
        !base.join("escaped.txt").exists(),
        "a refused traversal must not have created its target"
    );
    resolve_write_target(
        "file_write",
        &cwd,
        &scope,
        "../work/allowed.txt",
        &CancellationToken::new(),
    )
    .await
    .expect("a `..` that lands back inside the workspace is fine");
}

/// A symlink inside the workspace pointing out of it is refused on the canonical pass.
///
/// The lexical pass cannot see this one: `<root>/link/f.txt` is textually inside the root. Only
/// canonicalizing the resolved parent reveals that the bytes would land elsewhere.
#[tokio::test]
#[cfg(unix)]
async fn a_symlinked_escape_is_refused_after_canonicalization() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    let outside = base.join("outside");
    std::fs::create_dir(&work).expect("work");
    std::fs::create_dir(&outside).expect("outside");
    std::os::unix::fs::symlink(&outside, work.join("link")).expect("symlink");

    let cwd = meka_base::workspace::SharedCwd::new(work.clone());
    let scope = meka_base::workspace::WriteScope::confined(vec![work.clone()]);

    let refused = resolve_write_target(
        "file_write",
        &cwd,
        &scope,
        work.join("link/f.txt").to_str().unwrap(),
        &CancellationToken::new(),
    )
    .await
    .expect_err("a symlink resolving outside the root must be refused");
    let refused = refused.to_string();
    assert!(refused.contains("outside the workspace"), "{refused}");
    assert!(
        refused.contains(&work.join("link/f.txt").display().to_string())
            && !refused.contains(&outside.join("f.txt").display().to_string()),
        "the refusal names the path as spelled, not where the link leads: {refused}"
    );
    assert!(!outside.join("f.txt").exists());
}

/// Levels other than `workspace` impose no boundary, so the same write goes through.
#[tokio::test]
async fn an_unconfined_level_admits_a_write_anywhere() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");

    let cwd = meka_base::workspace::SharedCwd::new(work);
    let (target, _lock) = resolve_write_target(
        "file_write",
        &cwd,
        &meka_base::workspace::WriteScope::unconfined(),
        base.join("out.txt").to_str().unwrap(),
        &CancellationToken::new(),
    )
    .await
    .expect("unrestricted must not confine");
    assert_eq!(
        target,
        base.join("out.txt"),
        "the write lands where it was aimed, outside the working directory"
    );
}

/// A path past `MAX_PATH` still resolves, writes and reads back after the verbatim prefix is
/// stripped.
///
/// On Windows the `\\?\` prefix is what lets a path exceed 260 characters, and
/// `canonicalize_for_tool` strips it; deep paths still work because Rust's std re-adds the
/// prefix itself when it converts a long absolute path for the Win32 call, but that is a
/// property of the standard library rather than of this code, so it is measured here instead
/// of assumed.
#[cfg(windows)]
#[tokio::test]
async fn a_path_past_max_path_survives_having_its_verbatim_prefix_stripped() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut deep = meka_base::workspace::canonical_for_test(temp.path());
    while deep.as_os_str().len() < 300 {
        deep = deep.join("a-directory-with-a-long-name");
    }
    std::fs::create_dir_all(&deep).expect("create the deep tree");
    let target = deep.join("file.txt");
    assert!(
        target.as_os_str().len() > 260,
        "the fixture must actually exceed MAX_PATH, got {}",
        target.as_os_str().len()
    );

    super::write_file_bytes(&target, b"deep")
        .await
        .expect("write");
    let canonical = super::super::util::canonicalize_for_tool("file_read", &target)
        .await
        .expect("canonicalize a long path");
    assert!(
        !canonical.to_string_lossy().starts_with(r"\\?\"),
        "the prefix must be gone, or this proves nothing: {}",
        canonical.display()
    );
    assert_eq!(
        tokio::fs::read_to_string(&canonical)
            .await
            .expect("read back"),
        "deep",
        "a stripped long path must still open"
    );

    // And the second write, which is the `ReplaceFileW` arm rather than the create arm.
    super::write_file_bytes(&target, b"deeper")
        .await
        .expect("rewrite");
    assert_eq!(
        std::fs::read_to_string(&target).expect("read back"),
        "deeper"
    );
}

/// A write preserves an ACL the target's owner set, rather than replacing it with the
/// directory's inheritance.
///
/// `rename` installs a *new* file, so without this the published path carries whatever the
/// parent directory hands out: a file its owner had explicitly denied a principal comes back
/// permitting them, and the tool reports success. `ReplaceFileW` is the Win32 call whose whole
/// purpose is to keep the replaced file's security descriptor, and this is the assertion that
/// Meka is actually using it.
///
/// Uses `icacls` rather than the security API: this asserts what an administrator auditing the
/// file would see, and reading it back through the same API that set it would prove less.
#[cfg(windows)]
#[tokio::test]
async fn a_write_keeps_an_acl_the_target_already_carried() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let target = base.join("guarded.txt");
    std::fs::write(&target, "before").expect("seed");

    // A *grant* to a principal that a temp directory would never hand down, spelled by SID so
    // the assertion does not depend on the display locale. `S-1-5-32-546` is BUILTIN\\Guests.
    //
    // Deliberately not a deny ACE: `Everyone` includes Meka, and a deny wins over every grant,
    // so denying write to prove the ACE survives locks the writer out of the file it is meant
    // to be writing. The question here is only whether an explicit entry is carried across.
    let granted = std::process::Command::new("icacls")
        .arg(&target)
        .args(["/grant", "*S-1-5-32-546:(R)"])
        .output()
        .expect("icacls /grant");
    assert!(
        granted.status.success(),
        "could not set up the ACE: {}",
        String::from_utf8_lossy(&granted.stderr)
    );

    super::write_file_bytes(&target, b"after")
        .await
        .expect("write");

    assert_eq!(
        std::fs::read_to_string(&target).expect("read back"),
        "after",
        "the content must land, or the ACL assertion below is about the wrong file"
    );
    let after = std::process::Command::new("icacls")
        .arg(&target)
        .output()
        .expect("icacls");
    let acl = String::from_utf8_lossy(&after.stdout);
    assert!(
        acl.contains("S-1-5-32-546") || acl.to_lowercase().contains("guests"),
        "the explicit ACE did not survive the write: {acl}"
    );
}

/// A write whose target *is* a workspace root does not put its temp file outside the boundary.
///
/// `is_within_roots` admits a path equal to a root on purpose, and `write_file_bytes` names its
/// temp file with `with_file_name`, which for a root is a sibling of the root, one level above
/// the workspace. Without the refusal, `file_write({path: ".", force: true})` creates, writes
/// and `sync_all`s the model's content there before the rename fails with `EISDIR`, and a
/// crash in that window leaves it.
#[tokio::test]
async fn a_write_to_a_directory_never_puts_its_temp_file_outside_the_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");

    let cwd = meka_base::workspace::SharedCwd::new(work.clone());
    let scope = meka_base::workspace::WriteScope::confined(vec![work.clone()]);

    let before: Vec<_> = std::fs::read_dir(&base)
        .expect("read base")
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .collect();

    // The root itself, named the way a model would reach it.
    let refused = resolve_write_target("file_write", &cwd, &scope, ".", &CancellationToken::new())
        .await
        .expect_err("a directory is not a writable target");
    assert!(
        refused.to_string().contains("is a directory"),
        "the refusal must say why: {refused}"
    );

    let after: Vec<_> = std::fs::read_dir(&base)
        .expect("read base")
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .collect();
    assert_eq!(
        before, after,
        "nothing may appear beside the workspace root, temp file included"
    );
}

/// `file_write` honors the scope it was **built with**, driven through the tool.
///
/// Every other fence test in this module calls `resolve_write_target` directly, so replacing
/// `&self.scope` with an unconfined one in `WriteFileTool::execute` would leave them green, as
/// `an_edit_outside_the_workspace_is_refused` guards for `file_edit`.
#[tokio::test]
async fn a_write_through_the_tool_honors_the_scope_it_was_built_with() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");

    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::confined(vec![work.clone()]),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(work.clone())),
    };

    let outside = base.join("escaped.txt");
    let refused = tool
        .execute(
            serde_json::json!({
                "path": outside.to_str().expect("path"),
                "content": "payload",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(
        refused.is_err() || refused.as_ref().is_ok_and(|output| output.is_error),
        "a write outside every root must be refused: {refused:?}"
    );
    assert!(!outside.exists(), "and must not have been written");

    // The control, so the refusal is the boundary and not the fixture.
    let inside = work.join("allowed.txt");
    let accepted = tool
        .execute(
            serde_json::json!({
                "path": inside.to_str().expect("path"),
                "content": "payload",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a write inside the workspace");
    assert!(!accepted.is_error, "{accepted:?}");
    assert_eq!(
        std::fs::read_to_string(&inside).expect("read back"),
        "payload"
    );
}

/// A write outside the roots at `read` is refused however the user answers: an approved call
/// runs at the level, and below `unrestricted` the fence confines it. The tool says so ahead of
/// the approval prompt, in the fence's own words, and says nothing about a write the fence
/// would admit, which is the one worth asking about. Stating a refusal writes nothing.
#[tokio::test]
async fn a_write_the_fence_refuses_at_the_level_is_stated_ahead_of_the_prompt() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");
    let tool = WriteFileTool {
        scope: meka_base::workspace::WriteScope::confined(vec![work.clone()]),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(work.clone())),
    };
    let outside = base.join("escaped.txt");
    let inside = work.join("allowed.txt");
    let write_to = |path: &std::path::Path| {
        serde_json::json!({
            "path": path.to_str().expect("path"),
            "content": "payload",
        })
    };

    let refusal = tool
        .refusal_at_level(Permission::Read, &write_to(&outside))
        .await
        .expect("a write outside every root is refused at `read`");
    assert!(refusal.is_error);
    assert!(
        refusal.text_content().contains("outside the workspace"),
        "{}",
        refusal.text_content()
    );
    assert!(
        tool.refusal_at_level(Permission::Unrestricted, &write_to(&outside))
            .await
            .is_none(),
        "`unrestricted` disclaims the boundary"
    );
    assert!(
        tool.refusal_at_level(Permission::Read, &write_to(&inside))
            .await
            .is_none(),
        "a write the fence admits is the approval prompt's to decide"
    );
    assert!(
        !outside.exists() && !inside.exists(),
        "stating a refusal must not write"
    );
}

/// The same for `file_edit`, judged as spelled with what exists resolved: a target outside
/// every root is refused in the same words whether or not it exists, and a missing target
/// inside the workspace is `execute`'s to report, since that is not the level's doing.
#[tokio::test]
async fn an_edit_the_fence_refuses_at_the_level_is_stated_ahead_of_the_prompt() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");
    let inside = work.join("inside.txt");
    let outside = base.join("outside.txt");
    std::fs::write(&inside, "alpha\n").expect("inside");
    std::fs::write(&outside, "alpha\n").expect("outside");
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::confined(vec![work.clone()]),
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(work.clone())),
    };
    let edit = |path: &std::path::Path| {
        serde_json::json!({
            "path": path.to_str().expect("path"),
            "old_string": "alpha",
            "new_string": "BETA",
        })
    };

    let refusal = tool
        .refusal_at_level(Permission::Read, &edit(&outside))
        .await
        .expect("an edit outside every root is refused at `read`");
    assert!(refusal.is_error);
    assert!(
        refusal.text_content().starts_with("Tool error: "),
        "under the label a write's fence refusal reads under: {}",
        refusal.text_content()
    );
    assert!(
        tool.refusal_at_level(Permission::Read, &edit(&inside))
            .await
            .is_none()
    );
    let missing_outside = tool
        .refusal_at_level(Permission::Read, &edit(&base.join("missing.txt")))
        .await
        .expect("a missing file outside every root is refused like one that is there");
    assert_eq!(
        missing_outside.text_content(),
        refusal.text_content().replace(
            &outside.display().to_string(),
            &base.join("missing.txt").display().to_string()
        ),
        "the refusal does not say whether the file exists"
    );
    assert!(
        tool.refusal_at_level(Permission::Read, &edit(&work.join("missing.txt")))
            .await
            .is_none(),
        "a missing file inside the workspace is `execute`'s to report"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).expect("read outside"),
        "alpha\n",
        "stating a refusal must not edit"
    );
}

/// `file_edit` is fenced too, and its target already exists.
///
/// Every other test here drives `resolve_write_target`, which `file_edit` does **not** use: it
/// resolves through `canonicalize_for_tool` and calls `scope.admit_shown` itself. So the whole
/// fence could be deleted from `file_edit` without any of them noticing. The file has to
/// exist and have been read for the edit to get as far as the boundary check, which is what
/// makes this worth driving through the tool rather than the helper.
#[tokio::test]
async fn an_edit_outside_the_workspace_is_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");
    let inside = work.join("inside.txt");
    let outside = base.join("outside.txt");
    std::fs::write(&inside, "alpha\n").expect("inside");
    std::fs::write(&outside, "alpha\n").expect("outside");

    let cwd = meka_base::workspace::SharedCwd::new(work.clone());
    let tracker = tracker_for_test();
    mark_read(&tracker, &inside).await;
    mark_read(&tracker, &outside).await;
    let tool = EditFileTool {
        scope: meka_base::workspace::WriteScope::confined(vec![work]),
        read_tracker: tracker,
        site: crate::session::ToolSite::for_test().with_cwd(cwd),
    };

    let refused = tool
        .execute(
            serde_json::json!({
                "path": outside.to_str().expect("path"),
                "old_string": "alpha",
                "new_string": "BETA",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the refusal is a tool result, not a hard error");
    assert!(refused.is_error, "an edit outside every root must refuse");
    assert_eq!(
        std::fs::read_to_string(&outside).expect("read outside"),
        "alpha\n",
        "a refused edit must not have touched the file"
    );
    // A file that is not there is refused in the very words one that is there gets, ahead of
    // the resolution that would have answered "not found" instead.
    let missing = tool
        .execute(
            serde_json::json!({
                "path": base.join("missing.txt").to_str().expect("path"),
                "old_string": "alpha",
                "new_string": "BETA",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("outside the workspace, whether or not it exists");
    assert!(missing.is_error);
    assert_eq!(
        missing.text_content(),
        refused.text_content().replace(
            &outside.display().to_string(),
            &base.join("missing.txt").display().to_string()
        )
    );

    let accepted = tool
        .execute(
            serde_json::json!({
                "path": inside.to_str().expect("path"),
                "old_string": "alpha",
                "new_string": "BETA",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("edit inside");
    assert!(
        !accepted.is_error,
        "an edit inside the workspace must still work, or the refusal above proves nothing"
    );
    assert_eq!(
        std::fs::read_to_string(&inside).expect("read inside"),
        "BETA\n"
    );
}

/// With reads confined, `file_read` refuses a file outside the roots and names them, and reads
/// one inside as before.
#[tokio::test]
async fn a_confined_read_refuses_a_file_outside_the_roots() {
    let temp = tempfile::tempdir().expect("tempdir");
    let work = meka_base::workspace::canonical_for_test(temp.path()).join("work");
    let elsewhere = meka_base::workspace::canonical_for_test(temp.path()).join("elsewhere");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&elsewhere).expect("mkdir");
    std::fs::write(work.join("inside.txt"), "inside").expect("write");
    std::fs::write(elsewhere.join("secret.txt"), "secret").expect("write");
    let tool = ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(work.clone()))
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
            serde_json::json!({"path": elsewhere.join("secret.txt")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("outside the roots");
    let message = refused.to_string();
    assert!(
        message.contains("outside the readable directories")
            && message.contains(&work.display().to_string()),
        "{message}"
    );
    // A file that is not there is refused in the very words one that is there gets, so the
    // refusal does not say which: that is the only thing a confined session could learn
    // about a path outside its roots.
    let missing = tool
        .execute(
            serde_json::json!({"path": elsewhere.join("missing.txt")}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("outside the roots, whether or not it exists");
    assert_eq!(
        missing.to_string(),
        message.replace(
            &elsewhere.join("secret.txt").display().to_string(),
            &elsewhere.join("missing.txt").display().to_string()
        )
    );
    // A link out of the roots is refused by where it lands and named by where it was spelled:
    // the target's name is as much the boundary's as its contents.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(elsewhere.join("secret.txt"), work.join("link"))
            .expect("symlink");
        let through_link = tool
            .execute(
                serde_json::json!({"path": "link"}),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect_err("the link lands outside the roots")
            .to_string();
        assert!(
            through_link.contains(&work.join("link").display().to_string())
                && !through_link.contains(&elsewhere.join("secret.txt").display().to_string()),
            "{through_link}"
        );
    }
    let allowed = tool
        .execute(
            serde_json::json!({"path": "inside.txt"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("inside the roots");
    assert!(allowed.text_content().contains("inside"));
}

/// `file_read` at `level` in the process's directory, for the tests of what a read takes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn a_reader_at(level: Permission) -> ReadFileTool {
    ReadFileTool {
        read_tracker: tracker_for_test(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_permission(meka_base::permission::SharedPermission::new(
                level,
                meka_base::permission::EnabledPermissions::ALL,
            )),
    }
}

/// Every sandbox refuses a confined command another terminal's pty, since reading it takes what
/// is typed there, and `file_read` below `unrestricted` holds the same line. It refuses before it
/// takes anything: the words typed are still there for `unrestricted` to read. The pty is the
/// test's own.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn file_read_takes_nothing_typed_at_another_terminal_below_unrestricted() {
    use std::os::fd::{AsRawFd, FromRawFd};

    // SAFETY: plain libc calls on a descriptor this test opens and owns.
    let (master, terminal) = unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "a pty");
        assert_eq!(libc::grantpt(master), 0);
        assert_eq!(libc::unlockpt(master), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), 0);
        let terminal = std::ffi::CStr::from_ptr(name.as_ptr())
            .to_string_lossy()
            .into_owned();
        (std::fs::File::from_raw_fd(master), terminal)
    };
    // What a person types at that terminal, then end of input, so a read that is let through
    // returns instead of waiting for more.
    let typed = b"typed-at-a-prompt\n\x04";
    // SAFETY: the descriptor is open and the buffer is `typed`'s own.
    let wrote = unsafe { libc::write(master.as_raw_fd(), typed.as_ptr().cast(), typed.len()) };
    assert_eq!(wrote, typed.len() as isize);

    let refused = a_reader_at(Permission::Read)
        .execute(
            serde_json::json!({"path": terminal}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a terminal is not read at `read`")
        .to_string();
    assert!(
        refused.contains(&format!("'{terminal}' is a device"))
            && refused.contains("`unrestricted`"),
        "{refused}"
    );

    let read = a_reader_at(Permission::Unrestricted)
        .execute(
            serde_json::json!({"path": terminal}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("`unrestricted` reads it");
    assert!(
        read.text_content().contains("typed-at-a-prompt"),
        "the refusal took nothing, so the words are still there: {}",
        read.text_content()
    );
}

/// A descriptor Meka holds open has a name of its own, `/dev/fd/<n>`, and a read by that name
/// would take the bytes off a stream Meka itself reads: an editor's requests, an MCP server's
/// answers. Below `unrestricted` `file_read` refuses the name and takes nothing: what was written
/// to the pipe is all still there for the pipe's own reader. On macOS the name is the
/// descriptor's own and the read fence refuses it as such; on Linux it leads into this process's
/// `/proc` directory, which the fence refuses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn file_read_takes_nothing_off_a_descriptor_meka_holds_below_unrestricted() {
    use std::{
        io::{Read, Write},
        os::fd::{AsRawFd, FromRawFd},
    };

    let mut descriptors = [0 as libc::c_int; 2];
    // SAFETY: `pipe` fills the two descriptors of the array it is handed.
    assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0, "a pipe");
    // SAFETY: both descriptors are open, and each is owned by the one `File` made of it here.
    let (mut reader, mut writer) = unsafe {
        (
            std::fs::File::from_raw_fd(descriptors[0]),
            std::fs::File::from_raw_fd(descriptors[1]),
        )
    };
    // Written and closed, so a read that is let through ends instead of waiting for more.
    writer.write_all(b"an editor's request\n").expect("write");
    drop(writer);

    let name = format!("/dev/fd/{}", reader.as_raw_fd());
    let refused = a_reader_at(Permission::Read)
        .execute(
            serde_json::json!({"path": name}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a descriptor of Meka's own is not read at `read`")
        .to_string();
    assert!(
        refused.contains(&format!("'{name}'")) && refused.contains("`unrestricted`"),
        "{refused}"
    );
    #[cfg(target_os = "macos")]
    assert!(refused.contains("Meka's own descriptors"), "{refused}");

    let mut left = String::new();
    reader
        .read_to_string(&mut left)
        .expect("the pipe's own reader");
    assert_eq!(left, "an editor's request\n", "the refusal took nothing");
}

/// `file_edit` and `file_write` read a file before they write it, and hold `file_read`'s line on
/// what that read takes: below `unrestricted` a socket in the workspace is refused in the same
/// words, `force` or not, and is left as it is.
#[cfg(unix)]
#[tokio::test]
async fn an_edit_and_a_write_refuse_a_socket_below_unrestricted() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let work = meka_base::workspace::canonical_for_test(temp.path()).join("work");
    std::fs::create_dir(&work).expect("work");
    let socket = work.join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("a socket");
    let site = crate::session::ToolSite::for_test()
        .with_cwd(meka_base::workspace::SharedCwd::new(work.clone()))
        .with_permission(meka_base::permission::SharedPermission::new(
            Permission::Workspace,
            meka_base::permission::EnabledPermissions::ALL,
        ));

    let edit = EditFileTool {
        scope: meka_base::workspace::WriteScope::confined(vec![work.clone()]),
        read_tracker: tracker_for_test(),
        site: site.clone(),
    };
    let edited = edit
        .execute(
            serde_json::json!({
                "path": "socket",
                "old_string": "a",
                "new_string": "b",
                "force": true,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let edited = match edited {
        Ok(output) => output.text_content(),
        Err(error) => error.to_string(),
    };
    assert!(
        edited.contains("is a socket") && edited.contains("`unrestricted`"),
        "file_edit: {edited}"
    );

    let write = WriteFileTool {
        scope: meka_base::workspace::WriteScope::confined(vec![work.clone()]),
        read_tracker: tracker_for_test(),
        site,
    };
    let written = write
        .execute(
            serde_json::json!({"path": "socket", "content": "words", "force": true}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let written = match written {
        Ok(output) => output.text_content(),
        Err(error) => error.to_string(),
    };
    assert!(
        written.contains("is a socket") && written.contains("`unrestricted`"),
        "file_write: {written}"
    );
    assert!(
        std::fs::symlink_metadata(&socket).is_ok_and(|entry| entry.file_type().is_socket()),
        "the socket is left as it is"
    );
}

/// A writer of `pipe` that does not wait for a reader: its open succeeds only while a reader is
/// at the pipe, in its open or holding it open.
#[cfg(unix)]
fn a_writer_that_does_not_wait(pipe: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipe)
}

/// A pipe at `path`, which a test's own directory holds.
#[cfg(unix)]
fn a_pipe_at(path: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;

    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("a path");
    // SAFETY: a NUL-terminated path in a directory the calling test owns.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "a pipe");
}

/// Run the other tasks of this test until a read has opened one file more than `before`, or
/// `while_waiting` says to stop: the read then waits on nothing but that file's bytes. `false`
/// when it stopped first, or five seconds passed.
#[cfg(unix)]
async fn until_a_read_has_opened_its_file(
    before: usize,
    mut while_waiting: impl FnMut() -> bool,
) -> bool {
    let started = std::time::Instant::now();
    while OPENED_FOR_READING.with(std::cell::Cell::get) == before {
        if !while_waiting() || started.elapsed() > std::time::Duration::from_secs(5) {
            return false;
        }
        tokio::task::yield_now().await;
    }
    true
}

/// A pipe is the one special file a reader below `unrestricted` opens, and a pipe that is never
/// written keeps its reader waiting. A stop ends the call that waits, at every door that reads a
/// local file, and on Linux, where a pipe is read through the reactor, nothing of the call stays
/// at the pipe afterwards: no thread is left in the pipe's open or its read, where it would wait
/// for a writer that may never come or never speak.
///
/// Each call is stopped once it has the pipe open and a writer that writes nothing is at the
/// other end, the state every way of reading a pipe waits in.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_ends_every_call_that_waits_on_a_pipe_and_leaves_nothing_at_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let work = meka_base::workspace::canonical_for_test(temp.path()).join("work");
    std::fs::create_dir(&work).expect("work");
    let store = meka_store::Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let site = crate::session::ToolSite::for_test()
        .with_cwd(meka_base::workspace::SharedCwd::new(work.clone()))
        .with_session_id(crate::session::SharedSessionId::new(Some(session)))
        .with_permission(meka_base::permission::SharedPermission::new(
            Permission::Workspace,
            meka_base::permission::EnabledPermissions::ALL,
        ));
    let scope = || meka_base::workspace::WriteScope::confined(vec![work.clone()]);
    let doors: Vec<(&str, Arc<dyn Tool>, serde_json::Value)> = vec![
        (
            "file_read",
            Arc::new(ReadFileTool {
                read_tracker: tracker_for_test(),
                site: site.clone(),
            }),
            serde_json::json!({}),
        ),
        (
            "scratchpad_load_file",
            Arc::new(crate::scratchpad::ScratchpadLoadFileTool {
                store: store.clone(),
                site: site.clone(),
                inherited_names: Vec::new(),
            }),
            serde_json::json!({"name": "loaded"}),
        ),
        (
            "file_edit",
            Arc::new(EditFileTool {
                scope: scope(),
                read_tracker: tracker_for_test(),
                site: site.clone(),
            }),
            serde_json::json!({"old_string": "a", "new_string": "b", "force": true}),
        ),
        (
            "file_write",
            Arc::new(WriteFileTool {
                scope: scope(),
                read_tracker: tracker_for_test(),
                site: site.clone(),
            }),
            serde_json::json!({"content": "words"}),
        ),
    ];

    let mut failures = Vec::new();
    for (door, tool, mut input) in doors {
        let pipe = work.join(format!("{door}.pipe"));
        a_pipe_at(&pipe);
        input["path"] = serde_json::json!(pipe.to_string_lossy());

        let stop = CancellationToken::new();
        let before = OPENED_FOR_READING.with(std::cell::Cell::get);
        let call = tokio::spawn({
            let context = crate::ToolContext::for_test(stop.clone());
            async move { tool.execute(input, context).await }
        });
        // An open that waited for a writer would never return without one, so one is offered
        // while the call makes its way to the pipe, and held from then on, saying nothing.
        let mut writer = None;
        let opened = until_a_read_has_opened_its_file(before, || {
            if writer.is_none() {
                writer = a_writer_that_does_not_wait(&pipe).ok();
            }
            !call.is_finished()
        })
        .await;
        let writer = writer.or_else(|| a_writer_that_does_not_wait(&pipe).ok());
        if !opened || writer.is_none() {
            failures.push(format!("{door} answered, or never came to read the pipe"));
            continue;
        }

        stop.cancel();
        match tokio::time::timeout(std::time::Duration::from_secs(5), call).await {
            Ok(Ok(Err(MekaError::Interrupted))) => {}
            Ok(answer) => failures.push(format!("{door} answered {answer:?} to a stop")),
            Err(_) => failures.push(format!("{door} did not answer a stop")),
        }
        if cfg!(target_os = "linux") && a_writer_that_does_not_wait(&pipe).is_ok() {
            failures.push(format!("{door} left a reader at the pipe"));
        }
        // What a reader left behind waits for: the end of what is written.
        drop(writer);
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// On Linux a pipe is opened without waiting and reads as one opened the other way does: nothing
/// while no writer has come, then what a writer writes, up to its close. An open that waited for
/// the writer would hold a thread of the blocking pool until one came; a read that took the lack
/// of a writer for the end of the pipe would answer with nothing before anything was written.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_pipe_is_read_from_its_first_writer_to_that_writer_s_close() {
    use std::io::Write;

    let temp = tempfile::tempdir().expect("tempdir");
    let pipe = meka_base::workspace::canonical_for_test(temp.path()).join("pipe");
    a_pipe_at(&pipe);

    let before = OPENED_FOR_READING.with(std::cell::Cell::get);
    let reading = tokio::spawn({
        let pipe = pipe.clone();
        async move { read_file_to_string(&pipe, &CancellationToken::new()).await }
    });
    let opened = until_a_read_has_opened_its_file(before, || !reading.is_finished()).await;
    // The scheduler asks the reactor for what has happened every few dozen turns, so by the end
    // of these the read has been told of anything the pipe had to say with no writer at it.
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    let waited = opened && !reading.is_finished();
    // A writer either way, so an open or a read that waits for one is let go before the verdict.
    let writer = a_writer_that_does_not_wait(&pipe);
    assert!(
        waited,
        "the pipe was not opened without a writer, or its read ended before one came"
    );
    let mut writer = writer.expect("a reader is at the pipe");
    writer.write_all(b"what was written\n").expect("write");
    drop(writer);

    let read = tokio::time::timeout(std::time::Duration::from_secs(5), reading)
        .await
        .expect("the read ends at the writer's close")
        .expect("the read's task")
        .expect("not stopped")
        .expect("read");
    assert_eq!(read, "what was written\n");
}
