use std::{path::PathBuf, sync::Arc};

use meka_base::{
    clock::Clock,
    config::{CliOverrides, Environment, ResolvedConfig},
    error::MekaError,
    paths::Directories,
    skills::SkillWrite,
};
use meka_store::memory::{IfExists, MemoryFilter, MemoryView, MemoryWrite};

use super::{Memories, Skills};
use crate::runtime::assembly::Assembly;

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
                 [skills]\nenabled = {enabled}\nadditional_directories = ['{}']\n",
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
            Clock::following_tokio_for_test("2030-01-01T00:00:00Z".parse().expect("a time")),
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

    fn memories(&self) -> Memories {
        Memories::new(&self.assembly)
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
