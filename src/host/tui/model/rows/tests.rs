//! History drawn as the log is: each conversation of the page tests of `model/tests.rs` written
//! through the store of a runtime over a temporary installation, read back through the log's pages
//! (`load_page_above`, `load_page_below`) and through the runtime's history (`load_history_above`,
//! `load_history_below`), and the two drawings held equal, whole.

use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use meka_base::{
    checklist::{ChecklistItem, ChecklistStatus},
    clock::Clock,
    config::{CliOverrides, Environment, PromptPadding, ResolvedConfig, TurnEndFact},
    conversation::{
        CompactionRecord, ContentBlock, Event, InboxClass, Message, ReplyCut, ReplyRecord,
        ResultDisplay, Role, Stop, StopReason, ToolResultContent,
    },
    error::MekaError,
    frontend::FrontendEvent,
    image::ImageSource,
    paths::Directories,
    permission::Permission,
    turn::{CancelReason, TurnEnding, TurnSource, TurnStatus, TurnUsage},
};
use meka_store::{RecordedEvent, Store};
use uuid::Uuid;

use super::super::{Entry, Item, RanUnder, Settings, Transcript};
use crate::runtime::{
    event::RowPosition,
    history::HistoryEdge,
    process::{Runtime, RuntimeSettings, RuntimeSetup, Serves},
};

/// The installation's `config.toml`: one profile, which nothing here asks to answer.
const CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n";

/// One page read: the one above the window (from the opening row into an empty window) reaching
/// down to a position, or the one below it reaching up to a position.
#[derive(Debug, Clone, Copy)]
enum Read {
    Above(i64),
    Below(i64),
}

/// The whole log in one page.
const WHOLE: [Read; 1] = [Read::Above(0)];

/// A runtime over a temporary installation, and the session whose conversation a test writes
/// through the runtime's own store.
struct Fixture {
    _root: tempfile::TempDir,
    runtime: Runtime,
    store: Store,
    session: Uuid,
    /// The turns recorded so far, each opened ten minutes after the one before.
    turns: i64,
    /// The row the screen opened at, when a test wrote rows past it; else the log's end.
    opening: Option<i64>,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let config = root.path().join("config");
        let data = root.path().join("data");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::create_dir_all(&data).expect("the data directory");
        std::fs::write(config.join("config.toml"), CONFIG).expect("config.toml");
        let directories = Directories::new(Some(config), Some(data));
        let config = ResolvedConfig::resolve(
            CliOverrides::default(),
            &Environment::default(),
            &directories,
        );
        let runtime = Runtime::open(RuntimeSetup {
            config,
            clock: Clock::system(),
            serves: Serves::Nothing,
            settings: RuntimeSettings {
                idle_release: None,
                delete_when_idle: false,
                max_concurrent_turns: None,
                inbox_retry_ceiling: Duration::from_secs(60),
                reattach_grace: Duration::from_secs(30),
                shutdown_grace: Duration::from_secs(5),
                replay_events: 0,
                default_directory: None,
            },
            serving: None,
            item_error_text: None,
            item_reason_text: None,
            one_shot: false,
            mcp_without_servers: false,
            providers: None,
            tools: Vec::new(),
        })
        .await
        .expect("the runtime opens")
        .runtime;
        let store = runtime.store_for_test();
        let session = store.create_session(None, "mock").await.expect("a session");
        Self {
            _root: root,
            runtime,
            store,
            session,
            turns: 0,
            opening: None,
        }
    }

    /// Write `events` as rows of `turn`, in order; their positions.
    async fn write(&self, turn: Option<Uuid>, events: Vec<Event>) -> Vec<i64> {
        let mut positions = Vec::new();
        for event in events {
            positions.push(
                self.store
                    .save_event(self.session, &event, turn)
                    .await
                    .expect("the row is written"),
            );
        }
        positions
    }

    /// Write `message` as a reply of `turn` the provider said `record` about.
    async fn reply(&self, turn: Option<Uuid>, message: Message, record: ReplyRecord) {
        self.store
            .save_events_atomic(
                self.session,
                vec![RecordedEvent::reply(message, record)],
                turn,
            )
            .await
            .expect("the reply is written");
    }

    /// Write the repair a rewind writes, between turns.
    async fn rewind(&self, replaced_count: usize) {
        self.store
            .save_rewind(self.session, &Event::Repair {
                replaced_count,
                messages: Vec::new(),
            })
            .await
            .expect("the rewind is written");
    }

    /// Leave `rows` positions with no row, as a turn sweep leaves the rows it deleted.
    async fn gap(&self, rows: usize) {
        let filler: Vec<Event> = (0..rows).map(|_| said("swept")).collect();
        let positions = self
            .store
            .save_events_atomic(self.session, filler, None)
            .await
            .expect("the filler is written");
        if let (Some(first), Some(last)) = (positions.first(), positions.last()) {
            self.store
                .run_sql_for_test(&format!(
                    "DELETE FROM messages WHERE id BETWEEN {first} AND {last}"
                ))
                .await;
        }
    }

    /// Record client turn `id` at the read level; see [`Self::turn_as`].
    async fn turn(&mut self, id: Uuid, status: Option<TurnStatus>) {
        self.turn_as(id, status, Permission::Read, TurnSource::Client)
            .await;
    }

    /// Record turn `id`, opened under `permission` ten minutes after the turn before and, with a
    /// `status`, ended so 3m 17s later: each turn its own times, so a closing row drawn for the
    /// wrong turn says so.
    async fn turn_as(
        &mut self,
        id: Uuid,
        status: Option<TurnStatus>,
        permission: Permission,
        source: TurnSource,
    ) {
        let first: DateTime<Utc> = "2026-10-12T12:00:00Z".parse().expect("a time");
        let opened = first + chrono::Duration::minutes(10 * self.turns);
        self.turns += 1;
        let turns = self.store.turn_store();
        turns
            .open_turn(self.session, id, source, permission, &opened.to_rfc3339())
            .await
            .expect("the turn opens");
        let Some(status) = status else {
            return;
        };
        let usage = TurnUsage::default();
        let ending = match status {
            TurnStatus::Succeeded => TurnEnding::succeeded(StopReason::EndTurn, usage),
            TurnStatus::Canceled => TurnEnding::canceled(usage, CancelReason::Client),
            TurnStatus::Failed => TurnEnding::failed(&MekaError::Interrupted, usage),
        };
        turns.close_turn(id, &ending).await.expect("the turn ends");
        let ended = opened + chrono::Duration::seconds(197);
        self.store
            .run_sql_for_test(&format!(
                "UPDATE turns SET ended_at = '{}' WHERE id = '{id}'",
                ended.to_rfc3339()
            ))
            .await;
    }

    /// Write a compaction run by `turn` (none between turns): its boundary over `replaced_count`
    /// messages, then a copy of each message of `kept`.
    async fn compact(&self, turn: Option<Uuid>, replaced_count: usize, kept: &[Message]) {
        let boundary = boundary(CompactionRecord::for_test(), replaced_count);
        self.store
            .save_compaction(self.session, &boundary, kept, turn)
            .await
            .expect("the compaction is written");
    }

    /// Delete the turns that ended before `cutoff`, as `[session].turn_retention` does: a copy a
    /// compaction kept of one of their rows stands alone from then on.
    async fn sweep(&self, cutoff: DateTime<Utc>) {
        self.store
            .delete_expired_turns(cutoff, Some(self.session))
            .await
            .expect("the sweep");
    }

    /// The screen opens here: the rows written after this are the tail's.
    async fn open_here(&mut self) {
        self.opening = self
            .store
            .last_log_row(self.session)
            .await
            .expect("the log's end");
    }

    /// The conversation drawn through the log's pages and through the runtime's history: each
    /// transcript made by `make`, told where the screen opened and the session's turns, prepared
    /// by `prepare` as a screen is before it reads, then given each page of `reads`.
    async fn drawings(
        &self,
        make: fn() -> Transcript,
        prepare: impl Fn(&mut Transcript),
        reads: &[Read],
    ) -> (Transcript, Transcript) {
        let log_end = match self.opening {
            Some(opening) => Some(opening),
            None => self
                .store
                .last_log_row(self.session)
                .await
                .expect("the log's end"),
        };
        let mut old = make();
        old.set_log_end(log_end);
        old.set_turn_records(
            self.store
                .turn_store()
                .load_turns(self.session)
                .await
                .expect("the turns"),
        );
        prepare(&mut old);
        old.set_rewound(self.store.rewound(self.session).await.expect("the rewinds"));
        let mut new = make();
        new.set_log_end(log_end);
        new.set_turn_records(
            self.runtime
                .catalog()
                .turns(self.session, None, usize::MAX)
                .await
                .expect("the turns")
                .turns,
        );
        prepare(&mut new);
        for read in reads {
            self.read_log(&mut old, log_end, *read).await;
            self.read_history(&mut new, log_end, *read).await;
        }
        (old, new)
    }

    /// The conversation drawn whole from one page each way, by the default settings.
    async fn drawn_whole(&self) -> (Transcript, Transcript) {
        self.drawings(transcript, |_| {}, &WHOLE).await
    }

    /// Read `read` from the log as the screen reads it today: a page of rows. A read that would
    /// hold none is not made.
    async fn read_log(&self, transcript: &mut Transcript, log_end: Option<i64>, read: Read) {
        match read {
            Read::Above(down_to) => {
                let before = transcript.window_floor().or(log_end.map(|end| end + 1));
                let all = self
                    .store
                    .log_page_before(self.session, before, usize::MAX)
                    .await
                    .expect("the log");
                let rows = all.rows.iter().filter(|row| row.id >= down_to).count();
                if rows > 0 {
                    let page = self
                        .store
                        .log_page_before(self.session, before, rows)
                        .await
                        .expect("a page of the log");
                    transcript.load_page_above(page);
                }
            }
            Read::Below(up_to) => {
                let ceiling = transcript.window_ceiling().expect("a window");
                let through = log_end.expect("an opening row");
                let all = self
                    .store
                    .log_page_after(self.session, ceiling, through, usize::MAX)
                    .await
                    .expect("the log");
                let rows = all.rows.iter().filter(|row| row.id <= up_to).count();
                if rows > 0 {
                    let page = self
                        .store
                        .log_page_after(self.session, ceiling, through, rows)
                        .await
                        .expect("a page of the log");
                    transcript.load_page_below(page);
                }
            }
        }
    }

    /// Read `read` through the runtime's catalog, as the screen will: a page of history, with no
    /// upper bound going down. A read that would hold no entry is not made.
    async fn read_history(&self, transcript: &mut Transcript, log_end: Option<i64>, read: Read) {
        let catalog = self.runtime.catalog();
        let (edge, wanted): (HistoryEdge, Box<dyn Fn(i64) -> bool>) = match read {
            Read::Above(down_to) => (
                HistoryEdge::Before(
                    transcript
                        .window_floor()
                        .or(log_end.map(|end| end + 1))
                        .map(RowPosition),
                ),
                Box::new(move |position| position >= down_to),
            ),
            Read::Below(up_to) => (
                HistoryEdge::After(RowPosition(transcript.window_ceiling().expect("a window"))),
                Box::new(move |position| position <= up_to),
            ),
        };
        let all = catalog
            .history(self.session, edge, usize::MAX)
            .await
            .expect("the history");
        let entries = all
            .entries
            .iter()
            .filter(|entry| wanted(entry.position.0))
            .count();
        if entries == 0 {
            return;
        }
        let page = catalog
            .history(self.session, edge, entries)
            .await
            .expect("a page of history");
        match read {
            Read::Above(_) => transcript.load_history_above(page),
            Read::Below(_) => transcript.load_history_below(page),
        }
    }

    async fn done(self) {
        self.runtime.shutdown().await;
    }
}

