//! The sub-agents of the session the screen holds: the list `/subagent` picks from, and the view
//! of one, its conversation read and never written, followed for as long as it runs here.
//!
//! The view reaches nothing of its own accord: its watch attaches to the sub-agent as an observer
//! that only watches, and tells the screen what it reads ([`Told`]), which the screen hands to the
//! view on screen, if it is still the one the watch was started for.

use std::{path::PathBuf, sync::Arc};

use meka_base::{
    error::{MekaError, Result},
    text::{display_width, sanitize_to_line},
};
use meka_host::render::{tui as draw, tui::gray};
use meka_runtime::{
    catalog::{Listed, Page, SessionFilter},
    event::{Event, InboxChange, ReadFrom, Snapshot},
    history::HistoryEdge,
    observer::Observer,
    process::Runtime,
    stream::ProcessEvent,
};
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use super::{
    channel::{self, PaneKey, UiEvent, UiSender},
    held::Read,
    model::{Settings, Transcript},
    pane::{self, Pane, Remaining, WholeRead},
    view::{KeyLabel, key_spans},
};

/// The keys of the view, as its last row names them.
const KEYS: &[KeyLabel] = &[("PgUp/PgDn", "scroll"), ("Esc", "go back"), ("q", "close")];
/// The columns of a sub-agent's task the view's last row keeps at least, or leaves the task out.
const TASK_FLOOR: usize = 8;
/// The color of the word that says a sub-agent runs.
const RUNNING_COLOR: Color = Color::Green;

/// One of the session's sub-agents, as the list and the view name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Subagent {
    pub(crate) id: Uuid,
    /// Its id as far as it takes to name it apart from every stored session, as `meka session
    /// list` shortens the ids it prints.
    pub(crate) short_id: String,
    /// How many sub-agents stand between it and the session: none for one the session spawned.
    pub(crate) depth: usize,
    /// The first words of its task, on one line; empty for one that was given none yet.
    pub(crate) task: String,
    /// Whether it runs here now.
    pub(crate) running: bool,
    /// The directory it works in.
    directory: PathBuf,
}

impl Subagent {
    /// What says whether it runs.
    pub(crate) fn state(&self) -> &'static str {
        if self.running { "running" } else { "finished" }
    }
}

/// The sub-agents of `session`, each followed by its own, the newest first among those one
/// session spawned, and each with its id shortened among every stored session's.
pub(crate) async fn listed(runtime: &Runtime, session: Uuid) -> Result<Vec<Subagent>> {
    let mut found = tree(runtime, session).await?;
    let resolvable = runtime.catalog().ids().await?;
    let width = id_width(&found, &resolvable);
    for subagent in &mut found {
        let id = subagent.id.to_string();
        subagent.short_id = id.get(..width).unwrap_or(&id).to_string();
    }
    Ok(found)
}

/// The one of `subagents` whose id `prefix` begins, or what the screen says when it names none
/// of them or more than one.
pub(crate) fn named<'a>(
    subagents: &'a [Subagent],
    prefix: &str,
) -> std::result::Result<&'a Subagent, String> {
    let wanted = meka_base::text::id_prefix_for_matching(prefix);
    let mut named = subagents.iter().filter(|subagent| {
        meka_base::text::is_usable_id_prefix(&wanted)
            && subagent.id.to_string().starts_with(&wanted)
    });
    match (named.next(), named.count()) {
        (Some(subagent), 0) => Ok(subagent),
        (None, _) => Err(format!("No sub-agent matching '{prefix}'")),
        (Some(_), others) => Err(format!(
            "Sub-agent id '{prefix}' is ambiguous; it matches {} sub-agents",
            others + 1
        )),
    }
}

/// The sub-agents of `session`, each followed by its own, the newest first among those one
/// session spawned; their ids are not shortened yet.
async fn tree(runtime: &Runtime, session: Uuid) -> Result<Vec<Subagent>> {
    let mut found = Vec::new();
    // A session is listed once, so rows whose parents name each other in a circle end the walk
    // where it meets one again.
    let mut seen = std::collections::HashSet::from([session]);
    // Each level's sub-agents still to be listed, the deepest last.
    let mut levels = vec![spawned_by(runtime, session).await?.into_iter()];
    while let Some(level) = levels.last_mut() {
        let Some(listed) = level.next() else {
            levels.pop();
            continue;
        };
        let Some(row) = listed.record.row else {
            continue;
        };
        if !seen.insert(row.id) {
            continue;
        }
        found.push(Subagent {
            id: row.id,
            short_id: String::new(),
            depth: levels.len() - 1,
            task: sanitize_to_line(&row.title, usize::MAX),
            running: listed.live.is_some(),
            directory: listed.record.settings.directory,
        });
        levels.push(spawned_by(runtime, row.id).await?.into_iter());
    }
    Ok(found)
}

