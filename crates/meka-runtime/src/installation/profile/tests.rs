use super::*;

/// The door reads a change the same way whichever surface sent it: a blank string on a string
/// key is a removal, a blank `model` is the model no provider has, a `fallbacks` naming nothing
/// is refused, and the keys come out in the order the file carries them.
#[test]
fn the_edit_door_reads_each_change_the_same_way_for_every_surface() {
    let changes = ProfileChanges {
        effort: Patch::Set("  ".to_string()),
        context_window: Patch::Set(1_000_000),
        vision: Patch::Remove,
        ..Default::default()
    };
    assert_eq!(changes.keys(), ["context_window", "effort", "vision"]);
    let described: Vec<(&str, Option<String>)> = changes
        .to_document("work")
        .expect("document")
        .iter()
        .map(|(key, value)| (*key, value.as_ref().map(|value| value.to_string())))
        .collect();
    assert_eq!(described, vec![
        ("context_window", Some("1000000".to_string())),
        ("effort", None),
        ("vision", None),
    ]);
    let refused = ProfileChanges {
        fallbacks: Patch::Set(vec![" ".to_string()]),
        ..Default::default()
    };
    assert!(refused.to_document("work").is_err());
    assert!(ProfileChanges::default().is_empty());
}

/// A profile setting past `i64::MAX` is refused rather than wrapped into the file.
///
/// TOML has one integer type and it is signed, so `as i64` would turn `u64::MAX` into `-1` and
/// write it. `profile add brick --context-window 18446744073709551615` would then exit 0 having
/// bricked the config: every later command, including the `profile set` that would
/// repair it, would refuse the file with `invalid value: integer -1, expected u64`.
#[test]
fn an_integer_too_large_for_toml_is_refused_rather_than_wrapped() {
    for field in ["context_window", "thinking_budget", "max_output_tokens"] {
        let error = toml_integer(field, u64::MAX).expect_err("u64::MAX has no TOML form");
        let message = error.to_string();
        assert!(
            message.contains(field) && message.contains(&i64::MAX.to_string()),
            "the refusal names the setting and the ceiling: {message}"
        );
    }
    assert_eq!(
        toml_integer("context_window", 1_000_000).expect("an ordinary window fits"),
        1_000_000
    );
    // The boundary itself, so the refusal is `>` and not `>=`.
    assert_eq!(
        toml_integer("context_window", i64::MAX as u64).expect("the largest legal value fits"),
        i64::MAX
    );

    // And through the door every surface uses, since that is where a user meets it.
    let error = ProfileChanges {
        context_window: Patch::Set(u64::MAX),
        ..Default::default()
    }
    .to_document("work")
    .expect_err("the door refuses it too");
    assert!(
        error.to_string().contains("context_window"),
        "{}",
        error.to_string()
    );
}

/// A profile that names no model, or an empty one, is refused by both write doors.
///
/// `--unset model` and `--model ""` reach the same place: a profile every run refuses by name
/// and every session on it refuses to resume through. `""` is the half `is_none()` misses, and
/// the one that would otherwise go to the provider as the model's name.
#[test]
fn a_profile_without_a_model_is_refused_by_both_write_doors() {
    let with_model = "[accounts.work]\nbackend = \"anthropic-messages\"\n\n[profiles.work]\n\
                          account = \"work\"\nmodel = \"m\"\n";
    let without_model = "[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
                             [profiles.work]\naccount = \"work\"\n";
    let empty_model = "[accounts.work]\nbackend = \"anthropic-messages\"\n\n[profiles.work]\n\
                           account = \"work\"\nmodel = \"\"\n";
    refuse_a_profile_that_cannot_run(without_model, with_model, "work")
        .expect("a profile that gains a model can run");
    for broken in [without_model, empty_model] {
        let message = refuse_a_profile_that_cannot_run(with_model, broken, "work")
            .expect_err("a profile with no model cannot run")
            .to_string();
        assert!(
            message.contains("names no model") && message.contains("meka profile set work"),
            "the refusal names the profile and the command that fixes it: {message}"
        );
    }
    // And as a change, before the lock is taken.
    for blank in ["", "   "] {
        let changes = ProfileChanges {
            model: Patch::Set(blank.to_string()),
            ..Default::default()
        };
        assert!(changes.to_document("work").is_err(), "{blank:?}");
    }
}

const TWO_ACCOUNTS: &str = "[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
                                [accounts.oai]\nbackend = \"openai-responses\"\n\n";

/// Removing the default among several profiles unsets the pointer and leaves the siblings, so
/// the next run falls back to the selection rule rather than failing on a name that is gone.
#[tokio::test]
async fn remove_of_the_default_unsets_it_and_keeps_the_siblings() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "default_profile = \"work\"\n\n{TWO_ACCOUNTS}[profiles.work]\naccount = \
                 \"work\"\nmodel = \"m\"\n\n[profiles.personal]\naccount = \"work\"\nmodel = \
                 \"m\"\n"
        ),
    )
    .expect("write config");
    let manager = meka_store::Store::for_test().await;

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_profile("work", &manager, &directories).await;
    result.expect("removing the default succeeds");

    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(!contents.contains("default_profile"), "{contents}");
    assert!(!contents.contains("[profiles.work]"), "{contents}");
    assert!(contents.contains("[profiles.personal]"), "{contents}");
    assert!(
        contents.contains("[accounts.work]"),
        "the account the profile billed is not the profile's to remove: {contents}"
    );
}

/// A rename moves the name everywhere it is recorded: the table keeps its place and comment,
/// `default_profile` follows, and every session on the profile moves, a pinned sub-agent's
/// spawn terms included, while a session on another profile stays.
#[tokio::test]
async fn rename_moves_the_default_and_every_session_and_keeps_the_table_in_place() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "default_profile = \"work\"\n\n{TWO_ACCOUNTS}# Daily driver.\n[profiles.work]\n\
                 account = \"work\"\nmodel = \"m\"\n\n[profiles.personal]\naccount = \
                 \"work\"\nmodel = \"m\"\n"
        ),
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await;
    let root = store
        .create_session(None, "work".to_string())
        .await
        .expect("root");
    let (pinned, _lock) = store
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            Some(r#"{"permission":"read","tools":[],"profile":"work"}"#.to_string()),
            "read".to_string(),
            "work".to_string(),
        )
        .await
        .expect("pinned child");
    let (following, _lock) = store
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            Some(r#"{"permission":"read","tools":[]}"#.to_string()),
            "read".to_string(),
            "work".to_string(),
        )
        .await
        .expect("following child");
    let elsewhere = store
        .create_session(None, "personal".to_string())
        .await
        .expect("other");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = rename_profile("work", "main", &store, &directories).await;
    result.expect("the rename succeeds");

    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(
        contents.contains("default_profile = \"main\""),
        "{contents}"
    );
    assert!(
        contents.contains("# Daily driver.\n[profiles.main]\n"),
        "the table keeps its comment and its place: {contents}"
    );
    assert!(!contents.contains("[profiles.work]"), "{contents}");
    assert!(
        contents.find("[profiles.main]") < contents.find("[profiles.personal]"),
        "the tables keep their order: {contents}"
    );
    for id in [root, pinned, following] {
        assert_eq!(
            store.recorded_profile(id).await.expect("read").as_deref(),
            Some("main"),
            "every row on the profile moves"
        );
    }
    assert_eq!(
        store
            .recorded_profile(elsewhere)
            .await
            .expect("read")
            .as_deref(),
        Some("personal"),
        "a session on another profile stays"
    );
    assert!(
        store
            .load_subagent_spec(pinned)
            .await
            .expect("read")
            .is_some_and(|spec| spec.contains("\"profile\":\"main\"")),
        "the pinned spawn terms follow"
    );
    assert!(
        store
            .load_subagent_spec(following)
            .await
            .expect("read")
            .is_some_and(|spec| !spec.contains("profile")),
        "unpinned spawn terms gain no pin"
    );
}