/// What a transcript draws, whole: each item, the place of the compaction it is part of, whether
/// it shows open, the id it keeps while pages come and go around it, and the revision it was last
/// changed at, which has the screen draw it again.
fn drawn(transcript: &Transcript) -> Vec<(Item, Option<usize>, bool, u64, u64)> {
    let entries: Vec<&Entry> = transcript.drawn().collect();
    entries
        .iter()
        .map(|entry| {
            let compaction = entry
                .compaction
                .and_then(|head| entries.iter().position(|other| other.id == head));
            (
                entry.item.clone(),
                compaction,
                entry.expanded,
                entry.id,
                entry.revision,
            )
        })
        .collect()
}

/// History draws what the log draws, and the window reads alike over it.
#[track_caller]
fn assert_alike((old, new): &(Transcript, Transcript)) {
    let (from_log, from_history) = (drawn(old), drawn(new));
    assert!(!from_log.is_empty(), "the log draws nothing");
    assert_eq!(
        from_history, from_log,
        "history draws what the log does\nhistory: {from_history:#?}\nlog: {from_log:#?}"
    );
    assert_eq!(
        (new.has_more_above(), new.is_attached()),
        (old.has_more_above(), old.is_attached()),
        "whether more lies above, and whether the tail is drawn"
    );
}

fn transcript() -> Transcript {
    with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec())
}

fn with_summary(facts: Vec<TurnEndFact>) -> Transcript {
    Transcript::new(Settings {
        show_session_id_on_create: false,
        turn_end_summary: facts,
        fold_steps: true,
        expand_streaming_thinking: false,
        prompt_padding: PromptPadding::Full,
    })
}

fn every_fact() -> Transcript {
    with_summary(TurnEndFact::ALL.to_vec())
}

fn message(role: Role, content: Vec<ContentBlock>) -> Message {
    Message {
        role,
        content,
        provider_fields: None,
    }
}

