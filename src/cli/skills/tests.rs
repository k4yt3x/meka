use super::*;

/// The installation whose config directory is `temp`.
fn directories_over(temp: &tempfile::TempDir) -> meka_base::paths::Directories {
    meka_base::paths::Directories::new(Some(temp.path().to_path_buf()), None)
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

    run_add(
        add_args("demo", "demo desc"),
        &directories.skill_roots(&[]),
        &directories,
    )
    .await
    .expect("add");

    let skills = skills::discover_skills_in_roots(&directories.skill_roots(&[]));
    assert_eq!(skills.skills.len(), 1);
    let skill = &skills.skills[0];
    assert_eq!(skill.name, "demo");
    assert_eq!(skill.description, "demo desc");
}

/// `meka skill add` refuses an over-length description, like every other write door.
///
/// This path renders its own bytes and writes them directly rather than going through
/// `write_skill`, so it inherits none of that function's guards. Without the cap Meka's own
/// create command would author a skill the reference validator rejects on sight, and that
/// `skill_write` and `PUT /v1/skills` would have refused outright.
#[tokio::test]
async fn add_refuses_a_description_the_spec_rejects() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);
    let roots = directories.skill_roots(&[]);

    let boundary = "d".repeat(skills::MAX_DESCRIPTION_CHARS);
    run_add(add_args("atlimit", &boundary), &roots, &directories)
        .await
        .expect("the limit itself is allowed");

    let over = "d".repeat(skills::MAX_DESCRIPTION_CHARS + 1);
    let error = run_add(add_args("overlimit", &over), &roots, &directories)
        .await
        .expect_err("one character over must be refused");
    assert!(format!("{error}").contains("1025 characters"), "{error}");
    assert!(
        !temp.path().join("skills/overlimit").exists(),
        "a refused add must leave nothing behind"
    );

    // And through `--from-file`, which builds its bytes from a template rather than a flag.
    let template = temp.path().join("template.md");
    std::fs::write(
        &template,
        format!("---\nname: fromfile\ndescription: {over}\n---\n\nbody\n"),
    )
    .expect("write template");
    let mut args = add_args("fromfile", "");
    args.description = None;
    args.from_file = Some(&template);
    let error = run_add(args, &roots, &directories)
        .await
        .expect_err("--from-file must be held to the same rule");
    assert!(format!("{error}").contains("1025 characters"), "{error}");
}

/// `--from-file` may not install a skill whose `name` disagrees with its directory.
///
/// Refused by `parse_skill_definition`, which every write door goes through, rather than by a
/// rule of this command's own, which would be unreachable behind it. What this pins is that
/// `--from-file` (the one door that copies bytes instead of rendering `name:` from the
/// directory) is still held to it.
#[tokio::test]
async fn add_from_file_refuses_a_name_that_disagrees_with_the_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);
    let roots = directories.skill_roots(&[]);

    let template = temp.path().join("template.md");
    std::fs::write(
        &template,
        "---\nname: something-else\ndescription: A template.\n---\n\nbody\n",
    )
    .expect("write template");
    let mut args = add_args("fromfile", "");
    args.description = None;
    args.from_file = Some(&template);
    let error = run_add(args, &roots, &directories)
        .await
        .expect_err("must be refused");
    assert!(format!("{error}").contains("something-else"), "{error}");
    assert!(
        !temp.path().join("skills/fromfile").exists(),
        "a refused add must leave nothing behind"
    );

    // A template whose name agrees is fine, including one carrying a key the spec does not
    // define: preserving `when_to_use` is the point of the design, not a fault to refuse.
    for (name, body) in [
        ("agrees", "---\nname: agrees\ndescription: d\n---\n\nb\n"),
        (
            "extras",
            "---\nname: extras\ndescription: d\nwhen_to_use: whenever\n---\n\nb\n",
        ),
    ] {
        let path = temp.path().join(format!("{name}.md"));
        std::fs::write(&path, body).expect("write");
        let mut args = add_args(name, "");
        args.description = None;
        args.from_file = Some(&path);
        run_add(args, &roots, &directories)
            .await
            .unwrap_or_else(|error| panic!("'{name}' should be allowed: {error}"));
    }
}

