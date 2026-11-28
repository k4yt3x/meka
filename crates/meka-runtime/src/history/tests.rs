use std::time::Duration;

use meka_base::{
    clock::Clock,
    conversation::{
        CompactionRecord, CompactionTrigger, ContentBlock, Conversation, Event, FailedCompaction,
        Message, ReplyCut, ReplyRecord,
    },
    error::RecordedFailure,
    permission::Permission,
    turn::TurnSource,
};
use meka_store::RecordedEvent;

use super::*;

fn start() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

async fn store() -> Store {
    Store::with_clock_for_test(Clock::following_tokio_for_test(start())).await
}

/// A session's rows as the tests write them, a second of the clock apart.
struct Log {
    store: Store,
    session: Uuid,
}

impl Log {
    async fn new() -> Self {
        let store = store().await;
        let session = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("a session");
        Self { store, session }
    }

    async fn turn(&self) -> Uuid {
        let turn = Uuid::new_v4();
        self.store
            .turn_store()
            .open_turn(
                self.session,
                turn,
                TurnSource::Client,
                Permission::Read,
                &self.store.clock().now().to_rfc3339(),
            )
            .await
            .expect("a turn");
        turn
    }

    /// The position the last write took and when.
    async fn written(&self) -> (RowPosition, DateTime<Utc>) {
        let position = self
            .store
            .last_log_row(self.session)
            .await
            .expect("the log's end")
            .expect("a row");
        let at = self.store.clock().now();
        tokio::time::advance(Duration::from_secs(1)).await;
        (RowPosition(position), at)
    }

    async fn save(&self, event: Event, turn: Option<Uuid>) -> (RowPosition, DateTime<Utc>) {
        self.store
            .save_event_marking_inbox(self.session, &event, &[], turn)
            .await
            .expect("saved");
        self.written().await
    }

    async fn conversation(&self) -> Conversation {
        Conversation::from_events(self.store.load_events(self.session).await.expect("the log"))
    }

    async fn rewind(&self, turns: usize) -> (RowPosition, DateTime<Utc>) {
        let rewind = self
            .conversation()
            .await
            .rewind(turns)
            .expect("turns to rewind");
        self.store
            .save_rewind(self.session, &rewind)
            .await
            .expect("rewound");
        self.written().await
    }

    async fn compact(&self, kept: &[Message], turn: Option<Uuid>) -> (RowPosition, DateTime<Utc>) {
        let boundary = Event::CompactBoundary {
            summary: Message::user("the summary"),
            replaced_count: self.conversation().await.len(),
            record: CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        };
        self.store
            .save_compaction(self.session, &boundary, kept, turn)
            .await
            .expect("compacted");
        let boundary = self
            .store
            .last_log_row(self.session)
            .await
            .expect("the log's end")
            .expect("a row")
            - i64::try_from(kept.len()).expect("a few");
        let (_, at) = self.written().await;
        (RowPosition(boundary), at)
    }

    async fn page(&self, edge: HistoryEdge, limit: usize) -> HistoryPage {
        history(&self.store, self.session, edge, limit)
            .await
            .expect("a page")
    }

    async fn whole(&self) -> Vec<Recorded> {
        let page = self.page(HistoryEdge::Before(None), 1000).await;
        assert!(!page.more);
        page.entries
    }
}

fn message(
    (position, at): (RowPosition, DateTime<Utc>),
    turn_id: Option<Uuid>,
    body: Message,
    reply: Option<ReplyRecord>,
) -> Recorded {
    Recorded {
        position,
        turn_id,
        written_in: turn_id,
        at,
        row: Row::Message {
            body: Arc::new(body),
            reply,
        },
        preview: None,
    }
}

fn failed(error: Option<RecordedFailure>) -> FailedCompaction {
    FailedCompaction {
        trigger: CompactionTrigger::Manual,
        memories_written: Vec::new(),
        checkpoint: Vec::new(),
        summarizer: Vec::new(),
        error,
    }
}

