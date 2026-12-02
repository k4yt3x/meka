//! The portable form of a session: the JSON envelope `meka session export` writes and `meka
//! session import` reads, and the planning that turns an archive back into rows.

use super::*;

/// On-wire format version for `meka session export --format json`. Bumped when the envelope shape
/// or the underlying [`meka_base::conversation::Event`] serialization changes, a field added or
/// taken away included: the reader takes this version's shape alone, and an older archive the
/// migration module knows is brought forward before it is read. `meka session import` refuses any
/// other version.
pub(crate) const SESSION_EXPORT_FORMAT_VERSION: u32 = 32;

/// [`SESSION_EXPORT_FORMAT_VERSION`], for a test above.
#[cfg(any(test, feature = "testing"))]
pub const SESSION_EXPORT_FORMAT_VERSION_FOR_TEST: u32 = SESSION_EXPORT_FORMAT_VERSION;
/// Decode an archive, refusing one written for another `format_version` before its shape is read.
///
/// The version is read on its own first, because a release that changes the shape also changes
/// the version, and an archive from one is better refused by the number that names the remedy
/// than by whichever field it spelled differently. [`plan_import`] checks the version again for a
/// caller that built the envelope itself.
pub fn parse_session_export(raw: &[u8]) -> meka_base::error::Result<SessionExport> {
    #[derive(serde::Deserialize)]
    struct Envelope {
        format_version: u32,
    }
    let invalid = |error: serde_json::Error| {
        MekaError::Usage(format!("invalid session export JSON: {error}"))
    };
    let envelope: Envelope = serde_json::from_slice(raw).map_err(invalid)?;
    if envelope.format_version == SESSION_EXPORT_FORMAT_VERSION {
        return serde_json::from_slice(raw).map_err(invalid);
    }
    // Only the migration module knows what an older Meka wrote, so this door hands the document
    // over and reads the answer: brought forward, or not a version it knows.
    let mut document: serde_json::Value = serde_json::from_slice(raw).map_err(invalid)?;
    if !super::migrations::bring_archive_forward(
        &mut document,
        u64::from(SESSION_EXPORT_FORMAT_VERSION),
    ) {
        return Err(unsupported_format_version(envelope.format_version));
    }
    let mut export: SessionExport = serde_json::from_value(document).map_err(invalid)?;
    export.brought_from = Some(u64::from(envelope.format_version));
    Ok(export)
}

/// Whether this build reads archives of `version` as they are.
fn check_format_version(version: u32) -> meka_base::error::Result<()> {
    if version != SESSION_EXPORT_FORMAT_VERSION {
        return Err(unsupported_format_version(version));
    }
    Ok(())
}

fn unsupported_format_version(version: u32) -> MekaError {
    MekaError::Usage(format!(
        "unsupported session export format_version {version} (this build supports \
         {SESSION_EXPORT_FORMAT_VERSION})"
    ))
}