/// `--from-file` may not install a skill that declares no `name` at all.
///
/// The spec makes `name` required, and every other write door satisfies that by construction:
/// they render `name:` from the directory. This one copies bytes, and Meka reads identity from
/// the directory, so a missing key cost nothing *here* and produced a file `skills-ref
/// validate` rejects for a missing required field. Meka's own store is the one place its
/// conformance claim has to hold.
#[tokio::test]
async fn add_from_file_refuses_a_file_that_declares_no_name() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);
    let roots = directories.skill_roots(&[]);

    let template = temp.path().join("template.md");
    std::fs::write(
        &template,
        "---\ndescription: A procedure with no declared name.\nwhen_to_use: whenever\n---\n\nb\n",
    )
    .expect("write template");
    let mut args = add_args("nameless", "");
    args.description = None;
    args.from_file = Some(&template);
    let error = run_add(args, &roots, &directories)
        .await
        .expect_err("must be refused");
    let message = format!("{error}");
    assert!(message.contains("declares no `name`"), "{message}");
    assert!(
        message.contains("name: nameless"),
        "the refusal must say what to add: {message}"
    );
    assert!(
        !temp.path().join("skills/nameless").exists(),
        "a refused add must leave nothing behind"
    );
}

#[tokio::test]
async fn run_add_rejects_existing_without_force() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    run_add(
        add_args("dup", "first"),
        &directories.skill_roots(&[]),
        &directories,
    )
    .await
    .expect("first add");
    let err = run_add(
        add_args("dup", "second"),
        &directories.skill_roots(&[]),
        &directories,
    )
    .await
    .expect_err("second add should fail");
    assert!(format!("{err}").contains("already exists"));
}

#[tokio::test]
async fn run_add_force_overwrites() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    run_add(
        add_args("over", "old"),
        &directories.skill_roots(&[]),
        &directories,
    )
    .await
    .expect("first add");
    let mut args = add_args("over", "new");
    args.force = true;
    run_add(args, &directories.skill_roots(&[]), &directories)
        .await
        .expect("force overwrite");

    let skills = skills::discover_skills_in_roots(&directories.skill_roots(&[]));
    assert_eq!(skills.skills.len(), 1);
    assert_eq!(skills.skills[0].description, "new");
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
    run_add(args, &directories.skill_roots(&[]), &directories)
        .await
        .expect("add");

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
    run_add(args, &directories.skill_roots(&[]), &directories)
        .await
        .expect("from-file add");

    let skills = skills::discover_skills_in_roots(&directories.skill_roots(&[]));
    assert_eq!(skills.skills.len(), 1);
    assert_eq!(skills.skills[0].description, "tpl desc");
}

#[tokio::test]
async fn run_add_from_file_rejects_with_description_flag() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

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
    let err = run_add(args, &directories.skill_roots(&[]), &directories)
        .await
        .expect_err("should reject");
    assert!(format!("{err}").contains("cannot be combined"));
}

#[tokio::test]
async fn run_add_requires_description_without_from_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let args = AddArgs {
        name: "needs",
        description: None,
        priority: None,
        metadata: &[],
        from_file: None,
        force: false,
        edit: false,
    };
    let err = run_add(args, &directories.skill_roots(&[]), &directories)
        .await
        .expect_err("should reject");
    assert!(format!("{err}").contains("is required"));
}