/// `default_profile` follows the renamed profile and no other: one naming a sibling is left
/// exactly as it was.
#[tokio::test]
async fn rename_leaves_a_default_that_names_another_profile_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "default_profile = \"personal\" # the usual\n\n{TWO_ACCOUNTS}[profiles.work]\n\
                 account = \"work\"\nmodel = \"m\"\n\n[profiles.personal]\naccount = \
                 \"work\"\nmodel = \"m\"\n"
        ),
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await;

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = rename_profile("work", "main", &store, &directories).await;
    result.expect("the rename succeeds");

    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(
        contents.contains("default_profile = \"personal\" # the usual"),
        "{contents}"
    );
    assert!(contents.contains("[profiles.main]"), "{contents}");
}

/// Rows already recording the new name are what `profile remove` leaves behind. A rename onto
/// that name would adopt them, and its undo would carry them onto the old name, so it is
/// refused before any row moves.
#[tokio::test]
async fn rename_refuses_a_name_that_sessions_already_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!("{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n"),
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await;
    let on_work = store
        .create_session(None, "work".to_string())
        .await
        .expect("on work");
    let orphan = store
        .create_session(None, "main".to_string())
        .await
        .expect("left behind by a removal");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = rename_profile("work", "main", &store, &directories).await;

    let error = match result {
        Ok(_) => panic!("a rename onto a recorded name must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("1 session(s) already record the profile 'main'"),
        "{error}"
    );
    for (id, profile) in [(on_work, "work"), (orphan, "main")] {
        assert_eq!(
            store.recorded_profile(id).await.expect("read").as_deref(),
            Some(profile),
            "no row moved"
        );
    }
}

/// Refused by name before anything moves: a profile that does not exist, or a name in use.
#[tokio::test]
async fn rename_refuses_an_unknown_profile_and_a_taken_name_without_moving_a_row() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \
                 \"m\"\n\n[profiles.personal]\naccount = \"work\"\nmodel = \"m\"\n"
        ),
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await;
    let root = store
        .create_session(None, "work".to_string())
        .await
        .expect("root");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let unknown = rename_profile("nope", "fresh", &store, &directories).await;
    let taken = rename_profile("work", "personal", &store, &directories).await;

    let message = |result: meka_base::error::Result<Vec<uuid::Uuid>>| match result {
        Ok(_) => panic!("the rename must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(message(unknown).contains("no profile named 'nope'"));
    assert!(message(taken).contains("a profile named 'personal' already exists"));
    assert_eq!(
        store.recorded_profile(root).await.expect("read").as_deref(),
        Some("work"),
        "a refused rename moves no row"
    );
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("[profiles.work]"), "{contents}");
}

/// The rows move first and come back when the config write fails, so no session names a
/// profile the file does not have by the time the error is read.
#[cfg(unix)]
#[tokio::test]
async fn a_config_write_that_fails_moves_the_sessions_back() {
    use std::os::unix::fs::PermissionsExt as _;

    // Root writes through a read-only directory, so there is nothing to observe there.
    // SAFETY: `geteuid` reads a process attribute and has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    // A link into a read-only directory, for the reason the account test gives: the atomic
    // write fails beside the link's target, while the config directory stays writable.
    let dir = tempfile::tempdir().expect("tempdir");
    let managed = dir.path().join("managed");
    std::fs::create_dir(&managed).expect("managed dir");
    std::fs::write(
        managed.join("config.toml"),
        format!("{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n"),
    )
    .expect("write config");
    std::os::unix::fs::symlink(managed.join("config.toml"), dir.path().join("config.toml"))
        .expect("link");
    let store = meka_store::Store::for_test().await;
    let root = store
        .create_session(None, "work".to_string())
        .await
        .expect("root");
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o555))
        .expect("read-only dir");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = rename_profile("work", "main", &store, &directories).await;
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o755))
        .expect("writable again");

    assert!(result.is_err(), "the config write must fail");
    assert_eq!(
        store.recorded_profile(root).await.expect("read").as_deref(),
        Some("work"),
        "the row is back on the name the file still has"
    );
}

/// Without this, `profile remove typo` would report `removed profile 'typo'` and exit 0 having
/// done nothing at all.
#[tokio::test]
async fn remove_refuses_a_name_that_is_not_a_profile() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!("{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n"),
    )
    .expect("write config");
    let manager = meka_store::Store::for_test().await;

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_profile("typo", &manager, &directories).await;

    let error = match result {
        Ok(()) => panic!("removing a name that exists nowhere must fail"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("no profile named"), "{error}");
    // The untouched profile is still there: a failed remove must not rewrite anything.
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("[profiles.work]"), "{contents}");
}

