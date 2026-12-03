use super::*;

/// The installation whose config directory is `temp`.
fn directories_over(temp: &tempfile::TempDir) -> meka_base::paths::Directories {
    meka_base::paths::Directories::new(Some(temp.path().to_path_buf()), None)
}

/// The skills door of a process for a command over the installation whose config directory is
/// `temp`.
async fn skills_over(temp: &tempfile::TempDir) -> Skills {
    let (runtime, _) = crate::cli::tests::commands_runtime_over(temp.path(), "").await;
    runtime.skills()
}

fn add_args<'a>(name: &'a str, description: &'a str) -> AddArgs<'a> {
    AddArgs {
        name,
        description: Some(description),
        priority: None,
        metadata: &[],
        from_file: None,
        force: false,
        edit: false,
    }
}

#[tokio::test]
async fn run_add_then_discover_round_trip() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    run_add(&skills_over(&temp).await, add_args("demo", "demo desc"))
        .await
        .expect("add");

    let skills = skills::discover_skills_in_roots(&directories.skill_roots(&[]));
    assert_eq!(skills.skills.len(), 1);
    let skill = &skills.skills[0];
    assert_eq!(skill.name, "demo");
    assert_eq!(skill.description, "demo desc");
}

#[tokio::test]
async fn run_add_with_metadata_round_trips() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let pairs = [
        "version=1.0".to_string(),
        "author=John Doe <john.doe@example.com>".to_string(),
    ];
    let mut args = add_args("sourced", "a sourced skill");
    args.metadata = &pairs;
    run_add(&skills_over(&temp).await, args).await.expect("add");

    let skill = skills::require_skill("sourced", &directories.skill_roots(&[])).expect("found");
    assert_eq!(skill.version().as_deref(), Some("1.0"));
    assert_eq!(
        skill.author().as_deref(),
        Some("John Doe <john.doe@example.com>")
    );
}

#[tokio::test]
async fn run_add_from_file_copies_verbatim() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let template = temp.path().join("template.md");
    let body = "---\nname: tpl\ndescription: tpl desc\n---\n# Templated\n\nbody.\n";
    std::fs::write(&template, body).expect("write template");

    let args = AddArgs {
        name: "tpl",
        description: None,
        priority: None,
        metadata: &[],
        from_file: Some(&template),
        force: false,
        edit: false,
    };
    run_add(&skills_over(&temp).await, args)
        .await
        .expect("from-file add");

    let skills = skills::discover_skills_in_roots(&directories.skill_roots(&[]));
    assert_eq!(skills.skills.len(), 1);
    assert_eq!(skills.skills[0].description, "tpl desc");
}

#[tokio::test]
async fn run_add_from_file_rejects_with_description_flag() {
    let temp = tempfile::tempdir().expect("tempdir");

    let template = temp.path().join("template.md");
    std::fs::write(&template, "---\ndescription: x\n---\n").expect("write");

    let args = AddArgs {
        name: "tpl",
        description: Some("collides"),
        priority: None,
        metadata: &[],
        from_file: Some(&template),
        force: false,
        edit: false,
    };
    let err = run_add(&skills_over(&temp).await, args)
        .await
        .expect_err("should reject");
    assert!(format!("{err}").contains("cannot be combined"));
}

#[tokio::test]
async fn run_add_requires_description_without_from_file() {
    let temp = tempfile::tempdir().expect("tempdir");

    let args = AddArgs {
        name: "needs",
        description: None,
        priority: None,
        metadata: &[],
        from_file: None,
        force: false,
        edit: false,
    };
    let err = run_add(&skills_over(&temp).await, args)
        .await
        .expect_err("should reject");
    assert!(format!("{err}").contains("is required"));
}

/// The listing goes to stdout so it can be piped, so its columns are fixed: `External` is
/// present and boolean whether or not any skill is external, and `--paths` is the only thing
/// that changes the shape.
#[test]
fn the_listing_reports_external_skills_without_changing_shape() {
    let native = std::path::PathBuf::from("/config/skills");
    let shared = std::path::PathBuf::from("/elsewhere/skills");
    let mine = sample_skill("mine", &native, "Jane Doe");
    let theirs = sample_skill("theirs", &shared, "someone else");

    // Native only: the column is still there, and every row says so.
    let narrow = render(std::slice::from_ref(&mine), Some(&native), false);
    assert!(narrow.contains("External"), "{narrow}");
    assert!(
        narrow
            .lines()
            .any(|line| line.starts_with("mine") && line.contains("  no  ")),
        "{narrow}"
    );
    assert!(
        !narrow.contains("Version") && !narrow.contains("Path"),
        "{narrow}"
    );

    // A skill from a read-only root is flagged, without the header changing.
    let mixed = render(&[mine, theirs.clone()], Some(&native), false);
    // Fields, not bytes: `format_table` pads to the widest cell, so adding a row legitimately
    // changes the spacing. What must not change is which columns exist, or in what order.
    assert_eq!(
        fields(&mixed),
        fields(&narrow),
        "the columns must not depend on what the store happens to hold"
    );
    assert!(
        mixed
            .lines()
            .any(|line| line.starts_with("theirs") && line.contains("  yes  ")),
        "{mixed}"
    );

    // `--paths` answers the question `External` raises, and `Description` stays last either
    // way.
    let with_paths = render(&[theirs], Some(&native), true);
    assert_eq!(
        fields(&with_paths),
        vec![
            "Name",
            "Author",
            "Priority",
            "External",
            "Path",
            "Description"
        ],
        "--paths adds exactly one column, and Description stays last"
    );
    // Joined rather than spelled, because the rendered path uses the host separator and the
    // literal only matches on Unix.
    let expected = std::path::Path::new("/elsewhere/skills").join("theirs");
    assert!(
        with_paths.contains(&expected.display().to_string()),
        "{with_paths}"
    );
}