fn append(role: Role, content: Vec<ContentBlock>) -> Event {
    Event::Append(message(role, content))
}

fn text(words: &str) -> ContentBlock {
    ContentBlock::Text {
        text: words.to_string(),
        provider_fields: None,
    }
}

fn said(words: &str) -> Event {
    append(Role::Assistant, vec![text(words)])
}

fn asked(words: &str) -> Event {
    append(Role::User, vec![text(words)])
}

fn call(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.to_string(),
        name: name.to_string(),
        input,
        unparsed: None,
        provider_fields: None,
    }
}

fn calls(id: &str) -> Message {
    message(Role::Assistant, vec![call(
        id,
        "file_read",
        serde_json::json!({}),
    )])
}

fn result(id: &str, words: &str, display: Option<ResultDisplay>) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: vec![ToolResultContent::Text {
            text: words.to_string(),
        }],
        is_error: false,
        display,
    }
}

fn answered(id: &str, words: &str) -> Event {
    append(Role::User, vec![result(id, words, None)])
}

fn listed(status: ChecklistStatus) -> Vec<ChecklistItem> {
    vec![ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status,
        reason: None,
        task: None,
    }]
}

fn showing(list: Vec<ChecklistItem>) -> Option<ResultDisplay> {
    Some(ResultDisplay {
        checklist: Some(list),
        ..ResultDisplay::default()
    })
}

fn record(stop: Option<StopReason>, cut: Option<ReplyCut>) -> ReplyRecord {
    ReplyRecord {
        stop: stop.map(Stop::of),
        cut,
        model: None,
        profile: None,
        usage: None,
        provider_fields: None,
    }
}

fn boundary(record: CompactionRecord, replaced_count: usize) -> Event {
    Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count,
        record,
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    }
}

/// A four-pixel PNG, base64.
fn png() -> String {
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([9, 9, 9, 255]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("encode");
    base64::engine::general_purpose::STANDARD.encode(png)
}

fn an_image() -> ContentBlock {
    ContentBlock::Image {
        source: ImageSource::Base64 {
            media_type: "image/png".into(),
            data: png(),
        },
    }
}

#[tokio::test]
async fn a_replayed_image_draws_the_picture_read_for_its_page_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![append(Role::User, vec![an_image()])])
        .await;
    let page = fixture
        .store
        .log_page_before(fixture.session, None, 1)
        .await
        .expect("the row");
    let hash = page
        .rows
        .iter()
        .find_map(|row| match &row.event {
            Event::Append(message) => message.content.iter().find_map(|block| match block {
                ContentBlock::Image {
                    source: ImageSource::Blob { hash, .. },
                } => Some(hash.clone()),
                _ => None,
            }),
            _ => None,
        })
        .expect("the image rests in a blob");
    let picture = crate::render::tui::Picture::from_bytes(
        &base64::engine::general_purpose::STANDARD
            .decode(png())
            .expect("the bytes"),
    );
    let read = fixture
        .drawings(
            transcript,
            |transcript| {
                transcript.set_pictures(std::collections::HashMap::from([(
                    hash.clone(),
                    picture.clone(),
                )]));
            },
            &WHOLE,
        )
        .await;
    assert!(matches!(&drawn(&read.1)[..], [(Item::Image(shown), ..)] if *shown == picture));
    assert_alike(&read);
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_prompt_runs_under_the_level_its_turn_recorded_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let recorded = Uuid::new_v4();
    fixture
        .turn_as(
            recorded,
            Some(TurnStatus::Succeeded),
            Permission::Workspace,
            TurnSource::Client,
        )
        .await;
    fixture
        .write(Some(recorded), vec![asked("in a recorded turn")])
        .await;
    fixture
        .write(None, vec![asked("before turns were recorded")])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