/// The sub-agents `parent` spawned, as a listing has them.
async fn spawned_by(runtime: &Runtime, parent: Uuid) -> Result<Vec<Listed>> {
    let filter = SessionFilter {
        parent: Some(parent),
        ..SessionFilter::default()
    };
    Ok(runtime
        .catalog()
        .list(filter, Page::default())
        .await?
        .sessions)
}

/// How many characters of their ids name `subagents` apart from every session `resolvable` holds.
fn id_width(subagents: &[Subagent], resolvable: &[String]) -> usize {
    let ids: Vec<String> = subagents
        .iter()
        .map(|subagent| subagent.id.to_string())
        .collect();
    meka_base::text::unique_prefix_len_within(
        ids.iter().map(String::as_str),
        resolvable.iter().map(String::as_str),
    )
}

/// What the watch of a sub-agent tells the view it watches for.
#[derive(Debug)]
pub(crate) enum Told {
    /// It runs here: the snapshot the watch attached with, which its history is read up to
    /// unless the view holds it already.
    Attached(Box<Snapshot>),
    /// What it told since, or what waits in its inbox while it does not run.
    Event(Arc<Event>),
    /// It does not run here: it did not when the watch looked, or what it ran has ended.
    Idle {
        /// The last row of its log, read behind the watch's subscription to what the process
        /// tells; none for a log with no rows. A view that holds less was not handed all of it,
        /// and reads what is recorded again.
        log_end: Option<i64>,
    },
    /// The watch has ended, and how.
    Ended(Ended),
}

/// How the watch of a sub-agent ended.
#[derive(Debug)]
pub(crate) enum Ended {
    /// The sub-agent was removed.
    Gone,
    /// Watching it failed, or reading what is recorded of it did, and why.
    Failed(MekaError),
}

impl From<MekaError> for Ended {
    /// How a watch ended, by the error that ended it. An id with no row left is answered as a
    /// session nobody has loaded where the watch attaches, and as no session where it reads the
    /// log: either way the sub-agent was removed.
    fn from(error: MekaError) -> Self {
        match error {
            MekaError::SessionNotLoaded(_) | MekaError::SessionNotFound(_) => Self::Gone,
            other => Self::Failed(other),
        }
    }
}

/// The watch as an observer: one that only watches, and is handed every event, since nothing the
/// view draws can be read again. It does not declare itself shown reasoning, though the view
/// draws what streams: an observer that does costs the sub-agent the retry of an attempt that
/// failed while it reasoned, and watching changes nothing of what a sub-agent does.
fn the_watch() -> Observer {
    Observer {
        misses_nothing: true,
        ..Observer::default()
    }
}

