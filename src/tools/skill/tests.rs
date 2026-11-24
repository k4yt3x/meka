use std::path::Path;

use tokio_util::sync::CancellationToken;

use super::*;

fn write_skill(root: &Path, name: &str, body: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("create dir");
    std::fs::write(dir.join("SKILL.md"), body).expect("write SKILL.md");
}

#[tokio::test]
async fn skill_tool_unknown_skill() {
    let tool = SkillReadTool {
        skills: SkillCache::for_root(None),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "nonexistent-skill-xyz"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok with error output");

    assert!(result.is_error);
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&result.content);
    assert!(text.contains("not found"));
}

#[tokio::test]
async fn skill_tool_missing_name() {
    let tool = SkillReadTool {
        skills: SkillCache::for_root(None),
    };
    let result = tool
        .execute(
            serde_json::json!({}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn skill_tool_prepends_context_header() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(
        temp.path(),
        "demo",
        "---\ndescription: x\n---\nRun helper.py to do the thing.\n",
    );
    let tool = SkillReadTool {
        skills: SkillCache::for_root(Some(temp.path().to_path_buf())),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "demo"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should load");

    assert!(!result.is_error);
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&result.content);
    assert!(text.starts_with("Base directory for this skill and its bundled files:"));
    assert!(text.contains(&temp.path().join("demo").display().to_string()));
    assert!(text.contains("Run helper.py to do the thing."));
}

#[test]
fn an_index_tells_absent_from_unreadable() {
    let skill = meka_base::skills::Skill {
        name: "foo".to_string(),
        source_dir: std::path::PathBuf::from("/tmp"),
        description: "desc".to_string(),
        license: None,
        compatibility: None,
        allowed_tools: None,
        priority: meka_base::entry::DEFAULT_PRIORITY,
        metadata: None,
        extra: yaml_serde::Mapping::new(),
        conformance: meka_base::skills::Conformance::default(),
        body_path: std::path::PathBuf::from("/tmp/SKILL.md"),
        root: std::path::PathBuf::from("/tmp"),
    };
    let index = meka_base::skills::SkillIndex {
        skills: vec![skill],
        skipped: vec![meka_base::skills::SkippedSkill {
            name: "broken".to_string(),
            reason: "missing YAML frontmatter".to_string(),
            root: std::path::PathBuf::from("/tmp"),
        }],
    };
    assert!(index.find("foo").is_some());
    assert!(index.find("bar").is_none());
    // The distinction the whole index exists for: a name that is absent and a name whose file
    // is unreadable are different answers, and only one of them is "no such skill".
    assert_eq!(
        index.skip_reason("broken"),
        Some("missing YAML frontmatter")
    );
    assert_eq!(index.skip_reason("bar"), None);
    assert!(index.find("broken").is_none());
}

#[test]
fn write_skill_helper() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(
        temp.path(),
        "test",
        "---\ndescription: x\nwhen_to_use: y\n---\nbody\n",
    );
    assert!(temp.path().join("test/SKILL.md").exists());
}

fn cache_at(temp: &tempfile::TempDir) -> Arc<SkillCache> {
    SkillCache::for_root(Some(temp.path().to_path_buf()))
}

/// A body-only write reaches a skill whose stored description exceeds the spec cap, and one
/// whose file is present but unparseable is told so rather than told it does not exist.
///
/// `SkillIndex` keeps loaded and skipped skills disjoint, so resolving the description above
/// the refusal gates would report an unparseable skill absent; and `parse_skill_definition`
/// only warns about an over-long description, so handing a stored one back to `write_skill`
/// unchanged would refuse the write over a field the call never mentioned.
#[tokio::test]
async fn a_body_only_write_survives_an_awkward_stored_description() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("skills");
    std::fs::create_dir_all(&root).expect("root");

    // Longer than the spec's cap, which discovery accepts with a warning.
    let long = "d".repeat(skills::MAX_DESCRIPTION_CHARS + 76);
    let dir = root.join("imported");
    std::fs::create_dir_all(&dir).expect("skill dir");
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: imported\ndescription: {long}\n---\n\nORIGINAL\n"),
    )
    .expect("write");

    let skills_cache = SkillCache::new(Some(root.clone()), Vec::new());
    let write = SkillWriteTool {
        skills: skills_cache.clone(),
    };

    let refined = run(
        &write,
        serde_json::json!({"name": "imported", "body": "REFINED"}),
    )
    .await;
    assert!(
        !refined.is_error,
        "a body-only write must not be refused over the description it is carrying: {}",
        refined.text_content()
    );
    let stored = std::fs::read_to_string(dir.join("SKILL.md")).expect("read back");
    assert!(
        stored.contains("REFINED"),
        "the body must have landed: {stored}"
    );

    // A present-but-unparseable skill is named for what it is.
    let broken = root.join("broken");
    std::fs::create_dir_all(&broken).expect("broken dir");
    std::fs::write(
        broken.join("SKILL.md"),
        "---\ndescription: [unclosed\n---\nBODY\n",
    )
    .expect("write");
    skills_cache.invalidate().await;

    let result = run(&write, serde_json::json!({"name": "broken", "body": "new"})).await;
    let message = result.text_content();
    assert!(
        !message.contains("does not exist") && !message.contains("is required to create it"),
        "a skill whose file is on disk must not be reported as absent: {message}"
    );
}