/// The test's boundary, beside a compaction that failed, between turns and inside one, with the
/// turn a compaction ran as said by its divider alone.
#[tokio::test]
async fn a_compaction_is_a_row_in_the_words_its_boundary_replays_through_the_runtime() {
    let rounds = vec![
        message(Role::Assistant, vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "saving the notes first",
                )],
                opaque: None,
                provider_fields: None,
            },
            call(
                "call-1",
                "memory_write",
                serde_json::json!({"name": "notes"}),
            ),
        ]),
        message(Role::User, vec![result(
            "call-1",
            "Saved memory 'notes'.",
            None,
        )]),
        message(Role::Assistant, vec![call(
            "call-2",
            "context_replace",
            serde_json::json!({"summary": "a summary"}),
        )]),
    ];
    let record = CompactionRecord {
        trigger: meka_base::conversation::CompactionTrigger::Manual,
        source: meka_base::conversation::CompactionSource::Checkpoint,
        memories_written: vec!["notes".to_string()],
        kept_recent: true,
        person_keeps_recent: None,
        written_summary: "a summary\n\n[Checklist]\n\n1. carried over\n".to_string(),
        checkpoint: rounds
            .into_iter()
            .map(meka_base::conversation::RecordedMessage::unrecorded)
            .collect(),
        summarizer: Vec::new(),
    };
    let mut fixture = Fixture::new().await;
    let (asking, compacting, running) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    fixture.turn(asking, Some(TurnStatus::Succeeded)).await;
    fixture
        .turn_as(
            compacting,
            Some(TurnStatus::Succeeded),
            Permission::Read,
            TurnSource::Compaction,
        )
        .await;
    fixture.turn(running, Some(TurnStatus::Succeeded)).await;
    fixture
        .write(Some(asking), vec![asked("one?"), said("One.")])
        .await;
    fixture
        .write(Some(compacting), vec![
            Event::CompactionFailed(meka_base::conversation::FailedCompaction {
                trigger: record.trigger,
                memories_written: Vec::new(),
                checkpoint: Vec::new(),
                summarizer: Vec::new(),
                error: Some(meka_base::error::RecordedFailure::Sentence(
                    "the summarizer failed".to_string(),
                )),
            }),
            boundary(record.clone(), 2),
        ])
        .await;
    fixture
        .write(Some(running), vec![
            asked("two?"),
            boundary(record, 2),
            said("Two."),
        ])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_replayed_edit_derives_its_change_from_the_call_through_the_runtime() {
    let fixture = Fixture::new().await;
    let edit = serde_json::json!({
        "path": "/tmp/hello.py",
        "old_string": "a\n",
        "new_string": "b\n"
    });
    let replayed = [
        ("file_edit", edit.clone(), false),
        ("file_edit", edit, true),
        (
            "file_write",
            serde_json::json!({"path": "/tmp/x", "content": "all"}),
            false,
        ),
        (
            "memory_write",
            serde_json::json!({"name": "note", "body": "all"}),
            false,
        ),
    ];
    for (index, (name, input, is_error)) in replayed.into_iter().enumerate() {
        let id = format!("call-{index}");
        fixture
            .write(None, vec![
                append(Role::Assistant, vec![call(&id, name, input)]),
                append(Role::User, vec![ContentBlock::ToolResult {
                    tool_use_id: id.clone(),
                    content: vec![ToolResultContent::Text {
                        text: "done".into(),
                    }],
                    is_error,
                    display: None,
                }]),
            ])
            .await;
    }
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_resumed_call_reads_as_the_live_one_through_the_runtime() {
    use meka_base::frontend::ToolOutputMetadata;
    let calls: Vec<(&str, serde_json::Value, bool, Option<ToolOutputMetadata>)> = vec![
        (
            "file_edit",
            serde_json::json!({"path": "a.txt", "old_string": "b\n", "new_string": "B\n"}),
            false,
            Some(ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("a\nb\nc\n".into()),
                new_text: Some("a\nB\nc\n".into()),
            }),
        ),
        (
            "file_write",
            serde_json::json!({"path": "new.txt", "content": "one\n"}),
            false,
            Some(ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("old\n".into()),
                new_text: Some("one\n".into()),
            }),
        ),
        (
            "shell_execute",
            serde_json::json!({"command": "make\nmake check"}),
            true,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: Some(2),
                signal: None,
                reason: None,
                closing: None,
            }),
        ),
        (
            "mcp__exa__web_search_exa",
            serde_json::json!({"query": "ratatui", "numResults": 3}),
            false,
            None,
        ),
        (
            "checklist_add",
            serde_json::json!({"items": ["first thing"]}),
            false,
            None,
        ),
    ];
    let display_of = |name: &str, metadata: &Option<ToolOutputMetadata>| {
        let mut display = metadata
            .as_ref()
            .map(ToolOutputMetadata::display)
            .unwrap_or_default();
        if meka_tools::checklist::changes_the_list(name) {
            display.checklist = Some(listed(ChecklistStatus::Pending));
        }
        display.recorded()
    };
    let uses = calls
        .iter()
        .enumerate()
        .map(|(index, (name, input, ..))| call(&format!("call-{index}"), name, input.clone()))
        .collect();
    let results = calls
        .iter()
        .enumerate()
        .map(
            |(index, (name, _, is_error, metadata))| ContentBlock::ToolResult {
                tool_use_id: format!("call-{index}"),
                content: vec![ToolResultContent::Text {
                    text: match *name {
                        "shell_execute" => "built\n\nExit code: 2".to_string(),
                        _ => "done".to_string(),
                    },
                }],
                is_error: *is_error,
                display: display_of(name, metadata),
            },
        )
        .collect();
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::Assistant, uses),
            append(Role::User, results),
        ])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_replayed_checklist_shows_the_list_each_batch_left_through_the_runtime() {
    let fixture = Fixture::new().await;
    for (id, list) in [
        ("a", Some(listed(ChecklistStatus::Pending))),
        ("b", Some(listed(ChecklistStatus::Pending))),
        ("c", Some(listed(ChecklistStatus::InProgress))),
        ("d", Some(Vec::new())),
    ] {
        fixture
            .write(None, vec![
                append(Role::Assistant, vec![call(
                    id,
                    "checklist_edit",
                    serde_json::json!({"id": 1}),
                )]),
                append(Role::User, vec![result(id, "ok", list.and_then(showing))]),
            ])
            .await;
    }
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_stored_conversation_replays_as_items_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::User, vec![
                ContentBlock::TurnContext {
                    text: "[context]".into(),
                },
                text("list the files"),
            ]),
            append(Role::Assistant, vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                        "ls will do",
                    )],
                    opaque: None,
                    provider_fields: None,
                },
                call(
                    "call-1",
                    "shell_execute",
                    serde_json::json!({"command": "ls"}),
                ),
            ]),
            answered("call-1", "a b"),
            said("Two files."),
        ])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn an_invocation_reads_alike_live_and_replayed_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::User, vec![
                ContentBlock::TurnContext {
                    text: "[context]".into(),
                },
                ContentBlock::Invocation {
                    kind: meka_base::conversation::InvocationKind::Skill,
                    name: "review".into(),
                    directive: "the parser".into(),
                    text: "the parser\n\nBase directory for this skill: /skills/review".into(),
                },
                an_image(),
            ]),
            append(Role::User, vec![
                text("compare "),
                ContentBlock::Resource {
                    uri: "file:///src/a.rs".into(),
                    name: "a.rs".into(),
                    text: "<resource uri=\"file:///src/a.rs\">fn a() {}</resource>".into(),
                },
                text(" with the old one"),
            ]),
            // Invoked with no words typed: the direction alone.
            append(Role::User, vec![ContentBlock::Invocation {
                kind: meka_base::conversation::InvocationKind::Skill,
                name: "review".into(),
                directive: String::new(),
                text: "Base directory for this skill: /skills/review".into(),
            }]),
        ])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_page_above_goes_in_front_and_keeps_the_ids_below_it_through_the_runtime() {
    let fixture = Fixture::new().await;
    let positions = fixture
        .write(None, vec![
            said("Earlier."),
            append(Role::Assistant, vec![call(
                "call-1",
                "shell_execute",
                serde_json::json!({"command": "ls"}),
            )]),
            answered("call-1", "a b"),
            said("Two files."),
        ])
        .await;
    let newer = [Read::Above(positions[2])];
    assert_alike(&fixture.drawings(transcript, |_| {}, &newer).await);
    let both = [Read::Above(positions[2]), Read::Above(0)];
    let read = fixture.drawings(transcript, |_| {}, &both).await;
    assert_alike(&read);
    assert_eq!(read.0.window_floor(), read.1.window_floor());
    fixture.done().await;
}

