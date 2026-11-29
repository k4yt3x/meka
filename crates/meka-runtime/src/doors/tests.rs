use std::{path::PathBuf, sync::Arc};

use meka_base::{
    clock::Clock,
    config::{CliOverrides, Environment, ResolvedConfig},
    error::MekaError,
    paths::Directories,
    skills::SkillWrite,
};
use meka_store::memory::{IfExists, MemoryFilter, MemoryView, MemoryWrite};

use super::{Doors, ExportedMemoryFile, Memories, Skills};
use crate::{
    assembly::{Assembly, SharedDeps},
    process::tests::{logged, text, within},
};

/// An installation in a temporary directory: `config.toml` with one profile and a read-only skills
/// root named by `[skills].additional_directories`, and a store file in the data directory.
struct Installation {
    directory: tempfile::TempDir,
    assembly: Assembly,
}

impl Installation {
    async fn new() -> Self {
        Self::with_skills(true).await
    }

    /// With `[skills].enabled` as `enabled` says.
    async fn with_skills(enabled: bool) -> Self {
        Self::with(enabled, "").await
    }

    /// With `[skills].enabled` as `enabled` says and `extra` at the end of `config.toml`.
    async fn with(enabled: bool, extra: &str) -> Self {
        Self::at(enabled, extra, "2030-01-01T00:00:00Z").await
    }

    /// As [`Self::with`], over a store whose clock starts at `now`.
    async fn at(enabled: bool, extra: &str, now: &str) -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let config = directory.path().join("config");
        let data = directory.path().join("data");
        let read_only = directory.path().join("read-only");
        for created in [&config, &data, &read_only] {
            std::fs::create_dir_all(created).expect("a directory");
        }
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[accounts.a]\nbackend = \"openai-chat-completions\"\nbase_url = \
                 \"http://127.0.0.1:9/\"\n[profiles.p]\naccount = \"a\"\nmodel = \"m\"\n\
                 [skills]\nenabled = {enabled}\nadditional_directories = ['{}']\n{extra}",
                read_only.display()
            ),
        )
        .expect("the config");
        let directories = Directories::new(Some(config), Some(data.clone()));
        let config = ResolvedConfig::resolve(
            CliOverrides::default(),
            &Environment::default(),
            &directories,
        );
        let store = meka_store::Store::open(
            &data.join("meka.db"),
            &meka_store::migrations::Context::adopting(None),
            Clock::following_tokio_for_test(now.parse().expect("a time")),
        )
        .await
        .expect("the store");
        let (assembly, _) = Assembly::build(Arc::new(config), store, None, None)
            .await
            .expect("an assembly");
        Self {
            directory,
            assembly,
        }
    }

    /// The installation served over this assembly, as a process opened on it serves it.
    fn served(&self) -> SharedDeps {
        SharedDeps::over(self.assembly.clone(), false, None)
    }

    fn memories(&self) -> Memories {
        Memories::new(&self.assembly)
    }

    fn directories(&self) -> Directories {
        self.assembly.config.directories.clone()
    }

    /// Append `toml` to `config.toml`, as an edit made in a shell would, served by nothing.
    fn edit_the_file(&self, toml: &str) {
        let path = self.directory.path().join("config").join("config.toml");
        let mut text = std::fs::read_to_string(&path).expect("the config");
        text.push_str(toml);
        std::fs::write(&path, text).expect("the config");
    }

    /// Make `config.toml` hold `text` alone, served by nothing.
    fn write_the_file(&self, text: &str) {
        let path = self.directory.path().join("config").join("config.toml");
        std::fs::write(&path, text).expect("the config");
    }

    /// Credentials stored for account `a` and an MCP server named `served`, and for a name of
    /// each that nothing claims, `stray`.
    async fn store_credentials(&self) {
        let token_store = self.assembly.store.token_store();
        for account in ["a", "stray"] {
            token_store
                .save_account_credential(account, &meka_store::AuthCredential::ApiKey("k".into()))
                .await
                .expect("a credential");
        }
        for server in ["served", "stray"] {
            token_store
                .save_mcp_credentials(
                    server,
                    meka_store::McpCredentialKind::Bearer,
                    "secret",
                    "https://example.invalid",
                )
                .await
                .expect("a credential");
        }
    }

    /// The doors over this installation's assembly with an MCP client over its `config.toml`'s
    /// servers whose connector never starts: an enabled server stays pending, a disabled one
    /// disabled.
    async fn doors_with_an_idle_client(&self) -> Doors {
        let manager = crate::assembly::prepare_mcp_client(
            &self.assembly.config,
            self.assembly.store.token_store(),
        )
        .await
        .expect("a client");
        Doors::new(&SharedDeps::over(
            Assembly {
                mcp_manager: Some(manager),
                ..self.assembly.clone()
            },
            false,
            None,
        ))
    }

    fn skills(&self) -> Skills {
        Skills::new(&self.assembly)
    }

    /// Meka's own skills root.
    fn skills_root(&self) -> PathBuf {
        self.directory.path().join("config").join("skills")
    }

    fn read_only_root(&self) -> PathBuf {
        self.directory.path().join("read-only")
    }

    /// A skill directory planted by hand, as someone editing a root would leave it.
    fn plant(&self, root: &std::path::Path, name: &str, skill_md: &str) -> PathBuf {
        let directory = root.join(name);
        std::fs::create_dir_all(&directory).expect("a skill directory");
        std::fs::write(directory.join("SKILL.md"), skill_md).expect("a SKILL.md");
        directory
    }
}

/// A memory write a door would send: a name and a description through the operator's view.
fn memory(name: &str, description: &str) -> MemoryWrite {
    MemoryWrite {
        name: name.to_string(),
        view: MemoryView::All,
        description: Some(description.to_string()),
        ..MemoryWrite::default()
    }
}

/// A skill write from fields, as `PUT /v1/skills/{name}` and `skill_write` send one.
fn fields(name: &str, description: Option<&str>) -> SkillWrite {
    SkillWrite::Fields {
        name: name.to_string(),
        description: description.map(str::to_string),
        priority: None,
        body: None,
        author: None,
    }
}

/// A whole `SKILL.md`, as `meka skill add` writes one.
fn whole(name: &str, text: &str, replace: bool) -> SkillWrite {
    SkillWrite::File {
        name: name.to_string(),
        text: text.to_string(),
        from: None,
        replace,
    }
}

/// Whether `directory`'s volume tells two names apart by case: Windows and a default macOS volume
/// fold them onto one directory, where a fixture planting both would reopen the first.
fn case_sensitive(directory: &std::path::Path) -> bool {
    std::fs::create_dir_all(directory.join("Case-Sensitivity-Probe")).expect("a probe");
    !directory.join("case-sensitivity-probe").exists()
}

fn skill_md(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nSteps.\n")
}

async fn stored(installation: &Installation, name: &str) -> Option<meka_base::memory::Memory> {
    installation
        .assembly
        .memories
        .get(name, &MemoryView::All)
        .await
        .expect("a read")
}

#[tokio::test(start_paused = true)]
async fn a_memory_name_the_write_rule_refuses_is_refused_and_nothing_lands() {
    let installation = Installation::new().await;
    let refused = installation
        .memories()
        .write(memory("not a name", "a note"))
        .await;
    assert!(matches!(refused, Err(MekaError::Usage(_))), "{refused:?}");
    assert!(
        installation
            .memories()
            .list(&MemoryFilter {
                view: MemoryView::All,
                ..MemoryFilter::default()
            })
            .await
            .expect("a listing")
            .is_empty()
    );
}

/// What the tool alone checked: a description that is given and renders as nothing.
#[tokio::test(start_paused = true)]
async fn a_given_memory_description_that_renders_as_nothing_is_refused() {
    let installation = Installation::new().await;
    let refused = installation
        .memories()
        .write(memory("note", "\u{200b}\u{200b}"))
        .await;
    match refused {
        Err(MekaError::Usage(sentence)) => assert_eq!(sentence, "description cannot be empty"),
        other => panic!("refused as an empty description: {other:?}"),
    }
    assert!(stored(&installation, "note").await.is_none());
}

/// What the tool lacked: it clamps a priority, which is how it reads its argument, and the write
/// refuses one past nine for every door.
#[tokio::test(start_paused = true)]
async fn a_memory_priority_past_nine_is_refused() {
    let installation = Installation::new().await;
    let refused = installation
        .memories()
        .write(MemoryWrite {
            priority: Some(10),
            ..memory("note", "a note")
        })
        .await;
    match refused {
        Err(MekaError::Usage(sentence)) => {
            assert_eq!(sentence, "priority must be between 0 and 9")
        }
        other => panic!("refused as out of range: {other:?}"),
    }
    assert!(stored(&installation, "note").await.is_none());
}

/// What the tool lacked: a project the store does not have is refused, in the write's own
/// transaction.
#[tokio::test(start_paused = true)]
async fn a_memory_filed_under_a_project_the_store_lacks_is_refused() {
    let installation = Installation::new().await;
    installation
        .assembly
        .store
        .add_project("alpha")
        .await
        .expect("a project");
    let refused = installation
        .memories()
        .write(MemoryWrite {
            project: Some("nowhere".to_string()),
            ..memory("note", "a note")
        })
        .await;
    match refused {
        Err(MekaError::UnknownProject { name, known }) => {
            assert_eq!(
                (name.as_str(), known),
                ("nowhere", vec!["alpha".to_string()])
            )
        }
        other => panic!("refused as an unknown project: {other:?}"),
    }
    assert!(stored(&installation, "note").await.is_none());
    let filed = installation
        .memories()
        .write(MemoryWrite {
            project: Some("alpha".to_string()),
            ..memory("note", "a note")
        })
        .await
        .expect("a project the store has");
    assert_eq!(filed.project, "alpha");
}

/// What HTTP and the tool lacked: a write that will not overwrite refuses a name a memory holds,
/// in the shell's words; one that replaces updates it.
#[tokio::test(start_paused = true)]
async fn a_memory_name_already_held_is_refused_unless_the_write_replaces_it() {
    let installation = Installation::new().await;
    installation
        .memories()
        .write(memory("note", "the first"))
        .await
        .expect("the first write");
    let refused = installation
        .memories()
        .write(MemoryWrite {
            if_exists: IfExists::Refuse,
            ..memory("note", "the second")
        })
        .await;
    match &refused {
        Err(error @ MekaError::MemoryExists { .. }) => assert_eq!(
            error.to_string(),
            "memory 'note' already exists; pass `--force` to overwrite"
        ),
        other => panic!("refused as taken: {other:?}"),
    }
    assert_eq!(
        stored(&installation, "note")
            .await
            .map(|note| note.description),
        Some("the first".to_string())
    );
    let replaced = installation
        .memories()
        .write(memory("note", "the second"))
        .await
        .expect("a write that replaces");
    assert_eq!(replaced.description, "the second");
}

/// The shell's other sentence: naming another tier for a taken name would move the memory.
#[tokio::test(start_paused = true)]
async fn refusing_a_taken_memory_name_says_the_write_would_move_it() {
    let installation = Installation::new().await;
    installation
        .assembly
        .store
        .add_project("alpha")
        .await
        .expect("a project");
    installation
        .memories()
        .write(memory("note", "a global note"))
        .await
        .expect("the global note");
    let refused = installation
        .memories()
        .write(MemoryWrite {
            project: Some("alpha".to_string()),
            if_exists: IfExists::Refuse,
            ..memory("note", "a project note")
        })
        .await;
    match &refused {
        Err(error @ MekaError::MemoryExists { .. }) => assert_eq!(
            error.to_string(),
            "memory 'note' exists in the global tier; pass `--force` to move it into project \
             'alpha'"
        ),
        other => panic!("refused as taken: {other:?}"),
    }
    assert_eq!(
        stored(&installation, "note").await.map(|note| note.project),
        Some(String::new())
    );
}

