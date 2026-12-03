/// A set is large by its share of the window it rides in: what is nothing on a 1M-token
/// profile is a twentieth of a 128k one.
#[test]
fn a_set_is_large_by_its_share_of_the_window() {
    assert_eq!(large_share(8_449, 1_000_000), None);
    assert_eq!(large_share(8_449, 128_000), Some(6));
    assert_eq!(
        large_share(50_000, 1_000_000),
        None,
        "exactly the share is not past it"
    );
    assert_eq!(large_share(50_001, 1_000_000), Some(5));
    assert_eq!(large_share(1, 0), Some(100), "a window of nothing");
}

use super::*;

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).expect("write fixture");
}

#[test]
fn read_dir_concatenates_in_lexical_order() {
    let temp = tempfile::tempdir().expect("tempdir");
    write(temp.path(), "20-second.md", "second");
    write(temp.path(), "10-first.md", "first");
    write(temp.path(), "notes.txt", "ignored, not markdown");

    let found = read_dir(temp.path(), FileFilter::MarkdownOnly).expect("some");
    assert_eq!(found.text, "first\n\nsecond");
    match found.source {
        InstructionsSource::Files(paths) => {
            assert_eq!(paths.len(), 2, "only the *.md files contribute");
            assert!(paths[0].ends_with("10-first.md"));
        }
        other => panic!("expected Files, got {other:?}"),
    }
}

#[test]
fn read_dir_skips_blank_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    write(temp.path(), "10-real.md", "real content");
    write(temp.path(), "20-blank.md", "   \n\t\n");

    let found = read_dir(temp.path(), FileFilter::MarkdownOnly).expect("some");
    assert_eq!(found.text, "real content");
}

#[test]
fn read_dir_on_empty_directory_is_none() {
    let temp = tempfile::tempdir().expect("tempdir");
    assert!(read_dir(temp.path(), FileFilter::MarkdownOnly).is_none());
}

/// An explicitly named path failing quietly would leave the agent running without the guidance
/// the user believes they supplied, so it errors where discovery would shrug.
#[test]
fn read_explicit_errors_on_a_missing_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let missing = temp.path().join("nope.md");
    let error = read_explicit(&missing).expect_err("must not be silent");
    assert!(error.to_string().contains("nope.md"), "{error}");
}

#[test]
fn read_explicit_errors_on_an_empty_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    write(temp.path(), "empty.md", "  \n ");
    let error = read_explicit(&temp.path().join("empty.md")).expect_err("must not be silent");
    assert!(error.to_string().contains("empty"), "{error}");
}

/// A ConfigMap mounts as a directory of keys, so an explicit path has to accept one.
#[test]
fn read_explicit_accepts_a_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    write(temp.path(), "10-a.md", "alpha");
    write(temp.path(), "20-b.md", "beta");

    let found = read_explicit(temp.path()).expect("ok");
    assert_eq!(found.text, "alpha\n\nbeta");
}

/// A ConfigMap key is frequently just `instructions`, with no extension. Requiring one would
/// turn a naming choice made in someone else's YAML into a startup failure inside a pod.
#[test]
fn read_explicit_directory_takes_files_without_a_markdown_extension() {
    let temp = tempfile::tempdir().expect("tempdir");
    write(temp.path(), "instructions", "no extension here");

    assert_eq!(
        read_explicit(temp.path()).expect("ok").text,
        "no extension here"
    );
    // The conventional directory stays choosier: it shares the config directory with other
    // content, so a stray file there must not become instructions.
    assert!(read_dir(temp.path(), FileFilter::MarkdownOnly).is_none());
}

/// The shape Kubernetes actually produces: `..data` symlinked at a timestamped directory, and
/// one symlink per key beside it. The directories have to drop out without being listed.
#[test]
#[cfg(unix)]
fn read_explicit_handles_a_configmap_symlink_farm() {
    let temp = tempfile::tempdir().expect("tempdir");
    let versioned = temp.path().join("..2026_08_11_00_00_00.123456789");
    std::fs::create_dir(&versioned).expect("mkdir");
    std::fs::write(versioned.join("instructions.md"), "from the configmap").expect("write");
    std::os::unix::fs::symlink(&versioned, temp.path().join("..data")).expect("symlink data");
    std::os::unix::fs::symlink(
        versioned.join("instructions.md"),
        temp.path().join("instructions.md"),
    )
    .expect("symlink key");

    let found = read_explicit(temp.path()).expect("ok");
    assert_eq!(
        found.text, "from the configmap",
        "the key must be read exactly once, with the ..data directory skipped"
    );
}

