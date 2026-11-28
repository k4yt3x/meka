use base64::Engine as _;
use meka_base::skills::SkillCache;

use super::*;
use crate::host::{RewindWords, ScheduleWords, TaskWords};

/// A prompt's `usage` is what that turn spent, as its end carries it: each tier in its own field
/// and every tier in the total.
#[test]
fn a_prompt_s_usage_is_the_turn_s_own() {
    let usage = usage_of(&meka_base::turn::TurnUsage {
        input_tokens: 100,
        output_tokens: 30,
        cache_read_input_tokens: 4_000,
        ..Default::default()
    });
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.output_tokens, 30);
    assert_eq!(usage.cached_read_tokens, Some(4_000));
    assert_eq!(usage.total_tokens, 4_130);
}

/// A real PNG, because the payload has to survive a decode: a client's attachment goes through
/// the same [`meka_base::image::prepare_image_source`] door a tool result does.
fn tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]))
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("encode");
    out
}

#[tokio::test]
async fn decode_acp_image_passes_through_within_cap() {
    let data = base64::engine::general_purpose::STANDARD.encode(tiny_png());
    let image = ImageContent::new(data, "image/png".to_string());
    let source = decode_acp_image(&image).await.expect("decode");
    assert_eq!(source.media_type(), "image/png");
}

/// A client's attachment is refused for the same reason a `file_read` result is: forwarding
/// bytes that only look like a PNG lands the provider's rejection inside a committed message.
#[tokio::test]
async fn decode_acp_image_rejects_a_payload_that_does_not_decode() {
    let mut truncated = tiny_png();
    truncated.truncate(16);
    let data = base64::engine::general_purpose::STANDARD.encode(&truncated);
    let image = ImageContent::new(data, "image/png".to_string());
    let error = decode_acp_image(&image)
        .await
        .expect_err("should reject undecodable bytes");
    assert!(error.contains("decode"), "got: {error}");
}

#[tokio::test]
async fn decode_acp_image_rejects_oversized() {
    let raw = vec![0u8; meka_base::image::MAX_IMAGE_RAW_BYTES + 1];
    let data = base64::engine::general_purpose::STANDARD.encode(&raw);
    let image = ImageContent::new(data, "image/png".to_string());
    let error = decode_acp_image(&image)
        .await
        .expect_err("should reject oversized");
    assert!(error.contains("too large"), "got: {error}");
}

#[tokio::test]
async fn decode_acp_image_rejects_bad_base64() {
    let image = ImageContent::new("not%%%valid".to_string(), "image/png".to_string());
    assert!(decode_acp_image(&image).await.is_err());
}

#[test]
fn format_embedded_resource_text_inlines_contents() {
    let embedded = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
        agent_client_protocol::v1::schema::TextResourceContents::new(
            "fn main() {}",
            "file:///proj/src/main.rs",
        )
        .mime_type("text/x-rust".to_string()),
    ));
    let tag = format_embedded_resource(&embedded);
    assert_eq!(
        tag,
        "<resource uri=\"file:///proj/src/main.rs\" mime=\"text/x-rust\">fn main() {}</resource>"
    );
}

#[test]
fn format_embedded_resource_blob_emits_marker_without_payload() {
    let embedded = EmbeddedResource::new(EmbeddedResourceResource::BlobResourceContents(
        agent_client_protocol::v1::schema::BlobResourceContents::new(
            "QUJD",
            "file:///proj/logo.png",
        )
        .mime_type("image/png".to_string()),
    ));
    let tag = format_embedded_resource(&embedded);
    // The base64 payload must NOT be inlined; only a self-closing marker.
    assert_eq!(
        tag,
        "<resource uri=\"file:///proj/logo.png\" mime=\"image/png\" encoding=\"base64\"/>"
    );
    assert!(!tag.contains("QUJD"));
}