/// The tools report the skill file before and after, with its path, a delete with no after,
/// so every surface draws the change.
#[tokio::test]
async fn a_write_and_a_delete_report_the_file_before_and_after() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("skills");
    std::fs::create_dir_all(&root).expect("root");
    let skills = SkillCache::new(Some(root.clone()), Vec::new());
    let write = SkillWriteTool {
        skills: skills.clone(),
    };
    let change = |output: &ToolOutput| match output.frontend_metadata.clone() {
        Some(meka_base::frontend::ToolOutputMetadata::Diff {
            path,
            old_text,
            new_text,
        }) => (path, old_text, new_text),
        other => panic!("a change is reported: {other:?} {}", output.text_content()),
    };
    let file = root.join("demo").join("SKILL.md");

    let created = run(
        &write,
        serde_json::json!({"name": "demo", "description": "d", "body": "one"}),
    )
    .await;
    assert!(!created.is_error, "{}", created.text_content());
    let (path, old, new) = change(&created);
    assert_eq!(path.as_deref(), Some(file.as_path()));
    assert!(old.is_none(), "a create has no before");
    let new = new.expect("the file as written");
    assert_eq!(new, std::fs::read_to_string(&file).expect("read back"));

    let refined = run(&write, serde_json::json!({"name": "demo", "body": "two"})).await;
    assert!(!refined.is_error, "{}", refined.text_content());
    let (_, old, after) = change(&refined);
    assert_eq!(old.as_deref(), Some(new.as_str()));
    let after = after.expect("the file as rewritten");
    assert!(after.contains("two"), "{after}");

    let delete = SkillDeleteTool { skills };
    let deleted = run(&delete, serde_json::json!({"name": "demo"})).await;
    assert!(!deleted.is_error, "{}", deleted.text_content());
    let (path, old, new) = change(&deleted);
    assert_eq!(path.as_deref(), Some(file.as_path()));
    assert_eq!(old.as_deref(), Some(after.as_str()));
    assert!(new.is_none(), "a delete has no after");
}