/// `set` edits one key and leaves the rest of the file exactly as the user wrote it.
///
/// The whole reason this is not [`upsert_profile_document`]: replacing the table would rewrite
/// every key in Meka's order and drop the comments beside them, so a user who ran `set` once
/// would find their annotated config quietly reformatted and their notes gone. Nothing else
/// would fail, which is why the guard is here.
///
/// A key's surroundings live in two decors and `insert` clears both, so this asserts on both:
/// carrying the *value*'s decor alone saves the trailing `# note` and still deletes the
/// whole-line comment and blank line above the key, since those belong to the key's leaf decor.
/// Half a fix passes an assertion on either half alone.
#[test]
fn set_edits_one_key_and_preserves_everything_around_it() {
    let mut document = r#"default_profile = "work"

# Why this profile exists.
[profiles.work]
account = "work"

# The 1M-window model; keep context_window in step with it.
model = "old-model"       # the model, annotated
context_window = 200000

[profiles.other]
account = "oai"
model = "untouched"
"#
    .parse::<toml_edit::DocumentMut>()
    .expect("parse");

    assert!(set_profile_field(
        &mut document,
        "work",
        "model",
        Some(toml_edit::Value::from("new-model"))
    ));

    let rendered = document.to_string();
    assert!(rendered.contains("model = \"new-model\""), "{rendered}");
    assert!(
        rendered.contains("# Why this profile exists."),
        "the comment above the table survives: {rendered}"
    );
    assert!(
        rendered.contains("# the model, annotated"),
        "the comment beside the edited key survives: {rendered}"
    );
    assert!(
        rendered.contains("# The 1M-window model; keep context_window in step with it."),
        "and so does the one above it, which lives in the key's decor rather than the \
             value's: {rendered}"
    );
    assert!(
        rendered.contains("\n\n# The 1M-window model"),
        "including the blank line that separated it from the key before: {rendered}"
    );
    assert!(
        rendered.contains("context_window = 200000"),
        "the profile's other keys survive: {rendered}"
    );
    assert!(
        rendered.contains("model = \"untouched\""),
        "another profile is not touched: {rendered}"
    );
    assert!(
        rendered.find("account").unwrap() < rendered.find("context_window").unwrap(),
        "key order is the user's, not Meka's: {rendered}"
    );
}

/// The shared refusal both write doors ask, checked directly.
///
/// Reached only through `write_profile` and `run_set`, which both touch the real config path,
/// so nothing else exercises it: the whole function replaced with `Ok(())` would leave the
/// suite green. It is a pure function of the two documents and a name, so it does not
/// need the filesystem to be tested, only to be called.
#[test]
fn a_profile_that_could_not_start_is_refused_by_both_write_doors() {
    let good = "[accounts.work]\nbackend = \"anthropic-messages\"\n\n[profiles.work]\naccount = \
                    \"work\"\nmodel = \"m\"\nthinking = \"budgeted\"\nthinking_budget = \
                    8000\nmax_output_tokens = 32000\n";
    let cap_below_budget = "[accounts.work]\nbackend = \
                                \"anthropic-messages\"\n\n[profiles.work]\naccount = \
                                \"work\"\nmodel = \"m\"\nthinking = \"budgeted\"\n\
                                thinking_budget = 32000\nmax_output_tokens = 8000\n";
    refuse_a_profile_that_cannot_run(good, good, "work").expect("a workable pairing passes");
    let error = refuse_a_profile_that_cannot_run(good, cap_below_budget, "work")
        .expect_err("a cap at or below the budget cannot produce a valid request");
    let message = error.to_string();
    assert!(
        message.contains("work") && message.contains("32000"),
        "the refusal names the profile and the budget it must exceed: {message}"
    );

    // The budget falls back to the global when the profile states none, so the same pairing is
    // refused even though neither number is written beside the other.
    let global_budget = "[thinking]\nbudget = 64000\n\n[accounts.work]\nbackend = \
                             \"anthropic-messages\"\n\n[profiles.work]\naccount = \
                             \"work\"\nmodel = \"m\"\nthinking = \"budgeted\"\n\
                             max_output_tokens = 16000\n";
    refuse_a_profile_that_cannot_run(good, global_budget, "work")
        .expect_err("the fallback budget is checked too, not skipped for being absent");

    // A profile the edit did not touch is not this call's business.
    refuse_a_profile_that_cannot_run(good, cap_below_budget, "other")
        .expect("only the named profile is judged");
}

/// A blank string setting on an add writes no key, as one on an edit removes it, so it is not
/// refused either as a key the backend never sends.
#[test]
fn an_add_reads_a_blank_string_setting_as_unstated() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.oai]\nbackend = \"openai-responses\"\n",
    )
    .expect("write config");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let written = write_profile(
        "p",
        "oai",
        "m",
        &ProfileTuning {
            effort: Some("  ".to_string()),
            cyber_access_program: Some(String::new()),
            ..Default::default()
        },
        false,
        &directories,
    );

    written.expect("a blank states nothing to refuse");
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(
        !contents.contains("effort") && !contents.contains("cyber_access_program"),
        "{contents}"
    );
}

/// The account is checked under the lock the write takes, not only before the prompts.
///
/// `run_add` asks of the config it parsed before prompting, and `account remove` re-asks its
/// own side under this same lock; the pair holds only if the write asks too, or a removal that
/// landed during the prompts leaves a profile naming an account that is gone.
#[test]
fn write_profile_refuses_an_account_the_locked_file_does_not_have() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n",
    )
    .expect("write config");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let refused = write_profile(
        "daily",
        "gone",
        "m",
        &ProfileTuning::default(),
        false,
        &directories,
    );
    let written = write_profile(
        "daily",
        "work",
        "m",
        &ProfileTuning::default(),
        false,
        &directories,
    );

    let error = refused
        .expect_err("an account that is not configured")
        .to_string();
    assert!(error.contains("no account named 'gone'"), "{error}");
    written.expect("a configured account");
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("account = \"work\""), "{contents}");
    assert!(
        !contents.contains("gone"),
        "a refused write leaves nothing: {contents}"
    );
}

/// A sole profile is the default by the selection rule, so the second profile added names the
/// first as `default_profile`, and new sessions stay where they were; a third changes nothing,
/// and `--default` on the second wins.
#[test]
fn a_second_profile_keeps_the_first_as_the_default() {
    let add = |dir: &std::path::Path, name: &str, make_default: bool| {
        let directories = meka_base::paths::Directories::new(Some(dir.to_path_buf()), None);
        let written = write_profile(
            name,
            "work",
            "m",
            &ProfileTuning::default(),
            make_default,
            &directories,
        );
        written.expect("a configured account");
        std::fs::read_to_string(dir.join("config.toml")).expect("read back")
    };
    let account = "[accounts.work]\nbackend = \"anthropic-messages\"\n";

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), account).expect("write config");
    let first = add(dir.path(), "work", false);
    assert!(!first.contains("default_profile"), "{first}");
    let second = add(dir.path(), "cheap", false);
    assert!(second.contains("default_profile = \"work\""), "{second}");
    assert!(
        second.find("default_profile") < second.find("[accounts"),
        "the key precedes every table: {second}"
    );
    let third = add(dir.path(), "third", false);
    assert_eq!(third.matches("default_profile").count(), 1, "{third}");
    assert!(third.contains("default_profile = \"work\""), "{third}");

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), account).expect("write config");
    add(dir.path(), "work", false);
    let chosen = add(dir.path(), "cheap", true);
    assert!(chosen.contains("default_profile = \"cheap\""), "{chosen}");
    assert_eq!(chosen.matches("default_profile").count(), 1, "{chosen}");
}