/// Every door normalizes the same way, so a round trip through an export is byte-exact.
#[tokio::test(start_paused = true)]
async fn a_memory_s_fields_are_normalized_as_an_export_writes_them() {
    let installation = Installation::new().await;
    let written = installation
        .memories()
        .write(MemoryWrite {
            tags: Some(vec!["Infra".to_string(), " infra ".to_string()]),
            expires: Some("2031-01-01".to_string()),
            ..memory("note", "two\n   lines")
        })
        .await
        .expect("a write");
    assert_eq!(written.description, "two lines");
    assert_eq!(written.tags, vec!["infra".to_string()]);
    assert!(written.expires_at.is_some());
    let cleared = installation
        .memories()
        .write(MemoryWrite {
            name: "note".to_string(),
            view: MemoryView::All,
            expires: Some("  ".to_string()),
            ..MemoryWrite::default()
        })
        .await
        .expect("an update");
    assert_eq!(cleared.expires_at, None, "a blank expiry clears it");
    assert_eq!(cleared.description, "two lines", "an omitted one is kept");
}

/// Tags, references and a source are written as the write's own normalization makes them, and a
/// value the rule refuses is refused with nothing written.
#[tokio::test(start_paused = true)]
async fn a_memory_s_tags_references_and_source_are_normalized_and_a_bad_one_refused() {
    let installation = Installation::new().await;
    let written = installation
        .memories()
        .write(MemoryWrite {
            tags: Some(vec!["b".to_string(), "a".to_string(), "a".to_string()]),
            references: Some(vec!["Policy".to_string(), " policy ".to_string()]),
            source: Some("the runbook,\n  page two".to_string()),
            ..memory("note", "a note")
        })
        .await
        .expect("a write");
    assert_eq!(written.tags, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(written.references, vec!["Policy".to_string()]);
    assert_eq!(written.source, "the runbook, page two");
    for refused in [
        MemoryWrite {
            tags: Some(vec!["not a tag!".to_string()]),
            ..memory("bad-tag", "a note")
        },
        MemoryWrite {
            references: Some(vec!["two\u{7}bells".to_string()]),
            ..memory("bad-reference", "a note")
        },
        MemoryWrite {
            source: Some("s".repeat(501)),
            ..memory("bad-source", "a note")
        },
    ] {
        let name = refused.name.clone();
        let answer = installation.memories().write(refused).await;
        assert!(
            matches!(answer, Err(MekaError::Usage(_))),
            "{name}: {answer:?}"
        );
        assert!(stored(&installation, &name).await.is_none(), "{name}");
    }
}

/// "Already exists" is asked of the tier the write resolves to: a name only another project holds
/// is no memory a session's write would touch, and that project is named in no refusal.
#[tokio::test(start_paused = true)]
async fn whether_a_memory_name_is_taken_follows_the_writer_s_view() {
    let installation = Installation::new().await;
    for project in ["a", "b"] {
        installation
            .assembly
            .store
            .add_project(project)
            .await
            .expect("a project");
    }
    installation
        .memories()
        .write(MemoryWrite {
            project: Some("a".to_string()),
            ..memory("note", "project a's note")
        })
        .await
        .expect("project a's note");
    let through_b = || MemoryWrite {
        view: MemoryView::Session("b".to_string()),
        if_exists: IfExists::Refuse,
        ..memory("note", "project b's note")
    };
    let created = installation
        .memories()
        .write(through_b())
        .await
        .expect("a name only another project holds is free in this view");
    assert_eq!(created.project, "b");
    match installation.memories().write(through_b()).await {
        Err(error @ MekaError::MemoryExists { .. }) => {
            assert_eq!(
                error.to_string(),
                "memory 'note' already exists; pass `--force` to overwrite"
            );
            assert!(!format!("{error:?}").contains("\"a\""), "{error:?}");
        }
        other => panic!("refused as taken in b: {other:?}"),
    }
}

/// The store's own refusals are the caller's to act on at every door, said as such rather than
/// as a provider rejecting a body.
#[tokio::test(start_paused = true)]
async fn a_store_refusal_is_the_caller_s_through_every_memory_door() {
    let installation = Installation::new().await;
    for project in ["a", "b"] {
        installation
            .assembly
            .store
            .add_project(project)
            .await
            .expect("a project");
        installation
            .memories()
            .write(MemoryWrite {
                project: Some(project.to_string()),
                ..memory("note", "a note")
            })
            .await
            .expect("a note in each project");
    }
    let ambiguous = meka_base::text::ambiguous_project_name("memory", "note", &[
        "a".to_string(),
        "b".to_string(),
    ]);
    match installation.memories().show("note", &MemoryView::All).await {
        Err(MekaError::Usage(sentence)) => assert_eq!(sentence, ambiguous),
        other => panic!("refused as ambiguous: {other:?}"),
    }
    match installation
        .memories()
        .delete("note", &MemoryView::All)
        .await
    {
        Err(MekaError::Usage(sentence)) => assert_eq!(sentence, ambiguous),
        other => panic!("refused as ambiguous: {other:?}"),
    }
}

/// The store's own refusals are the caller's to act on, said as such rather than as a provider
/// rejecting a body.
#[tokio::test(start_paused = true)]
async fn a_memory_created_without_a_description_is_refused_as_the_caller_s_mistake() {
    let installation = Installation::new().await;
    let refused = installation
        .memories()
        .write(MemoryWrite {
            name: "note".to_string(),
            view: MemoryView::All,
            ..MemoryWrite::default()
        })
        .await;
    match refused {
        Err(MekaError::Usage(sentence)) => assert_eq!(
            sentence,
            "no memory named 'note' exists, so a description is required to create it"
        ),
        other => panic!("refused as a missing description: {other:?}"),
    }
}

/// An operator reading a memory is not the agent recalling it, and is told who cites it.
#[tokio::test(start_paused = true)]
async fn showing_a_memory_answers_its_body_and_backlinks_and_records_no_read() {
    let installation = Installation::new().await;
    let memories = installation.memories();
    memories
        .write(MemoryWrite {
            body: Some("the body".to_string()),
            ..memory("policy", "a policy")
        })
        .await
        .expect("a memory");
    memories
        .write(MemoryWrite {
            references: Some(vec!["policy".to_string()]),
            ..memory("citing", "it cites the policy")
        })
        .await
        .expect("a citing memory");
    let shown = memories
        .show("policy", &MemoryView::All)
        .await
        .expect("shown");
    assert_eq!(shown.memory.body.as_deref(), Some("the body"));
    assert_eq!(shown.referenced_by, vec!["citing".to_string()]);
    let again = memories
        .show("policy", &MemoryView::All)
        .await
        .expect("shown");
    assert_eq!(again.memory.read_count, 0);
    assert!(matches!(
        memories.show("absent", &MemoryView::All).await,
        Err(MekaError::MemoryNotFound { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn deleting_a_memory_answers_it_and_a_name_none_has_is_memory_not_found() {
    let installation = Installation::new().await;
    let memories = installation.memories();
    memories
        .write(memory("note", "a note"))
        .await
        .expect("a memory");
    let deleted = memories
        .delete("note", &MemoryView::All)
        .await
        .expect("deleted");
    assert_eq!(deleted.name, "note");
    match memories.delete("note", &MemoryView::All).await {
        Err(error @ MekaError::MemoryNotFound { .. }) => {
            assert_eq!(error.to_string(), "no memory named 'note'")
        }
        other => panic!("refused as not found: {other:?}"),
    }
    match memories.delete("", &MemoryView::All).await {
        Err(MekaError::Usage(sentence)) => assert_eq!(sentence, "memory name cannot be empty"),
        other => panic!("refused by the lookup rule: {other:?}"),
    }
}

/// The ladder the agent's search climbs, each hit read again as the index lists it.
#[tokio::test(start_paused = true)]
async fn a_memory_search_finds_what_the_agent_s_search_finds() {
    let installation = Installation::new().await;
    let memories = installation.memories();
    memories
        .write(MemoryWrite {
            body: Some("rotate the deploy keys every quarter".to_string()),
            ..memory("keys", "deploy key rotation")
        })
        .await
        .expect("a memory");
    memories
        .write(memory("lunch", "where the team eats"))
        .await
        .expect("another");
    let found = memories
        .search(
            "rotation",
            &MemoryFilter {
                view: MemoryView::All,
                ..MemoryFilter::default()
            },
            10,
        )
        .await
        .expect("a search");
    let names: Vec<&str> = found.iter().map(|hit| hit.memory.name.as_str()).collect();
    assert_eq!(names, vec!["keys"]);
}

/// The body is replaced only while it still reads what the editor was handed.
#[tokio::test(start_paused = true)]
async fn a_memory_body_is_saved_only_over_the_text_it_was_computed_against() {
    let installation = Installation::new().await;
    let memories = installation.memories();
    memories
        .write(MemoryWrite {
            body: Some("first".to_string()),
            ..memory("note", "a note")
        })
        .await
        .expect("a memory");
    let moved = memories
        .write_body(
            "note",
            &MemoryView::All,
            "stale",
            "edited".to_string(),
            false,
        )
        .await
        .expect("an answer");
    assert_eq!(moved, meka_store::memory::BodyWrite::ChangedUnderneath);
    let saved = memories
        .write_body(
            "note",
            &MemoryView::All,
            "first",
            "edited".to_string(),
            false,
        )
        .await
        .expect("an answer");
    assert_eq!(saved, meka_store::memory::BodyWrite::Saved);
}

/// An export is read file by file: a snapshot at a version this build does not read is refused,
/// a file that does not read is refused naming it, nothing of either lands, and a snapshot that
/// reads lands whole.
#[tokio::test(start_paused = true)]
async fn an_export_is_imported_file_by_file_and_one_that_does_not_read_moves_nothing() {
    let installation = Installation::new().await;
    let memories = installation.memories();
    memories
        .write(memory("tone", "Be brief"))
        .await
        .expect("a memory");
    let exported = memories.export(&MemoryView::All).await.expect("an export");
    let text = meka_base::memory::export_memory(&exported[0]);
    memories
        .delete("tone", &MemoryView::All)
        .await
        .expect("deleted");
    let file = |text: &str| ExportedMemoryFile {
        path: PathBuf::from("/snapshot/tone.md"),
        text: text.to_string(),
    };

    let refused = memories.import(2, vec![file(&text)], false).await;
    assert_eq!(
        refused
            .expect_err("a version this build does not read")
            .to_string(),
        "unsupported memory export format_version 2 (this build supports 1)"
    );
    let refused = memories
        .import(1, vec![file("no frontmatter")], false)
        .await;
    assert_eq!(
        refused.expect_err("a file that does not read").to_string(),
        "/snapshot/tone.md: missing YAML frontmatter"
    );
    assert!(
        stored(&installation, "tone").await.is_none(),
        "nothing moved"
    );

    assert_eq!(
        memories
            .import(1, vec![file(&text)], false)
            .await
            .expect("an import"),
        1
    );
    assert_eq!(
        stored(&installation, "tone")
            .await
            .map(|tone| tone.description),
        Some("Be brief".to_string())
    );
}

/// A process for a command over an installation in `directory` whose `config.toml` says `text`.
async fn commands_over(directory: &std::path::Path, text: &str) -> crate::process::Runtime {
    std::fs::write(directory.join("config.toml"), text).expect("the config");
    let directories = Directories::new(Some(directory.to_path_buf()), None);
    crate::process::Runtime::for_commands(
        ResolvedConfig::resolve(
            CliOverrides::default(),
            &Environment::default(),
            &directories,
        ),
        meka_store::Store::for_test().await,
    )
}

/// The settings a command's process resolved are refused as they refuse themselves when they did
/// not load, or name a start level they do not enable, and answered when they loaded.
#[tokio::test]
async fn a_command_s_process_refuses_settings_that_did_not_load_as_they_refuse_themselves() {
    for (text, refused) in [
        ("stray_unknown_key = 1\n", true),
        (
            "[permissions]\ndefault = \"unrestricted\"\nenabled = [\"read\"]\n",
            true,
        ),
        ("[permissions]\ndefault = \"read\"\n", false),
    ] {
        let directory = tempfile::tempdir().expect("a directory");
        let runtime = commands_over(directory.path(), text).await;
        let answered = runtime
            .installation()
            .require_readable_config()
            .map_err(|error| error.to_string());
        let directories = Directories::new(Some(directory.path().to_path_buf()), None);
        let own = ResolvedConfig::resolve(
            CliOverrides::default(),
            &Environment::default(),
            &directories,
        )
        .require_readable_config()
        .map_err(|error| error.to_string());
        assert_eq!(answered.is_err(), refused, "{text}: {answered:?}");
        assert_eq!(answered, own, "{text}");
    }
}

/// A command's process answers the retry ceiling a `meka serve` on its settings retries by: the
/// key as `[serve]` states it, the hour when it is unset.
#[tokio::test]
async fn the_inbox_retry_ceiling_is_the_serve_key_or_the_hour() {
    for (text, ceiling) in [
        (
            "[serve]\ninbox_retry_ceiling = \"10m\"\n",
            std::time::Duration::from_secs(600),
        ),
        ("[serve]\n", std::time::Duration::from_secs(3600)),
        ("", std::time::Duration::from_secs(3600)),
    ] {
        let directory = tempfile::tempdir().expect("a directory");
        let runtime = commands_over(directory.path(), text).await;
        assert_eq!(
            runtime.installation().inbox_retry_ceiling(),
            ceiling,
            "{text:?}"
        );
    }
}

/// What HTTP lacked: the door reads and writes skills whatever `[skills].enabled` says, which is
/// the agent's switch.
#[tokio::test(start_paused = true)]
async fn the_skills_door_writes_and_lists_with_skills_switched_off() {
    let installation = Installation::with_skills(false).await;
    let skills = installation.skills();
    skills
        .write(fields("deploy", Some("how to deploy")))
        .await
        .expect("a write");
    let listed = skills.list().await;
    assert!(listed.find("deploy").is_some(), "{listed:?}");
    assert!(installation.skills_root().join("deploy/SKILL.md").is_file());
}

/// With skills off the door holds a cache of its own, which walks the roots at the door's first
/// read and not as the door is made: a skill that does not load is warned of then, once, however
/// many clones of the door read.
#[tokio::test(start_paused = true)]
async fn with_skills_off_the_door_walks_the_roots_at_its_first_read_and_once() {
    let installation = Installation::with_skills(false).await;
    installation.plant(&installation.skills_root(), "broken", "not a skill at all");
    let (logs, _guard) = logged();
    let skills = installation.skills();
    assert!(
        !text(&logs).contains("skipping skill 'broken'"),
        "made, the door walked no root: {}",
        text(&logs)
    );
    let listed = skills.list().await;
    assert!(listed.skip_reason("broken").is_some(), "{listed:?}");
    assert_eq!(text(&logs).matches("skipping skill 'broken'").count(), 1);
    let again = skills.clone().list().await;
    assert!(again.skip_reason("broken").is_some(), "{again:?}");
    assert_eq!(
        text(&logs).matches("skipping skill 'broken'").count(),
        1,
        "{}",
        text(&logs)
    );
}

/// What the tool lacked: it clamps a priority, and the write refuses one past nine.
#[tokio::test(start_paused = true)]
async fn a_skill_priority_past_nine_is_refused() {
    let installation = Installation::new().await;
    let refused = installation
        .skills()
        .write(SkillWrite::Fields {
            name: "deploy".to_string(),
            description: Some("how to deploy".to_string()),
            priority: Some(10),
            body: None,
            author: None,
        })
        .await;
    match refused {
        Err(MekaError::Usage(sentence)) => {
            assert_eq!(sentence, "priority must be between 0 and 9")
        }
        other => panic!("refused as out of range: {other:?}"),
    }
    assert!(!installation.skills_root().join("deploy").exists());
}

/// Every door refused a name a read-only root holds; the shell's write now asks the same index,
/// and a delete is refused with its own remedy.
#[tokio::test(start_paused = true)]
async fn a_skill_in_a_read_only_root_is_neither_written_nor_deleted() {
    let installation = Installation::new().await;
    installation.plant(
        &installation.read_only_root(),
        "shared",
        &skill_md("shared", "theirs"),
    );
    installation.plant(
        &installation.read_only_root(),
        "broken-shared",
        "not a skill at all",
    );
    let skills = installation.skills();
    let refusal = "skill 'shared' is in a `[skills] additional_directories` root, which Meka does \
                   not write to; edit it where it lives";
    for write in [
        fields("shared", Some("mine")),
        whole("shared", &skill_md("shared", "mine"), true),
    ] {
        match skills.write(write).await {
            Err(error @ MekaError::SkillInReadOnlyRoot { .. }) => {
                assert_eq!(
                    error.to_string(),
                    format!(
                        "{refusal}: {}",
                        installation.read_only_root().join("shared").display()
                    ),
                    "the shell's sentence says where the skill lives"
                );
                assert_eq!(error.sentence(), refusal, "a caller's carries no path");
            }
            other => panic!("refused as read-only: {other:?}"),
        }
    }
    assert!(!installation.skills_root().join("shared").exists());
    // Asked before the file is parsed: a broken file there is told where it lives too.
    assert!(
        matches!(
            skills.write(fields("broken-shared", Some("mine"))).await,
            Err(MekaError::SkillInReadOnlyRoot { .. })
        ),
        "a file that does not parse in a read-only root is refused as read-only"
    );
    match skills.delete("shared").await {
        Err(MekaError::SkillInReadOnlyRoot { remedy, .. }) => {
            assert_eq!(remedy, "remove it where it lives")
        }
        other => panic!("refused as read-only: {other:?}"),
    }
    assert!(installation.read_only_root().join("shared").is_dir());
}

/// What HTTP lacked: a file of Meka's own that does not parse is refused ahead of the description,
/// which would otherwise say no such skill exists.
#[tokio::test(start_paused = true)]
async fn a_skill_that_does_not_parse_is_refused_ahead_of_its_description() {
    let installation = Installation::new().await;
    installation.plant(&installation.skills_root(), "broken", "not a skill at all");
    let refused = installation.skills().write(fields("broken", None)).await;
    match refused {
        Err(MekaError::Usage(sentence)) => assert!(
            sentence.starts_with("skill 'broken' exists but is not a valid skill ("),
            "{sentence}"
        ),
        other => panic!("refused as unparseable: {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(installation.skills_root().join("broken/SKILL.md"))
            .expect("the file"),
        "not a skill at all"
    );
}

/// What HTTP lacked: an omitted description is the stored one, cut to the spec's ceiling, and
/// what the shell lacked: an omitted priority is the stored one.
#[tokio::test(start_paused = true)]
async fn a_skill_update_keeps_what_it_omits() {
    let installation = Installation::new().await;
    let long = "d".repeat(1100);
    installation.plant(
        &installation.skills_root(),
        "deploy",
        &format!(
            "---\nname: deploy\ndescription: {long}\nmetadata:\n  meka-priority: \"2\"\n---\n\n\
             # deploy\n"
        ),
    );
    let saved = installation
        .skills()
        .write(SkillWrite::Fields {
            name: "deploy".to_string(),
            description: None,
            priority: None,
            body: Some("New steps.".to_string()),
            author: None,
        })
        .await
        .expect("a body-only update");
    let skill = saved.written.skill;
    assert_eq!(skill.description, "d".repeat(1024));
    assert_eq!(skill.priority, 2);
    let refused = installation.skills().write(fields("fresh", None)).await;
    match refused {
        Err(MekaError::Usage(sentence)) => assert_eq!(
            sentence,
            "no skill named 'fresh' exists, so a description is required to create it"
        ),
        other => panic!("refused as a missing description: {other:?}"),
    }
}

/// What the tool lacked: a given description is normalized before the ceiling judges it.
#[tokio::test(start_paused = true)]
async fn a_skill_description_is_normalized_before_its_length_is_judged() {
    let installation = Installation::new().await;
    let padded = format!("deploy{}carefully", " ".repeat(1100));
    let saved = installation
        .skills()
        .write(fields("deploy", Some(&padded)))
        .await
        .expect("a description that is short once normalized");
    assert_eq!(saved.written.skill.description, "deploy carefully");
}

/// What HTTP and the tool lacked: a whole file is refused on a taken name, in the shell's words,
/// unless it replaces the skill, bundled files and all.
#[tokio::test(start_paused = true)]
async fn a_whole_skill_file_is_refused_on_a_taken_name_unless_it_replaces_the_skill() {
    let installation = Installation::new().await;
    let skills = installation.skills();
    let directory = installation.plant(
        &installation.skills_root(),
        "deploy",
        &skill_md("deploy", "old"),
    );
    std::fs::write(directory.join("helper.sh"), "echo old").expect("a bundled file");
    match skills
        .write(whole("deploy", &skill_md("deploy", "new"), false))
        .await
    {
        Err(MekaError::SkillExists { name, at }) => {
            assert_eq!((name.as_str(), at), ("deploy", directory.clone()))
        }
        other => panic!("refused as taken: {other:?}"),
    }
    assert!(directory.join("helper.sh").is_file());
    let saved = skills
        .write(whole("deploy", &skill_md("deploy", "new"), true))
        .await
        .expect("a replacement");
    assert_eq!(saved.written.skill.description, "new");
    assert_eq!(saved.written.previous, Some(skill_md("deploy", "old")));
    assert!(saved.kept.is_empty());
    assert!(
        !directory.join("helper.sh").exists(),
        "the replacement takes the bundled files"
    );
}

/// The shell's repair: a replacement does not read the file it replaces.
#[tokio::test(start_paused = true)]
async fn a_replacement_repairs_a_skill_that_does_not_parse() {
    let installation = Installation::new().await;
    installation.plant(&installation.skills_root(), "broken", "not a skill at all");
    installation
        .skills()
        .write(whole("broken", &skill_md("broken", "repaired"), true))
        .await
        .expect("a replacement");
    assert!(installation.skills().list().await.find("broken").is_some());
}

/// The shell's checks of a whole file: it parses back, declares its name and keeps its
/// description within the spec's ceiling; a refusal names the file it came from.
#[tokio::test(start_paused = true)]
async fn a_whole_skill_file_is_refused_for_what_it_says() {
    let installation = Installation::new().await;
    let skills = installation.skills();
    let nameless = skills
        .write(SkillWrite::File {
            name: "deploy".to_string(),
            text: "---\ndescription: steps\n---\n\n# deploy\n".to_string(),
            from: Some(PathBuf::from("/tmp/deploy.md")),
            replace: false,
        })
        .await;
    match nameless {
        Err(MekaError::Usage(sentence)) => assert_eq!(
            sentence,
            "/tmp/deploy.md declares no `name`, which the Agent Skills spec requires; add `name: \
             deploy` to its frontmatter"
        ),
        other => panic!("refused as nameless: {other:?}"),
    }
    let long = skills
        .write(whole(
            "deploy",
            &skill_md("deploy", &"d".repeat(1100)),
            false,
        ))
        .await;
    match long {
        Err(MekaError::Usage(sentence)) => assert_eq!(
            sentence,
            "description is 1100 characters; the Agent Skills spec allows at most 1024"
        ),
        other => panic!("refused as too long: {other:?}"),
    }
    let unparsed = skills.write(whole("deploy", "no frontmatter", false)).await;
    match unparsed {
        Err(MekaError::Usage(sentence)) => assert!(
            sentence.starts_with("refusing to write a skill that would not parse back: "),
            "{sentence}"
        ),
        other => panic!("refused as unparseable: {other:?}"),
    }
    assert!(!installation.skills_root().join("deploy").exists());
}

/// Checked under the store's lock now, where the shell checked it before taking the lock.
///
/// Only representable where the volume tells the two names apart: elsewhere `deploy` is the
/// planted directory itself, and the write is refused as taken.
#[tokio::test(start_paused = true)]
async fn a_whole_skill_file_differing_from_another_only_by_case_is_refused() {
    let installation = Installation::new().await;
    if !case_sensitive(installation.directory.path()) {
        return;
    }
    installation.plant(
        &installation.skills_root(),
        "Deploy",
        &skill_md("Deploy", "old"),
    );
    let refused = installation
        .skills()
        .write(whole("deploy", &skill_md("deploy", "new"), false))
        .await;
    match refused {
        Err(MekaError::Usage(sentence)) => assert!(sentence.contains("only by case"), "{sentence}"),
        other => panic!("refused as a case collision: {other:?}"),
    }
    assert!(!installation.skills_root().join("deploy").exists());
}

/// What the shell lacked: the file inside a skill's directory is refused as a link too, as the
/// other doors refuse it.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_whole_skill_file_is_not_written_through_a_link() {
    let installation = Installation::new().await;
    let directory = installation.skills_root().join("deploy");
    std::fs::create_dir_all(&directory).expect("a directory");
    let elsewhere = installation.directory.path().join("elsewhere.md");
    std::fs::write(&elsewhere, "someone's file").expect("a file");
    std::os::unix::fs::symlink(&elsewhere, directory.join("SKILL.md")).expect("a link");
    let refused = installation
        .skills()
        .write(whole("deploy", &skill_md("deploy", "new"), true))
        .await;
    match refused {
        Err(MekaError::Usage(sentence)) => assert_eq!(
            sentence,
            "skill 'deploy' is a symlink, which Meka refuses to follow; remove the link"
        ),
        other => panic!("refused as a link: {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&elsewhere).expect("the file"),
        "someone's file"
    );
}

/// The name is asked first, of both kinds of write: a name the write rule refuses is refused for
/// its name, whatever else the write lacks, and nothing is created where it would point.
#[tokio::test(start_paused = true)]
async fn a_skill_name_the_write_rule_refuses_is_refused_first_by_either_write() {
    let installation = Installation::new().await;
    installation.plant(&installation.skills_root(), "Deploy", "not a skill at all");
    let skills = installation.skills();
    for name in ["../escape", "Deploy"] {
        let expected = meka_base::skills::validate_skill_name(name).expect_err("a refused name");
        for write in [
            fields(name, None),
            whole(name, &skill_md(name, "steps"), false),
        ] {
            match skills.write(write).await {
                Err(MekaError::Usage(sentence)) => assert_eq!(sentence, expected, "{name}"),
                other => panic!("{name}: refused for its name: {other:?}"),
            }
        }
    }
    assert!(!installation.skills_root().join("../escape").exists());
}

/// A replacement is refused when the skill's directory is a link, and what it links to is left as
/// it was rather than written into and cleared.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_whole_skill_file_is_not_written_through_a_directory_that_is_a_link() {
    let installation = Installation::new().await;
    let target = installation.directory.path().join("elsewhere");
    std::fs::create_dir_all(&target).expect("a directory");
    std::fs::write(target.join("notes.txt"), "someone's notes").expect("a file");
    std::fs::create_dir_all(installation.skills_root()).expect("the store");
    std::os::unix::fs::symlink(&target, installation.skills_root().join("deploy")).expect("a link");
    let refused = installation
        .skills()
        .write(whole("deploy", &skill_md("deploy", "new"), true))
        .await;
    match refused {
        Err(MekaError::Usage(sentence)) => assert_eq!(
            sentence,
            "skill 'deploy' is a symlink, which Meka refuses to follow; remove the link"
        ),
        other => panic!("refused as a link: {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(target.join("notes.txt")).expect("the file"),
        "someone's notes"
    );
    assert!(!target.join("SKILL.md").exists());
}

/// What a replacement reports it replaced is read only from a file of the store's own: a lowercase
/// `skill.md` that links out is not followed, and the replacement takes the link away.
///
/// Only where the volume tells `skill.md` from `SKILL.md`: elsewhere the link is the file the
/// replacement writes, and it is refused as one.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn the_text_a_replacement_reports_is_not_read_through_a_link() {
    let installation = Installation::new().await;
    if !case_sensitive(installation.directory.path()) {
        return;
    }
    let directory = installation.skills_root().join("deploy");
    std::fs::create_dir_all(&directory).expect("a directory");
    let elsewhere = installation.directory.path().join("elsewhere.md");
    std::fs::write(&elsewhere, "someone's file").expect("a file");
    std::os::unix::fs::symlink(&elsewhere, directory.join("skill.md")).expect("a link");
    let saved = installation
        .skills()
        .write(whole("deploy", &skill_md("deploy", "new"), true))
        .await
        .expect("a replacement");
    assert_eq!(saved.written.previous, None);
    assert!(std::fs::symlink_metadata(directory.join("skill.md")).is_err());
    assert_eq!(
        std::fs::read_to_string(&elsewhere).expect("the file"),
        "someone's file"
    );
}

/// A write the store's mtime cannot see, a rewrite of the same length inside one tick, is what the
/// sessions read next all the same: the write makes the cache read the store again. The tick is
/// pinned by setting the file's time back, so nothing races the clock.
#[tokio::test(start_paused = true)]
async fn a_skill_rewritten_inside_one_mtime_tick_is_what_the_next_read_sees() {
    let installation = Installation::new().await;
    let skills = installation.skills();
    skills
        .write(fields("deploy", Some("aaaa")))
        .await
        .expect("a skill");
    let file = installation.skills_root().join("deploy/SKILL.md");
    let modified = std::fs::metadata(&file)
        .and_then(|metadata| metadata.modified())
        .expect("a time");
    assert!(
        installation
            .assembly
            .skills
            .current()
            .await
            .find("deploy")
            .is_some()
    );
    skills
        .write(fields("deploy", Some("bbbb")))
        .await
        .expect("a rewrite");
    std::fs::File::options()
        .write(true)
        .open(&file)
        .and_then(|opened| opened.set_modified(modified))
        .expect("the time set back");
    let seen = installation.assembly.skills.current().await;
    assert_eq!(
        seen.find("deploy").map(|skill| skill.description.as_str()),
        Some("bbbb")
    );
}

/// One sentence for a skill that is not there, from the check the removal makes under the lock.
#[tokio::test(start_paused = true)]
async fn deleting_a_skill_takes_its_directory_and_a_name_none_has_is_skill_not_found() {
    let installation = Installation::new().await;
    let skills = installation.skills();
    let directory = installation.plant(
        &installation.skills_root(),
        "deploy",
        &skill_md("deploy", "steps"),
    );
    std::fs::write(directory.join("helper.sh"), "echo").expect("a bundled file");
    let deleted = skills.delete("deploy").await.expect("deleted");
    assert_eq!(deleted.dir, directory);
    assert!(!directory.exists());
    match skills.delete("deploy").await {
        Err(error @ MekaError::SkillNotFound { .. }) => {
            assert_eq!(error.to_string(), "no skill named 'deploy'")
        }
        other => panic!("refused as not found: {other:?}"),
    }
}

/// A skill's file as stored for an editing client, its body as the agent receives it, and a skill
/// that failed to load told apart from one that is not there.
#[tokio::test(start_paused = true)]
async fn a_skill_is_read_as_stored_and_as_the_agent_receives_it() {
    let installation = Installation::new().await;
    let skills = installation.skills();
    let text = skill_md("deploy", "steps");
    installation.plant(&installation.skills_root(), "deploy", &text);
    installation.plant(&installation.skills_root(), "broken", "not a skill at all");
    let sourced = skills.source("deploy").await.expect("the source");
    assert_eq!(sourced.text, "\n# deploy\n\nSteps.\n");
    let body = skills.body("deploy").await.expect("the body");
    assert!(body.ends_with("# deploy\n\nSteps.\n"), "{body}");
    assert_ne!(body, sourced.text, "the agent's copy carries its header");
    match skills.source("broken").await {
        Err(MekaError::Usage(sentence)) => assert!(
            sentence.starts_with("skill 'broken' exists on disk but failed to load: "),
            "{sentence}"
        ),
        other => panic!("refused as unloadable: {other:?}"),
    }
    assert!(matches!(
        skills.body("absent").await,
        Err(MekaError::SkillNotFound { .. })
    ));
}

/// A whole file is held to the spec's description ceiling, the ceiling itself allowed, as a
/// template renders it and as a file copied whole carries it, and a refused one leaves nothing.
#[tokio::test(start_paused = true)]
async fn a_whole_skill_file_is_held_to_the_description_ceiling_and_allowed_it() {
    let installation = Installation::new().await;
    let skills = installation.skills();
    let template = |name: &str, description: &str| {
        meka_base::skills::render_template(
            name,
            description,
            meka_base::entry::DEFAULT_PRIORITY,
            std::collections::BTreeMap::new(),
        )
    };

    let boundary = "d".repeat(meka_base::skills::MAX_DESCRIPTION_CHARS);
    skills
        .write(whole("atlimit", &template("atlimit", &boundary), false))
        .await
        .expect("the limit itself is allowed");

    let over = "d".repeat(meka_base::skills::MAX_DESCRIPTION_CHARS + 1);
    let error = skills
        .write(whole("overlimit", &template("overlimit", &over), false))
        .await
        .expect_err("one character over must be refused");
    assert!(format!("{error}").contains("1025 characters"), "{error}");
    assert!(
        !installation.skills_root().join("overlimit").exists(),
        "a refused add must leave nothing behind"
    );

    // And a file copied whole, rather than rendered from a template.
    let error = skills
        .write(SkillWrite::File {
            name: "fromfile".to_string(),
            text: format!("---\nname: fromfile\ndescription: {over}\n---\n\nbody\n"),
            from: Some(installation.directory.path().join("template.md")),
            replace: false,
        })
        .await
        .expect_err("--from-file must be held to the same rule");
    assert!(format!("{error}").contains("1025 characters"), "{error}");
}

/// A replacement refused for what its file says leaves the skill it would replace as it was,
/// bundled files included: every refusal comes before anything is destroyed.
#[tokio::test(start_paused = true)]
async fn a_refused_replacement_leaves_the_skill_and_its_bundled_files_as_they_were() {
    let installation = Installation::new().await;
    let directory = installation.plant(
        &installation.skills_root(),
        "precious",
        &skill_md("precious", "a precious procedure"),
    );
    std::fs::create_dir_all(directory.join("scripts")).expect("mkdir");
    std::fs::write(directory.join("scripts/helper.sh"), "#!/bin/sh\n").expect("bundled file");

    // A file whose contents are not a skill: the guard must fire.
    let error = installation
        .skills()
        .write(SkillWrite::File {
            name: "precious".to_string(),
            text: "not a skill\n".to_string(),
            from: Some(installation.directory.path().join("broken.md")),
            replace: true,
        })
        .await
        .expect_err("must refuse");
    assert!(
        format!("{error}").contains("would not parse back"),
        "{error}"
    );

    // Everything the skill had is still there.
    let skill = meka_base::skills::require_skill("precious", &[installation.skills_root()])
        .expect("the skill must still exist");
    assert_eq!(skill.description, "a precious procedure");
    assert!(
        directory.join("scripts/helper.sh").exists(),
        "a bundled file was destroyed by a write that never happened"
    );
}

/// A replacement refused for a directory differing from it only by case leaves the skill as it
/// was, bundled files included.
///
/// Only representable where the volume tells the two names apart.
#[tokio::test(start_paused = true)]
async fn a_replacement_refused_for_a_case_collision_leaves_the_skill_as_it_was() {
    let installation = Installation::new().await;
    let directory = installation.plant(
        &installation.skills_root(),
        "deploy",
        &skill_md("deploy", "a precious deployment procedure"),
    );
    std::fs::create_dir_all(directory.join("scripts")).expect("mkdir");
    std::fs::write(directory.join("scripts/helper.sh"), "#!/bin/sh\n").expect("bundled file");

    if case_sensitive(installation.directory.path()) {
        installation.plant(
            &installation.skills_root(),
            "Deploy",
            "---\nname: Deploy\ndescription: other\n---\nother\n",
        );
        let error = installation
            .skills()
            .write(whole(
                "deploy",
                &skill_md("deploy", "an updated procedure"),
                true,
            ))
            .await
            .expect_err("must refuse");
        assert!(format!("{error}").contains("only by case"), "{error}");
    }

    let skill = meka_base::skills::require_skill("deploy", &[installation.skills_root()])
        .expect("the skill must survive its refusal");
    assert_eq!(skill.description, "a precious deployment procedure");
    assert!(
        directory.join("scripts/helper.sh").exists(),
        "a bundled file was destroyed by a write that never happened"
    );
}

/// A whole file is refused a name a read-only root holds, whether or not the file there loads, and
/// the refusal says where that file is.
#[tokio::test(start_paused = true)]
async fn a_whole_skill_file_is_refused_a_read_only_root_s_name_whether_or_not_that_file_loads() {
    let installation = Installation::new().await;
    for (name, text) in [
        (
            "borrowed",
            "---\nname: borrowed\ndescription: theirs\n---\nTHEIRS\n",
        ),
        (
            "wrecked",
            "---\nname: wrecked\ndescription: [unclosed\n---\nTHEIRS\n",
        ),
    ] {
        installation.plant(&installation.read_only_root(), name, text);
    }
    let skills = installation.skills();
    for name in ["borrowed", "wrecked"] {
        let error = skills
            .write(whole(name, &skill_md(name, "mine"), false))
            .await
            .expect_err("must refuse to shadow a foreign skill");
        let message = format!("{error}");
        assert!(message.contains("does not write to"), "{name}: {message}");
        assert!(
            message.contains(
                &installation
                    .read_only_root()
                    .join(name)
                    .display()
                    .to_string()
            ),
            "the refusal must name where the file actually is: {message}"
        );
        assert!(
            !installation.skills_root().join(name).exists(),
            "{name}: nothing may be created in Meka's own store"
        );
    }
}

/// A skill in a read-only root whose file does not load is refused a delete that says where it
/// lives, rather than one Meka's own store has no directory for.
#[tokio::test(start_paused = true)]
async fn deleting_a_broken_skill_in_a_read_only_root_names_where_it_lives() {
    let installation = Installation::new().await;
    let wrecked = installation.plant(
        &installation.read_only_root(),
        "wrecked",
        "---\nname: wrecked\ndescription: [unclosed\n---\nTHEIRS\n",
    );
    let message = format!(
        "{}",
        installation
            .skills()
            .delete("wrecked")
            .await
            .expect_err("must refuse a foreign skill")
    );
    assert!(message.contains("remove it where it lives"), "{message}");
    assert!(
        message.contains(&wrecked.display().to_string()),
        "{message}"
    );
    assert!(wrecked.join("SKILL.md").exists());
}

#[test]
fn auth_status_from_credential() {
    let now: chrono::DateTime<chrono::Utc> = "2030-01-01T00:00:00Z".parse().expect("a time");
    let future = meka_store::AuthCredential::OAuthToken {
        access_token: "t".into(),
        refresh_token: None,
        // 1 hour out, in epoch millis.
        expires_at: Some((now.timestamp() + 3600) * 1000),
        account_id: None,
    };
    let status = super::AuthStatus::from_credential(&future, now);
    assert!(status.valid);
    assert!(status.expires_in_seconds.unwrap() > 3000);

    let expired = meka_store::AuthCredential::OAuthToken {
        access_token: "t".into(),
        refresh_token: None,
        expires_at: Some((now.timestamp() - 60) * 1000),
        account_id: None,
    };
    assert!(!super::AuthStatus::from_credential(&expired, now).valid);

    // API keys never expire.
    let api = meka_store::AuthCredential::ApiKey("k".into());
    let status = super::AuthStatus::from_credential(&api, now);
    assert!(status.valid);
    assert_eq!(status.expires_at, None);
}

/// Each read of what the process serves is made at its call, so it follows an edit served since
/// the door was made.
#[tokio::test(start_paused = true)]
async fn the_installation_s_reads_follow_an_edit_served_since_the_door_was_made() {
    let installation = Installation::new().await;
    let doors = Doors::new(&installation.served());
    installation.edit_the_file(
        "[accounts.b]\nbackend = \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\
         [profiles.q]\naccount = \"b\"\nmodel = \"n\"\n",
    );
    let (file, _) = meka_base::config::load_config_file(&installation.directories());
    installation.assembly.providers.replace_catalog(&file);
    let catalog = doors.installation.profiles();
    assert!(
        catalog.profiles.contains_key("q"),
        "{:?}",
        catalog.profiles.keys()
    );
    assert_eq!(
        doors
            .installation
            .profile_settings("q")
            .expect("the served profile")
            .account,
        "b"
    );
    let names: Vec<String> = doors
        .installation
        .accounts()
        .await
        .expect("the accounts")
        .accounts
        .into_iter()
        .map(|account| account.name)
        .collect();
    assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
}

/// A credential is an orphan only when neither what is served nor the file claims it: an account
/// added in a shell and not served yet is a configured account.
#[tokio::test(start_paused = true)]
async fn a_credential_the_file_claims_is_no_orphan_though_it_is_not_served() {
    let installation = Installation::new().await;
    let token_store = installation.assembly.store.token_store();
    for account in ["a", "c", "stray"] {
        token_store
            .save_account_credential(account, &meka_store::AuthCredential::ApiKey("k".into()))
            .await
            .expect("a credential");
    }
    installation.edit_the_file(
        "[accounts.c]\nbackend = \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n",
    );
    let listed = Doors::new(&installation.served())
        .installation
        .accounts()
        .await
        .expect("the accounts");
    assert_eq!(listed.orphaned_credentials, vec!["stray".to_string()]);
    assert_eq!(listed.accounts.len(), 1, "only what is served is listed");
    assert_eq!(listed.accounts[0].authenticated, "yes");
}

/// Each MCP entry is answered in two views: the listing's as it runs, under the `[mcp]`
/// defaults, and one entry's detail with the keys of its environment and headers, the kinds of
/// credential stored for it and what it inherits, never a value of either. The file claims a
/// credential as the client does, for the reason the accounts give.
#[tokio::test(start_paused = true)]
async fn an_mcp_entry_is_answered_as_its_view_and_its_detail_and_never_with_its_values() {
    let installation = Installation::with(
        true,
        "[mcp]\ndefault_required = true\n[[mcp.servers]]\nname = \"local\"\ntransport = \
         \"stdio\"\ncommand = \"/nonexistent/meka-test-server\"\nenv = { MEKA_TEST_TOKEN = \
         \"env-secret-value\" }\n[[mcp.servers]]\nname = \"remote\"\ntransport = \"http\"\nurl = \
         \"https://example.invalid/mcp\"\nheaders = { Authorization = \"header-secret-value\" }\n",
    )
    .await;
    let token_store = installation.assembly.store.token_store();
    for server in ["remote", "late", "stray"] {
        token_store
            .save_mcp_credentials(
                server,
                meka_store::McpCredentialKind::Bearer,
                "secret",
                "https://example.invalid/mcp",
            )
            .await
            .expect("a credential");
    }
    let doors = installation.doors_with_an_idle_client().await;
    installation.edit_the_file(
        "[[mcp.servers]]\nname = \"late\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-late-server\"\n",
    );
    let listed = doors.installation.mcp_servers().await.expect("the entries");
    assert_eq!(listed.orphaned_credentials, ["stray"]);
    let names: Vec<&str> = listed
        .servers
        .iter()
        .map(|view| view.name.as_str())
        .collect();
    assert_eq!(names, ["local", "remote"]);
    assert!(
        listed.servers.iter().all(|view| view.required),
        "the `[mcp]` default settles what the entry leaves unsaid: {listed:?}"
    );
    let local = doors
        .installation
        .mcp_server("local")
        .await
        .expect("its detail");
    assert_eq!(local.env_keys, ["MEKA_TEST_TOKEN"]);
    assert_eq!(local.inherited, ["required", "deferral"]);
    assert!(local.server.required, "{local:?}");
    let remote = doors
        .installation
        .mcp_server("remote")
        .await
        .expect("its detail");
    assert_eq!(remote.header_keys, ["Authorization"]);
    assert_eq!(remote.credentials, ["bearer token"]);
    for answer in [
        format!("{listed:?}"),
        format!("{local:?}"),
        format!("{remote:?}"),
    ] {
        for value in ["env-secret-value", "header-secret-value"] {
            assert!(!answer.contains(value), "{value} in {answer}");
        }
    }
    // The client's entries alone: one in the file and not served is unknown, and with no client,
    // every name is.
    let unknown = [
        doors.installation.mcp_server("late").await,
        Doors::new(&installation.served())
            .installation
            .mcp_server("local")
            .await,
    ];
    let known: [&[&str]; 2] = [&["local", "remote"], &[]];
    for ((answer, name), known) in unknown.into_iter().zip(["late", "local"]).zip(known) {
        match answer {
            Err(error @ MekaError::UnknownMcpServer { .. }) => assert_eq!(
                error.to_string(),
                meka_base::text::unknown_name("MCP server", name, known.iter().copied())
            ),
            other => panic!("{name} is unknown: {other:?}"),
        }
    }
}

/// A reconnect of a server the connector still owns attempts nothing: a second attempt would race
/// the connector's.
#[tokio::test(start_paused = true)]
async fn a_reconnect_of_a_pending_mcp_server_answers_its_state_and_attempts_nothing() {
    let installation = Installation::with(
        true,
        "[[mcp.servers]]\nname = \"slow\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-test-server\"\n",
    )
    .await;
    let doors = installation.doors_with_an_idle_client().await;
    let state = doors
        .mcp
        .reconnect("slow")
        .await
        .expect("answered as it is");
    assert_eq!(state.label(), "pending");
    let servers = doors.mcp.servers().await;
    assert_eq!(servers.len(), 1);
    assert_eq!(
        servers[0].state.as_ref().map(meka_mcp::ServerState::label),
        Some("pending")
    );
}

/// A disabled server's reconnect is refused as such, in words a host can tell apart.
#[tokio::test(start_paused = true)]
async fn a_reconnect_of_a_disabled_mcp_server_is_refused_as_disabled() {
    let installation = Installation::with(
        true,
        "[[mcp.servers]]\nname = \"off\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-test-server\"\ndisabled = true\n",
    )
    .await;
    let doors = installation.doors_with_an_idle_client().await;
    match doors.mcp.reconnect("off").await {
        Err(error @ MekaError::McpServerDisabled { .. }) => {
            assert_eq!(
                error.to_string(),
                "MCP server 'off' is disabled in config; run `meka mcp enable off`"
            );
            assert_eq!(error.kind(), meka_base::error::ErrorKind::InvalidBody);
            assert_eq!(
                error.sentence(),
                "MCP server 'off' did not reconnect; it is disabled; the reason is in the Meka log"
            );
        }
        Err(other) => panic!("refused as disabled: {other:?}"),
        Ok(state) => panic!("refused as disabled, not {}", state.label()),
    }
}

/// An attempt that failed carries the state it was tried from and the client's reason, which the
/// shell shows and a caller's sentence leaves in the log.
#[test]
fn a_failed_reconnect_carries_its_state_and_its_reason() {
    let failed = meka_mcp::ServerState::Failed {
        error: "connection refused".to_string(),
        at: std::time::Instant::now(),
        needs: None,
    };
    let refusal = super::reconnect_refusal(
        "remote",
        false,
        failed.label(),
        MekaError::Internal("connection refused".to_string()),
    );
    assert_eq!(
        refusal.to_string(),
        "MCP server 'remote' did not reconnect: internal error: connection refused"
    );
    assert_eq!(
        refusal.sentence(),
        "MCP server 'remote' did not reconnect; it is failed; the reason is in the Meka log"
    );
    assert_eq!(refusal.kind(), meka_base::error::ErrorKind::Provider);
}

/// An attempt that failed for a login the server lacks keeps that cause as it is, for a surface
/// with a login of its own to word, and reads as every failed attempt reads.
#[test]
fn a_reconnect_that_needs_a_login_keeps_its_cause_typed_and_its_words() {
    let failed = meka_mcp::ServerState::Failed {
        error: "no OAuth credentials for its URL".to_string(),
        at: std::time::Instant::now(),
        needs: Some(meka_mcp::CredentialNeed::Login),
    };
    let refusal = super::reconnect_refusal(
        "remote",
        false,
        failed.label(),
        MekaError::McpLoginRequired {
            server_name: "remote".to_string(),
        },
    );
    let MekaError::McpReconnectFailed { cause, .. } = &refusal else {
        panic!("a failed attempt: {refusal:?}");
    };
    assert!(
        matches!(&**cause, MekaError::McpLoginRequired { server_name } if server_name == "remote"),
        "{cause:?}"
    );
    assert_eq!(
        refusal.to_string(),
        "MCP server 'remote' did not reconnect: MCP server 'remote' has no OAuth credentials for \
         its URL; log in with `meka mcp login remote`"
    );
    assert_eq!(
        refusal.sentence(),
        "MCP server 'remote' did not reconnect; it is failed; the reason is in the Meka log"
    );
    assert_eq!(refusal.kind(), meka_base::error::ErrorKind::Provider);
}

/// A name the client has no entry for is refused by name, with the ones it has.
#[tokio::test(start_paused = true)]
async fn an_mcp_server_the_client_lacks_is_unknown_to_its_tools_its_reconnect_and_its_prompts() {
    let installation = Installation::with(
        true,
        "[[mcp.servers]]\nname = \"known\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-test-server\"\n",
    )
    .await;
    let doors = installation.doors_with_an_idle_client().await;
    let expected = meka_base::text::unknown_name("MCP server", "absent", ["known"]);
    match doors.mcp.tools("absent").await {
        Err(error @ MekaError::UnknownMcpServer { .. }) => {
            assert_eq!(error.to_string(), expected);
            assert_eq!(error.kind(), meka_base::error::ErrorKind::NotFound);
        }
        other => panic!("refused as unknown: {:?}", other.map(|tools| tools.len())),
    }
    match doors.mcp.reconnect("absent").await {
        Err(error @ MekaError::UnknownMcpServer { .. }) => assert_eq!(error.to_string(), expected),
        other => panic!("refused as unknown: {:?}", other.map(|state| state.label())),
    }
    match doors.mcp.prompt("absent", "p", &[]).await {
        Err(error @ MekaError::UnknownMcpServer { .. }) => assert_eq!(error.to_string(), expected),
        other => panic!("refused as unknown: {other:?}"),
    }
}

/// An installation whose one MCP server is the stub fixture on `state`, and the doors over it with
/// that server connected; the requests the stub was sent are logged in `log`, one a line.
struct Stub {
    _state: tempfile::TempDir,
    _installation: Installation,
    doors: Doors,
    log: PathBuf,
}

impl Stub {
    async fn connected(state: serde_json::Value) -> Self {
        Self::connected_running(state, |stub_args, _| ("python3".to_string(), stub_args)).await
    }

    /// [`Self::connected`], with the stub run under a shell as
    /// [`meka_mcp::testing::behind_a_shell`] says, and the guard that stops what it started.
    #[cfg(unix)]
    async fn connected_behind_a_shell(
        state: serde_json::Value,
        on_term: meka_mcp::testing::OnTerm,
    ) -> (Self, meka_mcp::testing::StopsTheShells) {
        let mut shells = None;
        let stub = Self::connected_running(state, |stub_args, state_file| {
            let (args, guard) = meka_mcp::testing::behind_a_shell(stub_args, state_file, on_term);
            shells = Some(guard);
            ("sh".to_string(), args)
        })
        .await;
        (stub, shells.expect("set as the server's command was"))
    }

    /// [`Self::connected`], the server's command and arguments being what `command` makes of the
    /// stub's own arguments and its state file.
    async fn connected_running(
        mut state: serde_json::Value,
        command: impl FnOnce(Vec<String>, &std::path::Path) -> (String, Vec<String>),
    ) -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let log = directory.path().join("requests.jsonl");
        state["log"] = serde_json::Value::String(log.display().to_string());
        let state_file = directory.path().join("state.json");
        std::fs::write(&state_file, state.to_string()).expect("the stub's state");
        let fixture = format!(
            "{}/../meka-mcp/tests/fixtures/mcp_stub_server.py",
            env!("CARGO_MANIFEST_DIR")
        );
        let (command, args) = command(vec![fixture, state_file.display().to_string()], &state_file);
        let installation = Installation::with(
            true,
            &format!(
                "[[mcp.servers]]\nname = \"stub\"\ntransport = \"stdio\"\ncommand = {command:?}\n\
                 args = {args:?}\n"
            ),
        )
        .await;
        let manager = crate::assembly::prepare_mcp_client(
            &installation.assembly.config,
            installation.assembly.store.token_store(),
        )
        .await
        .expect("a client");
        let entry = manager.server_entry("stub").expect("its entry");
        meka_mcp::testing::connect_one(
            entry,
            Arc::clone(&manager),
            std::time::Duration::from_secs(20),
        )
        .await;
        let doors = Doors::new(&SharedDeps::over(
            Assembly {
                mcp_manager: Some(manager),
                ..installation.assembly.clone()
            },
            false,
            None,
        ));
        Self {
            _state: directory,
            _installation: installation,
            doors,
            log,
        }
    }

    /// The methods of the requests the stub was sent, each with its params, in order.
    fn requests(&self) -> Vec<(String, serde_json::Value)> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let request: serde_json::Value = serde_json::from_str(line).expect("a request");
                (
                    request["method"].as_str().unwrap_or_default().to_string(),
                    request["params"].clone(),
                )
            })
            .collect()
    }
}

/// A reconnect closes the connection it replaces before it answers, the process of a stdio server
/// that ignores its stdin closing with it: nothing the door keeps holds that connection across its
/// replacement, so it is closed rather than dropped and left to a task a process on its way out
/// may never run again. A real child process, so the clock runs.
#[cfg(unix)]
#[tokio::test]
async fn a_reconnect_closes_the_connection_it_replaces_before_it_answers() {
    let (stub, shells) = Stub::connected_behind_a_shell(
        serde_json::json!({"tools": ["search"]}),
        meka_mcp::testing::OnTerm::Ignores,
    )
    .await;
    let started = shells.shells();
    assert_eq!(started.len(), 1, "one connection, one shell: {started:?}");

    let reconnected = stub.doors.mcp.reconnect("stub").await.expect("reconnected");
    assert_eq!(reconnected.label(), "connected");
    drop(reconnected);
    assert!(
        meka_mcp::testing::eventually(std::time::Duration::from_secs(1), async || !shells
            .is_running(started[0]))
        .await,
        "the server of the connection replaced outlived the reconnect"
    );
}

/// A server's prompt is rendered as the invocation a turn is opened on: its text messages, a line
/// of their role's, under the server's and the prompt's names, the arguments typed its directive;
/// a prompt that declares no argument is asked for with none. A real child process, so the clock
/// runs.
#[tokio::test]
async fn an_mcp_prompt_is_rendered_as_the_invocation_a_turn_is_opened_on() {
    let stub = Stub::connected(serde_json::json!({"prompts": ["p"]})).await;
    let invocation = stub
        .doors
        .mcp
        .prompt("stub", "p", &["one".to_string(), "two".to_string()])
        .await
        .expect("rendered");
    assert_eq!(
        invocation,
        meka_base::conversation::ContentBlock::Invocation {
            kind: meka_base::conversation::InvocationKind::McpPrompt,
            name: "stub:p".to_string(),
            directive: "one two".to_string(),
            text: "user: prompt p".to_string(),
        }
    );
    let asked: Vec<serde_json::Value> = stub
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "prompts/get")
        .map(|(_, params)| params)
        .collect();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["name"], "p");
    assert!(asked[0].get("arguments").is_none(), "{asked:?}");
}