#[test]
fn read_file_trims_and_reports_blank_as_none() {
    let temp = tempfile::tempdir().expect("tempdir");
    write(temp.path(), "padded.md", "\n\n  body  \n\n");
    assert_eq!(
        read_file(&temp.path().join("padded.md")).as_deref(),
        Some("body")
    );
    write(temp.path(), "blank.md", "\n\t ");
    assert!(read_file(&temp.path().join("blank.md")).is_none());
    assert!(read_file(&temp.path().join("absent.md")).is_none());
}

/// A relative entry is what the list is for: `AGENTS.md` names whichever project the session
/// is in. The directory is the session's, handed in, never the process's.
#[test]
fn listed_files_resolve_a_relative_entry_against_the_directory_and_keep_an_absolute_one() {
    let project = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    write(project.path(), "AGENTS.md", "project rules\n");
    write(elsewhere.path(), "site.md", "site rules");

    let entries = [PathBuf::from("AGENTS.md"), elsewhere.path().join("site.md")];
    let found = read_files(&entries, project.path()).expect("some");
    assert_eq!(found.text, "project rules\n\nsite rules");
    assert_eq!(
        found.source,
        InstructionsSource::Files(vec![
            project.path().join("AGENTS.md"),
            elsewhere.path().join("site.md"),
        ])
    );
}

/// Most directories have no `AGENTS.md`, so an absent entry is the ordinary case and reads as
/// nothing rather than as the refusal an explicitly named path gets.
#[test]
fn a_missing_listed_file_is_skipped() {
    let project = tempfile::tempdir().expect("tempdir");
    write(project.path(), "AGENTS.md", "project rules");
    let entries = [PathBuf::from("absent.md"), PathBuf::from("AGENTS.md")];
    assert_eq!(
        read_files(&entries, project.path()).expect("some").text,
        "project rules"
    );
    assert!(read_files(&[PathBuf::from("absent.md")], project.path()).is_none());
}

/// A listed directory is one the user named outright, so it takes any regular file, as the
/// path `MEKA_INSTRUCTIONS_FILE` names does.
#[test]
fn a_listed_directory_is_read_like_an_explicitly_named_one() {
    let project = tempfile::tempdir().expect("tempdir");
    let rules = project.path().join("rules");
    std::fs::create_dir(&rules).expect("mkdir");
    write(&rules, "20-style", "style");
    write(&rules, "10-scope.md", "scope");
    let found = read_files(&[PathBuf::from("rules")], project.path()).expect("some");
    assert_eq!(found.text, "scope\n\nstyle");
}

/// A file that is there but is not text warns and drops out, rather than putting bytes the
/// model cannot read into every request.
#[test]
fn a_listed_file_that_is_not_text_is_skipped() {
    let project = tempfile::tempdir().expect("tempdir");
    std::fs::write(project.path().join("AGENTS.md"), [0xff, 0xfe, 0xfd]).expect("write bytes");
    assert!(read_files(&[PathBuf::from("AGENTS.md")], project.path()).is_none());
}

/// A set is counted by the pieces it was read as: every file a directory contributed, one
/// for a flag or a variable, whose text arrives whole.
#[test]
fn a_set_counts_its_files_and_a_flag_as_one() {
    let temp = tempfile::tempdir().expect("tempdir");
    for name in ["00-style.md", "10-tools.md"] {
        std::fs::write(temp.path().join(name), "rule\n").expect("write");
    }
    let directory = read_explicit(temp.path()).expect("a directory of two");
    assert_eq!(directory.count(), 2);
    let one = read_explicit(&temp.path().join("00-style.md")).expect("one file");
    assert_eq!(one.count(), 1);
    let flag = resolve(
        &crate::config::StandingInstructions::Flag("be brief".to_string()),
        &Directories::new(None, None),
    )
    .expect("resolves")
    .expect("a flag is a set");
    assert_eq!(flag.count(), 1);
}

#[test]
fn join_puts_the_listed_files_after_the_standing_text() {
    let listed = || {
        Some(Instructions {
            text: "listed".to_string(),
            source: InstructionsSource::Files(Vec::new()),
        })
    };
    assert_eq!(
        join(Some("standing".to_string()), listed()).as_deref(),
        Some("standing\n\nlisted")
    );
    assert_eq!(
        join(Some("standing".to_string()), None).as_deref(),
        Some("standing")
    );
    assert_eq!(join(None, listed()).as_deref(), Some("listed"));
    assert_eq!(join(None, None), None);
}