/// A refused `--force` must leave the existing skill alone.
///
/// `--force` deletes the whole directory, bundled files included. Validating after that meant a
/// rejected write destroyed a skill that was fine a moment earlier and wrote nothing in its
/// place: the user was left with an empty directory and an error.
#[tokio::test]
async fn a_refused_force_add_leaves_the_existing_skill_intact() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    run_add(
        add_args("precious", "a precious procedure"),
        &directories.skill_roots(&[]),
        &directories,
    )
    .await
    .expect("seed");
    let dir = directories
        .skills_dir()
        .expect("skills dir")
        .join("precious");
    std::fs::create_dir_all(dir.join("scripts")).expect("mkdir");
    std::fs::write(dir.join("scripts/helper.sh"), "#!/bin/sh\n").expect("bundled file");

    // A `--from-file` whose contents are not a skill: the guard must fire.
    let template = temp.path().join("broken.md");
    std::fs::write(&template, "not a skill\n").expect("write");
    let args = AddArgs {
        name: "precious",
        description: None,
        priority: None,
        metadata: &[],
        from_file: Some(&template),
        force: true,
        edit: false,
    };
    let error = run_add(args, &directories.skill_roots(&[]), &directories)
        .await
        .expect_err("must refuse");
    assert!(
        format!("{error}").contains("would not parse back"),
        "{error}"
    );

    // Everything the skill had is still there.
    let skill = skills::require_skill("precious", &directories.skill_roots(&[]))
        .expect("the skill must still exist");
    assert_eq!(skill.description, "a precious procedure");
    assert!(
        dir.join("scripts/helper.sh").exists(),
        "a bundled file was destroyed by a write that never happened"
    );
}

/// The whole point of the check/mutate split: every refusal has to fire before anything is
/// destroyed. The case-collision check was the second guard found sitting below the delete, so
/// this covers the ordering itself rather than one guard.
#[tokio::test]
async fn every_force_refusal_leaves_the_existing_skill_intact() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);
    let roots = directories.skill_roots(&[]);

    run_add(
        add_args("deploy", "a precious deployment procedure"),
        &roots,
        &directories,
    )
    .await
    .expect("seed");
    let dir = directories.skills_dir().expect("skills dir").join("deploy");
    std::fs::create_dir_all(dir.join("scripts")).expect("mkdir");
    std::fs::write(dir.join("scripts/helper.sh"), "#!/bin/sh\n").expect("bundled file");

    // A directory differing only by case: `check_case_collision` refuses, and must do so before
    // the delete runs.
    //
    // Only representable on a case-sensitive filesystem. Windows and a default macOS volume
    // fold the two names onto one directory, so `create_dir_all` would silently reopen the
    // skill's own directory and the `SKILL.md` written below would overwrite the very file this
    // test asserts survives, a fixture that destroys its own subject and then fails on the
    // missing refusal. Probed rather than `cfg!`-gated, because the answer is a property of the
    // volume rather than of the operating system.
    let case_sensitive = {
        let probe = temp.path().join("Case-Sensitivity-Probe");
        std::fs::create_dir_all(&probe).expect("probe dir");
        !temp.path().join("case-sensitivity-probe").exists()
    };
    if case_sensitive {
        let collides = dir.with_file_name("Deploy");
        std::fs::create_dir_all(&collides).expect("mkdir");
        std::fs::write(
            collides.join("SKILL.md"),
            "---\nname: Deploy\ndescription: other\n---\nother\n",
        )
        .expect("seed");

        let mut args = add_args("deploy", "an updated procedure");
        args.force = true;
        let error = run_add(args, &roots, &directories)
            .await
            .expect_err("must refuse");
        assert!(format!("{error}").contains("only by case"), "{error}");
    }

    let skill =
        skills::require_skill("deploy", &roots).expect("the skill must survive its refusal");
    assert_eq!(skill.description, "a precious deployment procedure");
    assert!(
        dir.join("scripts/helper.sh").exists(),
        "a bundled file was destroyed by a write that never happened"
    );
}

/// `remove_dir_all` does not follow a link, so removing a symlinked entry loses the link and
/// keeps the target. The store functions refuse it; the CLI was the door that did not.
#[cfg(unix)]
#[tokio::test]
async fn the_cli_refuses_to_remove_or_replace_a_symlinked_skill() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);
    let roots = directories.skill_roots(&[]);

    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    let root = directories.skills_dir().expect("root");
    std::fs::create_dir_all(&root).expect("root");
    std::os::unix::fs::symlink(&outside, root.join("linked")).expect("symlink");

    let error = run_remove("linked", &roots, &directories)
        .await
        .expect_err("must refuse");
    assert!(format!("{error}").contains("symlink"), "{error}");
    assert!(root.join("linked").exists(), "the link was removed");

    let mut args = add_args("linked", "replacing a link");
    args.force = true;
    let error = run_add(args, &roots, &directories)
        .await
        .expect_err("must refuse");
    assert!(format!("{error}").contains("symlink"), "{error}");
    assert!(outside.is_dir(), "the link target must survive");
}

