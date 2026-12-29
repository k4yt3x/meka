//! History drawn as the screen draws it: each conversation written through the store of a runtime
//! over a temporary installation and read back through the runtime's history in pages
//! (`load_history_above`, `load_history_below`), the drawing held to what each rule says is drawn.

use base64::Engine as _;
use chrono::{DateTime, Utc};
use meka_base::{
    checklist::{ChecklistItem, ChecklistStatus},
    clock::Clock,
    config::{PromptPadding, TurnEndFact},
    conversation::{
        CompactionRecord, ContentBlock, Event, InboxClass, Message, ReplyCut, ReplyRecord,
        ResultDisplay, Role, Stop, StopReason, ToolResultContent,
    },
    error::MekaError,
    image::ImageSource,
    permission::Permission,
    turn::{CancelReason, TurnEnding, TurnSource, TurnStatus, TurnUsage},
};
use meka_runtime::{
    event::{Event as LiveEvent, MessageRef, PartDelta, PartEvent, PartRef, RowPosition},
    history::HistoryEdge,
    process::{Runtime, Serves},
};
use meka_store::{RecordedEvent, Store};
use uuid::Uuid;

use super::super::{Entry, Item, RanUnder, Settings, Transcript};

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
        let (root, runtime) =
            super::runtime_for_test(CONFIG, Clock::system(), Serves::Nothing, None, Vec::new())
                .await;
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
                    .save_event_marking_inbox(self.session, &event, &[], turn)
                    .await
                    .expect("the row is written")
                    .0,
            );
        }
        positions
    }

    /// Write `message` as a reply of `turn` the provider said `record` about.
    async fn reply(&self, turn: Option<Uuid>, message: Message, record: ReplyRecord) {
        self.store
            .save_events_atomic_marking_inbox(
                self.session,
                vec![RecordedEvent::reply(message, record)],
                &[],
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
            .save_events_atomic_marking_inbox(self.session, filler, &[], None)
            .await
            .expect("the filler is written")
            .0;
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

    /// Record client turn `id` as [`Self::turn`] does, failed on `error`.
    async fn failed_turn(&mut self, id: Uuid, error: &MekaError) {
        self.turn(id, None).await;
        self.store
            .turn_store()
            .close_turn(id, &TurnEnding::failed(error, TurnUsage::default()))
            .await
            .expect("the turn ends");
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

    /// The conversation drawn through the runtime's history: a transcript made by `make`, told
    /// where the screen opened and the session's turns, prepared by `prepare` as a screen is before
    /// it reads, then given each page of `reads`.
    async fn drawing(
        &self,
        make: fn() -> Transcript,
        prepare: impl Fn(&mut Transcript),
        reads: &[Read],
    ) -> Transcript {
        let log_end = match self.opening {
            Some(opening) => Some(opening),
            None => self
                .store
                .last_log_row(self.session)
                .await
                .expect("the log's end"),
        };
        let mut drawn = make();
        drawn.set_log_end(log_end);
        drawn.set_turn_records(
            self.runtime
                .catalog()
                .turns(self.session, None, usize::MAX)
                .await
                .expect("the turns")
                .turns,
        );
        prepare(&mut drawn);
        for read in reads {
            self.read_history(&mut drawn, log_end, *read).await;
        }
        drawn
    }

    /// The conversation drawn whole from one page, by the default settings.
    async fn drawn_whole(&self) -> Transcript {
        self.drawing(transcript, |_| {}, &WHOLE).await
    }

    /// Read `read` through the runtime's catalog, as the screen does: a page of history, with no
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

/// What `transcript` draws, its items alone.
fn items_of(transcript: &Transcript) -> Vec<Item> {
    transcript.drawn().map(|entry| entry.item.clone()).collect()
}

/// What `transcript` draws, by the kind of each item.
fn kinds(transcript: &Transcript) -> Vec<&'static str> {
    transcript
        .drawn()
        .map(|entry| match &entry.item {
            Item::Prompt { .. } => "prompt",
            Item::Text { .. } => "text",
            Item::TurnEnd(_) => "end",
            Item::Notice { .. } => "note",
            _ => "other",
        })
        .collect()
}

/// The closing rows `transcript` draws.
fn turn_end_texts(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::TurnEnd(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The ids of the calls `transcript` draws.
fn calls_drawn(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// What each prompt `transcript` draws ran under.
fn ran(transcript: &Transcript) -> Vec<RanUnder> {
    transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::Prompt { ran_under, .. } => Some(*ran_under),
            _ => None,
        })
        .collect()
}

/// The notices `transcript` draws.
fn notes(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn transcript() -> Transcript {
    with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec())
}

/// The part a turn's reply streams into, which no row of history holds yet.
fn streaming_part() -> PartRef {
    PartRef {
        turn_id: None,
        message: MessageRef(1),
        index: 0,
    }
}

/// The answer's `words`, streamed into a reply no row holds yet.
fn answer(words: &str) -> LiveEvent {
    LiveEvent::Part(PartEvent::Delta {
        part: streaming_part(),
        delta: PartDelta::Text(words.to_string()),
    })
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
    let picture = meka_host::render::tui::Picture::from_bytes(
        &base64::engine::general_purpose::STANDARD
            .decode(png())
            .expect("the bytes"),
    );
    let read = fixture
        .drawing(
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
    assert!(matches!(&drawn(&read)[..], [(Item::Image(shown), ..)] if *shown == picture));
    let unread = fixture.drawn_whole().await;
    assert!(
        matches!(&drawn(&unread)[..], [(Item::Image(shown), ..)]
            if *shown == meka_host::render::tui::Picture::unread()),
        "{:?}",
        drawn(&unread)
    );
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
        .write(None, vec![asked("in no recorded turn")])
        .await;
    let read = fixture.drawn_whole().await;
    assert_eq!(ran(&read), vec![
        RanUnder::Level(Permission::Workspace),
        RanUnder::Unrecorded
    ]);
    fixture.done().await;
}

/// A compaction's boundary, written by a compaction's turn of its own behind a compaction that
/// failed, the turn said by its divider alone, and again inside a turn a person opened.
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
    assert!(
        record
            .note()
            .starts_with("Compacted the conversation on user request. Wrote 1 memory: notes."),
    );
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
    let read = fixture.drawn_whole().await;
    // Each boundary: the row in the words that say what set it going, the memory it wrote one of
    // its steps, the call that handed the summary in no step, and the summary, each of the three
    // the compaction's own.
    let shown = drawn(&read);
    let heads: Vec<usize> = shown
        .iter()
        .enumerate()
        .filter(|(_, (item, ..))| matches!(item, Item::Compaction { .. }))
        .map(|(at, _)| at)
        .collect();
    assert_eq!(heads.len(), 2, "{shown:#?}");
    for head in heads {
        let Some(
            [
                (
                    Item::Compaction {
                        headline,
                        departures,
                    },
                    None,
                    ..,
                ),
                (Item::Thinking { .. }, thought, ..),
                (
                    Item::ToolCall {
                        name,
                        result: Some(_),
                        ..
                    },
                    call,
                    ..,
                ),
                (Item::CompactionSummary { text }, summary, ..),
            ],
        ) = shown.get(head..head + 4)
        else {
            panic!("a compaction row and its three items: {shown:#?}");
        };
        assert_eq!(headline, "Compacted the conversation on user request.");
        assert!(departures.is_empty(), "{departures:?}");
        assert_eq!(name, "memory_write");
        assert_eq!(text, "a summary\n\n[Checklist]\n\n1. carried over");
        assert_eq!([*thought, *call, *summary], [Some(head); 3], "{shown:#?}");
    }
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
    let read = fixture.drawn_whole().await;
    let changes: Vec<Option<meka_base::conversation::Change>> = items_of(&read)
        .into_iter()
        .filter_map(|item| match item {
            Item::ToolCall { change, .. } => Some(change),
            _ => None,
        })
        .collect();
    assert_eq!(
        changes,
        [
            Some(meka_base::conversation::Change::between(
                Some("a\n"),
                Some("b\n")
            )),
            None,
            None,
            None
        ],
        "an edit stands for the change its input describes; a failed edit, a write and a memory's \
         write for none"
    );
    fixture.done().await;
}

#[tokio::test]
async fn a_resumed_call_reads_as_the_live_one_through_the_runtime() {
    use meka_base::ports::ToolOutputMetadata;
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
    let read = fixture.drawn_whole().await;
    let shown: Vec<String> = read
        .drawn()
        .flat_map(|entry| {
            crate::view::entry_lines(entry, 80, std::path::Path::new("/w"), PromptPadding::Full)
        })
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();
    for expected in [
        "• file_edit a.txt  +1 -1",
        "    2 - b",
        "• file_write new.txt  +1 -1",
        "• shell_execute make  exit 2",
        "• mcp__exa__web_search_exa ratatui",
        "  └ □ first thing",
    ] {
        assert!(
            shown.iter().any(|row| row == expected),
            "{expected:?} in {shown:#?}"
        );
    }
    assert!(
        !shown
            .iter()
            .any(|row| row.contains("Exit code") || row.contains("streamed")),
        "the code is on the row: {shown:#?}"
    );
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
    let read = fixture.drawn_whole().await;
    let lists: Vec<Vec<ChecklistItem>> = items_of(&read)
        .into_iter()
        .filter_map(|item| match item {
            Item::Checklist { items } => Some(items),
            _ => None,
        })
        .collect();
    assert_eq!(
        lists,
        vec![
            listed(ChecklistStatus::Pending),
            listed(ChecklistStatus::InProgress)
        ],
        "the unchanged list is not drawn again, and the emptied one draws nothing"
    );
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
    let read = fixture.drawn_whole().await;
    let shown = items_of(&read);
    assert_eq!(shown.len(), 4, "{shown:?}");
    assert!(matches!(&shown[0], Item::Prompt { text, .. } if text == "list the files"));
    assert!(matches!(&shown[1], Item::Thinking { ended: true, .. }));
    assert!(
        matches!(&shown[2], Item::ToolCall { result: Some(result), state: super::super::ToolState::Done { is_error: false }, .. } if result == "a b")
    );
    assert!(matches!(&shown[3], Item::Text { text, streaming: false } if text == "Two files."));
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
    let read = fixture.drawn_whole().await;
    let shown = items_of(&read);
    assert_eq!(shown.len(), 5, "{shown:?}");
    assert!(
        matches!(&shown[0], Item::Notice { text, .. } if text == "Running skill 'review'."),
        "{shown:?}"
    );
    assert!(
        matches!(&shown[1], Item::Prompt { text, .. } if text == "the parser"),
        "{shown:?}"
    );
    assert!(matches!(&shown[2], Item::Image(_)), "{shown:?}");
    assert!(
        matches!(&shown[3], Item::Prompt { text, .. } if text == "compare @a.rs with the old one"),
        "{shown:?}"
    );
    assert!(
        matches!(&shown[4], Item::Notice { text, .. } if text == "Running skill 'review'."),
        "{shown:?}"
    );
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
    let first = fixture.drawing(transcript, |_| {}, &newer).await;
    let before: Vec<u64> = first.drawn().map(|entry| entry.id).collect();
    assert_eq!(before.len(), 1, "the result waits for its call");
    assert!(first.has_more_above());
    assert_eq!(first.window_floor(), Some(positions[2]));
    let both = [Read::Above(positions[2]), Read::Above(0)];
    let read = fixture.drawing(transcript, |_| {}, &both).await;
    let shown = items_of(&read);
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert!(matches!(&shown[0], Item::Text { text, .. } if text == "Earlier."));
    assert!(
        matches!(&shown[1], Item::ToolCall { result: Some(result), .. } if result == "a b"),
        "the result found its call: {shown:?}"
    );
    let after: Vec<u64> = read.drawn().map(|entry| entry.id).collect();
    assert_eq!(
        &after[2..],
        &before[..],
        "the rows already shown keep their ids"
    );
    assert!(!read.has_more_above());
    assert_eq!(read.window_floor(), Some(positions[0]));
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
            .save_events_atomic_marking_inbox(fixture.session, log, &[], None)
            .await
            .expect("the rows")
            .0;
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
        let bound = super::super::HISTORY_WINDOW_ROWS;
        let filled = fixture.drawing(transcript, live, &up[..4]).await;
        assert!(filled.is_attached());
        // Four pages fill the window to its bound: but for the repair history leaves out, which
        // the newest page ends short of.
        assert_eq!(
            filled.rows_held(),
            bound - usize::from(withdrawn),
            "four pages fill the window"
        );
        assert_eq!(
            filled.drawn_len(),
            filled.window.len() + 1,
            "the window and the tail"
        );
        for read in [&up[..5], &up[..]] {
            let detached = fixture.drawing(transcript, live, read).await;
            assert!(
                !detached.is_attached(),
                "the newest page went to keep the bound, taking the tail off screen"
            );
            assert_eq!(
                detached.rows_held(),
                bound,
                "each page read above the full window lets exactly one page go"
            );
            assert_eq!(detached.drawn_len(), detached.window.len());
            assert!(
                !items_of(&detached)
                    .iter()
                    .any(|item| matches!(item, Item::Text { text, .. } if text == "live")),
                "the tail is not drawn while the window is cut from it"
            );
        }
        let down = [up.as_slice(), &[Read::Below(page(1) - 1)]].concat();
        // The call that ends the page read back down is drawn again, its result on the page below
        // not read yet.
        let read = fixture.drawing(transcript, live, &down).await;
        assert!(!read.is_attached());
        let edge: Vec<Option<String>> = items_of(&read)
            .into_iter()
            .filter_map(|item| match item {
                Item::ToolCall { id, result, .. } if id == "edge" => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(edge, [None], "{:#?}", items_of(&read).last());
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
            let mut read = fixture.drawing(transcript, live, &back).await;
            assert!(read.is_attached(), "the page reached the opening row");
            assert!(
                items_of(&read)
                    .iter()
                    .any(|item| matches!(item, Item::Text { text, .. } if text == "live")),
                "and the tail is drawn again"
            );
            assert!(
                read.has_more_above(),
                "the oldest page went to keep the bound"
            );
            read.drop_window();
            assert_eq!(
                read.drawn_len(),
                1,
                "only the tail, until the last page is read again"
            );
            assert!(read.is_attached() && read.has_more_above());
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
    let read = fixture.drawn_whole().await;
    let shown = drawn(&read);
    assert!(
        matches!(&shown[0].0, Item::Compaction { headline, departures }
            if headline == "Autocompacted the conversation after context usage crossed the ceiling."
                && departures.is_empty()),
        "{shown:#?}"
    );
    assert!(
        matches!(&shown[1].0, Item::Notice { text, .. } if text == "Rewound 1 turn"),
        "{shown:#?}"
    );
    // The failed turn's error, as the live screen drew it, then its closing row.
    assert_eq!(
        kinds(&read)[2..5],
        ["prompt", "other", "end"],
        "the withdrawn prompt's repair draws nothing: {shown:#?}"
    );
    assert!(
        matches!(&shown[5..7], [
            (Item::Compaction { .. }, None, ..),
            (Item::ToolCall { name, input: Some(input), .. }, Some(5), ..),
        ] if name == "memory_write" && input["name"] == "release-notes"),
        "a boundary that recorded no rounds shows the memories its record names: {shown:#?}"
    );
    fixture.done().await;
}

#[tokio::test]
async fn the_banner_goes_when_the_conversation_starts_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture.write(None, vec![said("older")]).await;
    let banner = |transcript: &mut Transcript| {
        transcript.open_on(Item::Banner {
            version: "0.1.0".into(),
            revision: None,
            debug: false,
        });
    };
    let read = fixture.drawing(transcript, banner, &WHOLE).await;
    assert!(
        !items_of(&read)
            .iter()
            .any(|item| matches!(item, Item::Banner { .. })),
        "a page of history is a conversation: {:#?}",
        items_of(&read)
    );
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
    let item_id = Uuid::new_v4();
    let fixture = Fixture::new().await;
    fixture
        .write(None, vec![
            append(Role::User, vec![ContentBlock::Inbox {
                item_id: Some(item_id),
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
        .drawing(
            transcript,
            |transcript| transcript.remember_background_tasks(vec![task.clone()]),
            &WHOLE,
        )
        .await;
    let shown = items_of(&read);
    assert!(
        matches!(
            &shown[0],
            Item::Prompt {
                text,
                class: Some(InboxClass::Steer),
                inbox_id: Some(id),
                delivered: true,
                ran_under: RanUnder::Unrecorded,
            } if text == "also check the logs" && *id == item_id
        ),
        "an inbox item is the prompt it was, labeled: {:?}",
        shown[0]
    );
    assert_eq!(notes(&read), vec![
        "Schedule 1a2b3c4d fired: remind me to stretch",
        "Background task 7f3a1c22 finished after 30s",
        "Background task report",
    ]);
    assert!(
        !shown.iter().any(|item| matches!(item, Item::Prompt { text, .. } if text.contains("[Schedule ") || text.contains("[Background"))),
        "nothing Meka wrote is shown as a prompt: {shown:?}"
    );
    fixture.done().await;
}

/// A log written as a rewind and a join write it, the joined message holding the prompt it took
/// back and more: the store works out what each took. Read whole, split after each row, and in
/// three shorter logs: one whose rows name no turn, one whose only repair is a join, and one
/// whose prompt a turn withdrew.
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
    let read = whole.drawing(transcript, |_| {}, &WHOLE).await;
    let whole_kinds = kinds(&read);
    assert_eq!(whole_kinds, vec![
        "prompt", "text", "end", "note", "prompt", "text", "end"
    ]);
    assert!(
        matches!(&items_of(&read)[3], Item::Notice { text, .. } if text == "Rewound 2 turns"),
        "{:?}",
        items_of(&read)
    );
    let positions: Vec<i64> = whole
        .store
        .log_page_before(whole.session, None, usize::MAX)
        .await
        .expect("the log")
        .iter()
        .map(|row| row.id)
        .collect();
    for edge in positions.iter().skip(1) {
        let split = [Read::Above(*edge), Read::Above(0)];
        let read = whole.drawing(transcript, |_| {}, &split).await;
        assert_eq!(kinds(&read), whole_kinds, "split at row {edge}");
    }
    whole.done().await;
    // The prompts the join's row holds, the one it took back and what joined it, each drawn once
    // as the prompt its block is, and the row taken back not at all.
    let joined = |transcript: &Transcript, at: usize| {
        let shown = items_of(transcript);
        assert!(
            matches!(&shown[at..at + 2], [Item::Prompt { text: taken, .. }, Item::Prompt { text: more, .. }]
                if taken == "two?" && more == "and this"),
            "{shown:#?}"
        );
        assert_eq!(
            shown
                .iter()
                .filter(|item| matches!(item, Item::Prompt { text, .. } if text == "two?"))
                .count(),
            1,
            "{shown:#?}"
        );
    };
    // A log whose rows name no turn: a join in it is no rewind either, and its repair row says
    // nothing.
    for (turned, rows, expected) in [
        (false, 6, vec!["prompt", "text", "prompt", "prompt", "text"]),
        (true, 6, vec![
            "prompt", "text", "end", "prompt", "prompt", "text", "end",
        ]),
        (true, 4, vec!["prompt", "text", "end", "prompt", "end"]),
    ] {
        let fixture = written(turned, rows).await;
        let read = fixture.drawn_whole().await;
        assert_eq!(kinds(&read), expected, "{:?}", items_of(&read));
        if rows == 6 {
            joined(&read, if turned { 3 } else { 2 });
        }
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
            log.iter().any(|row| row.said_for_test().is_some()),
            "a kept copy stands alone"
        );
        let read = fixture.drawn_whole().await;
        let drawn = drawn(&read);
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
            for row in log.iter().skip(1) {
                let split = [Read::Above(row.id), Read::Above(0)];
                let split_read = fixture.drawing(transcript, |_| {}, &split).await;
                assert_eq!(
                    items_of(&split_read),
                    items_of(&read),
                    "split at row {}",
                    row.id
                );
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
    // A turn after the stopped one, which ends the stopped one's run.
    let after = Uuid::new_v4();
    fixture.turn(after, Some(TurnStatus::Succeeded)).await;
    fixture
        .write(Some(after), vec![asked("three?"), said("Three.")])
        .await;
    let read = fixture.drawn_whole().await;
    assert_eq!(calls_drawn(&read), ["ran"]);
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
    let read = cut.drawn_whole().await;
    assert!(calls_drawn(&read).is_empty(), "{:?}", calls_drawn(&read));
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
    let read = paged.drawing(every_fact, |_| {}, &reads).await;
    assert!(calls_drawn(&read).is_empty(), "{:?}", calls_drawn(&read));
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
    let read = scrolled.drawing(every_fact, |_| {}, &reads).await;
    assert!(calls_drawn(&read).is_empty(), "{:?}", calls_drawn(&read));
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
    // A call of the open turn nothing answered stays, whatever turn ends after it.
    let last = Uuid::new_v4();
    fixture.turn(last, Some(TurnStatus::Succeeded)).await;
    fixture
        .write(Some(open), vec![Event::Append(calls("pending"))])
        .await;
    fixture
        .write(Some(last), vec![asked("five?"), said("Five.")])
        .await;
    let read = fixture.drawn_whole().await;
    // The stopped turn says so ahead of its closing row, as the live screen did.
    assert_eq!(kinds(&read), vec![
        "prompt", "text", "end", "prompt", "text", "note", "end", "prompt", "text", "prompt",
        "text", "other", "prompt", "text", "end"
    ]);
    let texts = turn_end_texts(&read);
    assert!(
        texts[0].starts_with("Finished on 2026-10-1") && texts[0].ends_with("after 3m 17s"),
        "{texts:?}"
    );
    assert!(
        texts[1].starts_with("Interrupted on 2026-10-1"),
        "{texts:?}"
    );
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
    let read = straddling.drawing(transcript, |_| {}, &reads).await;
    assert_eq!(kinds(&read), vec![
        "prompt", "text", "end", "prompt", "text", "text", "end"
    ]);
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
    let read = at_the_join.drawing(transcript, |_| {}, &reads).await;
    assert_eq!(kinds(&read), vec![
        "prompt", "text", "end", "prompt", "text", "end"
    ]);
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
    let read = fixture.drawing(transcript, |_| {}, &up).await;
    assert!(!read.is_attached(), "the newest page went");
    assert_eq!(
        kinds(&read),
        vec!["prompt", "text", "end", "prompt", "text", "end"],
        "the newest page is out and the middle one still closes its turn at the join"
    );
    let back = [up.as_slice(), &[Read::Below(newest[1])]].concat();
    let read = fixture.drawing(transcript, |_| {}, &back).await;
    assert_eq!(kinds(&read), vec![
        "prompt", "text", "end", "prompt", "text", "note", "end"
    ]);
    let texts = turn_end_texts(&read);
    assert!(
        texts[0].starts_with("Finished") && texts[1].starts_with("Interrupted"),
        "the oldest page went, the middle one kept its row and the newest closed itself: {texts:?}"
    );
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
        transcript.take(&LiveEvent::Checklist(listed(ChecklistStatus::Pending)));
    };
    let lists = |transcript: &Transcript| {
        transcript
            .drawn()
            .filter(|entry| matches!(entry.item, Item::Checklist { .. }))
            .count()
    };
    let mut read = fixture.drawing(transcript, announced, &WHOLE).await;
    assert_eq!(lists(&read), 1);
    announced(&mut read);
    assert_eq!(lists(&read), 1, "{:?}", items_of(&read));
    read.take(&LiveEvent::Checklist(listed(ChecklistStatus::InProgress)));
    assert_eq!(lists(&read), 2);
    fixture.done().await;
}

/// Three replies in one conversation: one stopped at the output limit, one stopped to have its
/// calls run, one whose calls never ran; then one whose results another turn holds.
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
    // What stopped a reply is said by its own turn alone.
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
    let read = fixture.drawn_whole().await;
    assert_eq!(notes(&read), ["Reply hit the output limit"]);
    assert!(
        matches!(&items_of(&read)[..3], [
            Item::ToolCall { .. },
            Item::Checklist { .. },
            Item::Notice { .. }
        ]),
        "{:?}",
        items_of(&read)
    );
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
    let read = fixture.drawn_whole().await;
    let texts: Vec<String> = items_of(&read)
        .into_iter()
        .filter_map(|item| match item {
            Item::Text { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["The answer is 42."]);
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
    let read = fixture.drawn_whole().await;
    assert_eq!(items_of(&read), vec![Item::note(
        "The model returned no answer"
    )]);
    fixture.done().await;
}

/// A reply whose provider said why it was left unfinished says so in the provider's words, as a
/// warning, in place of the note that it answered nothing; one that also wrote words says it
/// under them. The words are a provider's, so what would steer the terminal is taken out of
/// them, and their markdown is read as an answer's is, a link as its words and where it goes.
/// What a provider says of a reply that ended as an answer is not said, and such a reply with
/// nothing in it is still said to have answered nothing.
#[tokio::test]
async fn a_stop_s_explanation_is_said_in_place_of_no_answer_through_the_runtime() {
    let stopped = |reason: StopReason, explanation: &str| ReplyRecord {
        stop: Some(Stop {
            explanation: Some(explanation.to_string()),
            ..Stop::of(reason)
        }),
        ..record(None, None)
    };
    let declined = |explanation: &str| stopped(StopReason::Refusal, explanation);
    let said = |words: &str| Item::Notice {
        level: meka_base::ports::NoticeLevel::Warn,
        text: words.to_string(),
    };
    let fixture = Fixture::new().await;
    fixture
        .reply(
            None,
            message(Role::Assistant, Vec::new()),
            declined("Safeguards \u{1b}[31mflagged this message."),
        )
        .await;
    fixture
        .reply(
            None,
            message(Role::Assistant, vec![text("Partway")]),
            declined("And [this one](https://a.example/b)."),
        )
        .await;
    fixture
        .reply(
            None,
            message(Role::Assistant, Vec::new()),
            stopped(StopReason::EndTurn, "The model stopped."),
        )
        .await;
    let read = fixture.drawn_whole().await;
    assert_eq!(items_of(&read), vec![
        said("Safeguards flagged this message."),
        Item::Text {
            text: "Partway".to_string(),
            streaming: false,
        },
        said("And this one (https://a.example/b)."),
        Item::note("The model returned no answer"),
    ]);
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
    let read = fixture.drawn_whole().await;
    assert!(
        !items_of(&read).contains(&Item::note("The model returned no answer")),
        "{:?}",
        items_of(&read)
    );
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
    for (above, expected, why) in [
        (
            vec![shell(), answered("call_0", "first"), shell()],
            vec![Some("first".to_string()), Some("second".to_string())],
            "the result goes to the call that has none",
        ),
        (
            vec![shell(), shell(), answered("call_0", "first")],
            vec![Some("second".to_string()), Some("first".to_string())],
            "a call that has its result keeps it",
        ),
        (
            vec![shell(), shell()],
            vec![None, Some("second".to_string())],
            "of two calls with none, the later is the one the result follows",
        ),
    ] {
        let fixture = Fixture::new().await;
        fixture.write(None, above).await;
        let below = fixture
            .write(None, vec![answered("call_0", "second")])
            .await;
        let reads = [Read::Above(below[0]), Read::Above(0)];
        let read = fixture.drawing(transcript, |_| {}, &reads).await;
        let results: Vec<Option<String>> = items_of(&read)
            .into_iter()
            .filter_map(|item| match item {
                Item::ToolCall { result, .. } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results, expected, "{why}");
        fixture.done().await;
    }
    // And a result the call on its own page took is owed to no call above it: of two calls with
    // one id, the earlier, on the page above, stays unanswered.
    let fixture = Fixture::new().await;
    let rows = fixture
        .write(None, vec![shell(), shell(), answered("call_0", "second")])
        .await;
    let reads = [Read::Above(rows[1]), Read::Above(0)];
    let read = fixture.drawing(transcript, |_| {}, &reads).await;
    assert_eq!(results(&read), [
        ("call_0".to_string(), None),
        shows("call_0", "second")
    ]);
    fixture.done().await;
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
    let read = fixture.drawing(transcript, |_| {}, &reads).await;
    let results: Vec<Option<String>> = drawn(&read)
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

/// The calls `transcript` draws, each by its id with the result it shows.
fn results(transcript: &Transcript) -> Vec<(String, Option<String>)> {
    items_of(transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::ToolCall { id, result, .. } => Some((id, result)),
            _ => None,
        })
        .collect()
}

/// What [`results`] says of call `id` once it shows `words` as its result.
fn shows(id: &str, words: &str) -> (String, Option<String>) {
    (id.to_string(), Some(words.to_string()))
}

/// The result of call `id`, saying `words`, as a command that failed leaves it: an error that
/// names how the command ended and holds an image.
fn failed(id: &str, words: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: vec![
            ToolResultContent::Text {
                text: words.to_string(),
            },
            ToolResultContent::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: png(),
                },
            },
        ],
        is_error: true,
        display: Some(ResultDisplay {
            exit_code: Some(2),
            ..ResultDisplay::default()
        }),
    }
}

/// A call whose result is on the page below it keeps the result for as long as that page is held:
/// the call's page, let go of at the top as the window moves down and read again above, finds it
/// again, where a call with no result there would be taken for one that never ran. A result a
/// call has is no other call's: an earlier call of the same id that nothing answered stays
/// unanswered. A call read below the window, as the reader goes down, is answered by the page
/// read below it, whole, and drawn again.
#[tokio::test]
async fn a_call_s_page_read_back_above_finds_the_result_the_page_below_holds_through_the_runtime() {
    // Five pages, the first four each ending on a call the next one answers; any two of the
    // last three fill the window between them. The second also holds a call of a turn still
    // open, which nothing answered, under the id the third page's call has.
    let half = super::super::HISTORY_WINDOW_ROWS / 2 - 2;
    let mut fixture = Fixture::new().await;
    let (first, open, last) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    fixture.turn(first, Some(TurnStatus::Succeeded)).await;
    fixture.turn(open, None).await;
    fixture.turn(last, Some(TurnStatus::Succeeded)).await;
    fixture
        .write(Some(first), vec![
            asked("one?"),
            Event::Append(calls("old")),
        ])
        .await;
    let second = fixture
        .write(Some(first), vec![answered("old", "was"), said("One.")])
        .await;
    fixture
        .write(Some(open), vec![
            asked("two?"),
            Event::Append(calls("late")),
        ])
        .await;
    fixture
        .write(Some(last), vec![
            asked("three?"),
            Event::Append(calls("ran")),
        ])
        .await;
    let third = fixture.write(Some(last), vec![answered("ran", "ok")]).await;
    fixture.gap(half).await;
    fixture
        .write(Some(last), vec![Event::Append(calls("late"))])
        .await;
    let fourth = fixture
        .write(Some(last), vec![answered("late", "done")])
        .await;
    fixture.gap(half).await;
    let fourth_end = fixture
        .write(Some(last), vec![Event::Append(calls("last"))])
        .await;
    let fifth = fixture
        .write(Some(last), vec![append(Role::User, vec![failed(
            "last", "end",
        )])])
        .await;
    fixture.gap(half).await;
    let end = fixture.write(Some(last), vec![said("Three.")]).await;
    let unanswered = ("late".to_string(), None);
    let up = [
        Read::Above(fifth[0]),
        Read::Above(fourth[0]),
        Read::Above(third[0]),
        Read::Above(second[0]),
    ];
    let read = fixture.drawing(transcript, |_| {}, &up).await;
    assert!(!read.is_attached(), "the newest pages went");
    assert_eq!(results(&read), [
        unanswered.clone(),
        shows("ran", "ok"),
        shows("late", "done")
    ]);
    // Down a page, which lets the second go at the top, and up again: the second page's call
    // finds its result on the third, and its unanswered call takes nothing of the fourth's,
    // which the third page's call was given as the fourth was read below it.
    let down = [up.as_slice(), &[Read::Below(fourth_end[0])]].concat();
    let back = [down.as_slice(), &[Read::Above(second[0])]].concat();
    let read = fixture.drawing(transcript, |_| {}, &back).await;
    assert_eq!(results(&read), [
        unanswered.clone(),
        shows("ran", "ok"),
        shows("late", "done")
    ]);
    // Down to the end, which lets the third go too, and all the way up: the third page's call
    // finds its result on the fourth, a page read below the window.
    let to_the_end = [down.as_slice(), &[Read::Below(end[0])]].concat();
    let read = fixture.drawing(transcript, |_| {}, &to_the_end).await;
    assert_eq!(
        results(&read),
        [shows("last", "end")],
        "the fourth page's call, read below the window, is answered by the page read below it"
    );
    let call_last = |read: &Transcript| {
        drawn(read)
            .into_iter()
            .find(|(item, ..)| matches!(item, Item::ToolCall { id, .. } if id == "last"))
            .expect("the call is drawn")
    };
    let (answered_below, .., redrawn_at) = call_last(&read);
    let whole = fixture.drawn_whole().await;
    assert_eq!(
        answered_below,
        call_last(&whole).0,
        "as a read of the whole log draws it"
    );
    let (.., drawn_at) = call_last(&fixture.drawing(transcript, |_| {}, &down).await);
    assert!(redrawn_at > drawn_at, "and it is drawn again, answered");
    let to_the_top = [to_the_end.as_slice(), &[
        Read::Above(third[0]),
        Read::Above(second[0]),
        Read::Above(0),
    ]]
    .concat();
    let read = fixture.drawing(transcript, |_| {}, &to_the_top).await;
    assert_eq!(
        results(&read),
        [
            shows("old", "was"),
            unanswered,
            shows("ran", "ok"),
            shows("late", "done")
        ],
        "read back above, each call has its own result"
    );
    fixture.done().await;
}

/// The calls of one round, their results on the page below, each take their own, and are drawn as
/// a read of the whole log draws them: an error that names how its command ended and holds an
/// image, a call nothing answered, which takes none. Two calls a backend gave one id each take
/// their own too, which only the page between them and their results tells apart.
#[tokio::test]
async fn the_calls_of_one_round_each_take_their_own_result_from_the_page_below_through_the_runtime()
{
    for (first, second, second_answered) in [
        ("left", "right", true),
        ("left", "right", false),
        ("call_0", "call_0", true),
    ] {
        let fixture = Fixture::new().await;
        let command = |words: &str| serde_json::json!({ "command": words });
        let mut answers = vec![failed(first, "FIRST")];
        if second_answered {
            answers.push(result(second, "SECOND", None));
        }
        let rows = fixture
            .write(None, vec![
                append(Role::Assistant, vec![
                    call(first, "shell_execute", command("false")),
                    call(second, "shell_execute", command("ls")),
                ]),
                append(Role::User, answers),
            ])
            .await;
        let reads = [Read::Above(rows[1]), Read::Above(0)];
        let paged = fixture.drawing(transcript, |_| {}, &reads).await;
        assert_eq!(results(&paged), [
            shows(first, "FIRST"),
            (
                second.to_string(),
                second_answered.then(|| "SECOND".to_string())
            )
        ]);
        // Calls that share an id are told apart only where their results are on another page:
        // on one page every result goes to the last call with its id.
        if first != second {
            let whole = fixture.drawn_whole().await;
            assert_eq!(items_of(&paged), items_of(&whole));
        }
        fixture.done().await;
    }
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
    let shown: Vec<String> = items_of(&read)
        .into_iter()
        .map(|item| match item {
            Item::ToolCall { id, .. } => format!("call {id}"),
            Item::Notice { text, .. } => text,
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        shown,
        ["call c1", "Schedule 1a2b3c4d fired: check the deploy"],
        "a stored fire says no lateness, after the round's results"
    );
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
    let read = fixture.drawn_whole().await;
    let kinds: Vec<&str> = items_of(&read)
        .iter()
        .map(|item| match item {
            Item::ToolCall { .. } => "call",
            Item::Checklist { .. } => "checklist",
            Item::Notice { .. } => "report",
            Item::Prompt { .. } => "prompt",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["call", "checklist", "report", "prompt"]);
    fixture.done().await;
}

#[tokio::test]
async fn a_resumed_session_s_checklist_waits_for_its_first_page_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture.write(None, vec![said("before")]).await;
    let switched = |transcript: &mut Transcript| {
        transcript.push(Item::note("from the session before"));
        transcript.forget_session();
        transcript.take(&LiveEvent::Checklist(listed(ChecklistStatus::Pending)));
        transcript.take(&answer("an answer "));
        assert!(
            !items_of(transcript)
                .iter()
                .any(|item| matches!(item, Item::Checklist { .. })),
            "held for the page: {:?}",
            items_of(transcript)
        );
    };
    let mut read = fixture.drawing(transcript, switched, &WHOLE).await;
    read.take(&answer("goes on"));
    assert!(
        matches!(&items_of(&read)[..], [Item::Text { .. }, Item::Checklist { .. }, Item::Text { text, .. }]
            if text == "an answer goes on"),
        "{:?}",
        items_of(&read)
    );
    fixture.done().await;
}

#[tokio::test]
async fn an_item_is_toggled_by_its_id_wherever_it_has_moved_through_the_runtime() {
    let fixture = Fixture::new().await;
    fixture.write(None, vec![said("older")]).await;
    let streamed = |transcript: &mut Transcript| {
        transcript.take(&LiveEvent::Part(PartEvent::Delta {
            part: streaming_part(),
            delta: PartDelta::Reasoning("a thought".into()),
        }));
        transcript.take(&answer("then words"));
    };
    let mut read = fixture.drawing(transcript, streamed, &WHOLE).await;
    let expanded = |transcript: &Transcript, id: u64| {
        transcript
            .drawn()
            .find(|entry| entry.id == id)
            .map(|entry| entry.expanded)
    };
    let thought = read
        .drawn()
        .find(|entry| matches!(entry.item, Item::Thinking { .. }))
        .map(|entry| entry.id)
        .expect("the thought");
    let before = expanded(&read, thought);
    assert!(read.toggle_item(thought));
    assert_eq!(expanded(&read, thought), before.map(|expanded| !expanded));
    fixture.done().await;
}

/// The blocks no page test above holds, each drawn as its kind says: a nudge as its counted
/// direction's replay, words Meka wrote for the model alone, an unrecognized block and words of
/// spaces alone as nothing, the model's refusal as its words, a redacted thought as a thought, a
/// call sent to the background as the task it started, and the stop of a reply whose round ran.
#[tokio::test]
async fn the_other_blocks_draw_as_their_kinds_say_through_the_runtime() {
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
    let read = fixture.drawn_whole().await;
    let shown = items_of(&read);
    assert_eq!(shown.len(), 5, "{shown:#?}");
    assert!(
        matches!(&shown[0], Item::Notice { text, .. } if text == "Checklist: items still open, continuing"),
        "{shown:#?}"
    );
    assert!(
        matches!(&shown[1], Item::Thinking { text, ended: true, .. } if text == "[redacted thinking]"),
        "{shown:#?}"
    );
    assert!(
        matches!(&shown[2], Item::Text { text, streaming: false } if text == "I won't."),
        "{shown:#?}"
    );
    assert!(
        matches!(&shown[3], Item::ToolCall { id, result: Some(result), .. }
            if id == "bg" && result.starts_with("Background task 7f3a1c22")),
        "{shown:#?}"
    );
    assert!(
        matches!(&shown[4], Item::Notice { text, .. } if text == "Reply hit the output limit"),
        "{shown:#?}"
    );
    fixture.done().await;
}

/// A call of the log's last turn that nothing answered, on the page above the one that ends the
/// turn with the log, never ran: the window holds the opening row, so the turn ends below the page
/// read, and its call is taken out as the page is put above.
#[tokio::test]
async fn a_call_the_log_s_last_turn_never_ran_goes_from_the_page_above_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let last = Uuid::new_v4();
    fixture.turn(last, Some(TurnStatus::Succeeded)).await;
    fixture
        .write(Some(last), vec![
            asked("go?"),
            Event::Append(calls("unrun")),
        ])
        .await;
    let newest = fixture.write(Some(last), vec![said("Cut short.")]).await;
    let reads = [Read::Above(newest[0]), Read::Above(0)];
    let read = fixture.drawing(transcript, |_| {}, &reads).await;
    assert!(read.is_attached(), "the window holds the opening row");
    assert!(calls_drawn(&read).is_empty(), "{:?}", items_of(&read));
    assert_eq!(kinds(&read), vec!["prompt", "text", "end"]);
    fixture.done().await;
}

/// A page read back above one that opens on the row closing the turn the page above ended, after
/// the bound let the page above go, finds the row drawn there and draws it no second time.
#[tokio::test]
async fn a_page_read_back_above_a_closing_row_does_not_close_its_turn_twice_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let bound = super::super::HISTORY_WINDOW_ROWS;
    let (zero, first, second, third) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    for turn in [zero, first, second, third] {
        fixture.turn(turn, Some(TurnStatus::Succeeded)).await;
    }
    // The oldest and the newest turn each span all but two rows of the window's bound.
    fixture.write(Some(zero), vec![asked("zero?")]).await;
    fixture.gap(bound - 4).await;
    fixture.write(Some(zero), vec![said("Zero.")]).await;
    let opened = fixture
        .write(Some(first), vec![asked("one?"), said("One part.")])
        .await;
    let rest = fixture.write(Some(first), vec![said("One more.")]).await;
    let closed = fixture
        .write(Some(second), vec![asked("two?"), said("Two.")])
        .await;
    let newest = fixture.write(Some(third), vec![asked("three?")]).await;
    fixture.gap(bound - 4).await;
    fixture.write(Some(third), vec![said("Three.")]).await;
    // Up to the oldest turn, which lets the pages of the first turn's end and of the second go;
    // down again, the second's page opening on the row closing the first, until the newest turn
    // lets the first turn's pages go; then the first turn's end read back above.
    let reads = [
        Read::Above(newest[0]),
        Read::Above(closed[0]),
        Read::Above(rest[0]),
        Read::Above(opened[0]),
        Read::Above(0),
        Read::Below(rest[0]),
        Read::Below(closed[1]),
        Read::Below(i64::MAX),
        Read::Above(rest[0]),
    ];
    let read = fixture.drawing(transcript, |_| {}, &reads).await;
    let shown = items_of(&read);
    let more = shown
        .iter()
        .position(|item| matches!(item, Item::Text { text, .. } if text == "One more."))
        .unwrap_or_else(|| panic!("the first turn's end is read back: {shown:#?}"));
    assert_eq!(
        kinds(&read)[more..more + 3],
        ["text", "end", "prompt"],
        "the first turn closes once, ahead of the second's prompt: {shown:#?}"
    );
    fixture.done().await;
}

/// A turn's end reads on a replay as it did live: what a failed turn failed on, in the words its
/// record keeps, and `Interrupted` for a stopped one, each ahead of its closing row, and each drawn
/// with no closing row when the summary is switched off.
#[tokio::test]
async fn a_failed_and_a_stopped_turn_end_on_a_replay_as_they_did_live_through_the_runtime() {
    let mut fixture = Fixture::new().await;
    let (failed, stopped) = (Uuid::new_v4(), Uuid::new_v4());
    let failure = MekaError::AccountCredentialGone {
        account: "work".to_string(),
    };
    fixture.failed_turn(failed, &failure).await;
    fixture.turn(stopped, Some(TurnStatus::Canceled)).await;
    fixture.write(Some(failed), vec![asked("one?")]).await;
    fixture.write(Some(stopped), vec![asked("two?")]).await;
    let read = fixture.drawn_whole().await;
    assert_eq!(kinds(&read), [
        "prompt", "other", "end", "prompt", "note", "end"
    ]);
    let said: Vec<Item> = items_of(&read)
        .into_iter()
        .filter(|item| matches!(item, Item::Error(_) | Item::Notice { .. }))
        .collect();
    assert!(
        matches!(&said[..], [Item::Error(error), interrupted]
            if *error == failure.sentence()
                && format!("{interrupted:?}") == format!("{:?}", Item::interrupted())),
        "{said:?}"
    );
    let read = fixture
        .drawing(|| with_summary(Vec::new()), |_| {}, &WHOLE)
        .await;
    assert_eq!(kinds(&read), ["prompt", "other", "prompt", "note"]);
    fixture.done().await;
}