/// A prompt that declares arguments is asked for with what was typed under the names it declares,
/// its own among the server's prompts, and what is typed past the last is not sent. A real child
/// process, so the clock runs.
#[tokio::test]
async fn an_mcp_prompt_is_asked_for_with_the_typed_arguments_under_the_names_it_declares() {
    let stub = Stub::connected(serde_json::json!({
        "prompts": ["other", "p"],
        "prompt_arguments": {"other": ["wrong"], "p": ["topic", "tone"]},
    }))
    .await;
    let typed = ["rust", "brief", "extra"].map(str::to_string);
    stub.doors
        .mcp
        .prompt("stub", "p", &typed)
        .await
        .expect("rendered");
    let asked: Vec<serde_json::Value> = stub
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "prompts/get")
        .map(|(_, params)| params)
        .collect();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["name"], "p");
    assert_eq!(
        asked[0]["arguments"],
        serde_json::json!({"topic": "rust", "tone": "brief"})
    );
}

/// A server that cannot list its prompts has its prompt refused with the listing's own error, and
/// the prompt is never asked for.
#[tokio::test]
async fn an_mcp_prompt_whose_server_cannot_list_its_prompts_is_refused_before_it_is_asked_for() {
    let stub =
        Stub::connected(serde_json::json!({"prompts": ["p"], "fail_prompts_list": -32603})).await;
    let refused = stub
        .doors
        .mcp
        .prompt("stub", "p", &[])
        .await
        .expect_err("the listing fails");
    assert!(
        matches!(&refused, MekaError::McpConnection { message, .. }
            if message.starts_with("failed to list prompts")),
        "{refused:?}"
    );
    let methods: Vec<String> = stub
        .requests()
        .into_iter()
        .map(|(method, _)| method)
        .collect();
    assert!(
        methods.iter().any(|method| method == "prompts/list"),
        "{methods:?}"
    );
    assert!(
        !methods.iter().any(|method| method == "prompts/get"),
        "{methods:?}"
    );
}