/// Six pages of a quarter of the window's bound each, the last row of the second newest a call the
/// first row of the newest answers, and two rows past the one the screen opened at. Read up past
/// the bound, so the newest pages go, then down again: the call drawn again before its result, then
/// the newest page up to the opening row, to a row of the tail and past it, where history runs on
/// into the tail's rows and the log's page stops. Once with the screen opened at a row history
/// holds, once at a turn's withdrawn prompt, whose repair history leaves out, after a call of that
/// turn nothing answered: there the last page is also read in two, the call on the first.
#[tokio::test]
async fn the_window_is_bounded_and_the_tail_is_drawn_only_at_its_end_through_the_runtime() {
    for withdrawn in [false, true] {
        let mut fixture = Fixture::new().await;
        let quarter = super::super::HISTORY_WINDOW_ROWS / 4;
        // The withdrawn turn's call nothing answered, its prompt and the repair that withdrew it
        // are the newest page's last rows.
        let withdrawal = if withdrawn { 3 } else { 0 };
        let mut log: Vec<Event> = (0..6 * quarter - withdrawal)
            .map(|n| said(&format!("row {n}")))
            .collect();
        log[5 * quarter - 1] = Event::Append(calls("edge"));
        log[5 * quarter] = answered("edge", "read");
        let mut positions = fixture
            .store
            .save_events_atomic(fixture.session, log, None)
            .await
            .expect("the rows");
        if withdrawn {
            let turn = Uuid::new_v4();
            fixture.turn(turn, Some(TurnStatus::Failed)).await;
            positions.extend(
                fixture
                    .write(Some(turn), vec![
                        Event::Append(calls("unrun")),
                        asked("withdrawn?"),
                        Event::Repair {
                            replaced_count: 1,
                            messages: Vec::new(),
                        },
                    ])
                    .await,
            );
        }
        fixture.open_here().await;
        let tail = fixture
            .write(None, vec![said("after the opening"), said("and more")])
            .await;
        // The first row of the `n`th newest page.
        let page = |n: usize| positions[positions.len() - n * quarter];
        let live = |transcript: &mut Transcript| {
            transcript.push(Item::Text {
                text: "live".into(),
                streaming: false,
            });
        };
        let up: Vec<Read> = (1..=6).map(|n| Read::Above(page(n))).collect();
        let filled = fixture.drawings(transcript, live, &up[..4]).await;
        assert!(filled.1.is_attached());
        assert_alike(&filled);
        for read in [&up[..5], &up[..]] {
            let detached = fixture.drawings(transcript, live, read).await;
            assert!(!detached.1.is_attached());
            assert_alike(&detached);
        }
        let down = [up.as_slice(), &[Read::Below(page(1) - 1)]].concat();
        assert_alike(&fixture.drawings(transcript, live, &down).await);
        let opening = fixture.opening.expect("the opening row");
        let mut ends = vec![
            vec![Read::Below(opening)],
            vec![Read::Below(tail[0])],
            vec![Read::Below(i64::MAX)],
        ];
        if withdrawn {
            // The withdrawn turn's call ends one page and its prompt is the next, which ends on
            // the last entry below the opening row.
            ends.push(vec![
                Read::Below(positions[positions.len() - 3]),
                Read::Below(opening),
            ]);
        }
        for end in ends {
            let back = [down.as_slice(), &end].concat();
            let read = fixture.drawings(transcript, live, &back).await;
            assert!(read.1.is_attached());
            assert_alike(&read);
        }
        fixture.done().await;
    }
}

/// A compaction and a rewind as rows of their own, a turn's withdrawn prompt whose repair says
/// nothing, and a boundary that recorded no rounds.
#[tokio::test]
async fn a_boundary_and_a_rewind_are_rows_and_a_repair_is_not_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let turns = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    fixture.turn(turns[0], Some(TurnStatus::Succeeded)).await;
    fixture.turn(turns[1], Some(TurnStatus::Failed)).await;
    fixture.turn(turns[2], Some(TurnStatus::Succeeded)).await;
    fixture
        .write(None, vec![boundary(CompactionRecord::for_test(), 0)])
        .await;
    fixture
        .write(Some(turns[0]), vec![asked("one?"), said("One.")])
        .await;
    fixture.rewind(2).await;
    fixture
        .write(Some(turns[1]), vec![asked("withdrawn?"), Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        }])
        .await;
    fixture
        .write(None, vec![boundary(
            CompactionRecord {
                memories_written: vec!["release-notes".to_string()],
                ..CompactionRecord::for_test()
            },
            1,
        )])
        .await;
    fixture
        .write(Some(turns[2]), vec![asked("three?"), said("Three.")])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn the_banner_goes_when_the_conversation_starts_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture.write(None, vec![said("older")]).await;
    let banner = |transcript: &mut Transcript| {
        transcript.push(Item::Banner {
            version: "0.1.0".into(),
            revision: None,
            debug: false,
            mcp_servers: 0,
            skills: 0,
            memories: 0,
            instructions: 0,
        });
    };
    assert_alike(&fixture.drawings(transcript, banner, &WHOLE).await);
    fixture.done().await;
}

#[tokio::test]
async fn a_replay_shows_what_meka_relayed_as_the_live_screen_did_through_the_runtime() {
    use meka_base::task::{BackgroundTask, TaskStatus};
    let finished_at = Utc::now();
    let task = BackgroundTask {
        id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
        session_id: Uuid::nil(),
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: TaskStatus::Completed,
        outcome: Some("ok".to_string()),
        scratchpad_entry: None,
        started_at: finished_at - chrono::Duration::seconds(30),
        finished_at: Some(finished_at),
        announced_at: None,
        delivered_at: Some(finished_at),
        subagent_id: None,
    };
    let context = || ContentBlock::TurnContext {
        text: "<context/>".to_string(),
    };
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::User, vec![ContentBlock::Inbox {
                item_id: Some(Uuid::new_v4()),
                class: Some(InboxClass::Steer),
                source: Some("telegram".to_string()),
                body: "also check the logs".to_string(),
                text: "[Message from telegram, arrived now]\nalso check the logs".to_string(),
            }]),
            said("Noted."),
            append(Role::User, vec![context(), ContentBlock::Scheduled {
                schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                prompt: "remind me to stretch".to_string(),
                text: "[Schedule 1a2b3c4d fired now]\n\nremind me to stretch".to_string(),
            }]),
            said("Stretching."),
            append(Role::User, vec![
                context(),
                ContentBlock::BackgroundReport {
                    task_ids: vec![task.id.clone()],
                    text: "[Background task reporting at now]\nok".to_string(),
                },
            ]),
            said("Good."),
            append(Role::User, vec![
                context(),
                ContentBlock::BackgroundReport {
                    task_ids: vec!["deadbeef".to_string()],
                    text: "[Background task reporting at now]\ngone".to_string(),
                },
            ]),
        ])
        .await;
    let read = fixture
        .drawings(
            transcript,
            |transcript| transcript.remember_background_tasks(vec![task.clone()]),
            &WHOLE,
        )
        .await;
    assert_alike(&read);
    fixture.done().await;
}

/// The test's log, written as a rewind and a join write it, the joined message holding the prompt
/// it took back and more: the store works out what each took, for both readers. Read whole, split
/// after each row, and in the test's shorter logs: one written before turns were recorded, one
/// whose only repair is a join, and one whose prompt a turn withdrew.
#[tokio::test]
async fn a_replay_leaves_out_what_a_rewind_took_through_the_runtime() {
    async fn written(turned: bool, rows: usize) -> Fixture {
        let mut fixture = Fixture::new().await;
        let turns = [
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        ];
        for turn in turns {
            fixture.turn(turn, Some(TurnStatus::Succeeded)).await;
        }
        let turn = |index: usize| turned.then(|| turns[index]);
        let taken = || Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        };
        let log: Vec<(Option<Uuid>, Event)> = vec![
            (turn(0), asked("one?")),
            (turn(0), said("One.")),
            (turn(1), asked("two?")),
            (turn(1), taken()),
            (
                turn(1),
                append(Role::User, vec![text("two?"), text("and this")]),
            ),
            (turn(1), said("Two.")),
            (turn(2), asked("three?")),
            (turn(2), said("Three.")),
        ];
        for (turn, event) in log.into_iter().take(rows) {
            fixture.write(turn, vec![event]).await;
        }
        if rows > 8 {
            fixture.rewind(2).await;
            fixture.rewind(2).await;
            fixture
                .write(turn(3), vec![asked("four?"), said("Four.")])
                .await;
        }
        fixture
    }
    let whole = written(true, 12).await;
    assert_alike(&whole.drawings(transcript, |_| {}, &WHOLE).await);
    let positions: Vec<i64> = whole
        .store
        .log_page_before(whole.session, None, usize::MAX)
        .await
        .expect("the log")
        .rows
        .iter()
        .map(|row| row.id)
        .collect();
    for edge in positions.iter().skip(1) {
        let split = [Read::Above(*edge), Read::Above(0)];
        assert_alike(&whole.drawings(transcript, |_| {}, &split).await);
    }
    whole.done().await;
    for (turned, rows) in [(false, 6), (true, 6), (true, 4)] {
        let fixture = written(turned, rows).await;
        assert_alike(&fixture.drawn_whole().await);
        fixture.done().await;
    }
}