/// `default_profile` is written only for a profile the locked file has.
///
/// Asked under the lock rather than of a parse taken before it, so a `profile remove` landing
/// between the two cannot leave the key naming a profile that is gone.
#[test]
fn set_default_profile_refuses_a_name_the_locked_file_does_not_have() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!("{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n"),
    )
    .expect("write config");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let refused = edit_profile("ghost", &ProfileChanges::default(), true, &directories);

    let error = refused
        .expect_err("a name that is not a profile")
        .to_string();
    assert!(error.contains("no profile named 'ghost'"), "{error}");
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(!contents.contains("default_profile"), "{contents}");
}

/// A file that was already unreadable is not blamed on the edit that found it.
///
/// The reparse covers the whole document, so any unrelated defect anywhere in it blocks the
/// write. Reporting that as "that change makes config.toml unreadable" would send the user
/// looking at the key they had just set, which is not the problem. Still a refusal either way;
/// only the sentence changes, and the sentence is the whole value.
#[test]
fn a_pre_existing_config_error_is_not_blamed_on_this_edit() {
    let already_broken = "[typo_section]\nfoo = 1\n";
    let error = refuse_a_profile_that_cannot_run(already_broken, already_broken, "work")
        .expect_err("an unreadable file is refused");
    assert!(
        error.to_string().contains("not what broke it"),
        "the message must say the edit is not what broke it: {error}"
    );

    let fine = "[profiles.work]\naccount = \"work\"\n";
    let error = refuse_a_profile_that_cannot_run(fine, already_broken, "work")
        .expect_err("an edit that breaks parsing is refused");
    assert!(
        error.to_string().contains("makes config.toml unreadable"),
        "and when the edit *is* what broke it, it says so: {error}"
    );
}

/// A thinking key is refused on a profile whose account's backend never sends one.
///
/// Every door refuses such a key, so it does not end up in a profile that ignores it.
#[test]
fn setting_a_thinking_key_on_a_backend_without_thinking_is_refused() {
    let document = r#"[accounts.oai]
backend = "openai-responses"

[accounts.work]
backend = "anthropic-messages"

[accounts.gpt]
backend = "chatgpt-subscription"

[accounts.typo]
backend = "not-a-backend"

[profiles.oai]
account = "oai"
model = "gpt-5.6"

[profiles.work]
account = "work"
model = "claude-opus-5-5"

[profiles.gpt]
account = "gpt"
model = "gpt-6-sol"

[profiles.typo]
account = "typo"
model = "m"

[profiles.orphan]
account = "gone"
model = "m"
"#
    .parse::<toml_edit::DocumentMut>()
    .expect("parse");

    for key in ["thinking", "thinking_budget", "thinking_display"] {
        let error =
            refuse_an_inert_key(&document, "oai", key).expect_err("inert on a Responses profile");
        let message = error.to_string();
        assert!(
            message.contains(key) && message.contains("openai-responses"),
            "the refusal names the key and the backend: {message}"
        );
        // `anthropic-messages` sends a thinking field but not the redaction beta, so the two
        // groups part company here rather than moving together.
        let on_messages = refuse_an_inert_key(&document, "work", key);
        if key == "thinking_display" {
            let message = on_messages
                .expect_err("the redaction beta is claude-subscription's alone")
                .to_string();
            assert!(
                message.contains(key) && message.contains("anthropic-messages"),
                "the refusal names the key and the backend: {message}"
            );
        } else {
            on_messages.expect("the thinking field itself is live on a Messages profile");
        }
        // An unrecognized backend is `validate_backend`'s to report, and a missing account is
        // `account_for`'s. Refusing here would answer a typo in one key with a complaint about
        // a different one.
        refuse_an_inert_key(&document, "typo", key)
            .expect("an unknown backend is not this function's to judge");
        refuse_an_inert_key(&document, "orphan", key)
            .expect("a missing account is not this function's to judge");
    }
    refuse_an_inert_key(&document, "oai", "model")
        .expect("a key every backend reads passes on any backend");
    // The request ceiling is every backend's: a default on the Anthropic ones, applied only
    // when stated on the others.
    refuse_an_inert_key(&document, "oai", "max_request_bytes")
        .expect("a Responses profile may state its endpoint's ceiling");
    // The breakpoint is `anthropic-messages`'s alone: the OpenAI wires have no such field.
    refuse_an_inert_key(&document, "work", "cache_control")
        .expect("a Messages profile may withhold the breakpoint");
    let message = refuse_an_inert_key(&document, "oai", "cache_control")
        .expect_err("a Responses profile has no breakpoint to withhold")
        .to_string();
    assert!(
        message.contains("cache_control") && message.contains("openai-responses"),
        "the refusal names the key and the backend: {message}"
    );
    // Codex's setting is `chatgpt-subscription`'s alone: an API-key Responses profile sends
    // the field among its `parameters`.
    refuse_an_inert_key(&document, "gpt", "cyber_access_program")
        .expect("a ChatGPT profile may ask for a program");
    for profile in ["oai", "work"] {
        refuse_an_inert_key(&document, profile, "cyber_access_program")
            .expect_err("no other backend sends it");
    }
}

/// `--unset` removes the key rather than writing an empty value.
///
/// The two are not the same: an absent key follows whatever Meka's default becomes, which is
/// the documented meaning of an unstated setting, while `model = ""` is a model named the empty
/// string and would be sent as one.
#[test]
fn unsetting_removes_the_key_rather_than_emptying_it() {
    let mut document = r#"[profiles.work]
account = "work"
effort = "high"
"#
    .parse::<toml_edit::DocumentMut>()
    .expect("parse");

    assert!(set_profile_field(&mut document, "work", "effort", None));
    let rendered = document.to_string();
    assert!(!rendered.contains("effort"), "the key is gone: {rendered}");
    assert!(rendered.contains("account ="), "the rest stays: {rendered}");
}

/// A profile that is not there is reported, never silently created.
///
/// Answering `true` here would have `set` write a `[profiles.<typo>]` table with one key in
/// it, report success, and leave the user's real profile unchanged with no indication why.
#[test]
fn setting_a_key_on_an_absent_profile_says_so() {
    let mut document = r#"[profiles.work]
account = "work"
"#
    .parse::<toml_edit::DocumentMut>()
    .expect("parse");

    assert!(!set_profile_field(
        &mut document,
        "ghost",
        "model",
        Some(toml_edit::Value::from("x"))
    ));
    assert!(
        !document.to_string().contains("ghost"),
        "a refused set writes nothing at all"
    );
}