/// The arguments typed for a prompt are named in the order it declares its own, those past the
/// last declared dropped; a prompt that declares none is sent none.
#[test]
fn typed_arguments_are_named_as_the_prompt_declares_them_and_extras_dropped() {
    let names = |declared: &[&str]| -> Vec<String> {
        declared.iter().map(|name| (*name).to_string()).collect()
    };
    let typed = names(&["rust", "brief", "extra"]);
    let named = super::named_arguments(&names(&["topic", "tone"]), &typed).expect("declared");
    assert_eq!(
        serde_json::Value::Object(named),
        serde_json::json!({"topic": "rust", "tone": "brief"})
    );
    let named = super::named_arguments(&names(&["topic", "tone"]), &typed[..1]).expect("declared");
    assert_eq!(
        serde_json::Value::Object(named),
        serde_json::json!({"topic": "rust"})
    );
    assert!(super::named_arguments(&[], &typed).is_none());
}

/// A rendering says each text message as a line of its role's and leaves out what is not text;
/// one with nothing to say is refused as an empty prompt.
#[test]
fn a_rendered_prompt_says_each_text_message_by_its_role_and_one_with_no_text_is_refused() {
    let rendered = |messages: serde_json::Value| -> rmcp::model::GetPromptResult {
        serde_json::from_value(serde_json::json!({"messages": messages})).expect("a rendering")
    };
    let image = serde_json::json!({
        "role": "user",
        "content": {"type": "image", "data": "aGk=", "mimeType": "image/png"}
    });
    let said = super::prompt_invocation(
        "s",
        "p",
        &[],
        &rendered(serde_json::json!([
            {"role": "user", "content": {"type": "text", "text": "look at this"}},
            image.clone(),
            {"role": "assistant", "content": {"type": "text", "text": "I see it"}},
        ])),
    )
    .expect("said");
    assert_eq!(said, meka_base::conversation::ContentBlock::Invocation {
        kind: meka_base::conversation::InvocationKind::McpPrompt,
        name: "s:p".to_string(),
        directive: String::new(),
        text: "user: look at this\nassistant: I see it".to_string(),
    });
    for nothing in [serde_json::json!([image]), serde_json::json!([])] {
        let refused = super::prompt_invocation("s", "p", &[], &rendered(nothing))
            .expect_err("nothing to say");
        assert!(matches!(refused, MekaError::EmptyPrompt), "{refused:?}");
    }
}