/// `meka skill remove` is a write door and refuses a read-only root like the others, rather
/// than reporting "not found" for a skill `meka skill list` just showed.
#[tokio::test]
async fn removing_a_skill_from_a_read_only_root_is_refused_with_its_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let shared = temp.path().join("shared");
    std::fs::create_dir_all(shared.join("borrowed")).expect("mkdir");
    std::fs::write(
        shared.join("borrowed/SKILL.md"),
        "---\nname: borrowed\ndescription: theirs\n---\nTHEIRS\n",
    )
    .expect("seed");
    let roots = directories.skill_roots(std::slice::from_ref(&shared));

    let error = run_remove("borrowed", &roots, &directories)
        .await
        .expect_err("must refuse a foreign skill");
    let message = format!("{error}");
    assert!(message.contains("does not write to"), "{message}");
    assert!(message.contains(&shared.display().to_string()), "{message}");
    assert!(
        shared.join("borrowed/SKILL.md").exists(),
        "the foreign file must survive"
    );
}

/// `meka skill add` must refuse a name that already resolves to a read-only root, and must do
/// so whether or not the file there parses.
///
/// Both halves were untested, and the second was wrong: the check read the *loaded* skills, so
/// a broken `SKILL.md` in an `additional_directories` root was a name nothing had an opinion
/// about. The add went through, Meka's own store won precedence forever after, and nothing
/// said a word, which is the worst case to shadow silently, because the original is not
/// reported anywhere either.
#[tokio::test]
async fn adding_over_a_read_only_root_is_refused_even_when_that_file_is_broken() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let shared = temp.path().join("shared");
    for (name, body) in [
        (
            "borrowed",
            "---\nname: borrowed\ndescription: theirs\n---\nTHEIRS\n",
        ),
        (
            "wrecked",
            "---\nname: wrecked\ndescription: [unclosed\n---\nTHEIRS\n",
        ),
    ] {
        std::fs::create_dir_all(shared.join(name)).expect("mkdir");
        std::fs::write(shared.join(name).join("SKILL.md"), body).expect("seed");
    }
    let roots = directories.skill_roots(std::slice::from_ref(&shared));

    for name in ["borrowed", "wrecked"] {
        let error = run_add(add_args(name, "mine"), &roots, &directories)
            .await
            .expect_err("must refuse to shadow a foreign skill");
        let message = format!("{error}");
        assert!(message.contains("does not write to"), "{name}: {message}");
        assert!(
            message.contains(&shared.join(name).display().to_string()),
            "the refusal must name where the file actually is: {message}"
        );
        assert!(
            !temp.path().join("skills").join(name).exists(),
            "{name}: nothing may be created in Meka's own store"
        );
    }
}

/// The same rule on the delete door, for a foreign file that does not parse.
///
/// `run_remove` compared against the loaded skills too, so this answered "not found at
/// <Meka's own store>", pointing at a directory that was never the one holding the file.
#[tokio::test]
async fn removing_a_broken_skill_in_a_read_only_root_names_where_it_lives() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let shared = temp.path().join("shared");
    std::fs::create_dir_all(shared.join("wrecked")).expect("mkdir");
    std::fs::write(
        shared.join("wrecked/SKILL.md"),
        "---\nname: wrecked\ndescription: [unclosed\n---\nTHEIRS\n",
    )
    .expect("seed");
    let roots = directories.skill_roots(std::slice::from_ref(&shared));

    let message = format!(
        "{}",
        run_remove("wrecked", &roots, &directories)
            .await
            .expect_err("must refuse a foreign skill")
    );
    assert!(message.contains("remove it where it lives"), "{message}");
    assert!(
        message.contains(&shared.join("wrecked").display().to_string()),
        "{message}"
    );
    assert!(shared.join("wrecked/SKILL.md").exists());
}