/// Every flag-only setting reaches the profile, and none is written when its flag was absent.
///
/// These never pass through a prompt, so the writer is the only thing standing between the
/// flag and the file: a missing `insert` would make `--vision false` exit 0 and change nothing,
/// and the profile would keep advertising images the model cannot take. The absent half matters
/// for the reason the sibling test gives: an unstated key follows the documented default, and
/// writing it eagerly would freeze today's default into every profile.
#[test]
fn the_flag_only_settings_reach_the_profile_and_only_when_given() {
    let mut bare = toml_edit::DocumentMut::new();
    upsert_profile_document(
        &mut bare,
        "local",
        "work",
        "some-local-model",
        &ProfileTuning::default(),
    )
    .expect("upsert");
    let rendered = bare.to_string();
    for key in [
        "thinking_budget",
        "vision",
        "max_output_tokens",
        "thinking_display",
        "max_request_bytes",
        "cache_control",
        "parameters",
    ] {
        assert!(!rendered.contains(key), "{key} written unasked: {rendered}");
    }
    // `use` sets the default; a sole profile is the default by the selection rule, and writing
    // the key here would rebind every new session on a config whose key was deleted by hand.
    assert!(
        !rendered.contains("default_profile"),
        "add must not set the default: {rendered}"
    );

    let mut tuned = toml_edit::DocumentMut::new();
    upsert_profile_document(
        &mut tuned,
        "local",
        "work",
        "some-local-model",
        &ProfileTuning {
            thinking_budget: Some(4_096),
            vision: Some(false),
            max_output_tokens: Some(32_000),
            thinking_display: Some(meka_base::config::ThinkingDisplay::Summarized),
            max_request_bytes: Some(8_388_608),
            cache_control: Some(false),
            parameters: vec![
                ("temperature".to_string(), toml_edit::Value::from(0.6)),
                (
                    "stop".to_string(),
                    toml_edit::Value::Array(["a"].into_iter().collect()),
                ),
            ],
            ..Default::default()
        },
    )
    .expect("upsert");

    // Read back through the real parser, so a key written under the wrong name or type is
    // caught here rather than by `deny_unknown_fields` on the user's next run.
    let parsed: config::ConfigFile = toml::from_str(&tuned.to_string()).expect("parses");
    let profile = parsed.profiles.get("local").expect("the profile");
    assert_eq!(profile.account, "work");
    assert_eq!(profile.thinking_budget, Some(4_096));
    assert_eq!(profile.vision, Some(false));
    assert_eq!(profile.max_output_tokens, Some(32_000));
    assert_eq!(
        profile.thinking_display,
        Some(meka_base::config::ThinkingDisplay::Summarized)
    );
    assert_eq!(profile.max_request_bytes, Some(8_388_608));
    assert_eq!(profile.cache_control, Some(false));
    assert_eq!(
        profile.parameters,
        Some(toml::from_str("temperature = 0.6\nstop = [\"a\"]").expect("a table"))
    );
}

/// `parameters` is edited a field at a time in a table of its own, placed after its profile's
/// keys and before the next profile, and a field's comments survive an edit as a key's do. The
/// table goes with its last field, a request's object replaces it whole, and an inline profile
/// gets an inline table.
#[test]
fn parameters_are_edited_field_by_field_in_their_own_table() {
    let mut document = r#"[profiles.work]
account = "work"
model = "m"

[profiles.other]
account = "work"
model = "o"
"#
    .parse::<toml_edit::DocumentMut>()
    .expect("parse");
    let field = |name: &str, value: Option<toml_edit::Value>| {
        ParametersChange::Field(name.to_string(), value)
    };
    set_profile_parameters(
        &mut document,
        "work",
        &field("temperature", Some(toml_edit::Value::from(0.6))),
    );
    set_profile_parameters(
        &mut document,
        "work",
        &field("top_p", Some(toml_edit::Value::from(0.9))),
    );
    assert_eq!(
        document.to_string(),
        "[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n\n[profiles.work.parameters]\n\
             temperature = 0.6\ntop_p = 0.9\n\n[profiles.other]\naccount = \"work\"\nmodel = \"o\"\n"
    );

    let mut annotated = document
        .to_string()
        .replace("temperature = 0.6", "# warm\ntemperature = 0.6 # for now")
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    set_profile_parameters(
        &mut annotated,
        "work",
        &field("temperature", Some(toml_edit::Value::from(0.2))),
    );
    let rendered = annotated.to_string();
    assert!(
        rendered.contains("# warm\ntemperature = 0.2 # for now"),
        "{rendered}"
    );

    set_profile_parameters(&mut document, "work", &field("temperature", None));
    set_profile_parameters(&mut document, "work", &field("top_p", None));
    assert!(
        !document.to_string().contains("parameters"),
        "the table goes with its last field: {document}"
    );

    set_profile_parameters(
        &mut document,
        "work",
        &ParametersChange::Replace(vec![("seed".to_string(), toml_edit::Value::from(7))]),
    );
    set_profile_parameters(
        &mut document,
        "work",
        &ParametersChange::Replace(vec![("top_k".to_string(), toml_edit::Value::from(20))]),
    );
    let rendered = document.to_string();
    assert!(
        rendered.contains("[profiles.work.parameters]\ntop_k = 20\n") && !rendered.contains("seed"),
        "a replacement leaves only what it names: {rendered}"
    );
    set_profile_parameters(&mut document, "work", &ParametersChange::Remove);
    assert!(!document.to_string().contains("parameters"), "{document}");

    let mut inline = "profiles.work = { account = \"work\", model = \"m\" }\n"
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    set_profile_parameters(
        &mut inline,
        "work",
        &field("temperature", Some(toml_edit::Value::from(0.6))),
    );
    let parsed: config::ConfigFile = toml::from_str(&inline.to_string()).expect("parses");
    assert_eq!(
        parsed.profiles["work"].parameters,
        Some(toml::from_str("temperature = 0.6").expect("a table")),
        "{inline}"
    );
}

/// An edit of another key sorts the profile's own keys and leaves `parameters` last, its fields
/// in the order they were written, a field named like a profile key included.
#[test]
fn an_edit_leaves_the_parameters_in_their_order() {
    let mut document = "[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n\
                            parameters.top_p = 0.9\nparameters.temperature = 0.6\n\
                            parameters.thinking = { type = \"disabled\" }\n"
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    assert!(set_profile_field(
        &mut document,
        "work",
        "effort",
        Some(toml_edit::Value::from("high"))
    ));
    assert_eq!(
        document.to_string(),
        "[profiles.work]\naccount = \"work\"\nmodel = \"m\"\neffort = \"high\"\n\
             parameters.top_p = 0.9\nparameters.temperature = 0.6\n\
             parameters.thinking = { type = \"disabled\" }\n"
    );
    let mut inline =
        "profiles.work = { account = \"work\", parameters = { b = 1, a = 2 }, model = \
                          \"m\" }\n"
            .parse::<toml_edit::DocumentMut>()
            .expect("parse");
    assert!(set_profile_field(
        &mut inline,
        "work",
        "effort",
        Some(toml_edit::Value::from("high"))
    ));
    let profile = inline["profiles"]["work"]
        .as_inline_table()
        .expect("an inline profile");
    assert_eq!(
        profile.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        ["account", "model", "effort", "parameters"],
        "{inline}"
    );
    let parameters = profile
        .get("parameters")
        .and_then(|value| value.as_inline_table())
        .expect("the parameters");
    assert_eq!(
        parameters.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        ["b", "a"],
        "{inline}"
    );
}