#[tokio::test(start_paused = true)]
async fn each_kind_of_row_reads_back_as_the_row_it_records() {
    let log = Log::new().await;
    let first = log.turn().await;
    let question = log
        .save(Event::Append(Message::user("one?")), Some(first))
        .await;
    let record = ReplyRecord {
        stop: None,
        cut: Some(ReplyCut::Stopped),
        model: Some("a-model".to_string()),
        profile: Some("test-profile".to_string()),
        usage: None,
        provider_fields: None,
    };
    log.store
        .save_events_atomic_marking_inbox(
            log.session,
            vec![RecordedEvent::reply(
                Message::assistant_text("One."),
                record.clone(),
            )],
            &[],
            Some(first),
        )
        .await
        .expect("a reply");
    let answer = log.written().await;
    let compaction = log.compact(&[], Some(first)).await;
    let stopped = log
        .save(Event::CompactionFailed(failed(None)), Some(first))
        .await;
    let error = Some(RecordedFailure::Sentence("It failed.".to_string()));
    let refused = log
        .save(Event::CompactionFailed(failed(error.clone())), Some(first))
        .await;

    let second = log.turn().await;
    let taken = [
        log.save(Event::Append(Message::user("two?")), Some(second))
            .await
            .0,
        log.save(Event::Append(Message::assistant_text("Two.")), Some(second))
            .await
            .0,
    ];
    let rewind = log.rewind(1).await;

    let third = log.turn().await;
    let prompt = Message::user("three?");
    let mut joined = prompt.clone();
    joined.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    let withdrawn = log.save(Event::Append(prompt), Some(third)).await.0;
    let join = log
        .save(
            Event::Repair {
                replaced_count: 1,
                messages: Vec::new(),
            },
            Some(third),
        )
        .await;
    let rejoined = log.save(Event::Append(joined.clone()), Some(third)).await;

    assert_eq!(log.whole().await, [
        message(question, Some(first), Message::user("one?"), None),
        message(
            answer,
            Some(first),
            Message::assistant_text("One."),
            Some(record)
        ),
        Recorded {
            position: compaction.0,
            turn_id: Some(first),
            written_in: Some(first),
            at: compaction.1,
            row: Row::Compaction {
                record: CompactionRecord::for_test(),
                generation: 1,
            },
            preview: None,
        },
        Recorded {
            position: stopped.0,
            turn_id: Some(first),
            written_in: Some(first),
            at: stopped.1,
            row: Row::CompactionFailed {
                failure: failed(None),
                interrupted: true,
            },
            preview: None,
        },
        Recorded {
            position: refused.0,
            turn_id: Some(first),
            written_in: Some(first),
            at: refused.1,
            row: Row::CompactionFailed {
                failure: failed(error),
                interrupted: false,
            },
            preview: None,
        },
        Recorded {
            position: rewind.0,
            turn_id: None,
            written_in: None,
            at: rewind.1,
            row: Row::Rewind {
                rows: vec![taken[0]..=taken[1]],
                turns: 1,
            },
            preview: None,
        },
        Recorded {
            position: join.0,
            turn_id: Some(third),
            written_in: Some(third),
            at: join.1,
            row: Row::Join {
                rows: vec![withdrawn..=withdrawn],
            },
            preview: None,
        },
        message(rejoined, Some(third), joined, None),
    ]);
}

#[tokio::test(start_paused = true)]
async fn paging_either_way_meets_in_the_middle_with_no_row_twice_or_missing() {
    let log = Log::new().await;
    for n in 0..4 {
        let turn = log.turn().await;
        log.save(Event::Append(Message::user(format!("{n}?"))), Some(turn))
            .await;
        log.save(
            Event::Append(Message::assistant_text(format!("{n}."))),
            Some(turn),
        )
        .await;
    }
    // A stretch the pages read past rather than count.
    log.rewind(1).await;
    for n in 4..7 {
        let turn = log.turn().await;
        log.save(Event::Append(Message::user(format!("{n}?"))), Some(turn))
            .await;
    }
    let whole: Vec<RowPosition> = log
        .whole()
        .await
        .iter()
        .map(|entry| entry.position)
        .collect();
    assert_eq!(whole.len(), 6 + 1 + 3);

    let mut backward: Vec<RowPosition> = Vec::new();
    let mut edge = HistoryEdge::Before(None);
    loop {
        let page = log.page(edge, 3).await;
        let mut positions: Vec<RowPosition> = page.entries.iter().map(|e| e.position).collect();
        let oldest = positions.first().copied();
        positions.append(&mut backward);
        backward = positions;
        match (page.more, oldest) {
            (true, Some(oldest)) => edge = HistoryEdge::Before(Some(oldest)),
            _ => break,
        }
    }
    assert_eq!(backward, whole, "from the end down");

    let mut forward: Vec<RowPosition> = Vec::new();
    let mut edge = HistoryEdge::After(RowPosition(0));
    loop {
        let page = log.page(edge, 3).await;
        forward.extend(page.entries.iter().map(|e| e.position));
        match (page.more, forward.last()) {
            (true, Some(&newest)) => edge = HistoryEdge::After(newest),
            _ => break,
        }
    }
    assert_eq!(forward, whole, "from the start up");

    // Two pages down from the end, and pages up from the start until they reach the first.
    let newest = log.page(HistoryEdge::Before(None), 3).await;
    let below = log
        .page(HistoryEdge::Before(Some(newest.entries[0].position)), 3)
        .await;
    let met: Vec<RowPosition> = below
        .entries
        .iter()
        .chain(&newest.entries)
        .map(|e| e.position)
        .collect();
    let mut up: Vec<RowPosition> = Vec::new();
    let mut edge = HistoryEdge::After(RowPosition(0));
    while up.last().is_none_or(|last| *last < met[0]) {
        let page = log.page(edge, 2).await;
        up.extend(
            page.entries
                .iter()
                .map(|e| e.position)
                .take_while(|position| *position < met[0]),
        );
        let Some(last) = page.entries.last() else {
            break;
        };
        if last.position >= met[0] {
            break;
        }
        edge = HistoryEdge::After(last.position);
    }
    up.extend(met);
    assert_eq!(up, whole, "meeting in the middle");
}