/// Sessions one `POST /v1/sessions/import` will accept.
///
/// Enforced by the HTTP handler, not by [`plan_import`], because the reason for it is
/// contention-specific: `import_sessions` runs the whole tree in one closure on the process's
/// single SQLite connection, so every other in-flight request queues behind it. A one-shot
/// `meka session import` restoring its own backup has nothing to contend with, and refusing it
/// would mean a tree that exported fine cannot be restored.
pub const MAX_IMPORT_SESSIONS: usize = 1_000;
/// Root envelope for a JSON session export. Carries the session plus any sub-agent descendants as a
/// flat, root-first list; parent links are by original id and get remapped on import. Deliberately
/// secret-free: credentials live in separate global tables and the `token_id` fingerprint is
/// omitted.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct SessionExport {
    pub(crate) format_version: u32,
    pub(crate) meka_version: String,
    pub(crate) exported_at: String,
    pub(crate) root_session_id: String,
    /// Reachable from outside because `POST /v1/sessions/import` enforces
    /// [`MAX_IMPORT_SESSIONS`] on the parsed body before handing it to [`plan_import`]; see that
    /// constant for why the cap is the handler's and not the planner's.
    pub sessions: Vec<ExportedSession>,
    /// The bytes behind every image block in `sessions`, once each; empty when there are none.
    pub(crate) blobs: Vec<ExportedBlob>,
    /// The `format_version` an older archive was written at, for one [`parse_session_export`]
    /// brought forward: what the migration module settles a session's profile by against the
    /// importing installation ([`plan_import`]), which the archive's door cannot know. Never
    /// written.
    #[serde(skip)]
    pub(crate) brought_from: Option<u64>,
}
/// One image's bytes in an archive, under the content hash its blocks reference.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ExportedBlob {
    pub(crate) hash: String,
    pub(crate) media_type: String,
    /// The bytes, base64-encoded: the archive is JSON.
    pub(crate) data: String,
}
/// What this installation configures, which [`plan_import`] settles every imported session against.
///
/// A session runs on the profile its row names and files its memories under the project it names,
/// and an import is a door that writes such a row, so it answers to the same rule as every other:
/// each name is one this installation has, or the import is refused. `--profile` is the explicit
/// act that moves a session onto another profile; a project the archive names is added first.
///
/// The level and the approvals switch are this installation's to say as well, as a new session's
/// are, whatever the archive recorded. A directory the archive names is recorded where it is a
/// directory here, as one a client names is.
pub struct ImportInstallation<'a> {
    /// `--profile <name>`, when it was passed: every imported session takes it, whatever the
    /// archive recorded.
    pub selected: Option<&'a str>,
    /// This installation's default profile, which the migration module gives a session of an
    /// archive written before sessions recorded one, when no flag was passed: the only thing that
    /// can be known about such a session.
    pub default: Option<&'a str>,
    /// The profiles this installation configures, which every name written has to be among.
    /// `None` only where there is no installation to check against, which is the planner's own
    /// tests: `meka session import` refuses ahead of planning when `config.toml` cannot be read,
    /// and the HTTP server always holds a parsed one.
    pub configured:
        Option<&'a std::collections::BTreeMap<String, meka_base::config::ProfileConfig>>,
    /// The projects this installation's store has, which a project the archive records has to be
    /// among.
    pub projects: Vec<String>,
    /// The level a new session starts at on the importing run, which every root session the
    /// archive carries takes whatever it recorded, and which a sub-agent's row is held within.
    /// `--permission` is the explicit act for another level, as `--profile` is for the profile.
    pub permission: meka_base::permission::Permission,
    /// `[permissions].approvals`, which every imported session takes.
    pub approvals: bool,
    /// The rule every door that records a directory holds one to, answering its canonical
    /// spelling, or why it is not a directory here in words that follow the path; a directory it
    /// refuses is not recorded. Handed in because the module that defines it sits above the
    /// store.
    pub accept_directory: fn(&std::path::Path) -> std::result::Result<std::path::PathBuf, String>,
}
#[cfg(any(test, feature = "testing"))]
impl ImportInstallation<'static> {
    /// The planner with no installation behind it, for a test to state over what it is about:
    /// nothing selected, defaulted or configured, the `read` level with approvals off, and every
    /// directory taken as spelled.
    pub fn for_test() -> Self {
        Self {
            selected: None,
            default: None,
            configured: None,
            projects: Vec::new(),
            permission: meka_base::permission::Permission::Read,
            approvals: false,
            accept_directory: |directory| Ok(directory.to_path_buf()),
        }
    }
}
/// What [`plan_import`] settled: the sessions to write, the image bytes they reference, and the
/// id the archive's root was given.
pub struct ImportPlan {
    pub records: Vec<crate::ImportSessionRecord>,
    pub blobs: Vec<super::blobs::StoredBlob>,
    pub root_new_id: uuid::Uuid,
}
/// What a session's `capabilities_json` holds, on its row and in an archive: who answers its
/// prompts, named as the HTTP API's `capabilities` are, field for field. Read only whole, every
/// flag its client was given, as this build writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecordedAnswers {
    pub supports_reasoning_stream: bool,
    pub supports_permission_prompts: bool,
    pub answers_prompts_on_return: bool,
    pub supports_elicitation: bool,
}
impl RecordedAnswers {
    /// The answers `recorded` holds, or why they cannot be read.
    pub fn read(recorded: &str) -> serde_json::Result<Self> {
        serde_json::from_str(recorded)
    }
}
/// A session's answers as an archive carries them, written as this build writes them, or refused
/// naming the session when they cannot be read: stored as they are, every opening of the session
/// would read them as a client that declared nothing.
fn recorded_answers_in(session: &str, answers: &str) -> meka_base::error::Result<String> {
    let read = RecordedAnswers::read(answers).map_err(|error| {
        MekaError::Usage(format!(
            "session {session} in the archive records `capabilities_json` Meka cannot read: \
             {error}"
        ))
    })?;
    serde_json::to_string(&read).map_err(|error| {
        MekaError::Internal(format!(
            "failed to encode the answers of session {session}: {error}"
        ))
    })
}
/// One session of an archive. Every key the exporter writes, `null` included, is required on read:
/// an archive written before one existed is given it by the migration module as it is brought
/// forward, and one at this version that lacks it is no archive this build wrote.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ExportedSession {
    pub id: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) parent_id: Option<String>,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
    /// A string in the archive, a path in the struct, like `additional_workspace_directories`
    /// below.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) working_directory: Option<std::path::PathBuf>,
    /// The level the session ran at, as its one spelling; an archive naming anything else is
    /// refused at parse rather than written to a row no reader could resolve.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) permission: Option<meka_base::permission::Permission>,
    /// Whether calls above the level were submitted for approval.
    pub(crate) approvals: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) capabilities_json: Option<String>,
    /// The workspace beyond the working directory; empty for a single-directory session.
    pub(crate) additional_workspace_directories: Vec<std::path::PathBuf>,
    /// A sub-agent's spawn terms; `null` for a session nothing spawned.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) subagent_spec_json: Option<String>,
    /// The profile the session ran on, which [`plan_import`] holds to this installation's
    /// profiles, and refuses when it names none.
    pub(crate) profile: String,
    /// The project the session was on; absent for none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) project: String,
    /// The title a user set; absent when none was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    /// When the session was pinned; absent when it was not, restored as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pinned_at: Option<String>,
    pub(crate) stats: meka_base::stats::SessionStatsSnapshot,
    /// Every turn that began on the session, oldest first, as its rows record them.
    pub(crate) turns: Vec<ExportedTurn>,
    pub(crate) events: Vec<ExportedEvent>,
    pub(crate) scratchpad_entries: std::collections::BTreeMap<String, String>,
}
/// One event of an archive's session, its keys required on read as an [`ExportedSession`]'s are.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ExportedEvent {
    /// RFC 3339 timestamp the event row was persisted; preserved across import.
    pub(crate) at: String,
    pub(crate) event: meka_base::conversation::Event,
    /// The turn that added the row, one of the session's `turns`, or none.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) turn_id: Option<String>,
    /// For a copy a compaction kept, the position among the session's `events` of the one it
    /// copies, always an earlier one: history shows that one and the model reads this.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) copy_of: Option<usize>,
    /// For a copy a compaction kept, the turn that said it, one of the session's `turns`; absent
    /// for one whose row names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) said_turn_id: Option<String>,
    /// For a copy a compaction kept, when it was said; absent on every other event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) said_at: Option<String>,
    /// For a reply, what its provider said about it beside its content; absent on every other
    /// event and on a reply whose row holds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reply: Option<meka_base::conversation::ReplyRecord>,
}
/// A turn as its row records it: the stored names (`status`, `error_type`) rather than the API's
/// spellings, so an import writes the row back as it was. Its keys are required on read as an
/// [`ExportedSession`]'s are.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ExportedTurn {
    pub(crate) id: String,
    pub(crate) source: String,
    pub(crate) started_at: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) ended_at: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) status: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) stop_reason: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) error_type: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) detail: Option<String>,
    /// What a turn that failed on a refusal records in place of `detail`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) refusal: Option<meka_base::error::RecordedRefusal>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) cancel_reason: Option<String>,
    /// The profile that served the turn when it was not the session's own.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) profile: Option<String>,
    /// The permission level the turn ran under.
    pub(crate) permission: String,
    pub(crate) usage: meka_base::turn::TurnUsage,
}
impl From<meka_base::turn::TurnRecord> for ExportedTurn {
    fn from(turn: meka_base::turn::TurnRecord) -> Self {
        let (error_type, detail, refusal) = match turn.error {
            Some(error) => {
                let kind = Some(error.kind.name().to_string());
                match error.failure {
                    meka_base::error::RecordedFailure::Sentence(sentence) => {
                        (kind, Some(sentence), None)
                    }
                    meka_base::error::RecordedFailure::Refusal(refusal) => {
                        (kind, None, Some(refusal))
                    }
                }
            }
            None => (None, None, None),
        };
        Self {
            id: turn.id.to_string(),
            source: turn.source.name().to_string(),
            started_at: turn.started_at,
            ended_at: turn.ended_at,
            status: turn.status.map(|status| status.name().to_string()),
            stop_reason: turn
                .stop_reason
                .map(|stop_reason| stop_reason.name().to_string()),
            error_type,
            detail,
            refusal,
            cancel_reason: turn.reason.map(|reason| reason.name().to_string()),
            profile: turn.profile,
            permission: turn.permission.name().to_string(),
            usage: turn.usage,
        }
    }
}
/// Assemble the structured JSON export envelope for a session and every sub-agent descendant.
/// Per-event timestamps and cumulative stats are preserved; `token_id` is intentionally excluded.
pub async fn build_session_export(
    store: &Store,
    root: uuid::Uuid,
) -> meka_base::error::Result<SessionExport> {
    let tree = store.load_session_tree(root).await?;
    let mut sessions = Vec::with_capacity(tree.len());
    let mut referenced: Vec<String> = Vec::new();
    for meta in tree {
        let loaded = store.load_events_with_timestamps(meta.id).await?;
        let positions: std::collections::HashMap<i64, usize> = loaded
            .iter()
            .enumerate()
            .map(|(position, (stamp, _))| (stamp.id, position))
            .collect();
        let events: Vec<ExportedEvent> = loaded
            .into_iter()
            .map(|(stamp, event)| ExportedEvent {
                at: stamp.created_at,
                event,
                turn_id: stamp.turn_id.map(|id| id.to_string()),
                copy_of: stamp
                    .copy_of
                    .and_then(|original| positions.get(&original).copied()),
                said_turn_id: stamp
                    .said
                    .as_ref()
                    .and_then(|said| said.turn_id)
                    .map(|id| id.to_string()),
                said_at: stamp.said.map(|said| said.created_at),
                reply: stamp.reply,
            })
            .collect();
        let turns: Vec<ExportedTurn> = store
            .turn_store()
            .load_turns(meta.id)
            .await?
            .into_iter()
            .map(ExportedTurn::from)
            .collect();
        for exported in &events {
            for hash in super::blobs::blob_references(&exported.event) {
                if !referenced.contains(&hash) {
                    referenced.push(hash);
                }
            }
        }
        let scratchpad_entries = store
            .load_all_scratchpad_entries(meta.id)
            .await?
            .into_iter()
            .collect();
        let stats = store.load_session_stats(meta.id).await?;
        sessions.push(ExportedSession {
            id: meta.id.to_string(),
            parent_id: meta.parent_id.map(|id| id.to_string()),
            created_at: meta.created_at,
            updated_at: meta.updated_at,
            working_directory: meta.cwd,
            permission: meta.permission,
            approvals: meta.approvals,
            capabilities_json: meta.capabilities_json,
            additional_workspace_directories: meta.additional_roots,
            subagent_spec_json: meta.subagent_spec_json,
            profile: meta.profile,
            project: meta.project,
            title: meta.title,
            pinned_at: meta.pinned_at,
            stats,
            turns,
            events,
            scratchpad_entries,
        });
    }
    let blobs = store
        .load_blobs(referenced)
        .await?
        .into_iter()
        .map(|blob| ExportedBlob {
            hash: blob.hash,
            media_type: blob.media_type,
            data: {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.encode(&blob.bytes)
            },
        })
        .collect();
    Ok(SessionExport {
        format_version: SESSION_EXPORT_FORMAT_VERSION,
        meka_version: env!("CARGO_PKG_VERSION").to_string(),
        exported_at: store.clock().now().to_rfc3339(),
        root_session_id: root.to_string(),
        sessions,
        blobs,
        brought_from: None,
    })
}
/// An archive stamp as the store writes one: RFC 3339 in UTC, the shape every reader compares as
/// text, so an archive's `+05:00` or `Z` is converted here rather than misordered against the
/// store's own stamps. A stamp that is not RFC 3339 is refused.
fn utc_rfc3339(session: &str, what: &str, stamp: &mut String) -> meka_base::error::Result<()> {
    let parsed = chrono::DateTime::parse_from_rfc3339(stamp).map_err(|error| {
        meka_base::error::MekaError::Usage(format!(
            "session '{session}' carries a `{what}` that is not RFC 3339 ('{stamp}'): {error}"
        ))
    })?;
    *stamp = parsed.with_timezone(&chrono::Utc).to_rfc3339();
    Ok(())
}