/// The check a door asks before it prompts refuses what load would, in load's words, and an
/// empty replacement is a removal, which a backend that never sends the table takes.
#[test]
fn a_door_asks_the_load_check_before_it_prompts() {
    let fields = |field: &str, value: toml_edit::Value| vec![(field.to_string(), value)];
    refuse_unsendable_parameters(
        config::Backend::OpenAiChatCompletions,
        &fields("temperature", toml_edit::Value::from(0.6)),
    )
    .expect("a field Meka leaves alone");
    let message = refuse_unsendable_parameters(
        config::Backend::OpenAiChatCompletions,
        &fields("stream", toml_edit::Value::from(false)),
    )
    .expect_err("a field Meka writes")
    .to_string();
    assert!(
        message.contains("`parameters.stream` is written by Meka on 'openai-chat-completions'"),
        "{message}"
    );
    let date = "1979-05-27"
        .parse::<toml_edit::Value>()
        .expect("a date literal");
    assert!(
        refuse_unsendable_parameters(config::Backend::ClaudeSubscription, &fields("when", date))
            .is_err()
    );
    assert_eq!(
        ParametersChange::Replace(Vec::new()).state(),
        PatchState::Remove
    );
}

/// A rename takes the profile's `parameters` table with it, and a removal takes it away.
#[test]
fn a_profile_s_parameters_follow_a_rename_and_a_removal() {
    let mut document = "[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n\n\
                            [profiles.work.parameters]\ntemperature = 0.6\n\n\
                            [profiles.other]\naccount = \"work\"\nmodel = \"o\"\n"
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    rename_table_entry(&mut document, "profiles", "work", "main").expect("rename");
    let parsed: config::ConfigFile = toml::from_str(&document.to_string()).expect("parses");
    assert_eq!(
        parsed.profiles["main"].parameters,
        Some(toml::from_str("temperature = 0.6").expect("a table")),
        "{document}"
    );
    assert!(!parsed.profiles.contains_key("work"), "{document}");
    assert!(remove_profile_document(&mut document, "main"));
    assert!(!document.to_string().contains("temperature"), "{document}");
}

/// A field Meka writes is refused by the check both write doors ask, before anything is
/// written, and a subscription refuses the table as a key it never sends.
#[test]
fn a_parameter_meka_writes_is_refused_by_both_write_doors() {
    let good = "[accounts.work]\nbackend = \"openai-chat-completions\"\n\n[profiles.work]\n\
                    account = \"work\"\nmodel = \"m\"\n";
    let with = |parameters: &str| format!("{good}\n[profiles.work.parameters]\n{parameters}\n");
    refuse_a_profile_that_cannot_run(good, &with("temperature = 0.6"), "work")
        .expect("a parameter Meka leaves alone");
    let message = refuse_a_profile_that_cannot_run(good, &with("stream = false"), "work")
        .expect_err("a field Meka writes")
        .to_string();
    assert!(
        message.contains("`parameters.stream` is written by Meka"),
        "{message}"
    );

    let document = "[accounts.claude]\nbackend = \"claude-subscription\"\n\n\
                        [profiles.claude]\naccount = \"claude\"\nmodel = \"m\"\n"
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    let message = refuse_an_inert_key(&document, "claude", "parameters")
        .expect_err("a subscription sends no parameters")
        .to_string();
    assert!(message.contains("never sends `parameters`"), "{message}");
}

/// A field Meka writes keys inside is set whole, as the inline table a shell gives it, and reaches
/// the file with the provider's keys; a key Meka writes there is refused by the check both write
/// doors ask, naming the setting that decides it.
#[test]
fn a_nested_parameter_is_written_whole_and_a_key_meka_writes_inside_is_refused() {
    let good = "[accounts.work]\nbackend = \"gemini-interactions\"\n\n[profiles.work]\n\
                    account = \"work\"\nmodel = \"m\"\n";
    let set = |literal: &str| {
        let mut document = good.parse::<toml_edit::DocumentMut>().expect("parse");
        set_profile_parameters(
            &mut document,
            "work",
            &ParametersChange::Field(
                "generation_config".to_string(),
                Some(parameter_from_literal("generation_config", literal).expect("a literal")),
            ),
        );
        document.to_string()
    };

    let written = set("{ temperature = 0.3 }");
    refuse_a_profile_that_cannot_run(good, &written, "work").expect("the provider's key");
    let parsed: config::ConfigFile = toml::from_str(&written).expect("parses");
    assert_eq!(
        parsed.profiles["work"].parameters,
        Some(toml::from_str("generation_config = { temperature = 0.3 }").expect("a table")),
        "{written}"
    );

    let refused = "`parameters.generation_config.thinking_level` is written by Meka on \
                   'gemini-interactions'; set the profile's `effort` instead";
    let written = set("{ temperature = 0.3, thinking_level = \"high\" }");
    let message = refuse_a_profile_that_cannot_run(good, &written, "work")
        .expect_err("a key Meka writes")
        .to_string();
    assert!(message.contains(refused), "{message}");
    let message = refuse_unsendable_parameters(config::Backend::GeminiInteractions, &[(
        "generation_config".to_string(),
        parameter_from_literal("generation_config", "{ thinking_level = \"high\" }")
            .expect("a literal"),
    )])
    .expect_err("a key Meka writes")
    .to_string();
    assert!(message.contains(refused), "{message}");
}