#[test]
fn embedded_resource_tag_survives_the_turn_message_shape() {
    // A `<resource>` tag is part of the user's prompt body. Stored beside the agent's own
    // context block, the words come back intact.
    let embedded = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
        agent_client_protocol::v1::schema::TextResourceContents::new("hello", "file:///note.txt"),
    ));
    let prompt_body = format!("see this\n{}", format_embedded_resource(&embedded));
    let message = meka_base::conversation::Message::user_turn(
        "<context>\n[Environment context]\n</context>",
        prompt_body.clone(),
        Vec::new(),
    );
    assert_eq!(message.text_content(), prompt_body);
}

/// What `parts` invoke among the skills `skills` holds, each skill's body read from its file.
async fn invocation_of(
    parts: &[meka_base::conversation::ContentBlock],
    skills: &Arc<SkillCache>,
) -> Result<Option<meka_base::conversation::ContentBlock>, SlashInvocationError> {
    invocation_in(
        parts,
        async || skills.current().await,
        async |skill: &meka_base::skills::Skill| {
            meka_base::skills::load_skill_body(skill, skills.root()).await
        },
    )
    .await
}

/// An ACP prompt of `text` alone, as the slash tests send one.
fn words(text: &str) -> Vec<meka_base::conversation::ContentBlock> {
    vec![meka_base::conversation::ContentBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    }]
}

/// A skill invoked with a file attached among the words takes the whole prompt: the model reads
/// the request with the file where it was attached, then the body, and a history shows the
/// words with the file as its mention.
#[tokio::test]
async fn an_invocation_takes_the_words_and_files_sent_with_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("demo");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: demo skill\n---\nthe method\n",
    )
    .expect("write SKILL.md");
    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));
    let parts = vec![
        meka_base::conversation::ContentBlock::Text {
            text: "/demo compare ".to_string(),
            provider_fields: None,
        },
        meka_base::conversation::ContentBlock::Resource {
            uri: "file:///a.rs".to_string(),
            name: "a.rs".to_string(),
            text: "<resource uri=\"file:///a.rs\">fn a() {}</resource>".to_string(),
        },
        meka_base::conversation::ContentBlock::Text {
            text: " with the old one".to_string(),
            provider_fields: None,
        },
    ];
    let Some(meka_base::conversation::ContentBlock::Invocation {
        directive, text, ..
    }) = invocation_of(&parts, &cache).await.expect("ok")
    else {
        panic!("a known skill is an invocation");
    };
    assert_eq!(directive, "compare @a.rs with the old one");
    let request = text.find("with the old one").expect("the request");
    assert!(
        text.find("fn a() {}").expect("the file") < request,
        "{text}"
    );
    assert!(
        request < text.find("the method").expect("the body"),
        "{text}"
    );

    // Two text blocks side by side are two lines, as the prompt's joined words read them.
    let split = vec![
        meka_base::conversation::ContentBlock::Text {
            text: "/demo fix".to_string(),
            provider_fields: None,
        },
        meka_base::conversation::ContentBlock::Text {
            text: "this".to_string(),
            provider_fields: None,
        },
    ];
    let Some(meka_base::conversation::ContentBlock::Invocation { directive, .. }) =
        invocation_of(&split, &cache).await.expect("ok")
    else {
        panic!("a known skill is an invocation");
    };
    assert_eq!(directive, "fix\nthis");
}

/// A local command followed by words is prose for the model, not a skill that is missing.
#[tokio::test]
async fn a_local_command_with_words_after_it_reaches_the_model() {
    let cache = SkillCache::for_root(None);
    let out = invocation_of(&words("/usage looks wrong, why?"), &cache)
        .await
        .expect("pass-through");
    assert_eq!(out, None);
}