/// Turn a deserialized [`SessionExport`] into the parents-first
/// [`crate::ImportSessionRecord`] list to persist, plus the freshly-minted root session
/// ID. Validates the format version, mints a new ID per session, and remaps parent links (a parent
/// pointing outside the exported set collapses to `None`, importing that session as a new root
/// session). Pure and I/O-free so the ID-remap and ordering are unit-testable.
pub fn plan_import(
    mut export: SessionExport,
    // How each session's profile and authority are settled, here rather than at the reader
    // because an import is where a session enters *this* installation.
    installation: ImportInstallation<'_>,
) -> meka_base::error::Result<ImportPlan> {
    check_format_version(export.format_version)?;
    if export.sessions.is_empty() {
        return Err(meka_base::error::MekaError::Usage(
            "session export contains no sessions".to_string(),
        ));
    }
    // Caught here rather than at the `sessions.id` primary key, which would surface a caller's
    // malformed envelope as an internal error.
    let mut seen = std::collections::HashSet::with_capacity(export.sessions.len());
    for session in &export.sessions {
        if !seen.insert(session.id.clone()) {
            return Err(meka_base::error::MekaError::Usage(format!(
                "session export contains duplicate id '{}'",
                session.id
            )));
        }
    }

    // A stamp Meka did not write is refused ahead of any row: every listing reads them back, and
    // a column cut from one has to be cut from a shape it knows.
    for session in &mut export.sessions {
        let id = session.id.clone();
        for (what, stamp) in [
            ("created_at", Some(&mut session.created_at)),
            ("updated_at", Some(&mut session.updated_at)),
            ("pinned_at", session.pinned_at.as_mut()),
        ] {
            if let Some(stamp) = stamp {
                utc_rfc3339(&id, what, stamp)?;
            }
        }
        for event in &mut session.events {
            utc_rfc3339(&id, "an event's `at`", &mut event.at)?;
            if let Some(said_at) = event.said_at.as_mut() {
                utc_rfc3339(&id, "an event's `said_at`", said_at)?;
            }
        }
    }

    let remap: std::collections::HashMap<String, uuid::Uuid> = export
        .sessions
        .iter()
        .map(|session| (session.id.clone(), uuid::Uuid::new_v4()))
        .collect();
    let root_new_id = remap.get(&export.root_session_id).copied().ok_or_else(|| {
        meka_base::error::MekaError::Usage(
            "root_session_id is not present in the sessions list".to_string(),
        )
    })?;

    let nodes: Vec<(String, Option<String>)> = export
        .sessions
        .iter()
        .map(|session| (session.id.clone(), session.parent_id.clone()))
        .collect();
    let order = parents_first_order(&nodes)?;

    // Checked once, ahead of any session being planned: a flag naming nothing moves nothing.
    if let (Some(name), Some(configured)) = (installation.selected, installation.configured) {
        meka_base::config::require_profile(name, configured).map_err(|refusal| {
            meka_base::error::MekaError::Usage(format!(
                "{refusal}; pass a configured name to `--profile`"
            ))
        })?;
    }

    // Decoded and checked against their hashes before any session is planned: a blob whose bytes
    // do not hash to the name its blocks reference would be served under a name it does not
    // deserve, by every reader that trusts the name.
    let mut blobs = Vec::with_capacity(export.blobs.len());
    for blob in export.blobs {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(blob.data.as_bytes())
            .map_err(|error| {
                meka_base::error::MekaError::Usage(format!(
                    "archive blob {} is not base64: {error}",
                    blob.hash
                ))
            })?;
        // Served back as the `Content-Type` of the blob route, so a label that is not an image
        // would have a client's browser render the bytes as whatever it names.
        if !meka_base::image::is_raster_media_type(&blob.media_type) {
            return Err(meka_base::error::MekaError::Usage(format!(
                "archive blob {} is labeled '{}', which is not an image type",
                blob.hash, blob.media_type
            )));
        }
        let actual = super::blobs::content_hash(&bytes);
        if actual != blob.hash {
            return Err(meka_base::error::MekaError::Usage(format!(
                "archive blob {} does not hash to its name (bytes hash to {actual})",
                blob.hash
            )));
        }
        blobs.push(super::blobs::StoredBlob {
            hash: blob.hash,
            media_type: blob.media_type,
            bytes,
        });
    }

    let brought_from = export.brought_from;
    let mut slots: Vec<Option<ExportedSession>> = export.sessions.into_iter().map(Some).collect();
    let mut records = Vec::with_capacity(order.len());
    for index in order {
        let session = slots.get_mut(index).and_then(Option::take).ok_or_else(|| {
            meka_base::error::MekaError::Usage(
                "duplicate session index while ordering import".to_string(),
            )
        })?;
        let new_id = remap.get(&session.id).copied().ok_or_else(|| {
            meka_base::error::MekaError::Usage(
                "internal error: session id missing from id remap".to_string(),
            )
        })?;
        let new_parent_id = session
            .parent_id
            .as_ref()
            .and_then(|parent| remap.get(parent).copied());
        // Turns take ids of their own, as sessions do, and the events that name them follow.
        let mut turn_ids: std::collections::HashMap<String, uuid::Uuid> =
            std::collections::HashMap::new();
        let mut turns = Vec::with_capacity(session.turns.len());
        for mut turn in session.turns {
            utc_rfc3339(&session.id, "a turn's started_at", &mut turn.started_at)?;
            if let Some(ended_at) = &mut turn.ended_at {
                utc_rfc3339(&session.id, "a turn's ended_at", ended_at)?;
            }
            if turn.source.parse::<meka_base::turn::TurnSource>().is_err() {
                return Err(meka_base::error::MekaError::Usage(format!(
                    "session {} in the archive records a turn source Meka does not know: '{}'",
                    session.id, turn.source
                )));
            }
            if turn
                .permission
                .parse::<meka_base::permission::Permission>()
                .is_err()
            {
                return Err(meka_base::error::MekaError::Usage(format!(
                    "session {} in the archive records a permission level Meka does not know: \
                     '{}'",
                    session.id, turn.permission
                )));
            }
            if let Some(reason) = &turn.cancel_reason
                && reason.parse::<meka_base::turn::CancelReason>().is_err()
            {
                return Err(meka_base::error::MekaError::Usage(format!(
                    "session {} in the archive records a cancel reason Meka does not know: \
                     '{reason}'",
                    session.id
                )));
            }
            if let Some(status) = &turn.status
                && status.parse::<meka_base::turn::TurnStatus>().is_err()
            {
                return Err(meka_base::error::MekaError::Usage(format!(
                    "session {} in the archive records a turn status Meka does not know: '{status}'",
                    session.id
                )));
            }
            if let Some(error_type) = &turn.error_type
                && meka_base::error::ErrorKind::from_name(error_type).is_none()
            {
                return Err(meka_base::error::MekaError::Usage(format!(
                    "session {} in the archive records an error type Meka does not know: \
                     '{error_type}'",
                    session.id
                )));
            }
            let new_turn = uuid::Uuid::new_v4();
            turn_ids.insert(
                std::mem::replace(&mut turn.id, new_turn.to_string()),
                new_turn,
            );
            turns.push(turn);
        }
        let mut events: Vec<crate::ImportedEvent> = Vec::with_capacity(session.events.len());
        // What the view the latest compaction replaced showed of each message row it held, by the
        // row's position: what a copy of that row may hold, whatever the view rewrote on the way.
        // `None` when that view cannot be replayed, a turn sweep having taken rows a repair in it
        // rewrote: a copy then stands for any message row the view was built from.
        let mut shown_before_boundary: Option<
            std::collections::HashSet<(usize, (String, String))>,
        > = Some(std::collections::HashSet::new());
        let mut replaced = 0..0;
        let mut since_boundary = 0;
        for event in session.events {
            if matches!(
                event.event,
                meka_base::conversation::Event::CompactBoundary { .. }
            ) {
                let window: Vec<(usize, meka_base::conversation::Event)> = events
                    .iter()
                    .enumerate()
                    .skip(since_boundary)
                    .map(|(position, earlier)| (position, earlier.event.clone()))
                    .collect();
                let view = meka_base::conversation::materialize_annotated(&window);
                replaced = since_boundary..events.len();
                shown_before_boundary = view.whole.then(|| {
                    view.messages
                        .iter()
                        .zip(&view.stamps)
                        .filter(|(_, position)| {
                            matches!(
                                events.get(**position).map(|earlier| &earlier.event),
                                Some(meka_base::conversation::Event::Append(_))
                            )
                        })
                        .filter_map(|(message, position)| {
                            match super::sessions::encode_message_for_db(message) {
                                Ok(held) => Some((*position, held)),
                                Err(_) => None,
                            }
                        })
                        .collect()
                });
                since_boundary = events.len();
            }
            let carried = |turn: Option<String>| -> meka_base::error::Result<Option<uuid::Uuid>> {
                match turn {
                    Some(old) => Ok(Some(turn_ids.get(&old).copied().ok_or_else(|| {
                        meka_base::error::MekaError::Usage(format!(
                            "session {} in the archive has an event naming turn '{old}', which \
                             the archive does not carry",
                            session.id
                        ))
                    })?)),
                    None => Ok(None),
                }
            };
            let turn = carried(event.turn_id)?;
            let said = match (event.said_turn_id, event.said_at) {
                (turn, Some(at))
                    if matches!(event.event, meka_base::conversation::Event::Append(_)) =>
                {
                    Some(crate::SaidStamp {
                        turn_id: carried(turn)?,
                        created_at: at,
                    })
                }
                (_, Some(_)) => {
                    return Err(meka_base::error::MekaError::Usage(format!(
                        "session {} in the archive has event {position} saying where it was said, \
                         which only a message does",
                        session.id,
                        position = events.len()
                    )));
                }
                (None, None) => None,
                (Some(_), None) => {
                    return Err(meka_base::error::MekaError::Usage(format!(
                        "session {} in the archive has event {position} naming the turn it was \
                         said in but not when",
                        session.id,
                        position = events.len()
                    )));
                }
            };
            // A link hides the copy from every history, so it is taken only in the shapes a
            // compaction writes: a message holding what an earlier row was shown as in the view
            // the latest compaction replaced, or repeating an earlier one word for word below a
            // boundary the original is above. On anything else it would hide what it names.
            if let Some(original) = event.copy_of {
                let stands_for = match (&event.event, &shown_before_boundary) {
                    (meka_base::conversation::Event::Append(message), Some(shown)) => {
                        super::sessions::encode_message_for_db(message)
                            .is_ok_and(|held| shown.contains(&(original, held)))
                    }
                    (meka_base::conversation::Event::Append(_), None) => {
                        replaced.contains(&original)
                            && matches!(
                                events.get(original).map(|earlier| &earlier.event),
                                Some(meka_base::conversation::Event::Append(_))
                            )
                    }
                    _ => false,
                };
                let repeats = |earlier: &meka_base::conversation::Event| {
                    matches!(
                        (earlier, &event.event),
                        (
                            meka_base::conversation::Event::Append(_),
                            meka_base::conversation::Event::Append(_)
                        )
                    ) && matches!(
                        (
                            super::sessions::encode_event_for_db(earlier),
                            super::sessions::encode_event_for_db(&event.event),
                        ),
                        (Ok(earlier), Ok(copy)) if earlier == copy
                    )
                };
                let copies_a_message = events
                    .get(original)
                    .is_some_and(|earlier: &crate::ImportedEvent| repeats(&earlier.event))
                    && events.iter().skip(original + 1).any(|between| {
                        matches!(
                            between.event,
                            meka_base::conversation::Event::CompactBoundary { .. }
                        )
                    });
                if !stands_for && !copies_a_message {
                    return Err(meka_base::error::MekaError::Usage(format!(
                        "session {} in the archive has event {position} copying event {original}, \
                         which is not an earlier message it repeats from before a compaction",
                        session.id,
                        position = events.len()
                    )));
                }
            }
            events.push(crate::ImportedEvent {
                at: event.at,
                event: event.event,
                turn_id: turn,
                copy_of: event.copy_of,
                said,
                reply: event.reply,
            });
        }
        // A sub-agent's row by the rule `Store::spawn_terms` reads one by. Its level is the
        // lower of what it recorded and this installation's, since a follow-up narrows a worker
        // and never widens it; a root's is this installation's, as a new session's is.
        let spawned = super::sessions::is_spawned(
            new_parent_id.is_some(),
            session.subagent_spec_json.is_some(),
        );
        let permission = match session.permission {
            Some(recorded) if spawned => recorded.greatest_within_both(installation.permission),
            _ => installation.permission,
        };
        let profile = match installation.selected {
            Some(name) => name.to_string(),
            // Refused rather than written: a row naming a profile this installation lacks, or
            // none, is a session every resume refuses, and a state no other door can produce.
            None => {
                let named = super::migrations::archive_profile_0_65(
                    brought_from,
                    &session.profile,
                    installation.default,
                );
                if named.is_empty() {
                    return Err(meka_base::error::MekaError::ImportNamesNoProfile);
                }
                if let Some(configured) = installation.configured {
                    meka_base::config::require_profile(&named, configured).map_err(|refusal| {
                        match refusal {
                            meka_base::error::MekaError::ProfileNotConfigured { name, known } => {
                                meka_base::error::MekaError::ImportNamesUnknownProfile {
                                    name,
                                    known,
                                }
                            }
                            other => other,
                        }
                    })?;
                }
                named
            }
        };
        // A directory this installation would refuse from a client is left out rather than
        // recorded: a row without a working directory opens where its host does.
        let accepted = |noun: &str, directory: &std::path::Path| match (installation
            .accept_directory)(
            directory
        ) {
            Ok(canonical) => Some(canonical),
            Err(reason) => {
                tracing::info!(
                    "session {id} in the archive is imported without its {noun} '{path}', \
                         which {reason}",
                    id = session.id,
                    path = directory.display()
                );
                None
            }
        };
        // Refused rather than written, as a profile is: a row naming a project this installation
        // lacks is a session every resume refuses by name.
        if !session.project.is_empty() && !installation.projects.contains(&session.project) {
            return Err(meka_base::error::MekaError::ImportNamesUnknownProject {
                name: session.project,
                known: installation.projects,
            });
        }
        records.push(crate::ImportSessionRecord {
            new_id,
            new_parent_id,
            created_at: session.created_at,
            cwd: session
                .working_directory
                .as_deref()
                .and_then(|directory| accepted("working directory", directory)),
            permission,
            approvals: installation.approvals,
            capabilities_json: session
                .capabilities_json
                .as_deref()
                .map(|answers| recorded_answers_in(&session.id, answers))
                .transpose()?,
            additional_roots: session
                .additional_workspace_directories
                .iter()
                .filter_map(|root| accepted("workspace directory", root))
                .collect(),
            subagent_spec_json: session.subagent_spec_json,
            profile,
            project: session.project,
            // Through the same acceptor every door that sets one uses, so an archive cannot
            // plant a title no `PATCH` could.
            title: match session.title.as_deref() {
                Some(title) => crate::normalize_title(title)?,
                None => None,
            },
            pinned_at: session.pinned_at,
            stats: session.stats,
            turns,
            events,
            scratchpad_entries: session.scratchpad_entries.into_iter().collect(),
        });
    }

    Ok(ImportPlan {
        records,
        blobs,
        root_new_id,
    })
}
/// Order sessions parents-first (a topological sort over `parent_id` edges, considering only
/// parents present in the set) so an importer can insert each session after its parent and satisfy
/// the `parent_session_id` foreign key. Returns indices into `nodes`. Errors on a cyclic
/// relationship. Sessions whose parent is absent from the set are treated as roots.
pub(crate) fn parents_first_order(
    nodes: &[(String, Option<String>)],
) -> meka_base::error::Result<Vec<usize>> {
    use std::collections::{HashMap, VecDeque};

    let index_of: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, (id, _))| (id.as_str(), index))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut indegree = vec![0usize; nodes.len()];
    for (index, (_, parent)) in nodes.iter().enumerate() {
        if let Some(parent) = parent
            && let Some(&parent_index) = index_of.get(parent.as_str())
            && let Some(siblings) = children.get_mut(parent_index)
            && let Some(count) = indegree.get_mut(index)
        {
            siblings.push(index);
            *count += 1;
        }
    }
    let mut queue: VecDeque<usize> = indegree
        .iter()
        .enumerate()
        .filter(|&(_, &count)| count == 0)
        .map(|(index, _)| index)
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(node) = queue.pop_front() {
        order.push(node);
        for &child in children.get(node).into_iter().flatten() {
            if let Some(count) = indegree.get_mut(child) {
                *count -= 1;
                if *count == 0 {
                    queue.push_back(child);
                }
            }
        }
    }
    if order.len() != nodes.len() {
        return Err(meka_base::error::MekaError::Usage(
            "session export has a cyclic parent relationship".to_string(),
        ));
    }
    Ok(order)
}