/// An account's credential is judged at the store's time, as every other decision is.
#[tokio::test(start_paused = true)]
async fn an_account_s_credential_is_judged_by_the_store_s_clock() {
    let installation = Installation::at(true, "", "2020-01-01T00:00:00Z").await;
    installation.assembly.providers.install_scripted(Arc::new(
        meka_provider::mock::MockProvider::from_rounds(Vec::new()),
    ));
    let accounts = Doors::new(&installation.served()).accounts;
    match accounts.identity("a").await {
        Err(error @ MekaError::AccountLoginRequired { .. }) => assert_eq!(
            error.to_string(),
            "account 'a' has no stored credential; run `meka account login a`"
        ),
        other => panic!("refused as logged out: {other:?}"),
    }
    // Valid by the store's clock, long expired by any real one.
    let expiry = "2021-01-01T00:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .expect("a time");
    installation
        .assembly
        .store
        .token_store()
        .save_account_credential("a", &meka_store::AuthCredential::OAuthToken {
            access_token: "t".into(),
            refresh_token: None,
            expires_at: Some(expiry.timestamp_millis()),
            account_id: None,
        })
        .await
        .expect("a credential");
    let whoami = accounts.identity("a").await.expect("an identity");
    assert!(whoami.auth.valid, "{whoami:?}");
}