/// `format_table` pads to the widest cell, so an untruncated author indents every other
/// column on every row. That is a layout bug, not merely a long cell.
#[test]
fn a_long_author_cannot_widen_the_whole_table() {
    let native = std::path::PathBuf::from("/config/skills");
    let long = "Anthropic (claude-security plugin), ported to Meka";
    let rendered = render(
        &[sample_skill("security-review", &native, long)],
        Some(&native),
        false,
    );

    assert!(
        !rendered.contains(long),
        "the author must be cut: {rendered}"
    );
    for line in rendered.lines() {
        assert!(
            meka_base::text::display_width(line) <= meka_base::text::TABLE_WIDTH,
            "a {}-char author widened the table to {}: {line}",
            long.chars().count(),
            meka_base::text::display_width(line)
        );
    }
}

/// A frontmatter key the file chose cannot overwrite a line Meka wrote: the file's own
/// `priority` and `body` arrive under `extra.`, beside the modeled ones rather than in place
/// of them.
#[test]
fn get_namespaces_every_key_the_file_chose() {
    let native = std::path::PathBuf::from("/config/skills");
    let mut skill = sample_skill("mine", &native, "Jane Doe");
    skill.extra.insert("priority".into(), 3.into());
    skill.extra.insert("body".into(), "forged".into());
    let labels: Vec<String> = get_fields(&skill, 12)
        .into_iter()
        .map(|(label, _)| label.into_owned())
        .collect();
    for label in ["priority", "body", "metadata.author"] {
        assert_eq!(
            labels
                .iter()
                .filter(|candidate| *candidate == label)
                .count(),
            1,
            "{labels:?}"
        );
    }
    assert!(labels.contains(&"extra.priority".to_string()), "{labels:?}");
    assert!(labels.contains(&"extra.body".to_string()), "{labels:?}");
}

fn sample_skill(name: &str, root: &Path, author: &str) -> skills::Skill {
    let mut map = yaml_serde::Mapping::new();
    map.insert("author".into(), author.into());
    map.insert("version".into(), "1.0".into());
    let metadata = Some(yaml_serde::Value::Mapping(map));
    skills::Skill {
        name: name.to_string(),
        source_dir: root.join(name),
        description: "What this skill is for.".to_string(),
        license: None,
        compatibility: None,
        allowed_tools: None,
        priority: meka_base::entry::DEFAULT_PRIORITY,
        metadata,

        extra: yaml_serde::Mapping::new(),
        conformance: skills::Conformance {
            declares_name: true,
            ..Default::default()
        },
        body_path: root.join(name).join("SKILL.md"),
        root: root.to_path_buf(),
    }
}

fn render(skills: &[skills::Skill], native_root: Option<&Path>, paths: bool) -> String {
    render_list(skills, native_root, paths)
}

/// The header's column names, with the padding that varies by content removed.
fn fields(table: &str) -> Vec<&str> {
    table
        .lines()
        .next()
        .expect("header")
        .split_whitespace()
        .collect()
}

/// The `--paths` column is a path, and a path's leaf is a directory name someone else chose.
///
/// Every other cell goes through the sanitizer, and were this one to skip it, a directory whose
/// name carries a newline would split its row in two, in a table this module's own docs
/// advertise as pipeable, which makes the extra line a fabricated record rather than a smudge.
#[test]
fn the_paths_column_cannot_fabricate_a_row() {
    let root = Path::new("/tmp/skills");
    let hostile = root.join("ok\nINJECTED  x  9  true");
    let mut skill = sample_skill("ok", root, "someone");
    skill.source_dir = hostile;

    let table = render(std::slice::from_ref(&skill), Some(root), true);
    assert_eq!(
        table.lines().count(),
        2,
        "one skill and one header is two lines: {table:?}"
    );
    assert!(!table.contains('\r'), "{table:?}");

    // The column is still there and still names the directory, minus what it cannot carry.
    assert!(table.contains("INJECTED"), "{table:?}");
}