/// A non-string `body` is refused, not read as "leave it alone": `as_str` would put
/// `body: ["a", "b"]` down the omit-to-keep path and report success while storing nothing the
/// caller sent.
#[tokio::test]
async fn a_non_string_body_is_refused_rather_than_treated_as_absent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("skills");
    std::fs::create_dir_all(&root).expect("root");
    let write = SkillWriteTool {
        skills: SkillCache::new(Some(root), Vec::new()),
    };

    let result = write
        .execute(
            serde_json::json!({
                "name": "listy",
                "description": "d",
                "body": ["line one", "line two"],
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let message = match result {
        Err(error) => error.to_string(),
        Ok(output) => output.text_content(),
    };
    assert!(
        message.contains("'body' must be a string"),
        "a list body must be refused by name: {message}"
    );
}

/// An omitted `description` keeps the stored one, and is refused when there is none to keep.
///
/// The only copy of a description an agent can see is the `[Skills]` index's, elided to 500
/// characters, so requiring the field would make a body-only refinement resend the elision.
#[tokio::test]
async fn omitting_a_skill_description_keeps_the_stored_one() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("skills");
    std::fs::create_dir_all(&root).expect("root");
    let skills = SkillCache::new(Some(root.clone()), Vec::new());
    let write = SkillWriteTool {
        skills: skills.clone(),
    };

    // Longer than the index elides to, which is the case that made the loss invisible.
    let long = format!("how to triage a build failure {}", "in detail ".repeat(90));
    let created = run(
        &write,
        serde_json::json!({"name": "triage", "description": long, "body": "FIRST"}),
    )
    .await;
    assert!(!created.is_error, "{}", created.text_content());

    let refined = run(
        &write,
        serde_json::json!({"name": "triage", "body": "SECOND"}),
    )
    .await;
    assert!(!refined.is_error, "{}", refined.text_content());

    let stored = skills.current().await;
    let skill = stored.find("triage").expect("still installed");
    assert_eq!(
        skill.description,
        meka_base::entry::normalize_description(&long),
        "refining the body must not rewrite the description"
    );

    // Nothing to keep: creating a skill still needs one, and the refusal says so.
    let missing = write
        .execute(
            serde_json::json!({"name": "brand-new", "body": "text"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let message = match missing {
        Err(error) => error.to_string(),
        Ok(output) => output.text_content(),
    };
    assert!(
        message.contains("description is required to create it"),
        "creating without a description must say which case this is: {message}"
    );
}

/// Both write doors refuse a skill that lives in a read-only extra root, and neither writes
/// anything anywhere as a side effect, which is the half worth a test.
#[tokio::test]
async fn write_and_delete_refuse_a_skill_from_a_read_only_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let native = temp.path().join("native");
    let shared = temp.path().join("shared");
    std::fs::create_dir_all(&native).expect("native");
    write_skill(
        &shared,
        "borrowed",
        "---\ndescription: theirs\n---\nTHEIR PROCEDURE\n",
    );
    let skills = SkillCache::new(Some(native.clone()), vec![shared.clone()]);

    let write = SkillWriteTool {
        skills: skills.clone(),
    };
    let result = run(
        &write,
        serde_json::json!({"name": "borrowed", "description": "mine", "body": "MINE"}),
    )
    .await;
    assert!(result.is_error);
    assert!(
        result.text_content().contains("does not write to"),
        "{}",
        result.text_content()
    );

    let delete = SkillDeleteTool {
        skills: skills.clone(),
    };
    let result = run(&delete, serde_json::json!({"name": "borrowed"})).await;
    assert!(result.is_error);
    assert!(result.text_content().contains("does not write to"));

    // Neither refusal touched the foreign file, and neither created a shadow copy.
    assert!(
        std::fs::read_to_string(shared.join("borrowed/SKILL.md"))
            .expect("still there")
            .contains("THEIR PROCEDURE")
    );
    assert!(
        !native.join("borrowed").exists(),
        "a shadowing copy must not be created in Meka's own root"
    );

    // A name Meka does own is unaffected.
    let result = run(
        &write,
        serde_json::json!({"name": "ours", "description": "d", "body": "b"}),
    )
    .await;
    assert!(!result.is_error, "{}", result.text_content());
}

/// The read-only rule covers a foreign skill whose `SKILL.md` does not parse, and the refusal
/// sends the reader to the file rather than to a command that cannot reach it.
///
/// Compared against the loaded skills alone, an unparseable file in an `additional_directories`
/// root is a name nothing has an opinion about and gets shadowed silently, the worst case
/// to shadow since the original is then reported nowhere; and `meka skill remove` answers
/// "not found" for a file Meka does not own.
#[tokio::test]
async fn a_broken_skill_in_a_read_only_root_is_neither_shadowed_nor_misdirected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let native = temp.path().join("native");
    let shared = temp.path().join("shared");
    std::fs::create_dir_all(&native).expect("native");
    write_skill(
        &shared,
        "wrecked",
        "---\ndescription: [unclosed\n---\nTHEIRS\n",
    );
    let skills = SkillCache::new(Some(native.clone()), vec![shared.clone()]);

    let write = SkillWriteTool {
        skills: skills.clone(),
    };
    let result = run(
        &write,
        serde_json::json!({"name": "wrecked", "description": "mine", "body": "MINE"}),
    )
    .await;
    assert!(result.is_error, "{}", result.text_content());
    let text = result.text_content();
    assert!(
        text.contains(&shared.join("wrecked").display().to_string()),
        "the refusal must name where the file is: {text}"
    );
    assert!(
        !text.contains("meka skill remove"),
        "that command cannot reach a read-only root: {text}"
    );
    assert!(
        !native.join("wrecked").exists(),
        "an unparseable foreign skill must not be shadowed either"
    );

    // A broken skill Meka *does* own still gets the remedy that works for it.
    write_skill(&native, "ours-wrecked", "no frontmatter\n");
    skills.invalidate().await;
    let result = run(
        &write,
        serde_json::json!({"name": "ours-wrecked", "description": "mine"}),
    )
    .await;
    assert!(result.is_error);
    assert!(
        result
            .text_content()
            .contains("meka skill remove ours-wrecked"),
        "{}",
        result.text_content()
    );
}

/// A name that loaded is writable, whatever a shadowed copy of it elsewhere looks like.
///
/// Roots merge first-wins and the skip list records every failure, so Meka's own working
/// `deploy` and a broken `deploy/` in a read-only root would put one name in both halves of
/// the index, and `reject_unreadable` answering from the skipped half alone would refuse every
/// write and delete of a skill plainly in the index.
#[tokio::test]
async fn a_skill_that_loaded_is_writable_though_a_broken_copy_shadows_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let native = temp.path().join("native");
    let shared = temp.path().join("shared");
    write_skill(
        &native,
        "deploy",
        "---\nname: deploy\ndescription: mine and working\n---\nMINE\n",
    );
    write_skill(
        &shared,
        "deploy",
        "---\ndescription: [unclosed\n---\nTHEIRS\n",
    );
    let skills = SkillCache::new(Some(native.clone()), vec![shared.clone()]);
    let index = skills.current().await;
    assert!(index.find("deploy").is_some(), "the native copy wins");
    assert_eq!(
        index.skip_reason("deploy"),
        None,
        "and the shadowed broken copy must not also claim the name"
    );

    let write = SkillWriteTool {
        skills: skills.clone(),
    };
    let result = run(
        &write,
        serde_json::json!({"name": "deploy", "description": "refined", "body": "MINE2"}),
    )
    .await;
    assert!(!result.is_error, "{}", result.text_content());
    assert!(
        std::fs::read_to_string(native.join("deploy/SKILL.md"))
            .expect("still there")
            .contains("MINE2"),
        "the write must land in Meka's own root"
    );
    assert!(
        std::fs::read_to_string(shared.join("deploy/SKILL.md"))
            .expect("still there")
            .contains("THEIRS"),
        "and must not touch the read-only one"
    );

    skills.invalidate().await;
    let delete = SkillDeleteTool {
        skills: skills.clone(),
    };
    let result = run(&delete, serde_json::json!({"name": "deploy"})).await;
    assert!(!result.is_error, "{}", result.text_content());
    assert!(!native.join("deploy").exists(), "removed from Meka's store");
    assert!(shared.join("deploy").exists(), "left alone elsewhere");
}

/// A skill whose file is unreadable is reported as unreadable, not as absent: collapsed into
/// "not found", a model handed a procedure with a typo in its frontmatter improvises its own
/// version.
#[tokio::test]
async fn read_says_a_broken_skill_is_broken_rather_than_missing() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(temp.path(), "broken", "no frontmatter at all\nKEEP ME\n");
    write_skill(temp.path(), "fine", "---\ndescription: d\n---\nbody\n");
    let skills = cache_at(&temp);

    let read = SkillReadTool {
        skills: skills.clone(),
    };
    let result = run(&read, serde_json::json!({"name": "broken"})).await;
    assert!(result.is_error);
    let text = result.text_content();
    assert!(
        text.contains("could not be read"),
        "reported as missing: {text}"
    );
    assert!(
        !text.contains("not found"),
        "a file that is right there is not 'not found': {text}"
    );
    // And the reason, which is the part the model can act on by telling the user.
    assert!(text.contains("frontmatter"), "{text}");

    // A name that really is absent still gets the plain answer, with the available list.
    let result = run(&read, serde_json::json!({"name": "absent"})).await;
    let text = result.text_content();
    assert!(text.contains("not found"), "{text}");
    assert!(text.contains("fine"), "{text}");
}