/// The lines typed on the screen, kept, listed oldest first and searched newest first.
#[tokio::test(start_paused = true)]
async fn recall_keeps_the_lines_typed_and_answers_them() {
    let installation = Installation::new().await;
    let recall = Doors::new(&installation.served())
        .recall()
        .expect("the recall");
    for line in ["build it", "test it"] {
        recall.append(line).expect("kept");
    }
    assert_eq!(recall.latest().expect("read").as_deref(), Some("test it"));
    assert_eq!(recall.recent(0).expect("read"), vec![
        "build it".to_string(),
        "test it".to_string()
    ]);
    assert_eq!(recall.search("build", 10).expect("read"), vec![
        "build it".to_string()
    ]);
    assert_eq!(recall.search("", 10).expect("read"), vec![
        "test it".to_string(),
        "build it".to_string()
    ]);
    assert_eq!(recall.clear().expect("cleared"), 2);
}

/// The file as served says where it is, when it was read whole, whether it has changed since and
/// what of it only a restart applies; serving it again reads it whole, and it is unchanged again.
#[tokio::test(start_paused = true)]
async fn the_file_as_served_says_when_it_was_read_and_whether_it_changed_since() {
    let installation = Installation::new().await;
    let served = installation.served();
    let door = Doors::new(&served).installation;
    let directories = installation.directories();
    let file = door.file();
    assert_eq!(file.path, directories.config_file());
    assert_eq!(file.data_directory.as_deref(), directories.data_dir());
    assert_eq!(file.read_at, installation.assembly.config.read_at);
    assert!(!file.changed, "{file:?}");
    assert!(file.restart_required.is_empty(), "{file:?}");

    installation.edit_the_file("[shell]\nsandbox = false\n");
    let path = directories.config_file().expect("a config file");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(later))
        .expect("its time moved on");
    let file = door.file();
    assert!(file.changed, "{file:?}");
    assert_eq!(
        file.modified_at,
        Some(chrono::DateTime::<chrono::Utc>::from(later))
    );
    assert_eq!(file.restart_required, ["shell"]);

    served
        .write_installation(async |_| Ok::<(), MekaError>(()))
        .await
        .expect("served again");
    let file = door.file();
    assert!(!file.changed, "{file:?}");
    assert_eq!(
        file.restart_required,
        ["shell"],
        "only a restart applies it"
    );
}