/// A command whose words are read is a local command bare and with a shape of its words, which
/// it answers with what they ask; one that takes none is one alone on its line.
#[test]
fn a_shape_of_a_command_s_words_is_a_local_command() {
    for (prompt, name, words) in [
        ("/task", "task", Some(CommandWords::Task(TaskWords::List))),
        (
            "/task show 7f3a1c22",
            "task",
            Some(CommandWords::Task(TaskWords::Show("7f3a1c22".to_string()))),
        ),
        (
            "/task cancel all",
            "task",
            Some(CommandWords::Task(TaskWords::Cancel(None))),
        ),
        (
            "/schedule cancel 1a2b3c4d",
            "schedule",
            Some(CommandWords::Schedule(ScheduleWords::Cancel(
                "1a2b3c4d".to_string(),
            ))),
        ),
        ("/status", "status", None),
        ("/mcp", "mcp", None),
    ] {
        assert_eq!(
            local_command(prompt),
            Some(LocalCommand { name, words }),
            "{prompt}"
        );
    }
}

/// `/compact`'s words are its instructions whole, `/rewind`'s one word a count or none, and
/// `/export` a local command alone on its line.
#[test]
fn the_edits_of_the_session_are_local_commands_with_their_words() {
    for (prompt, name, words) in [
        (
            "/compact keep the decisions, drop the logs",
            "compact",
            Some(CommandWords::Compact(Some(
                "keep the decisions, drop the logs".to_string(),
            ))),
        ),
        ("/compact", "compact", Some(CommandWords::Compact(None))),
        (
            "/rewind 2",
            "rewind",
            Some(CommandWords::Rewind(RewindWords::Count(2))),
        ),
        (
            "/rewind two",
            "rewind",
            Some(CommandWords::Rewind(RewindWords::NotACount(
                "two".to_string(),
            ))),
        ),
        ("/export", "export", None),
    ] {
        assert_eq!(
            local_command(prompt),
            Some(LocalCommand { name, words }),
            "{prompt}"
        );
    }
}

/// Words after a command that are no shape of its words, or any words after a command that
/// takes none, leave the prompt to the model as it was sent.
#[tokio::test]
async fn words_that_are_no_shape_of_a_command_reach_the_model() {
    let cache = SkillCache::for_root(None);
    for prompt in [
        "/task what is running",
        "/task show a b",
        "/schedule showabc",
        "/status now",
        "/mcp login exa",
        "/rewind back two turns",
        "/export to my desktop",
    ] {
        assert_eq!(local_command(prompt), None, "{prompt}");
        let out = invocation_of(&words(prompt), &cache)
            .await
            .expect("pass-through");
        assert_eq!(out, None, "{prompt}");
    }
}

/// An editor is told of an input for a command whose words are read, the hint its help shows, and
/// of none for one that takes no words there: `/mcp` among them, whose words only the screen reads.
#[test]
fn only_a_command_whose_words_are_read_is_offered_with_an_input() {
    let SessionUpdate::AvailableCommandsUpdate(update) =
        available_commands(&meka_base::skills::SkillIndex::default())
    else {
        panic!("the palette is an available_commands_update");
    };
    let hints: Vec<(String, Option<String>)> = update
        .available_commands
        .iter()
        .map(|command| {
            let hint = command.input.as_ref().map(|input| match input {
                AvailableCommandInput::Unstructured(input) => input.hint.clone(),
                _ => panic!("an input Meka sends is unstructured"),
            });
            (command.name.clone(), hint)
        })
        .collect();
    let hint = |hint: &str| Some(hint.to_string());
    assert_eq!(hints, [
        ("compact".to_string(), hint("[instructions]")),
        ("rewind".to_string(), hint("[N]")),
        ("export".to_string(), None),
        ("schedule".to_string(), hint("[show|cancel <id>]")),
        ("task".to_string(), hint("[show|cancel <id>]")),
        ("mcp".to_string(), None),
        ("status".to_string(), None),
        ("usage".to_string(), None),
    ]);
}

#[tokio::test]
async fn a_prompt_that_opens_without_a_slash_invokes_nothing() {
    let cache = SkillCache::for_root(None);
    let out = invocation_of(&words("just a normal prompt"), &cache)
        .await
        .expect("ok");
    assert_eq!(out, None);
}