/// `meka skill get` and `meka skill show` must not deny a skill the startup warning names.
///
/// Both went through one lookup that answered "no skill named 'x'" for a file that is sitting
/// in the store and merely will not parse, which is the reading a user reaches for straight
/// after seeing that file named on stderr.
#[tokio::test]
async fn showing_a_broken_skill_says_it_is_broken_rather_than_absent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let root = temp.path().join("skills");
    std::fs::create_dir_all(root.join("wrecked")).expect("mkdir");
    std::fs::write(
        root.join("wrecked/SKILL.md"),
        "---\nname: wrecked\ndescription: [unclosed\n---\nBODY\n",
    )
    .expect("seed");
    let roots = directories.skill_roots(&[]);

    let broken = format!(
        "{}",
        run_get("wrecked", &roots, crate::cli::OutputFormat::Plain).expect_err("must fail")
    );
    assert!(
        broken.contains("failed to load"),
        "a present-but-unparseable file must not read as absent: {broken}"
    );
    assert!(broken.contains("invalid frontmatter"), "{broken}");

    let absent = format!(
        "{}",
        run_show(
            "no-such-thing",
            &roots,
            crate::cli::OutputFormat::Plain,
            &directories
        )
        .await
        .expect_err("must fail")
    );
    assert_eq!(
        absent, "no skill named 'no-such-thing'",
        "a name nobody wrote still reads as absent"
    );
}

#[tokio::test]
async fn run_remove_deletes_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    run_add(
        add_args("gone", "x"),
        &directories.skill_roots(&[]),
        &directories,
    )
    .await
    .expect("add");
    assert_eq!(
        skills::discover_skills_in_roots(&directories.skill_roots(&[]))
            .skills
            .len(),
        1
    );

    run_remove("gone", &directories.skill_roots(&[]), &directories)
        .await
        .expect("remove");
    assert!(
        skills::discover_skills_in_roots(&directories.skill_roots(&[]))
            .skills
            .is_empty()
    );
}

#[tokio::test]
async fn run_remove_errors_on_missing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let err = run_remove("ghost", &directories.skill_roots(&[]), &directories)
        .await
        .expect_err("should error");
    assert!(format!("{err}").contains("no skill named"));
}

#[tokio::test]
async fn run_get_errors_on_missing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    let err = run_get(
        "ghost",
        &directories.skill_roots(&[]),
        crate::cli::OutputFormat::Plain,
    )
    .expect_err("should error");
    assert!(format!("{err}").contains("no skill named"));
}

#[tokio::test]
async fn run_show_renders_header_and_verbatim_body() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directories = directories_over(&temp);

    run_add(
        add_args("subst", "desc"),
        &directories.skill_roots(&[]),
        &directories,
    )
    .await
    .expect("add");

    let dir = directories.skills_dir().expect("skills dir").join("subst");
    let body = "---\ndescription: x\n---\nRun scripts/helper.sh\nLiteral ${MEKA_SKILL_DIR}\n";
    std::fs::write(dir.join("SKILL.md"), body).expect("rewrite");

    // run_show prints to stdout; exercise the loader directly, since capturing stdout in tests
    // is brittle.
    let skill = skills::require_skill("subst", &directories.skill_roots(&[])).expect("found");
    let rendered = skills::load_skill_body(&skill, directories.skills_dir().as_deref())
        .await
        .expect("load");
    // The header names the base directory; the body itself is untouched.
    assert!(rendered.contains(&dir.display().to_string()));
    assert!(rendered.contains("Run scripts/helper.sh"));
    assert!(rendered.contains("Literal ${MEKA_SKILL_DIR}"));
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
    // literal only matched on Unix.
    let expected = std::path::Path::new("/elsewhere/skills").join("theirs");
    assert!(
        with_paths.contains(&expected.display().to_string()),
        "{with_paths}"
    );
}

/// `format_table` pads to the widest cell, so an untruncated author indents every other
/// column on every row. This is the layout bug, not merely a long cell.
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
/// Every other cell went through the sanitizer and this one did not, so a directory whose name
/// carried a newline split its row in two, in a table this module's own docs advertise as
/// pipeable, which makes the extra line a fabricated record rather than a smudge.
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