/// Watch sub-agent `id` for the view numbered `view`, until `stop`: attach to it whenever it runs
/// here, hand on what it tells, say when it does not run, and end once it is removed or cannot be
/// read. Each time it finds the sub-agent not running it says where its log ends and what waits in
/// its inbox, read behind its subscription to the process, so nothing written between two things
/// it listens to is lost to the view; and it waits for the next run where the runtime attaches it
/// as that run opens, so the view is told the run whole and reads nothing again to follow it. A
/// run that opened before the wait began is attached to as it stands, and the view reads what it
/// lacks of it.
fn watch(runtime: Runtime, id: Uuid, view: u64, sender: UiSender, stop: CancellationToken) {
    tokio::spawn(async move {
        let tell = |told| channel::send(&sender, UiEvent::Subagent { view, told });
        'watching: loop {
            // Subscribed ahead of the attach, so what is left for a sub-agent, or its removal,
            // between an attach refused and the wait for its next run is not lost; and anew for
            // each wait, since one kept across a run would hand over, once the run ended, the
            // inbox changes the run's own stream told as they were made.
            let mut process = runtime.subscribe(ReadFrom::Now);
            let mut attached = tokio::select! {
                attached = runtime.observe(id, the_watch()) => attached,
                () = stop.cancelled() => return,
            };
            if matches!(attached, Err(MekaError::SubagentNotRunning(_))) {
                // A log that cannot be read ends the watch: a view left open would show, as the
                // whole of the conversation, what it happened to hold.
                match log_end(&runtime, id).await {
                    Ok(log_end) => tell(Told::Idle { log_end }),
                    Err(error) => {
                        tell(Told::Ended(error.into()));
                        return;
                    }
                }
                for item in pane::read_inbox(&runtime, id).await {
                    tell(Told::Event(Arc::new(Event::Inbox(InboxChange::arrived(
                        item, None,
                    )))));
                }
                let mut next_run = runtime.observe_next_run(id, the_watch());
                // Whether a session of it is open: what the process tells of its inbox then, the
                // session's own stream tells.
                let mut resident = false;
                attached = loop {
                    tokio::select! {
                        // In the order they were told: what the process says of the sub-agent
                        // before its run opens is not the run's own stream's to say.
                        biased;
                        told = process.next() => {
                            match told.as_ref().map(|published| &*published.event) {
                                Some(ProcessEvent::Resident { id: opened, .. })
                                    if *opened == id =>
                                {
                                    resident = true;
                                }
                                // A session of it was let go while the watch waits: of a run
                                // that opened before the wait began, of one that never took its
                                // turn, or of the run the watch followed, told released behind
                                // its close. What it left is looked for again.
                                Some(ProcessEvent::Released { id: released, .. })
                                    if *released == id =>
                                {
                                    continue 'watching;
                                }
                                Some(ProcessEvent::SessionDeleted { id: deleted })
                                    if *deleted == id =>
                                {
                                    tell(Told::Ended(Ended::Gone));
                                    return;
                                }
                                // Words left for it while it does not run, which no stream of its
                                // own tells.
                                Some(ProcessEvent::Inbox {
                                    session, change, ..
                                }) if *session == id && !resident => {
                                    tell(Told::Event(Arc::new(Event::Inbox(change.clone()))));
                                }
                                // What was lost may have been its removal, or words left for it:
                                // both are looked for again.
                                Some(ProcessEvent::Gap { .. }) => continue 'watching,
                                Some(_) => {}
                                None => return,
                            }
                        }
                        attached = &mut next_run => break attached,
                        () = stop.cancelled() => return,
                    }
                };
            }
            match attached {
                Ok(mut subscription) => loop {
                    let published = tokio::select! {
                        published = subscription.next() => published,
                        () = stop.cancelled() => return,
                    };
                    // The run has ended: whether another has started since is asked again, behind
                    // a subscription that holds none of the inbox changes this one told.
                    let Some(published) = published else {
                        break;
                    };
                    match &*published.event {
                        Event::Attached(snapshot) => tell(Told::Attached(snapshot.clone())),
                        _ => tell(Told::Event(published.event)),
                    }
                },
                // No run took the attach: one is looked for again.
                Err(MekaError::SubagentNotRunning(_)) => {}
                // The process is leaving, and the screen with it.
                Err(MekaError::Leaving) => return,
                Err(error) => {
                    tell(Told::Ended(error.into()));
                    return;
                }
            }
        }
    });
}

/// The last row of sub-agent `id`'s log; none for a log with no rows.
async fn log_end(runtime: &Runtime, id: Uuid) -> Result<Option<i64>> {
    let page = runtime
        .catalog()
        .history(id, HistoryEdge::Before(None), 1)
        .await?;
    Ok(pane::log_end(page.position))
}

/// The view of one sub-agent.
pub(crate) struct View {
    subagent: Subagent,
    /// The view's number, which what is read for it answers under.
    number: u64,
    pub(crate) pane: Pane,
    /// Where the sub-agent's log ended when it was last found not running, until the view is held
    /// against it ([`Self::catch_up`]).
    idle_log_end: Option<i64>,
    /// Stops the watch when the view goes.
    _watch: DropGuard,
}

impl View {
    /// The view numbered `number` of `subagent`, drawn as a transcript that starts from
    /// `settings` is, and watched from now on for as long as it is kept.
    pub(crate) fn open(
        subagent: Subagent,
        number: u64,
        settings: &Settings,
        runtime: &Runtime,
        sender: &UiSender,
    ) -> Self {
        let stop = CancellationToken::new();
        watch(
            runtime.clone(),
            subagent.id,
            number,
            sender.clone(),
            stop.clone(),
        );
        Self {
            subagent,
            number,
            // A sub-agent's row is written before anything attaches to it, so its id is never
            // news to say.
            pane: Pane::new(Transcript::watching(Settings {
                show_session_id_on_create: false,
                ..settings.clone()
            })),
            idle_log_end: None,
            _watch: stop.drop_guard(),
        }
    }

    pub(crate) fn id(&self) -> Uuid {
        self.subagent.id
    }

    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    /// The directory the sub-agent works in, which the paths its calls name are shown against.
    pub(crate) fn directory(&self) -> PathBuf {
        self.subagent.directory.clone()
    }