/// A prompt and an answer a compaction kept, standing alone once turn retention took the rows
/// they were said in: drawn under the level of the turn that said them, inside the run of the turn
/// whose compaction wrote them, which they neither end nor close the turn they copy. The compaction
/// runs inside a turn, then between turns as a turn of its own; the first is read whole and split
/// at every row.
#[tokio::test]
async fn a_kept_prompt_standing_alone_shows_the_level_it_was_said_under_through_the_runtime() {
    for inside_a_turn in [true, false] {
        let mut fixture = Fixture::new().await;
        let (said_in, compacting, after) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        fixture
            .turn_as(
                said_in,
                Some(TurnStatus::Succeeded),
                Permission::Workspace,
                TurnSource::Client,
            )
            .await;
        let source = if inside_a_turn {
            TurnSource::Client
        } else {
            TurnSource::Compaction
        };
        fixture
            .turn_as(
                compacting,
                Some(TurnStatus::Succeeded),
                Permission::Read,
                source,
            )
            .await;
        fixture.turn(after, Some(TurnStatus::Succeeded)).await;
        let kept = vec![
            Message::user("kept?"),
            message(Role::Assistant, vec![text("Kept.")]),
        ];
        fixture
            .write(
                Some(said_in),
                kept.iter().cloned().map(Event::Append).collect(),
            )
            .await;
        if inside_a_turn {
            fixture.write(Some(compacting), vec![asked("two?")]).await;
            let mut kept = kept.clone();
            kept.push(Message::user("two?"));
            fixture.compact(Some(compacting), 3, &kept).await;
            fixture.write(Some(compacting), vec![said("Two.")]).await;
        } else {
            fixture.compact(Some(compacting), 2, &kept).await;
        }
        fixture
            .write(Some(after), vec![asked("three?"), said("Three.")])
            .await;
        // Between the turn that said what was kept and the one that compacted.
        let first: DateTime<Utc> = "2026-10-12T12:05:00Z".parse().expect("a time");
        fixture.sweep(first).await;
        let log = fixture
            .store
            .log_page_before(fixture.session, None, usize::MAX)
            .await
            .expect("the log");
        assert!(
            log.rows.iter().any(|row| row.said.is_some()),
            "a kept copy stands alone"
        );
        let read = fixture.drawn_whole().await;
        assert_alike(&read);
        let drawn = drawn(&read.1);
        assert!(
            drawn.iter().any(|(item, ..)| matches!(item, Item::Prompt {
                text,
                ran_under: RanUnder::Level(Permission::Workspace),
                ..
            } if text == "kept?")),
            "{drawn:#?}"
        );
        assert_eq!(
            drawn
                .iter()
                .filter(|(item, ..)| matches!(item, Item::TurnEnd(_)))
                .count(),
            if inside_a_turn { 2 } else { 1 },
            "each turn that wrote rows closes once, a compaction's by its divider: {drawn:#?}"
        );
        if inside_a_turn {
            for row in log.rows.iter().skip(1) {
                let split = [Read::Above(row.id), Read::Above(0)];
                assert_alike(&fixture.drawings(transcript, |_| {}, &split).await);
            }
        }
        fixture.done().await;
    }
}

#[tokio::test]
async fn a_call_that_never_ran_is_gone_live_and_on_a_replay_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let (answered_turn, stopped) = (Uuid::new_v4(), Uuid::new_v4());
    fixture
        .turn(answered_turn, Some(TurnStatus::Succeeded))
        .await;
    fixture.turn(stopped, Some(TurnStatus::Canceled)).await;
    fixture
        .write(Some(answered_turn), vec![
            asked("one?"),
            Event::Append(calls("ran")),
            answered("ran", "ok"),
            said("One."),
        ])
        .await;
    fixture
        .write(Some(stopped), vec![
            asked("two?"),
            Event::Append(calls("never")),
        ])
        .await;
    // Beyond the test's log: a turn after the stopped one, which ends the stopped one's run.
    let after = Uuid::new_v4();
    fixture.turn(after, Some(TurnStatus::Succeeded)).await;
    fixture
        .write(Some(after), vec![asked("three?"), said("Three.")])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

/// A cut reply's call, a call whose turn ends on the page below, and one whose turn ends on a page
/// read back below the window after the bound let it go.
#[tokio::test]
async fn a_call_that_never_ran_is_gone_across_pages_and_when_cut_through_the_runtime() {
    let cut = Fixture::new().await;
    cut.write(None, vec![asked("one?")]).await;
    cut.reply(None, calls("cut"), record(None, Some(ReplyCut::Stopped)))
        .await;
    assert_alike(&cut.drawn_whole().await);
    cut.done().await;

    let mut paged = Fixture::new().await;
    let (stopped, after) = (Uuid::new_v4(), Uuid::new_v4());
    paged.turn(stopped, Some(TurnStatus::Canceled)).await;
    paged.turn(after, Some(TurnStatus::Succeeded)).await;
    paged
        .write(Some(stopped), vec![
            asked("one?"),
            Event::Append(calls("never")),
        ])
        .await;
    let newer = paged.write(Some(stopped), vec![said("Partial.")]).await;
    paged
        .write(Some(after), vec![asked("two?"), said("Two.")])
        .await;
    let reads = [Read::Above(newer[0]), Read::Above(0)];
    assert_alike(&paged.drawings(every_fact, |_| {}, &reads).await);
    paged.done().await;

    let mut scrolled = Fixture::new().await;
    let older = Uuid::new_v4();
    scrolled.turn(older, Some(TurnStatus::Succeeded)).await;
    scrolled.turn(stopped, Some(TurnStatus::Canceled)).await;
    scrolled.turn(after, Some(TurnStatus::Succeeded)).await;
    scrolled.write(Some(older), vec![asked("zero?")]).await;
    scrolled.gap(super::super::HISTORY_WINDOW_ROWS - 3).await;
    scrolled.write(Some(older), vec![said("Zero.")]).await;
    let middle = scrolled
        .write(Some(stopped), vec![
            asked("one?"),
            Event::Append(calls("never")),
        ])
        .await;
    let newest = scrolled
        .write(Some(after), vec![asked("two?"), said("Two.")])
        .await;
    let reads = [
        Read::Above(newest[0]),
        Read::Above(middle[0]),
        Read::Above(0),
        Read::Below(middle[1]),
        Read::Below(newest[1]),
    ];
    let read = scrolled.drawings(every_fact, |_| {}, &reads).await;
    assert_alike(&read);
    scrolled.done().await;
}