/// The standing instructions are read as served, with the file a write lands in; with none served,
/// none, and the file all the same.
#[tokio::test(start_paused = true)]
async fn the_standing_instructions_are_read_as_served_with_where_a_write_lands() {
    let installation = Installation::new().await;
    let served = installation.served();
    let door = Doors::new(&served).installation;
    let target = installation
        .directory
        .path()
        .join("config")
        .join("instructions.md");
    let none = door.instructions();
    assert!(none.found.is_none(), "{none:?}");
    assert_eq!(none.written_to.as_deref(), Some(target.as_path()));

    served
        .write_instructions(|| {
            std::fs::write(&target, "Be brief.").map_err(|error| MekaError::io(error.to_string()))
        })
        .await
        .map_err(|_| "failed")
        .expect("written and read again");
    let served = door.instructions();
    assert_eq!(
        served.found.map(|found| found.text).as_deref(),
        Some("Be brief.")
    );
    assert_eq!(served.written_to, Some(target));
}

/// The skills door says whether skills are on, and the levels whether approvals start on, each as
/// the installation configures it.
#[tokio::test(start_paused = true)]
async fn the_doors_say_whether_skills_are_enabled_and_whether_approvals_start_on() {
    for enabled in [true, false] {
        let installation = Installation::with_skills(enabled).await;
        assert_eq!(installation.skills().is_enabled(), enabled);
    }
    for approvals in [true, false] {
        let installation =
            Installation::with(true, &format!("[permissions]\napprovals = {approvals}\n")).await;
        let levels = Doors::new(&installation.served()).installation.levels();
        assert_eq!(levels.approvals, approvals);
    }
}

/// The doors are made once, as the process opens: a runtime hands out the same skill cache at
/// every ask, which with skills off is one it builds at the first ask, and the same recall.
#[tokio::test(start_paused = true)]
async fn a_runtime_hands_out_the_doors_it_made_as_it_opened() {
    let installation = Installation::with_skills(false).await;
    let config = ResolvedConfig::resolve(
        CliOverrides::default(),
        &Environment::default(),
        &installation.directories(),
    );
    let opened = crate::process::Runtime::open(crate::process::RuntimeSetup {
        one_shot: false,
        mcp_without_servers: true,
        serving: None,
        item_error_text: None,
        item_reason_text: None,
        config,
        clock: Clock::following_tokio_for_test("2030-01-01T00:00:00Z".parse().expect("a time")),
        serves: crate::process::Serves::Nothing,
        settings: crate::process::RuntimeSettings {
            idle_release: None,
            delete_when_idle: false,
            max_concurrent_turns: None,
            inbox_retry_ceiling: std::time::Duration::from_secs(3600),
            reattach_grace: std::time::Duration::from_secs(60),
            shutdown_grace: std::time::Duration::from_secs(5),
            replay_events: 64,
            default_directory: None,
        },
        providers: None,
        tools: Vec::new(),
    })
    .await
    .expect("a runtime");
    let runtime = opened.runtime;
    assert!(Arc::ptr_eq(
        &runtime.skills().cache,
        &runtime.skills().cache
    ));
    assert!(Arc::ptr_eq(
        &runtime.recall().expect("the recall").store,
        &runtime.recall().expect("the recall").store
    ));
}

/// A listing of tools that fails is refused as upstream and by the server's name: the shell reads
/// the client's reason, and a caller's sentence leaves it in the log, where the door puts it.
#[tokio::test(start_paused = true)]
async fn a_listing_of_a_pending_server_s_tools_is_refused_as_one_that_failed() {
    let installation = Installation::with(
        true,
        "[[mcp.servers]]\nname = \"slow\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-test-server\"\n",
    )
    .await;
    let doors = installation.doors_with_an_idle_client().await;
    let (logged, _guard) = logged();
    let error = doors
        .mcp
        .tools("slow")
        .await
        .map(|tools| tools.len())
        .expect_err("a pending server lists nothing");
    let MekaError::McpToolsFailed { name, reason } = &error else {
        panic!("refused as a listing that failed: {error:?}");
    };
    assert_eq!(name, "slow");
    assert!(reason.contains("slow"), "{reason}");
    assert_eq!(
        error.to_string(),
        format!("MCP server 'slow' could not list its tools: {reason}")
    );
    assert_eq!(
        error.sentence(),
        "MCP server 'slow' could not list its tools; the reason is in the Meka log"
    );
    assert_eq!(error.kind(), meka_base::error::ErrorKind::Provider);
    assert!(
        text(&logged).contains(&format!(
            "failed to list the tools of MCP server 'slow': {reason}"
        )),
        "{}",
        text(&logged)
    );
}

/// The recall's connection is opened at the first ask, not as the doors are made, and kept: two
/// asks answer the same recall. Unix: the store's directory is moved from under its open file,
/// which Windows refuses.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn the_recall_is_opened_at_the_first_ask_and_kept() {
    let installation = Installation::new().await;
    let data = installation.directory.path().join("data");
    let away = installation.directory.path().join("away");
    // The store keeps the connections it holds; a new one to its file cannot be opened.
    std::fs::rename(&data, &away).expect("moved away");
    let doors = Doors::new(&installation.served());
    std::fs::rename(&away, &data).expect("moved back");
    let first = doors.recall().expect("opened at the first ask");
    let second = doors.clone().recall().expect("kept");
    assert!(Arc::ptr_eq(&first.store, &second.store));
}

/// Doors made where the recall cannot be opened are made all the same: the other doors answer, and
/// the recall answers why, kept as it was first given. Unix: the store's directory is moved from
/// under its open file, which Windows refuses.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn doors_whose_recall_cannot_be_opened_answer_all_the_same() {
    let installation = Installation::new().await;
    let data = installation.directory.path().join("data");
    let away = installation.directory.path().join("away");
    std::fs::rename(&data, &away).expect("moved away");
    let doors = Doors::new(&installation.served());
    assert!(doors.recall().is_err(), "the store's file is not there");
    std::fs::rename(&away, &data).expect("moved back");
    assert!(doors.recall().is_err(), "the first answer is kept");
    assert_eq!(
        doors.installation.levels().default,
        installation.assembly.config.permission
    );
    assert!(doors.installation.profiles().profiles.contains_key("p"));
}

/// The recall answers no more than it is asked for: the newest `n` lines, oldest first, and at
/// most `n` found.
#[tokio::test(start_paused = true)]
async fn the_recall_answers_no_more_than_it_is_asked_for() {
    let installation = Installation::new().await;
    let recall = Doors::new(&installation.served())
        .recall()
        .expect("the recall");
    for line in ["build it", "test it", "ship it"] {
        recall.append(line).expect("kept");
    }
    assert_eq!(recall.recent(2).expect("read"), ["test it", "ship it"]);
    assert_eq!(recall.search("it", 2).expect("read"), [
        "ship it", "test it"
    ]);
}

/// What is served claims its credential too: an account and an MCP server served and since gone
/// from the file are no orphans.
#[tokio::test(start_paused = true)]
async fn a_credential_what_is_served_claims_is_no_orphan_though_the_file_dropped_it() {
    let installation = Installation::with(
        true,
        "[[mcp.servers]]\nname = \"served\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-test-server\"\n",
    )
    .await;
    installation.store_credentials().await;
    let doors = installation.doors_with_an_idle_client().await;
    installation.write_the_file("");
    let accounts = doors.installation.accounts().await.expect("the accounts");
    assert_eq!(accounts.orphaned_credentials, ["stray"]);
    let servers = doors.installation.mcp_servers().await.expect("the entries");
    assert_eq!(servers.orphaned_credentials, ["stray"]);
}

/// A file that fails to parse leaves both listings standing: it claims nothing, and what is served
/// is listed, with its orphans judged by what is served alone.
#[tokio::test(start_paused = true)]
async fn a_file_that_fails_to_parse_leaves_the_listings_standing() {
    let installation = Installation::with(
        true,
        "[[mcp.servers]]\nname = \"served\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-test-server\"\n",
    )
    .await;
    installation.store_credentials().await;
    let doors = installation.doors_with_an_idle_client().await;
    installation.write_the_file("[accounts.a\n");
    let accounts = doors
        .installation
        .accounts()
        .await
        .expect("listed though the file fails to parse");
    let names: Vec<&str> = accounts
        .accounts
        .iter()
        .map(|account| account.name.as_str())
        .collect();
    assert_eq!(names, ["a"]);
    assert_eq!(accounts.orphaned_credentials, ["stray"]);
    let servers = doors
        .installation
        .mcp_servers()
        .await
        .expect("listed though the file fails to parse");
    let names: Vec<&str> = servers
        .servers
        .iter()
        .map(|view| view.name.as_str())
        .collect();
    assert_eq!(names, ["served"]);
    assert_eq!(servers.orphaned_credentials, ["stray"]);
}

/// With no MCP client no entry is listed, and the file judges which credentials are orphans.
#[tokio::test(start_paused = true)]
async fn with_no_mcp_client_no_entry_is_listed_and_the_file_judges_the_orphans() {
    let installation = Installation::with(
        true,
        "[[mcp.servers]]\nname = \"served\"\ntransport = \"stdio\"\ncommand = \
         \"/nonexistent/meka-test-server\"\n",
    )
    .await;
    installation.store_credentials().await;
    let listed = Doors::new(&installation.served())
        .installation
        .mcp_servers()
        .await
        .expect("the entries");
    assert!(listed.servers.is_empty(), "{listed:?}");
    assert_eq!(listed.orphaned_credentials, ["stray"]);
}