    /// What the view's pane reads the sub-agent's history through, landing on `sender`.
    pub(crate) fn source<'a>(
        &self,
        runtime: &'a Runtime,
        sender: &'a UiSender,
    ) -> pane::Source<'a> {
        pane::Source {
            runtime,
            session_id: Some(self.subagent.id),
            sender,
            key: PaneKey::Subagent(self.number),
        }
    }

    /// Take what the watch tells. How the watch ended is handed back: the view goes with it.
    pub(crate) fn told(&mut self, told: Told, source: pane::Source<'_>) -> Option<Ended> {
        match told {
            Told::Attached(snapshot) => {
                self.subagent.running = true;
                self.subagent.directory = snapshot.session.settings.directory.clone();
                if self.stands_at(&snapshot) {
                    self.pane.transcript.take(&Event::Attached(snapshot));
                } else {
                    self.pane.transcript.forget_session();
                    let remaining =
                        self.pane
                            .read_whole(WholeRead::StartingOver, Some(snapshot), source);
                    self.take_remaining(remaining, source);
                }
            }
            Told::Event(event) => self.take(Read::Event(event), source),
            Told::Idle { log_end } => {
                self.subagent.running = false;
                self.idle_log_end = log_end;
                self.catch_up(source);
            }
            Told::Ended(ended) => return Some(ended),
        }
        None
    }

    /// Whether the view stands where `snapshot` was taken: handed the sub-agent's log through the
    /// snapshot's position and no further, with no read of it on its way. The session tells every
    /// row after that position, so such a view takes the snapshot as it is, where its reader left
    /// it, and reads nothing; one handed less lacks rows, and one handed more would be told them
    /// twice. Where a view stands once a run has ended, as the next run opens.
    fn stands_at(&self, snapshot: &Snapshot) -> bool {
        !self.pane.is_reading()
            && pane::history_end(snapshot) == self.pane.transcript.holds_through()
    }

    /// Read what is recorded of a sub-agent found not running, which nothing runs to tell the view,
    /// whenever its log holds rows the view was not handed, the first time among them. Does
    /// nothing while a whole read is on its way, and [`Self::take_remaining`] calls it again: what
    /// waits behind such a read is the view's only once it lands, and a run's own words, an error's
    /// detail among them, are in no record.
    fn catch_up(&mut self, source: pane::Source<'_>) {
        if self.pane.is_reading() {
            return;
        }
        if self.idle_log_end.take() > self.pane.transcript.holds_through() {
            self.pane.transcript.forget_session();
            let remaining = self.pane.read_recorded(WholeRead::StartingOver, source);
            self.take_remaining(remaining, source);
        }
    }

    /// History read whole for the view has landed.
    pub(crate) fn landed(&mut self, landed: pane::Landed, source: pane::Source<'_>) {
        let remaining = self.pane.landed(landed);
        self.take_remaining(remaining, source);
    }

    /// Take what is left of a whole read whose page is drawn, if it landed: the snapshot it was
    /// read for, what waits in the sub-agent's inbox, then what the watch told meanwhile; and catch
    /// up with the log, if the sub-agent was found not running meanwhile.
    fn take_remaining(&mut self, remaining: Option<Remaining>, source: pane::Source<'_>) {
        let Some(Remaining {
            attach,
            inbox,
            reads,
        }) = remaining
        else {
            return;
        };
        if let Some(snapshot) = attach {
            self.pane.transcript.take(&Event::Attached(snapshot));
        }
        self.pane.show_waiting(inbox);
        // A read that asks for history again holds the rest behind it.
        for read in reads {
            self.take(read, source);
        }
        self.catch_up(source);
    }

    /// Take what the watch read, or hold it behind the whole read on its way.
    fn take(&mut self, read: Read, source: pane::Source<'_>) {
        let Some(Read::Event(event)) = self.pane.hold(read) else {
            return;
        };
        self.pane.transcript.take(&event);
        if pane::reads_again(&event) {
            let remaining = self.pane.read_whole(WholeRead::Again, None, source);
            self.take_remaining(remaining, source);
        }
    }

    /// The view's last row, `width` columns of it: the sub-agent by its id, whether it runs and
    /// the first words of its task, then the keys. The task gives way to the rest on a narrow
    /// row.
    pub(crate) fn last_row(&self, width: usize) -> Line<'static> {
        let state = self.subagent.state();
        let state_style = if self.subagent.running {
            Style::default().fg(RUNNING_COLOR)
        } else {
            gray()
        };
        let dot = || Span::styled(" · ", gray());
        let mut spans = vec![
            Span::raw(" ".repeat(draw::TEXT_EDGE)),
            Span::raw(self.subagent.short_id.clone()),
            dot(),
            Span::styled(state, state_style),
        ];
        let keys = key_spans(KEYS);
        let taken = Line::from(spans.clone()).width()
            + display_width(" · ")
            + 2
            + Line::from(keys.clone()).width()
            + draw::RIGHT_MARGIN;
        let room = width.saturating_sub(taken);
        if room >= TASK_FLOOR && !self.subagent.task.is_empty() {
            spans.push(dot());
            spans.push(Span::styled(
                draw::cut_text(&self.subagent.task, room),
                gray(),
            ));
        }
        spans.push(Span::raw("  "));
        spans.extend(keys);
        draw::cut_line(Line::from(spans), width.saturating_sub(draw::RIGHT_MARGIN))
    }
}

#[cfg(test)]
mod tests;