#[tokio::test]
async fn a_replayed_turn_closes_where_its_rows_end_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let (first, second, open, unknown) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    fixture.turn(first, Some(TurnStatus::Succeeded)).await;
    fixture.turn(second, Some(TurnStatus::Canceled)).await;
    fixture.turn(open, None).await;
    for (turn, words) in [
        (first, "one"),
        (second, "two"),
        (open, "three"),
        (unknown, "four"),
    ] {
        fixture
            .write(Some(turn), vec![
                asked(&format!("{words}?")),
                said(&format!("{words}.")),
            ])
            .await;
    }
    // Beyond the test's log: a call of the open turn nothing answered stays, whatever turn ends
    // after it.
    let last = Uuid::new_v4();
    fixture.turn(last, Some(TurnStatus::Succeeded)).await;
    fixture
        .write(Some(open), vec![Event::Append(calls("pending"))])
        .await;
    fixture
        .write(Some(last), vec![asked("five?"), said("Five.")])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_turn_across_two_pages_closes_once_through_the_runtime() {
    let mut straddling = Fixture::new().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    straddling.turn(first, Some(TurnStatus::Succeeded)).await;
    straddling.turn(second, Some(TurnStatus::Succeeded)).await;
    straddling
        .write(Some(first), vec![asked("one?"), said("One.")])
        .await;
    straddling
        .write(Some(second), vec![
            asked("two?"),
            said("The first part and the "),
        ])
        .await;
    let rest = straddling.write(Some(second), vec![said("rest.")]).await;
    let reads = [Read::Above(rest[0]), Read::Above(0)];
    assert_alike(&straddling.drawings(transcript, |_| {}, &reads).await);
    straddling.done().await;

    let mut at_the_join = Fixture::new().await;
    at_the_join.turn(first, Some(TurnStatus::Succeeded)).await;
    at_the_join.turn(second, Some(TurnStatus::Succeeded)).await;
    at_the_join
        .write(Some(first), vec![asked("one?"), said("One.")])
        .await;
    let newer = at_the_join
        .write(Some(second), vec![asked("two?"), said("Two.")])
        .await;
    let reads = [Read::Above(newer[0]), Read::Above(0)];
    assert_alike(&at_the_join.drawings(transcript, |_| {}, &reads).await);
    at_the_join.done().await;
}

#[tokio::test]
async fn a_page_read_back_below_the_window_does_not_close_a_turn_twice_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let (zero, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    fixture.turn(zero, Some(TurnStatus::Succeeded)).await;
    fixture.turn(first, Some(TurnStatus::Succeeded)).await;
    fixture.turn(second, Some(TurnStatus::Canceled)).await;
    fixture.write(Some(zero), vec![asked("zero?")]).await;
    fixture.gap(super::super::HISTORY_WINDOW_ROWS - 4).await;
    fixture.write(Some(zero), vec![said("Zero.")]).await;
    let middle = fixture
        .write(Some(first), vec![asked("one?"), said("One.")])
        .await;
    let newest = fixture
        .write(Some(second), vec![asked("two?"), said("Two.")])
        .await;
    let up = [
        Read::Above(newest[0]),
        Read::Above(middle[0]),
        Read::Above(0),
    ];
    let read = fixture.drawings(transcript, |_| {}, &up).await;
    assert!(!read.1.is_attached(), "the newest page went");
    assert_alike(&read);
    let back = [up.as_slice(), &[Read::Below(newest[1])]].concat();
    assert_alike(&fixture.drawings(transcript, |_| {}, &back).await);
    fixture.done().await;
}

#[tokio::test]
async fn a_resumed_session_shows_its_checklist_once_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::Assistant, vec![call(
                "c1",
                "checklist_add",
                serde_json::json!({"items": ["first thing"]}),
            )]),
            append(Role::User, vec![result(
                "c1",
                "ok",
                showing(listed(ChecklistStatus::Pending)),
            )]),
        ])
        .await;
    let announced = |transcript: &mut Transcript| {
        transcript.apply(FrontendEvent::ChecklistUpdated {
            items: listed(ChecklistStatus::Pending),
        });
    };
    let mut read = fixture.drawings(transcript, announced, &WHOLE).await;
    assert_alike(&read);
    for transcript in [&mut read.0, &mut read.1] {
        announced(transcript);
        transcript.apply(FrontendEvent::ChecklistUpdated {
            items: listed(ChecklistStatus::InProgress),
        });
    }
    assert_alike(&read);
    fixture.done().await;
}

/// The test's three replies in one conversation: one stopped at the output limit, one stopped to
/// have its calls run, one whose calls never ran; then one whose results another turn holds.
#[tokio::test]
async fn a_round_cut_short_is_said_live_and_on_a_replay_through_the_runtime() {
    let fixture = Fixture::new().await;
    for (id, stop, answers) in [
        ("call-1", StopReason::MaxTokens, true),
        ("call-2", StopReason::ToolUse, true),
        ("call-3", StopReason::MaxTokens, false),
    ] {
        fixture
            .reply(
                None,
                message(Role::Assistant, vec![call(
                    id,
                    "checklist_add",
                    serde_json::json!({}),
                )]),
                record(Some(stop), None),
            )
            .await;
        if answers {
            fixture
                .write(None, vec![append(Role::User, vec![result(
                    id,
                    "ok",
                    showing(listed(ChecklistStatus::Pending)),
                )])])
                .await;
        }
    }
    // Beyond the test's: what stopped a reply is said by its own turn alone.
    fixture
        .reply(
            Some(Uuid::new_v4()),
            calls("call-4"),
            record(Some(StopReason::MaxTokens), None),
        )
        .await;
    fixture
        .write(Some(Uuid::new_v4()), vec![answered("call-4", "ok")])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_reply_split_into_text_blocks_is_one_text_on_a_replay_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![append(Role::Assistant, vec![
            text("The answer is "),
            text("42."),
        ])])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_thinking_block_with_no_words_is_no_step_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![append(Role::Assistant, vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning("")],
                opaque: None,
                provider_fields: None,
            },
        ])])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_reply_cut_before_it_answered_is_not_said_to_have_answered_nothing_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .reply(
            None,
            message(Role::Assistant, vec![ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning("Working")],
                opaque: None,
                provider_fields: None,
            }]),
            record(None, Some(ReplyCut::Failed)),
        )
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_result_from_the_page_below_goes_to_its_own_call_through_the_runtime() {
    let shell = || {
        append(Role::Assistant, vec![call(
            "call_0",
            "shell_execute",
            serde_json::json!({"command": "ls"}),
        )])
    };
    for above in [
        vec![shell(), answered("call_0", "first"), shell()],
        vec![shell(), shell(), answered("call_0", "first")],
        vec![shell(), shell()],
    ] {
        let fixture = Fixture::new().await;
        fixture.write(None, above).await;
        let below = fixture
            .write(None, vec![answered("call_0", "second")])
            .await;
        let reads = [Read::Above(below[0]), Read::Above(0)];
        assert_alike(&fixture.drawings(transcript, |_| {}, &reads).await);
        fixture.done().await;
    }
}