/// A provider that reports on its account: a usage, a history, and an identity, whose call saves
/// `rotated` over account `a`'s credential first, as a refresh does, and fails when
/// `identity_fails` says.
struct Reporting {
    scripted: meka_provider::mock::MockProvider,
    token_store: meka_store::TokenStore,
    rotated: Option<meka_store::AuthCredential>,
    identity_fails: bool,
}

impl Reporting {
    fn installed(
        installation: &Installation,
        rotated: Option<meka_store::AuthCredential>,
        identity_fails: bool,
    ) {
        installation
            .assembly
            .providers
            .install_scripted(Arc::new(Self {
                scripted: meka_provider::mock::MockProvider::from_rounds(Vec::new()),
                token_store: installation.assembly.store.token_store(),
                rotated,
                identity_fails,
            }));
    }
}

fn reported_usage() -> meka_provider::AccountUsage {
    meka_provider::AccountUsage {
        windows: vec![meka_provider::UsageWindow {
            label: "Weekly".to_string(),
            used_percent: 40.0,
            resets_at: None,
        }],
        extra_usage: None,
        note: None,
    }
}

fn reported_stats() -> meka_provider::UsageStats {
    meka_provider::UsageStats {
        lifetime_tokens: Some(42),
        peak_daily_tokens: None,
        current_streak_days: None,
        longest_streak_days: None,
        first_used: Some("2029-06-01".to_string()),
        daily: Vec::new(),
    }
}

fn reported_identity() -> meka_provider::AccountIdentity {
    meka_provider::AccountIdentity {
        display_name: Some("Ada".to_string()),
        email: None,
        plan: Some("max".to_string()),
        tier: None,
        subscription_status: None,
        organization: None,
        role: None,
    }
}

#[async_trait::async_trait]
impl meka_provider::Provider for Reporting {
    async fn complete(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> meka_base::error::Result<meka_provider::Completion> {
        self.scripted.complete(request, cancellation).await
    }

    async fn stream(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        event_sender: tokio::sync::mpsc::Sender<meka_provider::StreamEvent>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> meka_base::error::Result<()> {
        self.scripted
            .stream(request, event_sender, cancellation)
            .await
    }

    async fn fetch_usage(&self) -> meka_base::error::Result<Option<meka_provider::AccountUsage>> {
        Ok(Some(reported_usage()))
    }

    async fn fetch_usage_stats(
        &self,
    ) -> meka_base::error::Result<Option<meka_provider::UsageStats>> {
        Ok(Some(reported_stats()))
    }

    async fn fetch_identity(
        &self,
    ) -> meka_base::error::Result<Option<meka_provider::AccountIdentity>> {
        if let Some(rotated) = &self.rotated {
            self.token_store
                .save_account_credential("a", rotated)
                .await?;
        }
        if self.identity_fails {
            return Err(MekaError::Internal(
                "the profile endpoint failed".to_string(),
            ));
        }
        Ok(Some(reported_identity()))
    }
}

/// An OAuth credential that expires at `expiry`.
fn token(expiry: &str) -> meka_store::AuthCredential {
    meka_store::AuthCredential::OAuthToken {
        access_token: "t".into(),
        refresh_token: None,
        expires_at: Some(
            expiry
                .parse::<chrono::DateTime<chrono::Utc>>()
                .expect("a time")
                .timestamp_millis(),
        ),
        account_id: None,
    }
}

/// Each account door asks the account it is given: one the catalog lacks is refused by name.
#[tokio::test(start_paused = true)]
async fn an_account_the_catalog_lacks_is_refused_by_name_at_each_door() {
    let installation = Installation::new().await;
    Reporting::installed(&installation, None, false);
    let accounts = Doors::new(&installation.served()).accounts;
    let expected = format!(
        "configuration error: {}",
        meka_base::text::unknown_name("account", "absent", ["a"])
    );
    let answers = [
        accounts.usage("absent").await.map(|_| ()),
        accounts.identity("absent").await.map(|_| ()),
        accounts.stats("absent").await.map(|_| ()),
    ];
    for answer in answers {
        assert_eq!(answer.expect_err("refused").to_string(), expected);
    }
}

/// An account's usage and history are what its provider reports.
#[tokio::test(start_paused = true)]
async fn an_account_s_usage_and_history_are_what_its_provider_reports() {
    let installation = Installation::new().await;
    Reporting::installed(&installation, None, false);
    let accounts = Doors::new(&installation.served()).accounts;
    assert_eq!(
        accounts.usage("a").await.expect("the usage"),
        Some(reported_usage())
    );
    assert_eq!(
        accounts.stats("a").await.expect("the history"),
        Some(reported_stats())
    );
}

/// The credential is read after the identity call, which may rotate it, and an identity the
/// provider cannot give still answers the credential's state.
#[tokio::test(start_paused = true)]
async fn an_account_s_credential_is_read_after_its_identity_whether_or_not_one_is_given() {
    let installation = Installation::new().await;
    let token_store = installation.assembly.store.token_store();
    let accounts = Doors::new(&installation.served()).accounts;
    for identity_fails in [false, true] {
        // Expired by the store's clock; the call rotates it for one that is valid.
        token_store
            .save_account_credential("a", &token("2029-01-01T00:00:00Z"))
            .await
            .expect("a credential");
        Reporting::installed(
            &installation,
            Some(token("2031-01-01T00:00:00Z")),
            identity_fails,
        );
        let whoami = accounts.identity("a").await.expect("an identity");
        assert!(whoami.auth.valid, "the rotated credential: {whoami:?}");
        let expected = (!identity_fails).then(reported_identity);
        assert_eq!(whoami.identity, expected);
    }
}

/// A logged-out account is told once, by the refusal that names its remedy: an identity call that
/// failed is not logged ahead of it. One that is logged in is told of the failure.
#[tokio::test(start_paused = true)]
async fn a_logged_out_account_is_told_once() {
    let installation = Installation::new().await;
    Reporting::installed(&installation, None, true);
    let accounts = Doors::new(&installation.served()).accounts;
    let (logged, _guard) = logged();
    match accounts.identity("a").await {
        Err(MekaError::AccountLoginRequired { .. }) => {}
        other => panic!("refused as logged out: {other:?}"),
    }
    assert!(
        !text(&logged).contains("failed to fetch identity"),
        "{}",
        text(&logged)
    );
    installation
        .assembly
        .store
        .token_store()
        .save_account_credential("a", &token("2031-01-01T00:00:00Z"))
        .await
        .expect("a credential");
    accounts.identity("a").await.expect("an identity");
    assert!(
        text(&logged).contains("failed to fetch identity"),
        "{}",
        text(&logged)
    );
}

/// An account with no stored credential is refused at each door before its device id is
/// resolved, which for a `claude-subscription` account stating none would write one into
/// `config.toml`.
#[tokio::test]
async fn an_account_with_no_credential_is_refused_before_a_device_id_is_written() {
    let directory = tempfile::tempdir().expect("a directory");
    let runtime = commands_over(
        directory.path(),
        "[accounts.claude]\nbackend = \"claude-subscription\"\n",
    )
    .await;
    let config = directory.path().join("config.toml");
    let before = std::fs::read(&config).expect("the config");
    let accounts = runtime.accounts();
    let answers = [
        accounts.usage("claude").await.map(|_| ()),
        accounts.identity("claude").await.map(|_| ()),
        accounts.stats("claude").await.map(|_| ()),
    ];
    for answer in answers {
        match answer {
            Err(MekaError::AccountLoginRequired { account }) => assert_eq!(account, "claude"),
            other => panic!("refused as logged out: {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(&config).expect("the config"),
        before,
        "no device id is written"
    );
}

/// The built-in tools are what a session the same process opens on the same settings is offered:
/// every name, description, level and deferral. The session's registry is built over the
/// runtime's ports and the listing's over [`super::Unopened`], so no registration or definition
/// reads a port.
#[tokio::test(start_paused = true)]
async fn the_built_in_tools_are_what_a_session_on_the_same_settings_is_offered() {
    let install = crate::process::tests::Install::new();
    let scripts = crate::process::tests::Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let offered: Vec<_> = within(handle.tools())
        .await
        .expect("the session's tools")
        .into_iter()
        .map(|tool| (tool.name, tool.description, tool.permission, tool.deferred))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let listed: Vec<_> = runtime
        .builtin_tools()
        .expect("the built-in tools")
        .list()
        .into_iter()
        .map(|view| {
            (
                view.tool.name,
                view.tool.description,
                view.tool.required_permission,
                view.tool.deferred,
            )
        })
        .collect();
    assert!(
        listed.iter().any(|tool| tool.0 == "agent_spawn"),
        "{listed:?}"
    );
    assert_eq!(listed, offered);
    within(runtime.shutdown()).await;
}

/// Each port a listing's registry is built over refuses as a process that opens no session
/// refuses an opening: a listed tool is never called, and one that were would start, steer,
/// delete or cancel nothing.
#[tokio::test]
async fn each_port_a_listing_is_built_over_refuses_as_no_session_opens() {
    use meka_base::permission::{EnabledPermissions, Permission, SharedPermission};
    use meka_tools::{schedule::Schedules, subagent::ChildSessions, task_tools::Tasks};

    let cells = meka_tools::session::SessionCells::new(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        meka_base::workspace::cwd_for_test(),
        meka_base::workspace::roots_for_test(),
        meka_provider::PublishedProfile::unbound(),
        Arc::new(meka_base::ports::Unattended),
        Arc::new(meka_base::ports::Unattended),
        Arc::new(meka_base::ports::Unattended),
        &Directories::new(None, None),
    );
    let terms = || meka_tools::subagent::ChildTerms {
        spec: meka_tools::subagent::testing::spec_for_test(Permission::Read),
        workspace: meka_tools::subagent::WorkerWorkspace {
            cwd: meka_base::workspace::cwd_for_test(),
            roots: meka_base::workspace::roots_for_test(),
            read_only_roots: meka_base::workspace::SharedRoots::default(),
            read_boundary: meka_base::workspace::ReadBoundary::unconfined(&Directories::new(
                None, None,
            )),
            network: meka_base::config::Network::Host,
        },
        permission: Permission::Read,
    };
    let parent = meka_tools::subagent::ToolBuilderParams {
        materials: meka_tools::session::SessionMaterials::for_test(
            meka_store::Store::for_test().await,
        ),
        root_session: cells.session_id.clone(),
        cells,
        memory_access: meka_base::config::MemoryAccess::Write,
        config_scope: meka_tools::ToolScope::default(),
        parent_options: meka_tools::session::AgentOptions::for_test(),
        children: meka_tools::subagent::no_children_for_test(),
    };
    let call = meka_tools::ToolContext::for_test(tokio_util::sync::CancellationToken::new());
    let task = |text: &str| meka_base::conversation::ContentBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    };
    let (session, child) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let running = meka_base::task::BackgroundTask {
        id: "7f3a1c22".to_string(),
        session_id: session,
        tool: "shell_execute".to_string(),
        label: "sleep 60".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let ports = super::Unopened;
    let refused = |answer: Result<(), MekaError>| matches!(answer, Err(MekaError::OpensNoSession));
    assert!(refused(
        ports
            .start(&parent, session, terms(), task("work"), &call)
            .await
            .map(drop)
    ));
    assert!(refused(
        ports
            .follow_up(&parent, session, child, terms(), "more".to_string(), &call)
            .await
            .map(drop)
    ));
    assert!(refused(
        ports
            .steer(
                &parent,
                child,
                meka_base::conversation::InboxClass::Steer,
                "stop".to_string()
            )
            .await
            .map(drop)
    ));
    assert!(refused(ports.delete(&parent, child).await));
    assert!(refused(Tasks::cancel(&ports, &running).await.map(drop)));
    assert!(refused(ports.cancel_every(session).await.map(drop)));
    assert!(refused(
        Schedules::cancel(&ports, session, "7f3a").await.map(drop)
    ));
}