#[tokio::test]
async fn a_pasted_path_invokes_nothing() {
    // A pasted path like `/etc/hosts is a config file` has an invalid skill-name first token
    // (slash inside the name), so the helper must NOT touch it.
    let cache = SkillCache::for_root(None);
    let out = invocation_of(&words("/etc/hosts is the config file"), &cache)
        .await
        .expect("pass-through");
    assert_eq!(out, None);
}

#[tokio::test]
async fn a_double_slash_comment_invokes_nothing() {
    // `//foo` parses as name="/foo", which is invalid; pass through.
    let cache = SkillCache::for_root(None);
    let out = invocation_of(&words("//comment line"), &cache)
        .await
        .expect("pass-through");
    assert_eq!(out, None);
}

#[tokio::test]
async fn a_valid_name_no_skill_has_is_not_found() {
    // A clean `/<name>` shape with a syntactically valid skill name that isn't installed:
    // error, since the only realistic source of this shape is a typo'd palette pick.
    let cache = SkillCache::for_root(None);
    let err = invocation_of(&words("/nonexistent"), &cache)
        .await
        .expect_err("should error");
    assert!(
        matches!(err, SlashInvocationError::SkillNotFound(ref reason)
            if reason == "no skill named 'nonexistent'"),
        "an absent name reads as absent, not as an unreadable file: {err}"
    );
}

/// `/name` for a skill whose `SKILL.md` will not parse reports the file, not "unknown skill".
///
/// This is a person typing a name they know exists, so answering that it does not sends them
/// looking for something they already have.
#[tokio::test]
async fn a_skill_that_will_not_parse_is_reported_as_broken() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("wrecked");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: wrecked\ndescription: [unclosed\n---\nbody\n",
    )
    .expect("write skill");
    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));

    let err = invocation_of(&words("/wrecked"), &cache)
        .await
        .expect_err("should error");
    let message = err.to_string();
    assert!(
        message.contains("failed to load"),
        "a file that is right there is not an unknown skill: {message}"
    );
    assert!(message.contains("frontmatter"), "{message}");
}

/// A known skill becomes an invocation: the words typed with it kept apart as its directive,
/// and the text the model reads leading with them, then the body under its header.
#[tokio::test]
async fn a_known_skill_leads_with_the_words_typed_then_its_body() {
    // Drop a SKILL.md under a tempdir, point a fresh cache at it.
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("demo");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: demo skill\n---\nrun ls in scripts/\n",
    )
    .expect("write SKILL.md");

    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));
    let out = invocation_of(&words("/demo only fetch UK news"), &cache)
        .await
        .expect("ok");
    let Some(meka_base::conversation::ContentBlock::Invocation {
        kind,
        name,
        directive,
        text,
    }) = out
    else {
        panic!("a known skill is an invocation: {out:?}");
    };
    assert_eq!(kind, meka_base::conversation::InvocationKind::Skill);
    assert_eq!(name, "demo");
    assert_eq!(directive, "only fetch UK news");
    assert!(
        text.starts_with("only fetch UK news\n\n"),
        "extra context must lead: {text}"
    );
    assert!(
        text.contains("run ls in scripts/"),
        "body must be passed through verbatim: {text}"
    );
    assert!(
        text.contains("Base directory for this skill"),
        "skill_context_header must be present: {text}"
    );
}

#[tokio::test]
async fn a_known_skill_invoked_alone_has_only_its_body() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("ping");
    std::fs::create_dir_all(&skill_dir).expect("mkdir");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: ping\n---\npong\n",
    )
    .expect("write");

    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));
    let out = invocation_of(&words("/ping"), &cache).await.expect("ok");
    let Some(meka_base::conversation::ContentBlock::Invocation {
        directive, text, ..
    }) = out
    else {
        panic!("a known skill is an invocation: {out:?}");
    };
    // No `extra\n\n` prefix when the user passed only the skill name; the body stands alone.
    assert_eq!(directive, "");
    assert!(
        !text.starts_with("\n\n"),
        "bare /skill must not have a leading newline: {text:?}"
    );
    assert!(text.contains("pong"));
}