/// A result alone on its page, its call on the page above and a later call of the same id on the
/// page below: a page read above the window owes the window's calls nothing, so the result waits
/// for the page its own call is on.
#[tokio::test]
async fn a_result_read_above_the_window_waits_for_its_own_call_through_the_runtime() {
    let shell = || {
        append(Role::Assistant, vec![call(
            "call_0",
            "shell_execute",
            serde_json::json!({"command": "ls"}),
        )])
    };
    let fixture = Fixture::new().await;
    let rows = fixture
        .write(None, vec![
            shell(),
            answered("call_0", "first"),
            shell(),
            answered("call_0", "second"),
        ])
        .await;
    let reads = [Read::Above(rows[2]), Read::Above(rows[1]), Read::Above(0)];
    let read = fixture.drawings(transcript, |_| {}, &reads).await;
    assert_alike(&read);
    let results: Vec<Option<String>> = drawn(&read.1)
        .into_iter()
        .filter_map(|(item, ..)| match item {
            Item::ToolCall { result, .. } => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results, [
        Some("first".to_string()),
        Some("second".to_string())
    ]);
    fixture.done().await;
}

#[tokio::test]
async fn a_fire_read_behind_a_round_is_said_where_it_lands_and_replayed_there_through_the_runtime()
{
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::Assistant, vec![call(
                "c1",
                "shell_execute",
                serde_json::json!({"command": "ls"}),
            )]),
            append(Role::User, vec![
                result("c1", "a\n", None),
                ContentBlock::Scheduled {
                    schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".into(),
                    prompt: "check the deploy".into(),
                    text: "[Schedule 1a2b3c4d fired now]\n\ncheck the deploy".into(),
                },
            ]),
        ])
        .await;
    let read = fixture.drawn_whole().await;
    assert!(
        drawn(&read.1)
            .iter()
            .any(|(item, ..)| matches!(item, Item::Notice { text, .. }
            if text == "Schedule 1a2b3c4d fired: check the deploy")),
        "a stored fire says no lateness"
    );
    assert_alike(&read);
    fixture.done().await;
}

#[tokio::test]
async fn a_replayed_batch_s_checklist_comes_before_what_arrived_behind_it_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::Assistant, vec![call(
                "a",
                "checklist_add",
                serde_json::json!({"items": ["first thing"]}),
            )]),
            append(Role::User, vec![
                result("a", "ok", showing(listed(ChecklistStatus::Pending))),
                ContentBlock::BackgroundReport {
                    task_ids: vec!["7f3a1c22".into()],
                    text: "[Background task reporting]".into(),
                },
                ContentBlock::Inbox {
                    item_id: None,
                    class: Some(InboxClass::Steer),
                    source: None,
                    body: "look here".into(),
                    text: "look here".into(),
                },
            ]),
        ])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}

#[tokio::test]
async fn a_resumed_session_s_checklist_waits_for_its_first_page_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture.write(None, vec![said("before")]).await;
    let switched = |transcript: &mut Transcript| {
        transcript.push(Item::note("from the session before"));
        transcript.forget_session();
        transcript.apply(FrontendEvent::ChecklistUpdated {
            items: listed(ChecklistStatus::Pending),
        });
        transcript.apply(FrontendEvent::AssistantTextDelta("an answer ".into()));
    };
    let mut read = fixture.drawings(transcript, switched, &WHOLE).await;
    for transcript in [&mut read.0, &mut read.1] {
        transcript.apply(FrontendEvent::AssistantTextDelta("goes on".into()));
    }
    assert_alike(&read);
    fixture.done().await;
}

#[tokio::test]
async fn an_item_is_toggled_by_its_id_wherever_it_has_moved_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture.write(None, vec![said("older")]).await;
    let streamed = |transcript: &mut Transcript| {
        transcript.apply(FrontendEvent::ThinkingDelta("a thought".into()));
        transcript.apply(FrontendEvent::AssistantTextDelta("then words".into()));
    };
    let mut read = fixture.drawings(transcript, streamed, &WHOLE).await;
    for transcript in [&mut read.0, &mut read.1] {
        let thought = transcript
            .drawn()
            .find(|entry| matches!(entry.item, Item::Thinking { .. }))
            .map(|entry| entry.id)
            .expect("the thought");
        assert!(transcript.toggle_item(thought));
    }
    assert_alike(&read);
    fixture.done().await;
}

/// The blocks no page test above holds: a nudge, words Meka wrote for the model alone, words of
/// spaces alone, the model's refusal, a redacted thought, a call sent to the background, and the
/// stop of a reply whose round ran.
#[tokio::test]
async fn every_other_block_draws_alike_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::User, vec![
                ContentBlock::Nudge {
                    kind: meka_base::conversation::NudgeKind::Checklist,
                    text: "[Checklist: items are still open.]".into(),
                },
                ContentBlock::HarnessNote {
                    note: "an image was removed".into(),
                },
                ContentBlock::Unrecognized { parts: Vec::new() },
                text("  "),
            ]),
            append(Role::Assistant, vec![
                ContentBlock::RedactedThinking {
                    data: "opaque".into(),
                    provider_fields: None,
                },
                ContentBlock::Refusal {
                    text: "I won't.".into(),
                    provider_fields: None,
                },
            ]),
        ])
        .await;
    fixture
        .reply(
            None,
            message(Role::Assistant, vec![call(
                "bg",
                "shell_execute",
                serde_json::json!({"command": "make"}),
            )]),
            record(Some(StopReason::MaxTokens), None),
        )
        .await;
    fixture
        .write(None, vec![append(Role::User, vec![result(
            "bg",
            "started",
            Some(ResultDisplay {
                background: Some(meka_base::conversation::BackgroundStart {
                    task: "7f3a1c22-0000-4000-8000-000000000000".into(),
                    subagent: None,
                }),
                ..ResultDisplay::default()
            }),
        )])])
        .await;
    assert_alike(&fixture.drawn_whole().await);
    fixture.done().await;
}