#[tokio::test(start_paused = true)]
async fn a_rewound_stretch_is_absent_and_its_rewind_says_which_rows_it_took() {
    let log = Log::new().await;
    let first = log.turn().await;
    log.save(Event::Append(Message::user("one?")), Some(first))
        .await;
    log.save(Event::Append(Message::assistant_text("One.")), Some(first))
        .await;
    let second = log.turn().await;
    let taken = [
        log.save(Event::Append(Message::user("two?")), Some(second))
            .await
            .0,
        log.save(Event::Append(Message::assistant_text("Two.")), Some(second))
            .await
            .0,
    ];
    log.rewind(1).await;

    let whole = log.whole().await;
    assert!(
        whole
            .iter()
            .all(|entry| entry.position != taken[0] && entry.position != taken[1]),
        "{whole:#?}"
    );
    let Some(Row::Rewind { rows, turns: 1 }) = whole.last().map(|entry| &entry.row) else {
        panic!("the rewind is said where it was written: {whole:#?}");
    };
    assert_eq!(rows, &vec![taken[0]..=taken[1]]);
}

#[tokio::test(start_paused = true)]
async fn a_message_a_compaction_kept_is_read_back_once_where_it_was_said() {
    let log = Log::new().await;
    let first = log.turn().await;
    let question = log
        .save(Event::Append(Message::user("one?")), Some(first))
        .await;
    let answer = log
        .save(Event::Append(Message::assistant_text("One.")), Some(first))
        .await;
    let compacting = log.turn().await;
    log.compact(
        &[Message::user("one?"), Message::assistant_text("One.")],
        Some(compacting),
    )
    .await;

    let said: Vec<(RowPosition, String)> = log
        .whole()
        .await
        .iter()
        .filter_map(|entry| match &entry.row {
            Row::Message { body, .. } => Some((entry.position, body.text_content())),
            _ => None,
        })
        .collect();
    assert_eq!(said, [
        (question.0, "one?".to_string()),
        (answer.0, "One.".to_string()),
    ]);
}

#[tokio::test(start_paused = true)]
async fn a_page_s_position_is_the_log_s_end_however_little_of_it_history_shows() {
    let log = Log::new().await;
    let turn = log.turn().await;
    log.save(Event::Append(Message::user("one?")), Some(turn))
        .await;
    // A row that rewrites the context and says nothing in history.
    let (end, _) = log.save(Event::Unsign, Some(turn)).await;

    let page = log.page(HistoryEdge::Before(None), 10).await;
    assert_eq!(page.position, end);
    assert!(page.entries.iter().all(|entry| entry.position < end));
    let nobody = history(&log.store, Uuid::new_v4(), HistoryEdge::Before(None), 10)
        .await
        .expect("a page");
    assert!(nobody.entries.is_empty() && !nobody.more);
    assert_eq!(nobody.position, RowPosition(0));
}

/// A copy a compaction kept, standing alone once the sweep took the rows it copies, reads back with
/// the turn that said it and the turn that wrote it, the one that compacted; an ordinary row reads
/// back with the same turn twice.
#[tokio::test(start_paused = true)]
async fn a_copy_standing_alone_reads_back_with_the_turn_that_said_it_and_the_one_that_wrote_it() {
    let log = Log::new().await;
    let kept = log.turn().await;
    let words = [Message::user("kept"), Message::assistant_text("about kept")];
    for message in &words {
        log.save(Event::Append(message.clone()), Some(kept)).await;
    }
    log.store
        .turn_store()
        .close_turn(
            kept,
            &meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        )
        .await
        .expect("closed");
    tokio::time::advance(Duration::from_secs(90 * 24 * 60 * 60)).await;
    let compacting = log.turn().await;
    log.compact(&words, Some(compacting)).await;
    let recent = log.turn().await;
    log.save(Event::Append(Message::user("recent")), Some(recent))
        .await;
    log.store
        .delete_expired_turns(log.store.clock().now() - chrono::Duration::days(30), None)
        .await
        .expect("swept");

    let read: Vec<(String, Option<Uuid>, Option<Uuid>)> = log
        .whole()
        .await
        .iter()
        .filter_map(|recorded| match &recorded.row {
            Row::Message { body, .. } => {
                Some((body.text_content(), recorded.turn_id, recorded.written_in))
            }
            _ => None,
        })
        .collect();
    assert_eq!(read, [
        ("kept".to_string(), Some(kept), Some(compacting)),
        ("about kept".to_string(), Some(kept), Some(compacting)),
        ("recent".to_string(), Some(recent), Some(recent)),
    ]);
}

#[test]
fn a_row_whose_time_does_not_parse_is_kept_at_the_unix_epoch() {
    let entry = HistoryEntry {
        position: 7,
        turn_id: None,
        written_in: None,
        created_at: "yesterday".to_string(),
        kind: HistoryKind::Message {
            message: Message::user("words"),
            reply: None,
        },
    };
    assert_eq!(
        recorded(entry),
        message(
            (RowPosition(7), DateTime::UNIX_EPOCH),
            None,
            Message::user("words"),
            None
        )
    );
}