/// `skill_write` surfaces the store's refusal of a `metadata` it cannot record in, rather than
/// writing and then explaining to the model why the rank it asked for did not apply.
#[tokio::test]
async fn write_surfaces_the_refusal_of_a_metadata_it_cannot_record_in() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(
        temp.path(),
        "verbatim",
        "---\nname: verbatim\ndescription: original\nmetadata: none\n---\nBODY\n",
    );
    let skills = cache_at(&temp);
    let write = SkillWriteTool {
        skills: skills.clone(),
    };

    let error = write
        .execute(
            serde_json::json!({"name": "verbatim", "description": "refined", "priority": 1}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("must refuse rather than write and explain");
    assert!(error.to_string().contains("not a map"), "{error}");

    // The file is untouched, and an ordinary skill still reports the rank it was given.
    let result = run(
        &write,
        serde_json::json!({"name": "ordinary", "description": "d", "priority": 1}),
    )
    .await;
    assert!(
        result.text_content().contains("(priority 1)"),
        "{}",
        result.text_content()
    );
}

async fn run(tool: &dyn Tool, input: serde_json::Value) -> ToolOutput {
    tool.execute(
        input,
        crate::tools::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("tool should return Ok")
}

#[tokio::test]
async fn skill_write_creates_a_loadable_skill() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skills = cache_at(&temp);
    let write = SkillWriteTool {
        skills: skills.clone(),
    };

    let result = run(
        &write,
        serde_json::json!({
            "name": "triage",
            "description": "How to triage a build failure",
            "priority": 2,
            "body": "1. Read the log.\n2. Bisect.\n"
        }),
    )
    .await;
    assert!(!result.is_error, "{}", result.text_content());

    // Round-trips through discovery rather than just checking the bytes: what matters is that
    // the file this wrote is one the parser accepts, since a skill that fails to parse is
    // silently skipped and would look identical from the write side.
    let discovered = skills.current().await;
    let skill = discovered
        .skills
        .iter()
        .find(|skill| skill.name == "triage")
        .expect("written skill must be discoverable");
    assert_eq!(skill.description, "How to triage a build failure");
    assert_eq!(skill.priority, 2);
    assert_eq!(skill.author().as_deref(), Some(AGENT_AUTHOR));

    let read = SkillReadTool { skills };
    let body = run(&read, serde_json::json!({"name": "triage"}))
        .await
        .text_content();
    assert!(body.contains("1. Read the log."), "{}", body);
}

/// An omitted `body` is "leave it alone", not "make it empty". A call that only re-prioritizes
/// a skill is one the schema invites, and treating the absent field as an empty string would
/// delete the whole procedure on exactly that call.
#[tokio::test]
async fn skill_write_without_body_keeps_the_existing_one() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skills = cache_at(&temp);
    let write = SkillWriteTool {
        skills: skills.clone(),
    };

    run(
        &write,
        serde_json::json!({
            "name": "keep",
            "description": "first",
            "body": "PRECIOUS PROCEDURE"
        }),
    )
    .await;
    let result = run(
        &write,
        serde_json::json!({"name": "keep", "description": "second", "priority": 1}),
    )
    .await;
    assert!(result.text_content().contains("keeping the existing body"));

    let read = SkillReadTool {
        skills: skills.clone(),
    };
    let body = run(&read, serde_json::json!({"name": "keep"}))
        .await
        .text_content();
    assert!(body.contains("PRECIOUS PROCEDURE"), "{}", body);

    let discovered = skills.current().await;
    let skill = discovered
        .skills
        .iter()
        .find(|s| s.name == "keep")
        .expect("keep");
    assert_eq!(skill.description, "second");
    assert_eq!(skill.priority, 1);
}