#[cfg(test)]
mod tests;

/// [`parents_first_order`], for a test above.
#[cfg(any(test, feature = "testing"))]
pub fn parents_first_order_for_test(
    nodes: &[(String, Option<String>)],
) -> meka_base::error::Result<Vec<usize>> {
    parents_first_order(nodes)
}

#[cfg(any(test, feature = "testing"))]
impl SessionExport {
    /// An archive of no session at `format_version`, for a test above of what a planner refuses.
    pub fn empty_for_test(format_version: u32) -> Self {
        Self {
            format_version,
            meka_version: "test".into(),
            exported_at: "now".into(),
            root_session_id: "r".into(),
            sessions: Vec::new(),
            blobs: Vec::new(),
            brought_from: None,
        }
    }

    /// The archive's format version, for a test above.
    pub fn format_version_for_test(&self) -> u32 {
        self.format_version
    }
}

#[cfg(any(test, feature = "testing"))]
impl ExportedSession {
    /// The project the session was on, for a test above.
    pub fn project_for_test(&self) -> &str {
        &self.project
    }
}

#[cfg(any(test, feature = "testing"))]
impl ExportedTurn {
    /// The profile the turn ran on, for a test above.
    pub fn profile_for_test(&self) -> Option<&str> {
        self.profile.as_deref()
    }
}