/// A shell's literal and a request's JSON reach the file as the TOML they mean, and a value
/// TOML has no form for is refused naming where it sits.
#[test]
fn a_shell_s_and_a_request_s_parameters_reach_the_file_as_toml() {
    for (literal, expected) in [
        ("0.6", "0.6"),
        ("20", "20"),
        ("true", "true"),
        ("\"text\"", "\"text\""),
        ("[\"a\", 1]", "[\"a\", 1]"),
        ("{ order = [\"x\"] }", "{ order = [\"x\"] }"),
    ] {
        assert_eq!(
            parameter_from_literal("field", literal)
                .expect("a literal")
                .to_string(),
            expected
        );
    }
    let message = parameter_from_literal("provider", "deepinfra")
        .expect_err("a bare word")
        .to_string();
    assert!(
        message.contains("a string takes quotes: '\"deepinfra\"'"),
        "{message}"
    );
    for broken in ["[\"a\",", "{ order = ", "a\\b"] {
        let message = parameter_from_literal("stop", broken)
            .expect_err("not a value")
            .to_string();
        assert!(
            message.contains("is not a TOML value") && !message.contains("takes quotes"),
            "quoting would not make '{broken}' one: {message}"
        );
    }

    let from_json = |json: serde_json::Value| {
        parameters_from_json(json.as_object().expect("an object")).map(|fields| {
            fields
                .into_iter()
                .map(|(field, value)| format!("{field} = {value}"))
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(
        from_json(serde_json::json!({
            "temperature": 0.6,
            "seed": 7,
            "stream_extra": true,
            "provider": {"order": ["x"], "weights": [1, 2.5]},
        }))
        .expect("fields"),
        [
            "temperature = 0.6",
            "seed = 7",
            "stream_extra = true",
            "provider = { order = [\"x\"], weights = [1, 2.5] }",
        ]
    );
    for (json, refusal) in [
        (
            serde_json::json!({"provider": {"order": [null]}}),
            "`parameters.provider.order[0]` is null",
        ),
        (
            serde_json::json!({"seed": u64::MAX}),
            "`parameters.seed` must be at most 9223372036854775807",
        ),
    ] {
        let message = from_json(json).expect_err("no TOML form").to_string();
        assert!(message.contains(refusal), "{message}");
    }
}

#[test]
fn the_advanced_settings_are_written_only_when_chosen() {
    // Unset knobs stay out of the profile rather than being written at their defaults, so a
    // profile records the user's choices and a later change to a default still reaches it.
    let mut bare = toml_edit::DocumentMut::new();
    upsert_profile_document(
        &mut bare,
        "local",
        "work",
        "some-local-model",
        &ProfileTuning::default(),
    )
    .expect("upsert");
    let rendered = bare.to_string();
    for key in ["thinking", "context_window", "effort"] {
        assert!(!rendered.contains(key), "{key} in: {rendered}");
    }

    // Chosen ones round-trip through the runtime config, which is what actually reads them.
    let mut tuned = toml_edit::DocumentMut::new();
    upsert_profile_document(
        &mut tuned,
        "local",
        "work",
        "some-local-model",
        &ProfileTuning {
            thinking: Some(config::ThinkingMode::Budgeted),
            context_window: Some(262_144),
            effort: Some("medium".to_string()),
            ..Default::default()
        },
    )
    .expect("upsert");
    let config: config::ConfigFile = toml::from_str(&tuned.to_string()).expect("re-parse config");
    let profile = config.profiles.get("local").expect("profile present");
    assert_eq!(profile.thinking, Some(config::ThinkingMode::Budgeted));
    assert_eq!(profile.context_window, Some(262_144));
    assert_eq!(profile.effort.as_deref(), Some("medium"));
}

/// `fallbacks` is written as an array in the canonical place, after `model`, and reads back
/// as the list it was given.
#[test]
fn upsert_profile_document_writes_fallbacks_after_model() {
    let mut document = toml_edit::DocumentMut::new();
    upsert_profile_document(&mut document, "main", "a", "m", &ProfileTuning {
        fallbacks: vec!["backup".to_string(), "last".to_string()],
        context_window: Some(1_024),
        ..Default::default()
    })
    .expect("upsert");
    let rendered = document.to_string();
    let model_at = rendered.find("model").expect("model");
    let fallbacks_at = rendered.find("fallbacks").expect("fallbacks");
    let window_at = rendered.find("context_window").expect("window");
    assert!(
        model_at < fallbacks_at && fallbacks_at < window_at,
        "{rendered}"
    );
    let config: config::ConfigFile = toml::from_str(&rendered).expect("re-parse config");
    assert_eq!(config.profiles["main"].fallbacks, vec!["backup", "last"]);
}

/// The write doors apply the startup rule to the file they are about to write: a list may not
/// name the profile itself, a profile the file does not have, or one name twice, and a
/// fallback must carry what its profile holds. A chain the file already broke is not blamed on
/// an edit that leaves it as it was.
#[test]
fn a_bad_chain_is_refused_at_the_write_door() {
    let file = |main_extra: &str, backup_extra: &str| {
        format!(
            "[accounts.a]\nbackend = \"anthropic-messages\"\n\n[profiles.main]\naccount = \
                 \"a\"\nmodel = \"m\"\n{main_extra}\n[profiles.backup]\naccount = \"a\"\nmodel = \
                 \"m\"\n{backup_extra}"
        )
    };
    let before = file("", "");
    refuse_a_profile_that_cannot_run(&before, &file("fallbacks = [\"backup\"]\n", ""), "main")
        .expect("a good chain");
    for (after, word) in [
        (file("fallbacks = [\"main\"]\n", ""), "itself"),
        (file("fallbacks = [\"nowhere\"]\n", ""), "nowhere"),
        (file("fallbacks = [\"backup\", \"backup\"]\n", ""), "twice"),
        (
            file("fallbacks = [\"backup\"]\n", "vision = false\n"),
            "vision",
        ),
        (
            file("fallbacks = [\"backup\"]\n", "context_window = 200000\n"),
            "200000",
        ),
        (
            file(
                "fallbacks = [\"backup\"]\n",
                "deferred_tools = \"indirect\"\n",
            ),
            "'backup' has `deferred_tools = \"indirect\"`",
        ),
        (
            file(
                "fallbacks = [\"backup\"]\ndeferred_tools = \"indirect\"\n",
                "",
            ),
            "'backup' does not have `deferred_tools = \"indirect\"`",
        ),
    ] {
        let error = refuse_a_profile_that_cannot_run(&before, &after, "main").expect_err(word);
        assert!(error.to_string().contains(word), "{error}");
    }
    refuse_a_profile_that_cannot_run(
        &before,
        &file(
            "fallbacks = [\"backup\"]\ndeferred_tools = \"indirect\"\n",
            "deferred_tools = \"indirect\"\n",
        ),
        "main",
    )
    .expect("indirect on both");

    let broken = file("fallbacks = [\"backup\"]\n", "vision = false\n");
    let unrelated = file(
        "fallbacks = [\"backup\"]\neffort = \"high\"\n",
        "vision = false\n",
    );
    refuse_a_profile_that_cannot_run(&broken, &unrelated, "main")
        .expect("a chain broken on disk is not this edit's to answer for");
}

/// A profile another's `fallbacks` names is found by the removal door, and a rename moves the
/// name inside every list, comment and all.
#[test]
fn fallback_lists_follow_a_remove_and_a_rename() {
    let mut document: toml_edit::DocumentMut = "[profiles.main]\naccount = \"a\"\n\
             fallbacks = [\"backup\", \"last\"] # in order\n\n[profiles.other]\naccount = \"a\"\n\
             fallbacks = [\"backup\"]\n\n[profiles.backup]\naccount = \"a\"\n"
        .parse()
        .expect("a document");
    assert_eq!(profiles_naming_as_fallback(&document, "backup"), vec![
        "main", "other"
    ]);
    assert!(profiles_naming_as_fallback(&document, "main").is_empty());

    repoint_fallbacks(&mut document, "backup", "reserve");
    let rendered = document.to_string();
    assert!(
        rendered.contains("fallbacks = [\"reserve\", \"last\"] # in order"),
        "{rendered}"
    );
    assert!(rendered.contains("fallbacks = [\"reserve\"]"), "{rendered}");
    assert!(profiles_naming_as_fallback(&document, "backup").is_empty());
}

#[test]
fn upsert_profile_document_sets_no_default() {
    let mut document = toml_edit::DocumentMut::new();
    upsert_profile_document(
        &mut document,
        "work",
        "oai",
        "gpt-4o",
        &ProfileTuning::default(),
    )
    .expect("upsert");
    // The rendered TOML must parse back into the runtime config with the profile. No default
    // is written: a sole profile is the default by the selection rule, and `use` is the one
    // command that sets the key.
    let config: config::ConfigFile =
        toml::from_str(&document.to_string()).expect("re-parse config");
    assert_eq!(config.default_profile, None);
    let profile = config.profiles.get("work").expect("profile present");
    assert_eq!(profile.account, "oai");
    assert_eq!(profile.model.as_deref(), Some("gpt-4o"));

    let mut with_default: toml_edit::DocumentMut = "default_profile = \"work\"\n"
        .parse()
        .expect("a document with a default");
    upsert_profile_document(
        &mut with_default,
        "personal",
        "oai",
        "gpt-4o",
        &ProfileTuning::default(),
    )
    .expect("upsert personal");
    let config: config::ConfigFile =
        toml::from_str(&with_default.to_string()).expect("re-parse config");
    // The default must remain the first profile, not silently flip to the newest one.
    assert_eq!(config.default_profile.as_deref(), Some("work"));
    assert!(config.profiles.contains_key("personal"));
}

/// `profiles = { work = { … } }` is valid TOML that serde reads, so `profile list` and the
/// duplicate guard both see `work`. Treating "not a header table" as "absent" and overwriting
/// would destroy it: one `profile add home` would leave a config naming only `home`, silently,
/// with exit 0.
#[test]
fn adding_a_profile_refuses_an_inline_profiles_table_rather_than_replacing_it() {
    let mut document = "default_profile = \"work\"\n\
             profiles = { work = { account = \"a\", model = \"m1\" } }\n"
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    let error =
        upsert_profile_document(&mut document, "home", "a", "m2", &ProfileTuning::default())
            .expect_err("an inline `profiles` must be refused, not overwritten");
    assert!(
        error.to_string().contains("is not a section"),
        "the refusal must say what to do about it: {error}"
    );
    let config: config::ConfigFile =
        toml::from_str(&document.to_string()).expect("re-parse config");
    assert!(
        config.profiles.contains_key("work"),
        "the existing profile must survive a refused add"
    );
    assert_eq!(config.default_profile.as_deref(), Some("work"));
}

/// The other half of the same rule. Removal *is* safe on either spelling, and the caller cannot
/// infer whether it happened from a separate `as_table` probe: such a probe says "absent" while
/// the profile is in the file, so `remove` would drop `default_profile`, leave
/// `[profiles.work]` in place, and report "no profile was configured" about one `meka profile
/// list` still shows.
#[test]
fn removing_a_profile_reaches_an_inline_profiles_table_and_says_it_did() {
    let mut document = "default_profile = \"work\"\n\
             profiles = { work = { account = \"a\", model = \"m1\" }, \
             side = { account = \"a\", model = \"m2\" } }\n"
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    assert!(
        remove_profile_document(&mut document, "work"),
        "a profile that was there must be reported as removed"
    );
    let config: config::ConfigFile =
        toml::from_str(&document.to_string()).expect("re-parse config");
    assert!(!config.profiles.contains_key("work"));
    assert!(config.profiles.contains_key("side"));
    assert_eq!(config.default_profile, None);

    assert!(
        !remove_profile_document(&mut document, "work"),
        "a second removal has nothing to remove and must say so"
    );
}

#[test]
fn remove_profile_document_clears_dangling_default() {
    let mut document: toml_edit::DocumentMut = "default_profile = \"work\"\n"
        .parse()
        .expect("a document with a default");
    upsert_profile_document(
        &mut document,
        "work",
        "a",
        "claude-x",
        &ProfileTuning::default(),
    )
    .expect("upsert work");
    upsert_profile_document(
        &mut document,
        "personal",
        "a",
        "gpt-4o",
        &ProfileTuning::default(),
    )
    .expect("upsert personal");
    remove_profile_document(&mut document, "work");
    let config: config::ConfigFile =
        toml::from_str(&document.to_string()).expect("re-parse config");
    assert!(!config.profiles.contains_key("work"));
    assert!(config.profiles.contains_key("personal"));
    // `work` was the default; removing it must drop the dangling pointer rather than leave it.
    assert!(config.default_profile.is_none());
}

/// `native` on a backend whose protocol has no mechanism of its own is refused by both write
/// doors, the add and the edit, naming the key and the backend, with nothing written; `indirect`
/// is written by both on that backend, as on every other, and `native` where there is a
/// mechanism.
#[test]
fn both_write_doors_refuse_native_deferred_tools_where_there_is_no_mechanism() {
    use meka_base::config::{Backend, DeferredTools};
    for backend in Backend::ALL {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "[accounts.work]\nbackend = \"{backend}\"\n\n[profiles.kept]\naccount = \
                 \"work\"\nmodel = \"m\"\n"
            ),
        )
        .expect("write config");
        let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
        let add = |name: &str, setting: DeferredTools| {
            write_profile(
                name,
                "work",
                "m",
                &ProfileTuning {
                    deferred_tools: Some(setting),
                    ..ProfileTuning::default()
                },
                false,
                &directories,
            )
        };
        let set = |setting: DeferredTools| {
            edit_profile(
                "kept",
                &ProfileChanges {
                    deferred_tools: Patch::Set(setting),
                    ..ProfileChanges::default()
                },
                false,
                &directories,
            )
        };

        add("indirect", DeferredTools::Indirect).expect("taken on every backend");
        set(DeferredTools::Indirect).expect("taken on every backend");
        let before = std::fs::read_to_string(&config).expect("read back");
        assert_eq!(before.matches("deferred_tools = \"indirect\"").count(), 2);

        let (added, edited) = (
            add("native", DeferredTools::Native),
            set(DeferredTools::Native),
        );
        let after = std::fs::read_to_string(&config).expect("read back");
        if backend.loads_deferred_tools_natively() {
            added.expect("the backend has a mechanism");
            edited.expect("the backend has a mechanism");
            assert_eq!(after.matches("deferred_tools = \"native\"").count(), 2);
        } else {
            for refused in [added, edited] {
                let message = refused.expect_err("no mechanism to ask for").to_string();
                assert!(
                    ["`deferred_tools`", "'native'", backend.name()]
                        .iter()
                        .all(|said| message.contains(said)),
                    "{backend}: {message}"
                );
            }
            assert_eq!(
                after, before,
                "{backend}: a refused write leaves the file as it was"
            );
        }
    }
}