#[tokio::test]
async fn skill_write_clears_the_body_on_an_explicit_empty_string() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skills = cache_at(&temp);
    let write = SkillWriteTool {
        skills: skills.clone(),
    };

    run(
        &write,
        serde_json::json!({"name": "clear", "description": "d", "body": "GONE"}),
    )
    .await;
    run(
        &write,
        serde_json::json!({"name": "clear", "description": "d", "body": ""}),
    )
    .await;

    let read = SkillReadTool { skills };
    let body = run(&read, serde_json::json!({"name": "clear"}))
        .await
        .text_content();
    assert!(!body.contains("GONE"), "{}", body);
    // Pinned, not merely "GONE is absent": a skill *is* its body, so an emptied one falls back
    // to a bare heading rather than leaving `skill_read` with only the directory header.
    assert!(body.contains("# clear"), "{}", body);
}

/// The name is joined onto the skills root, so this is the guard that keeps a read-permission
/// tool from writing anywhere on disk.
#[tokio::test]
async fn skill_write_rejects_a_traversing_name() {
    let temp = tempfile::tempdir().expect("tempdir");
    let write = SkillWriteTool {
        skills: cache_at(&temp),
    };
    let result = write
        .execute(
            serde_json::json!({"name": "../escape", "description": "d"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err(), "a traversing name must not reach the disk");
    assert!(
        !temp
            .path()
            .parent()
            .is_some_and(|p| p.join("escape").exists())
    );
}

/// Bundled files are part of a skill, so a delete that left them behind would produce a broken
/// half-skill that discovery keeps warning about.
#[tokio::test]
async fn skill_delete_removes_bundled_files_too() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(temp.path(), "bundled", "---\ndescription: x\n---\nbody\n");
    std::fs::write(temp.path().join("bundled/helper.sh"), "#!/bin/sh\n").expect("write helper");

    let delete = SkillDeleteTool {
        skills: cache_at(&temp),
    };
    let result = run(&delete, serde_json::json!({"name": "bundled"})).await;
    assert!(!result.is_error, "{}", result.text_content());
    assert!(!temp.path().join("bundled").exists());
}

#[tokio::test]
async fn skill_delete_reports_a_missing_skill() {
    let temp = tempfile::tempdir().expect("tempdir");
    let delete = SkillDeleteTool {
        skills: cache_at(&temp),
    };
    let result = run(&delete, serde_json::json!({"name": "absent"})).await;
    assert!(result.is_error);
    assert!(result.text_content().contains("not found"));
}

/// A directory whose `SKILL.md` does not parse is absent from every index, so "not found" is a
/// lie the user can disprove with `ls`. Both tools refuse it, and say which case it is.
#[tokio::test]
async fn both_tools_distinguish_a_broken_skill_from_a_missing_one() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(temp.path(), "broken", "no frontmatter at all\nKEEP ME\n");
    let skills = cache_at(&temp);

    let delete = SkillDeleteTool {
        skills: skills.clone(),
    };
    let result = run(&delete, serde_json::json!({"name": "broken"})).await;
    assert!(result.is_error);
    let text = result.text_content();
    assert!(text.contains("not a valid skill"), "{text}");
    assert!(!text.contains("not found"), "{text}");

    let write = SkillWriteTool { skills };
    let result = run(
        &write,
        serde_json::json!({"name": "broken", "description": "d", "body": "new"}),
    )
    .await;
    assert!(result.is_error);
    assert!(result.text_content().contains("not a valid skill"));

    assert!(
        std::fs::read_to_string(temp.path().join("broken/SKILL.md"))
            .expect("read")
            .contains("KEEP ME")
    );
}

/// Searching bodies is the whole point: a skill whose description says nothing about the term
/// is exactly the one the pushed index cannot help with.
#[tokio::test]
async fn skill_search_matches_bodies_not_just_descriptions() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(
        temp.path(),
        "deploy",
        "---\ndescription: Ship it\n---\nRun kubectl rollout status.\n",
    );
    write_skill(
        temp.path(),
        "unrelated",
        "---\ndescription: Something else\n---\nNothing to see.\n",
    );

    let search = SkillSearchTool {
        skills: cache_at(&temp),
    };
    let text = run(&search, serde_json::json!({"pattern": "kubectl"}))
        .await
        .text_content();
    assert!(text.contains("deploy:"), "{}", text);
    assert!(!text.contains("unrelated"), "{}", text);

    let text = run(&search, serde_json::json!({"pattern": "zzz-no-match"}))
        .await
        .text_content();
    assert!(text.contains("No skills matched"), "{}", text);
}

/// Priority arrives through three doors (frontmatter, CLI flag, this schema) and they do not
/// agree by accident: a number outside the range is clamped, but a non-number is refused
/// outright rather than silently becoming the default.
#[tokio::test]
async fn skill_write_clamps_a_wild_priority_and_refuses_a_non_number() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skills = cache_at(&temp);
    let write = SkillWriteTool {
        skills: skills.clone(),
    };

    for (name, given, expected) in [("low", -5, 0u8), ("high", 99, 9)] {
        run(
            &write,
            serde_json::json!({"name": name, "description": "d", "priority": given}),
        )
        .await;
        let found = skills.current().await;
        let skill = found
            .skills
            .iter()
            .find(|s| s.name == name)
            .expect(name)
            .clone();
        assert_eq!(skill.priority, expected, "{name}");
    }

    let result = write
        .execute(
            serde_json::json!({"name": "words", "description": "d", "priority": "high"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err(), "a non-number priority must not be guessed");
}

/// The tail matters as much as the matches: without it a truncated result reads as the whole
/// answer, which is the same failure the capped index exists to avoid.
#[tokio::test]
async fn skill_search_reports_when_it_stopped_early() {
    let temp = tempfile::tempdir().expect("tempdir");
    let body: String = (0..MAX_SEARCH_MATCHES + 20)
        .map(|index| format!("needle line {index}\n"))
        .collect();
    write_skill(
        temp.path(),
        "haystack",
        &format!("---\ndescription: x\n---\n{body}"),
    );

    let search = SkillSearchTool {
        skills: cache_at(&temp),
    };
    let text = run(&search, serde_json::json!({"pattern": "needle"}))
        .await
        .text_content();
    assert_eq!(
        text.lines().filter(|l| l.contains("needle")).count(),
        MAX_SEARCH_MATCHES
    );
    assert!(text.contains("narrow the pattern"), "{text}");
}

#[tokio::test]
async fn skill_search_rejects_an_invalid_regex() {
    let temp = tempfile::tempdir().expect("tempdir");
    let search = SkillSearchTool {
        skills: cache_at(&temp),
    };
    let result = search
        .execute(
            serde_json::json!({"pattern": "[unclosed"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err());
}

/// A rootless cache means "nowhere to write to", which is a different failure from an empty
/// store and has to say so rather than reporting success against a path that does not exist.
#[tokio::test]
async fn write_without_a_root_fails_with_a_reason() {
    let write = SkillWriteTool {
        skills: SkillCache::for_root(None),
    };
    let error = write
        .execute(
            serde_json::json!({"name": "x", "description": "d"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a rootless cache has nowhere to write");
    assert!(error.to_string().contains("disabled"), "{}", error);
}

/// An omitted priority keeps the one the skill already has, matching `PUT /v1/skills`: reading
/// the absence as the default would demote a prioritized skill every time the agent refined
/// its text, and priority decides which entries the index cap drops.
#[tokio::test]
async fn skill_write_keeps_an_omitted_priority() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skills = cache_at(&temp);
    let write = SkillWriteTool {
        skills: skills.clone(),
    };

    run(
        &write,
        serde_json::json!({"name": "ranked", "description": "first", "priority": 1}),
    )
    .await;
    let result = run(
        &write,
        serde_json::json!({"name": "ranked", "description": "refined"}),
    )
    .await;
    assert!(
        result.text_content().contains("(priority 1)"),
        "the confirmation must state what landed: {}",
        result.text_content()
    );

    let discovered = skills.current().await;
    let skill = discovered
        .skills
        .iter()
        .find(|skill| skill.name == "ranked")
        .expect("skill");
    assert_eq!(skill.priority, 1, "a refinement must not demote it");
    assert_eq!(skill.description, "refined");
}

/// `skill_edit` swaps one exact string, refuses an ambiguous one, replaces every occurrence
/// when asked, deletes with an empty replacement, anchors on the stored body rather than the
/// header `skill_read` shows, leaves the frontmatter alone, points at a near-miss name, and
/// reports the file before and after.
#[tokio::test]
async fn skill_edit_changes_the_body_in_place() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("skills");
    std::fs::create_dir_all(&root).expect("root");
    let skills = SkillCache::new(Some(root.clone()), Vec::new());
    let write = SkillWriteTool {
        skills: skills.clone(),
    };
    let edit = SkillEditTool {
        skills: skills.clone(),
    };
    let file = root.join("note").join("SKILL.md");
    let created = run(
        &write,
        serde_json::json!({
            "name": "note",
            "description": "a note",
            "priority": 2,
            "body": "alpha beta alpha"
        }),
    )
    .await;
    assert!(!created.is_error, "{}", created.text_content());

    let ambiguous = run(
        &edit,
        serde_json::json!({"name": "note", "old_string": "alpha", "new_string": "gamma"}),
    )
    .await;
    assert!(ambiguous.is_error, "{}", ambiguous.text_content());
    assert!(
        ambiguous.text_content().contains("matches 2 times"),
        "{}",
        ambiguous.text_content()
    );

    let all = run(
        &edit,
        serde_json::json!({
            "name": "note",
            "old_string": "alpha",
            "new_string": "gamma",
            "replace_all": true
        }),
    )
    .await;
    assert!(!all.is_error, "{}", all.text_content());
    assert!(
        all.text_content()
            .starts_with("Edited skill 'note': 2 occurrence(s)."),
        "{}",
        all.text_content()
    );
    assert!(
        all.text_content().contains("1 | gamma beta gamma"),
        "the snippet numbers the body's own first line as 1: {}",
        all.text_content()
    );
    match all.frontend_metadata.clone() {
        Some(meka_base::frontend::ToolOutputMetadata::Diff {
            path: Some(path),
            old_text: Some(old),
            new_text: Some(new),
        }) => {
            assert_eq!(path, file);
            assert!(old.ends_with("---\n\nalpha beta alpha\n"), "{old}");
            assert!(new.ends_with("---\n\ngamma beta gamma\n"), "{new}");
            assert_eq!(new, std::fs::read_to_string(&file).expect("read back"));
        }
        other => panic!("an edit reports the file before and after: {other:?}"),
    }
    let current = skills.current().await;
    let skill = current.find("note").expect("still listed");
    assert_eq!(skill.priority, 2, "an edit leaves the frontmatter alone");
    assert_eq!(skill.description, "a note");

    let deleted = run(
        &edit,
        serde_json::json!({"name": "note", "old_string": "beta ", "new_string": ""}),
    )
    .await;
    assert!(!deleted.is_error, "{}", deleted.text_content());
    let current = skills.current().await;
    let body = skills::load_skill_source(current.find("note").expect("listed"))
        .await
        .expect("body");
    // The blank line the renderer puts after the closing fence is part of the stored body.
    assert_eq!(body, "\ngamma gamma\n");

    // The line `skill_read` puts above the body is not in the file, so an anchor that quotes
    // it misses rather than matching something the write would then duplicate.
    let read = SkillReadTool {
        skills: skills.clone(),
    };
    let shown = run(&read, serde_json::json!({"name": "note"}))
        .await
        .text_content();
    let header = shown.lines().next().expect("a header line").to_string();
    assert!(header.starts_with("Base directory"), "{shown}");
    let missing = run(
        &edit,
        serde_json::json!({"name": "note", "old_string": header, "new_string": "x"}),
    )
    .await;
    assert!(
        missing.is_error
            && missing
                .text_content()
                .contains("not found in the body of skill 'note'"),
        "{}",
        missing.text_content()
    );

    let unknown = edit
        .execute(
            serde_json::json!({"name": "nots", "old_string": "a", "new_string": "b"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    match unknown {
        Err(MekaError::ToolExecution { message, .. }) => {
            assert!(message.contains("no skill named 'nots'"), "{message}");
            assert!(message.contains("note"), "{message}");
        }
        other => panic!("an unknown name is an error naming the near miss: {other:?}"),
    }
    let not_a_bool = edit
        .execute(
            serde_json::json!({
                "name": "note",
                "old_string": "a",
                "new_string": "b",
                "replace_all": "yes"
            }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(not_a_bool.is_err(), "a string replace_all is refused");
    assert_eq!(edit.required_permission(), Permission::Read);
}

/// The edit door applies the write rules: a skill from a read-only root is refused without
/// a shadow copy, a broken file is refused with its parse error rather than "not found", and
/// a traversing name is refused before anything is joined onto the root.
#[tokio::test]
async fn skill_edit_refuses_what_skill_write_refuses() {
    let temp = tempfile::tempdir().expect("tempdir");
    let native = temp.path().join("native");
    let shared = temp.path().join("shared");
    write_skill(
        &shared,
        "borrowed",
        "---\ndescription: theirs\n---\nTHEIR PROCEDURE\n",
    );
    write_skill(&native, "broken", "no frontmatter at all\nKEEP ME\n");
    let edit = SkillEditTool {
        skills: SkillCache::new(Some(native.clone()), vec![shared.clone()]),
    };

    let foreign = run(
        &edit,
        serde_json::json!({"name": "borrowed", "old_string": "THEIR", "new_string": "MY"}),
    )
    .await;
    assert!(foreign.is_error, "{}", foreign.text_content());
    assert!(
        foreign.text_content().contains("does not write to"),
        "{}",
        foreign.text_content()
    );
    assert!(
        std::fs::read_to_string(shared.join("borrowed/SKILL.md"))
            .expect("still there")
            .contains("THEIR PROCEDURE")
    );
    assert!(
        !native.join("borrowed").exists(),
        "a shadowing copy must not be created in Meka's own root"
    );

    let broken = run(
        &edit,
        serde_json::json!({"name": "broken", "old_string": "KEEP", "new_string": "DROP"}),
    )
    .await;
    assert!(broken.is_error, "{}", broken.text_content());
    assert!(
        broken.text_content().contains("not a valid skill"),
        "{}",
        broken.text_content()
    );
    assert!(!broken.text_content().contains("not found"));
    assert!(
        std::fs::read_to_string(native.join("broken/SKILL.md"))
            .expect("read")
            .contains("KEEP ME")
    );

    let traversing = edit
        .execute(
            serde_json::json!({"name": "../escape", "old_string": "a", "new_string": "b"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(
        traversing.is_err(),
        "a traversing name must not reach the disk"
    );
}

/// A hand-written `SKILL.md` with CRLF line endings: an LF anchor across a line break misses,
/// and the refusal names the cause, as `file_edit`'s does.
#[tokio::test]
async fn skill_edit_names_crlf_when_an_lf_anchor_misses() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_skill(
        temp.path(),
        "windows",
        "---\r\ndescription: d\r\n---\r\nline one\r\nline two\r\n",
    );
    let edit = SkillEditTool {
        skills: cache_at(&temp),
    };
    let missed = run(
        &edit,
        serde_json::json!({
            "name": "windows",
            "old_string": "line one\nline two",
            "new_string": "x"
        }),
    )
    .await;
    assert!(missed.is_error, "{}", missed.text_content());
    assert!(
        missed.text_content().contains("CRLF line endings"),
        "{}",
        missed.text_content()
    );
    let matched = run(
        &edit,
        serde_json::json!({
            "name": "windows",
            "old_string": "line one\r\nline two",
            "new_string": "one line"
        }),
    )
    .await;
    assert!(!matched.is_error, "{}", matched.text_content());
}
