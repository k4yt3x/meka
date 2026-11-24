//! `HttpFrontend`, the `meka serve` impl of [`crate::frontend::Frontend`].
//!
//! Blocking mode folds every emitted event into the turn's [`TurnFacts`]; mid-turn pause primitives
//! (permission approval, MCP elicitation) short-circuit to their safe defaults (`Deny`,
//! `Decline`) and append a diagnostic `Notice` so the caller can detect the misconfiguration.
//!
//! Every event also goes out on the session's feed: one `broadcast::Sender` per resident session,
//! installed when the session is loaded and living as long as it does, with a replay ring behind
//! it. `POST /turns` with `stream: true` is a view of that feed scoped to one turn;
//! `GET /v1/sessions/{id}/feed` is the feed itself, across turns, and is how a client sees the
//! turns nobody asked for over HTTP: a scheduled fire, a background outcome, an inbox item. The
//! pause primitives park on a `oneshot::Receiver` until the client POSTs to
//! `/v1/sessions/{id}/responses/{request_id}`, but only for a turn a streaming client attends.
//!
//! The HTTP API deliberately omits frontend-tool delegation (`delegate_fs_read` / `_fs_write` /
//! `_execute`). See the HTTP API docs. The
//! `Frontend` trait defaults already return `None`, which is the correct behavior (the agent
//! falls back to local I/O).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};

use super::sse::{EventIdGenerator, SseEvent, SseEventType, translate};
use crate::frontend::{
    APPROVAL_TIMEOUT, ELICITATION_TIMEOUT, ElicitationKind, ElicitationPrompt, ElicitationResponse,
    Frontend, FrontendEvent, Notice, PermissionOutcome, PermissionRequest, StickyApprovals,
};

/// How often the parked `request_permission` poll checks whether the SSE consumer has
/// disconnected. `tokio::sync::broadcast::Sender` has no async "wait for subscriber count
/// change" primitive, so we poll `client_disconnected()` on a short interval. 500ms is fast
/// enough to feel instant to a human operator while consuming negligible CPU.
const DISCONNECT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The HTTP host's frontend, one per resident session, held on its `SessionEntry` for as long as
/// the session is resident. A turn handler reads the turn's facts out of it to assemble the
/// terminal and the JSON response body.
///
/// One HttpFrontend per session. The turn's facts are a [`Mutex`] around [`TurnFacts`]; the
/// session feed is installed once by [`Self::install_feed`], and `emit` fans events out to both.
pub(crate) struct HttpFrontend {
    facts: Mutex<TurnFacts>,
    /// Whether events are folded into the turn's facts. A sub-agent's feed has no host draining
    /// it, so it publishes and keeps nothing.
    records: bool,
    /// What the feed was installed with, for the feeds of this session's sub-agents.
    wiring: Mutex<Option<FeedWiring>>,
    /// The session's event feed, and the turn currently publishing on it. `None` only on a
    /// frontend nobody installed a feed on, which no resident session is; the slot exists because
    /// the capacities come from the server's config, not from this type.
    feed: Mutex<Option<SessionFeed>>,
    /// In-memory parking lot for mid-turn pause primitives (`request_permission` and
    /// `handle_elicitation`). The HTTP turn handler emits an SSE event with the `request_id`,
    /// then `POST /v1/sessions/{id}/responses/{request_id}` pushes the resolution through the
    /// matching oneshot.
    pending: Arc<Mutex<HashMap<String, Pending>>>,
    /// Per-session capabilities, declared at session creation. Controls SSE event filtering
    /// (`supports_reasoning_stream`) and whether a gated tool parks for approval or is denied
    /// outright (`supports_permission_prompts`).
    capabilities: SessionCapabilities,
    /// The `allow_always` and `deny_always` answers given this session, which short-circuit
    /// `request_permission` without re-emitting the SSE pause event.
    sticky: StickyApprovals,
    /// Output a running command has produced that the feed has not been sent yet, per tool call.
    /// See [`Self::wire_events`].
    live_output: Mutex<HashMap<String, crate::host::LiveOutput>>,
    /// Event ids, monotonic across the *session* rather than restarting per turn.
    ///
    /// Per-turn ids look tidier and make `Last-Event-ID` unusable: a client holding id 5 from one
    /// turn and reconnecting during the next cannot be told apart from one that is up to date,
    /// because the new turn issues id 5 too. Filtering against it then discards the entire backlog
    /// as already-delivered. Session-scoped ids make a stale position sort strictly below
    /// everything the current turn emitted, so the ordinary `event.id > last` filter is correct
    /// without needing to know which turn the id came from.
    ids: Arc<EventIdGenerator>,
}

/// Per-session capabilities flags declared at create time. Defaults match the bot/bridge use
/// case (server handles everything locally; SSE clients get assistant text + tool calls but not
/// thinking deltas). See the HTTP API docs § "Capabilities".
///
/// `Serialize` / `Deserialize` are derived so the value can be persisted on the session row and
/// re-hydrated by `reattach::ensure_session_loaded` when a GC-evicted session is reconstructed.
/// `ToSchema` is derived so the field can ride on `SessionResponse` in the OpenAPI spec.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct SessionCapabilities {
    /// When `true`, the SSE stream includes `thinking.delta` events for extended-thinking
    /// content and `thinking.redacted` for a block the provider withheld. Default `false` so
    /// chat-transcript clients (Telegram bridges, etc.) don't surface reasoning inline.
    pub(crate) supports_reasoning_stream: bool,
    /// When `false`, a mid-turn permission request is denied immediately with a notice instead of
    /// parking on the SSE channel for [`APPROVAL_TIMEOUT`].
    ///
    /// Streaming mode otherwise assumes the consumer can answer a prompt, which is wrong for a
    /// service-to-service client: it wants streaming for liveness on a long turn and has no
    /// interface to put an approval in front of, so a session with approvals on stalls for the
    /// whole approval timeout per gated call and then denies anyway. That reads as a hang rather
    /// than a misconfiguration. Setting this `false` gets blocking mode's behavior (immediate deny
    /// plus an explanatory notice), which is the same outcome without the stall and legible in
    /// the response rather than only in the timing.
    ///
    /// Defaults to `true`, so a client that declares nothing and an imported `capabilities_json`
    /// that omits the flag both park rather than refuse without asking.
    pub(crate) supports_permission_prompts: bool,
    /// When `true`, a prompt raised in a turn no request holds parks whether or not anyone is
    /// attending, and closes only on an answer, the turn's cancellation or its expiry: the
    /// session's client comes and goes and answers what it finds parked on return. A held turn
    /// keeps the grace rule, since absence stops it anyway.
    ///
    /// Defaults to `false`: a session nobody declared this for refuses a gated call with nobody
    /// attending rather than holding the session for the prompt's lifetime.
    pub(crate) answers_prompts_on_return: bool,
    /// When `true`, an MCP server's elicitation parks as an `elicitation.requested` event for an
    /// attending client to answer, under the attendance rule approvals follow; when `false` it
    /// is declined with a notice. Defaults to `false`: a bridge that answers approvals has no
    /// form to render, and a prompt nobody renders holds the call for its lifetime.
    #[serde(default)]
    pub(crate) supports_elicitation: bool,
}

impl Default for SessionCapabilities {
    fn default() -> Self {
        Self {
            supports_reasoning_stream: false,
            supports_permission_prompts: true,
            answers_prompts_on_return: false,
            supports_elicitation: false,
        }
    }
}

use super::feed::{
    Attendance, CaughtUp, FEED_BROADCAST_CAPACITY, LiveTurn, Opener, SessionFeed, StreamAttachment,
};
pub(crate) use crate::host::scheduler::TurnStarter;

/// One parked prompt: the channel its answer arrives on. What the prompt is about rides the
/// `approval.requested` or `elicitation.requested` event, which the feed replays while the prompt
/// is parked.
pub(crate) enum Pending {
    Permission(oneshot::Sender<PermissionResolution>),
    /// `form` says the prompt is a form, whose `accept` carries the fields its schema named; an
    /// `accept` with nothing is refused at the responses door rather than forwarded empty.
    Elicitation {
        sender: oneshot::Sender<ElicitationResponse>,
        form: bool,
    },
}

/// Which prompt a parked request is, so the responses door can hold an answer to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingKind {
    Permission,
    /// `form` as on [`Pending::Elicitation`].
    Elicitation {
        form: bool,
    },
}

/// The `elicitation.requested` SSE event's payload: what a client needs to show the prompt and
/// answer it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct ElicitationRequestedEvent {
    /// Names the parked request on `POST /v1/sessions/{id}/responses/{request_id}`.
    pub(crate) request_id: String,
    /// The MCP server asking.
    pub(crate) server: String,
    /// `form`, a JSON Schema of fields to fill, or `url`, an address to open.
    pub(crate) kind: &'static str,
    pub(crate) message: String,
    /// The schema the server sent, on a `form`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) schema: Option<serde_json::Value>,
    /// The address to open, on a `url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
    /// How long the request stays answerable before it is declined, counted from when it was
    /// parked.
    pub(crate) expires_in_seconds: u64,
    /// RFC 3339, when the request is declined unanswered.
    pub(crate) expires_at: String,
    /// The sub-agent whose MCP server asked, when one did, as `approval.requested` names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subagent_id: Option<uuid::Uuid>,
}

/// A parked elicitation's place in the lot, given up however the wait ends: the MCP side's own
/// timeout drops the wait rather than answering it, and the turn's cancellation drops the call,
/// so the drop is the one exit every ending shares.
struct ParkedElicitation<'a> {
    frontend: &'a HttpFrontend,
    request_id: String,
    /// Whose feed mirrors the close, when a sub-agent's server asked.
    subagent_id: Option<uuid::Uuid>,
    closed_as: Option<&'static str>,
}

impl ParkedElicitation<'_> {
    fn close(mut self, closed_as: &'static str) {
        self.closed_as = Some(closed_as);
    }
}

impl Drop for ParkedElicitation<'_> {
    fn drop(&mut self) {
        let closed_as = self.closed_as.unwrap_or("canceled");
        crate::sync::lock(&self.frontend.pending).remove(&self.request_id);
        let resolved = serde_json::json!({ "request_id": self.request_id, "outcome": closed_as });
        self.frontend
            .push_sse(SseEventType::ElicitationResolved, resolved.clone());
        self.frontend.mirror_to_subagent(
            self.subagent_id,
            SseEventType::ElicitationResolved,
            &resolved,
        );
    }
}

/// The `approval.requested` SSE event's payload: what a client needs to show the prompt and
/// answer it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct ApprovalRequestedEvent {
    /// Names the parked request on `POST /v1/sessions/{id}/responses/{request_id}`.
    pub(crate) request_id: String,
    pub(crate) tool_name: String,
    /// Every argument the tool was called with, plus `background` when the call would detach. The
    /// prompt has to show what is being written, not only where; see
    /// [`PermissionRequest::input`].
    pub(crate) input: serde_json::Value,
    /// How long the request stays answerable before it is denied, counted from when it was
    /// parked.
    pub(crate) expires_in_seconds: u64,
    /// RFC 3339, when the request is denied unanswered. The absolute form of
    /// `expires_in_seconds`, for a client that receives the event from the replay ring minutes
    /// after it was parked.
    pub(crate) expires_at: String,
    /// The sub-agent whose call this is, when a sub-agent asked through its parent's feed.
    /// Omitted for the session's own call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subagent_id: Option<uuid::Uuid>,
}

/// Outcome carried by `POST /responses/{request_id}` for permission resolution. `*_always` also
/// records a sticky decision for the tool once the waiting turn has taken the answer.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PermissionResolution {
    Allow,
    AllowAlways,
    Deny,
    DenyAlways,
}

impl PermissionResolution {
    /// The decision's wire word, as `POST /responses/{request_id}` takes it and
    /// `approval.resolved` reports it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AllowAlways => "allow_always",
            Self::Deny => "deny",
            Self::DenyAlways => "deny_always",
        }
    }

    const fn outcome(self) -> PermissionOutcome {
        match self {
            Self::Allow | Self::AllowAlways => PermissionOutcome::Allow,
            Self::Deny | Self::DenyAlways => PermissionOutcome::Deny,
        }
    }
}

/// What a turn's events said that its terminal and a held turn's answer are built from, folded as
/// each event passes so that nothing else of an event is kept. The turn handler reads it back
/// after `run_turn` returns.
#[derive(Debug, Default)]
pub(crate) struct TurnFacts {
    /// Whether a `TurnStarted` passed.
    pub(crate) started: bool,
    /// Whether a `PromptWithdrawn` passed.
    pub(crate) prompt_withdrawn: bool,
    /// The last usage reported.
    pub(crate) usage: Option<crate::stats::TokenUsage>,
    /// How each turn that ended said it ended, by its id.
    pub(crate) endings: HashMap<uuid::Uuid, crate::turn::TurnEnding>,
    /// The notices said, in the order they came.
    pub(crate) notices: Vec<Notice>,
}

impl TurnFacts {
    fn fold(&mut self, event: FrontendEvent) {
        match event {
            FrontendEvent::TurnStarted { .. } => self.started = true,
            FrontendEvent::PromptWithdrawn => self.prompt_withdrawn = true,
            FrontendEvent::TokenUsage(usage) => self.usage = Some(usage),
            FrontendEvent::TurnEnded { turn_id, ending } => {
                self.endings.insert(turn_id, ending);
            }
            FrontendEvent::Notice(notice) => self.notices.push(notice),
            _ => {}
        }
    }
}

impl HttpFrontend {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_capabilities(SessionCapabilities::default())
    }

    pub(crate) fn with_capabilities(capabilities: SessionCapabilities) -> Self {
        Self {
            facts: Mutex::new(TurnFacts::default()),
            records: true,
            wiring: Mutex::new(None),
            feed: Mutex::new(None),
            pending: Arc::new(Mutex::new(HashMap::new())),
            capabilities,
            sticky: StickyApprovals::default(),
            live_output: Mutex::new(HashMap::new()),
            ids: Arc::new(EventIdGenerator::default()),
        }
    }

    /// The id the feed issued first, which a test reads positions from.
    #[cfg(test)]
    fn first_event_id(&self) -> u64 {
        crate::sync::lock(&self.feed)
            .as_ref()
            .map(|feed| feed.ids.origin())
            .expect("a feed is installed")
    }

    #[cfg(test)]
    fn is_always_allowed(&self, tool_name: &str) -> bool {
        self.sticky.remembered(tool_name) == Some(PermissionOutcome::Allow)
    }

    /// What the request that opened the live turn is to it. With no turn in flight, or one a
    /// driver opened, nothing holds it and nothing renders it.
    fn opener(&self) -> Opener {
        let guard = crate::sync::lock(&self.feed);
        guard
            .as_ref()
            .and_then(|feed| feed.turn.as_ref())
            .map_or(Opener::DRIVER, |turn| turn.opener)
    }

    /// How many readers are attending the session right now: the SSE response of a `POST /turns`
    /// on a session that said it shows prompts, and every feed reader that said so itself.
    fn attending(&self) -> usize {
        let guard = crate::sync::lock(&self.feed);
        guard.as_ref().map_or(0, |feed| {
            feed.attending.load(std::sync::atomic::Ordering::SeqCst)
        })
    }

    /// Whether a prompt parked now waits for a client to come back: the session said its client
    /// answers prompts on return, and no request holds the turn. A held turn is stopped for
    /// absence anyway, and a prompt kept past that would park the turn for the whole timeout on
    /// a client that is not coming back to it.
    fn waits_for_return(&self) -> bool {
        self.capabilities.answers_prompts_on_return && !self.opener().holds
    }

    /// Whether anyone will answer a prompt parked now: a reader attending the session, or the
    /// client the session promised will return. Decides park-or-deny; [`Self::prompt_abandoned`]
    /// decides, polled, when a parked prompt is given up on.
    fn prompt_answerable(&self) -> bool {
        self.attending() > 0 || self.waits_for_return()
    }

    /// What the store reads as now, through the store handle the session's wiring carries, so a
    /// parked prompt's `expires_at` is told on the clock the store stamps by. A frontend wired to
    /// no store reads the system's clock.
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        crate::sync::lock(&self.wiring)
            .as_ref()
            .and_then(|wiring| wiring.background.as_ref())
            .map_or_else(chrono::Utc::now, |background| background.clock().now())
    }

    /// Whether everyone who could have answered a parked prompt has gone, on a session that does
    /// not wait for them to return: no attendee is left and none has been for the reattach grace.
    /// Asked separately from [`Self::prompt_answerable`] because a reader inside its grace is
    /// neither: it cannot answer yet, and the prompt has to wait for it, as it always has.
    fn prompt_abandoned(&self) -> bool {
        self.attenders_gone() && !self.waits_for_return()
    }

    /// Whether no attending reader is left, and none has been for the feed's reattach grace,
    /// counted from the last one leaving. A reader that never attended has nobody to wait for; a
    /// browser tab reloading or waking from suspension is a departure only once the window it
    /// would have come back inside has passed, the same window a streaming client gets. The
    /// grace is the feed's, not a live turn's: a detached sub-agent parks its prompt after the
    /// parent's turn has ended.
    fn attenders_gone(&self) -> bool {
        let guard = crate::sync::lock(&self.feed);
        let Some(feed) = guard.as_ref() else {
            return true;
        };
        if feed.attending.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            return false;
        }
        let Some(since) = *crate::sync::lock(&feed.unattended_since) else {
            return true;
        };
        let grace = feed.reattach_grace;
        drop(guard);
        since.elapsed() >= grace
    }

    /// Resolve a pending mid-turn permission request by `request_id`. Returns true iff the entry
    /// existed and the waiting turn took the answer. Called by
    /// `POST /v1/sessions/{id}/responses/{request_id}`.
    ///
    /// `request_permission` resolves through a `tokio::select!`, so its `oneshot::Receiver` is
    /// already dropped once the approval timeout expires, the turn is canceled, or the SSE client
    /// disconnects; a reply that loses that race is reported to the caller as
    /// `404 request-not-found`, and an answer nobody received grants nothing: the sticky decision
    /// an `*_always` carries is recorded by the waiter, on receipt, for that reason.
    pub(crate) fn resolve_permission(
        &self,
        request_id: &str,
        resolution: PermissionResolution,
    ) -> bool {
        let entry = {
            let mut guard = crate::sync::lock(&self.pending);
            match guard.get(request_id) {
                Some(Pending::Permission(_)) => guard.remove(request_id),
                _ => None,
            }
        };
        match entry {
            Some(Pending::Permission(sender)) => sender.send(resolution).is_ok(),
            _ => false,
        }
    }

    /// [`Self::resolve_permission`] for a parked elicitation: true iff the entry existed, was an
    /// elicitation, and the waiting call took the answer.
    pub(crate) fn resolve_elicitation(
        &self,
        request_id: &str,
        response: ElicitationResponse,
    ) -> bool {
        let entry = {
            let mut guard = crate::sync::lock(&self.pending);
            match guard.get(request_id) {
                Some(Pending::Elicitation { .. }) => guard.remove(request_id),
                _ => None,
            }
        };
        match entry {
            Some(Pending::Elicitation { sender, .. }) => sender.send(response).is_ok(),
            _ => false,
        }
    }

    /// Which prompt `request_id` names, while it is parked.
    pub(crate) fn pending_kind(&self, request_id: &str) -> Option<PendingKind> {
        match crate::sync::lock(&self.pending).get(request_id) {
            Some(Pending::Permission(_)) => Some(PendingKind::Permission),
            Some(Pending::Elicitation { form, .. }) => {
                Some(PendingKind::Elicitation { form: *form })
            }
            None => None,
        }
    }

    /// How many requests, approvals and elicitations, are parked on this session right now.
    pub(crate) fn requests_pending(&self) -> u64 {
        crate::sync::lock(&self.pending).len() as u64
    }

    /// Swap the turn's facts out for empty ones and return what was collected. Called by the
    /// turn handler after `run_turn` returns; the per-session `HttpFrontend` lives across
    /// turns so consuming `self` isn't an option.
    pub(crate) fn drain(&self) -> TurnFacts {
        let mut guard = crate::sync::lock(&self.facts);
        std::mem::take(&mut *guard)
    }

    /// Close the session's feed, when the session leaves the process: dropping the channel is
    /// what ends every `GET /feed` still reading it, since the stream holds this frontend and
    /// nothing else would. A turn on the frontend afterwards installs a fresh one.
    pub(crate) fn close_feed(&self) {
        crate::sync::lock(&self.feed).take();
    }

    /// Install the session's feed. Once, when the session becomes resident; a second call is a
    /// no-op, so the first turn on a frontend a test built bare can install one too.
    pub(crate) fn install_feed(&self, session_id: uuid::Uuid, wiring: &FeedWiring) {
        // The wiring is kept with the feed: a streaming turn installs a bare one, and the
        // session's is what registers the feed of every sub-agent the session spawns.
        crate::sync::lock(&self.wiring).get_or_insert_with(|| wiring.clone());
        let mut guard = crate::sync::lock(&self.feed);
        guard.get_or_insert_with(|| {
            SessionFeed::new(
                session_id,
                Arc::clone(&self.ids),
                wiring.capacity,
                wiring.replay_capacity,
                wiring.webhooks.clone(),
                wiring.server.clone(),
                wiring.reattach_grace,
            )
        });
    }

    /// Publish and keep nothing: for a feed no host drains.
    fn without_facts(mut self) -> Self {
        self.records = false;
        self
    }

    /// The parked prompt's events go to the feed of the sub-agent that asked as well, so a client
    /// watching the worker sees it waiting and sees the wait end.
    fn mirror_to_subagent(
        &self,
        subagent_id: Option<uuid::Uuid>,
        event_type: SseEventType,
        data: &serde_json::Value,
    ) {
        let Some(child) = subagent_id else {
            return;
        };
        let feed = crate::sync::lock(&self.wiring)
            .as_ref()
            .and_then(|wiring| wiring.children.as_ref())
            .and_then(|children| crate::sync::lock(children).get(&child).cloned());
        if let Some(feed) = feed {
            feed.push_sse(event_type, data.clone());
        }
    }

    /// Open a turn on the feed: subscribe, then announce it with a numbered `turn.started` that
    /// the subscription sees first. The receiver is taken before the announcement so a streaming
    /// handler misses nothing between the two.
    ///
    /// `opener` is what the request that opened the turn is to it; only a held turn is subject to
    /// [`Self::client_disconnected`]. Installs a feed if none is, since a turn on a frontend
    /// nobody installed one on would otherwise publish nowhere.
    pub(crate) fn begin_turn(
        &self,
        turn_id: uuid::Uuid,
        source: TurnStarter,
        opener: Opener,
        reattach_grace: Duration,
        replay_capacity: usize,
    ) -> (broadcast::Receiver<SseEvent>, Arc<EventIdGenerator>) {
        let mut guard = crate::sync::lock(&self.feed);
        // A frontend nobody installed a feed on gets one here rather than publishing nowhere;
        // every resident session's was installed with its session id when it was loaded.
        let feed = guard.get_or_insert_with(|| {
            SessionFeed::new(
                uuid::Uuid::nil(),
                Arc::clone(&self.ids),
                FEED_BROADCAST_CAPACITY,
                replay_capacity,
                None,
                None,
                reattach_grace,
            )
        });
        let started_at = chrono::Utc::now().to_rfc3339();
        let mut data = serde_json::json!({
            "turn_id": turn_id.to_string(),
            "started_at": started_at,
        });
        source.describe(&mut data);
        feed.turn = Some(LiveTurn {
            turn_id,
            source,
            started_at,
            opener,
            disconnected_since: None,
            reattach_grace,
            started_id: None,
            opening: None,
            permission: None,
        });
        let receiver = feed.sender.subscribe();
        let started = feed.publish(SseEventType::TurnStarted, data);
        if let Some(turn) = feed.turn.as_mut() {
            turn.started_id = started.id;
        }
        let ids = Arc::clone(&self.ids);
        drop(guard);
        (receiver, ids)
    }

    /// [`Self::begin_turn`] for a streaming client's own turn, which is the attended case.
    pub(crate) fn install_stream(
        &self,
        capacity: usize,
        replay_capacity: usize,
        reattach_grace: Duration,
        turn_id: uuid::Uuid,
        opener: Opener,
    ) -> (broadcast::Receiver<SseEvent>, Arc<EventIdGenerator>) {
        self.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(capacity, replay_capacity, reattach_grace),
        );
        self.begin_turn(
            turn_id,
            TurnStarter::Client,
            opener,
            reattach_grace,
            replay_capacity,
        )
    }

    /// The live turn as the record `GET /turns` would show, for the window between its admission
    /// and the row the turn writes for itself: what a detached request's 202 carries, and what
    /// its `Location` answers until the row exists. Its level is the one it opened under once it
    /// has opened, and until then `permission`, the session's level, which it opens under unless
    /// the level moves first. `None` between turns.
    pub(crate) fn in_flight_turn(
        &self,
        permission: crate::permission::Permission,
    ) -> Option<crate::turn::TurnRecord> {
        let guard = crate::sync::lock(&self.feed);
        let record = guard
            .as_ref()
            .and_then(|feed| feed.turn.as_ref())
            .map(|turn| crate::turn::TurnRecord {
                id: turn.turn_id,
                source: turn.source.source(),
                started_at: turn.started_at.clone(),
                permission: turn.permission.unwrap_or(permission),
                ended_at: None,
                status: None,
                stop_reason: None,
                error: None,
                reason: None,
                profile: None,
                usage: crate::turn::TurnUsage::default(),
            });
        drop(guard);
        record
    }

    /// Count a reader in as one that answers approval prompts, for as long as the guard lives.
    /// `None` when no feed is installed.
    pub(crate) fn attend(&self) -> Option<Attendance> {
        let guard = crate::sync::lock(&self.feed);
        guard.as_ref().map(Self::attendance_of)
    }

    fn attendance_of(feed: &SessionFeed) -> Attendance {
        feed.attending
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // A reader back inside the window is a reconnect, not a new departure to wait on.
        *crate::sync::lock(&feed.unattended_since) = None;
        Attendance {
            attending: Arc::clone(&feed.attending),
            unattended_since: Arc::clone(&feed.unattended_since),
        }
    }

    /// Record and broadcast a turn's terminal event. Kept as the feed's terminal for a client
    /// that reconnects after the turn is over; see [`SessionFeed`].
    pub(crate) fn record_terminal(
        &self,
        event_type: SseEventType,
        data: serde_json::Value,
    ) -> SseEvent {
        let mut guard = crate::sync::lock(&self.feed);
        let Some(feed) = guard.as_mut() else {
            return SseEvent {
                id: Some(self.ids.next()),
                event_type,
                data,
            };
        };
        let turn_id = feed.turn.as_ref().map(|turn| turn.turn_id);
        let event = feed.publish(event_type, data);
        if let Some(turn_id) = turn_id {
            feed.terminal = Some((turn_id, event.clone()));
        }
        drop(guard);
        event
    }

    /// Publish an event the host assembled itself, one no [`FrontendEvent`] describes: an inbox
    /// item withdrawn or given up on.
    pub(crate) fn push_sse(&self, event_type: SseEventType, data: serde_json::Value) {
        let mut guard = crate::sync::lock(&self.feed);
        if let Some(feed) = guard.as_mut() {
            feed.publish(event_type, data);
        }
    }

    /// How many feed readers keep the session loaded right now; see [`Self::attach_stream`].
    pub(crate) fn readers_keeping_loaded(&self) -> usize {
        let guard = crate::sync::lock(&self.feed);
        guard.as_ref().map_or(0, |feed| {
            feed.keeping_loaded
                .load(std::sync::atomic::Ordering::SeqCst)
        })
    }

    /// How many consumers are reading the feed right now.
    pub(crate) fn subscriber_count(&self) -> usize {
        let guard = crate::sync::lock(&self.feed);
        guard
            .as_ref()
            .map_or(0, |feed| feed.sender.receiver_count())
    }

    /// The position just ahead of the in-flight turn's `turn.started`, once it is published: where
    /// a stream opened on the turn stands before it has received anything, and `None` when that
    /// event was the feed's first, as for a reader that has been handed nothing.
    pub(crate) fn position_before_turn_started(&self) -> Option<u64> {
        crate::sync::lock(&self.feed).as_ref().and_then(|feed| {
            let started = feed.turn.as_ref()?.started_id?;
            (started > feed.ids.origin()).then(|| started - 1)
        })
    }

    /// Close the turn's view of the feed. The feed itself stays open: the next turn, whoever
    /// starts it, publishes on the same channel and a subscriber keeps its position.
    pub(crate) fn end_turn(&self) {
        let mut guard = crate::sync::lock(&self.feed);
        if let Some(feed) = guard.as_mut() {
            feed.turn = None;
        }
    }

    /// The terminal event of the most recent turn, once it has one.
    ///
    /// Re-read after a live subscription closes rather than trusted from the attachment snapshot:
    /// a client that attached mid-turn captured `terminal: None` because the turn had not ended
    /// yet. Scoped to `turn_id`: a re-attacher that wakes after the next turn has already started
    /// must not be handed that turn's terminal, or `None` for a turn that actually succeeded.
    /// Returning `None` on a mismatch lets the caller say what is true: the turn ended and its
    /// outcome is no longer held here.
    pub(crate) fn recorded_terminal(&self, turn_id: uuid::Uuid) -> Option<SseEvent> {
        let guard = crate::sync::lock(&self.feed);
        guard
            .as_ref()
            .and_then(|feed| feed.terminal.as_ref())
            .filter(|(recorded, _)| *recorded == turn_id)
            .map(|(_, event)| event.clone())
    }

    /// Attach to the feed, replaying anything after `last_event_id`. With `attend`, the reader is
    /// counted as one that answers approval prompts for as long as the attachment lives; with
    /// `keeps_loaded`, as one that keeps the session loaded, which is a reader whose token could
    /// load it.
    ///
    /// The backlog snapshot and the `subscribe()` happen under one lock, and [`Self::emit`] takes
    /// the same lock to append. That is what makes the replay gap-free: without it an event
    /// emitted between the snapshot and the subscribe would be in neither.
    ///
    /// `None` when no feed is installed.
    pub(crate) fn attach_stream(
        &self,
        last_event_id: Option<u64>,
        attend: bool,
        keeps_loaded: bool,
    ) -> Option<StreamAttachment> {
        let mut guard = crate::sync::lock(&self.feed);
        let feed = guard.as_mut()?;
        // Someone is listening again, so the grace clock restarts. Cleared here and not only in
        // `client_disconnected`, which the agent loop reaches at provider-round boundaries: a
        // client that reconnects and drops again before the next boundary would otherwise have its
        // second grace measured from the *first* disconnect, and so get almost none of it.
        if let Some(turn) = feed.turn.as_mut() {
            turn.disconnected_since = None;
        }
        let mut replay = feed.ring.replay(last_event_id, &feed.ids);
        // Taking `pending` while holding `feed` is safe in this order only: `request_permission`
        // releases `pending` before it acquires `feed` (see `park_permission` / `emit_pause`),
        // and `resolve_permission` never touches `feed` at all, so there is no inversion.
        let still_pending = crate::sync::lock(&self.pending);
        Self::withhold_answered_prompts(&mut replay.backlog, &still_pending);
        drop(still_pending);
        let turn_id = feed.turn.as_ref().map(|turn| turn.turn_id);
        let turn_source = feed.turn.as_ref().map(|turn| turn.source.clone());
        // Re-issued only to a reader that has not had it: one resuming from past its id was
        // delivered it, and one the replay reaches back to is handed it there, so either would
        // otherwise be handed the opening twice.
        let turn_opening = feed
            .turn
            .as_ref()
            .and_then(|turn| turn.opening.as_ref())
            .filter(|opening| {
                let behind_it = match (replay.resume_from, opening.id) {
                    (Some(position), Some(id)) => position < id,
                    _ => true,
                };
                behind_it && !replay.backlog.iter().any(|event| event.id == opening.id)
            })
            .map(|opening| opening.data.clone());
        // Handed over only when no turn is running: with one in flight, the live subscription is
        // where its terminal will arrive, and the previous turn's is history the ring already
        // replays.
        let terminal = match turn_id {
            Some(_) => None,
            None => feed.terminal.as_ref().map(|(_, event)| event.clone()),
        };
        let attendance = attend.then(|| Self::attendance_of(feed));
        let keeps_loaded = keeps_loaded.then(|| super::feed::KeepsLoaded::of(&feed.keeping_loaded));
        let attachment = StreamAttachment {
            turn_id,
            turn_source,
            turn_opening,
            attendance,
            keeps_loaded,
            backlog: replay.backlog,
            receiver: feed.sender.subscribe(),
            terminal,
            gap: replay.gap,
            resume_from: replay.resume_from,
            joined_after: feed.ids.last_issued(),
        };
        drop(guard);
        Some(attachment)
    }

    /// The feed's replay for a reader that fell behind the broadcast, from the last id it
    /// delivered, with a fresh subscription taken under the same lock; `None` when no feed is
    /// installed. The reader keeps its attendance and its turn: only the subscription is renewed.
    pub(crate) fn catch_up(&self, last_delivered: Option<u64>) -> Option<CaughtUp> {
        let guard = crate::sync::lock(&self.feed);
        let feed = guard.as_ref()?;
        let mut replay = feed.ring.replay(last_delivered, &feed.ids);
        let still_pending = crate::sync::lock(&self.pending);
        Self::withhold_answered_prompts(&mut replay.backlog, &still_pending);
        drop(still_pending);
        let caught_up = CaughtUp {
            backlog: replay.backlog,
            receiver: feed.sender.subscribe(),
            gap: replay.gap,
        };
        drop(guard);
        Some(caught_up)
    }

    /// A pause is stateful, not additive. Replaying one the client already answered (or that
    /// timed out) would put a prompt, an approval's or an elicitation's, back on screen for a
    /// request that no longer exists, and any answer sent for it comes back 404. Replay it only
    /// while it is still actionable, which is exactly while it is still parked.
    fn withhold_answered_prompts<Parked>(
        backlog: &mut Vec<SseEvent>,
        still_pending: &std::collections::HashMap<String, Parked>,
    ) {
        backlog.retain(|event| {
            if !matches!(
                event.event_type,
                SseEventType::ApprovalRequested | SseEventType::ElicitationRequested
            ) {
                return true;
            }
            event
                .data
                .get("request_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|request_id| still_pending.contains_key(request_id))
        });
    }

    /// Drop SSE events the per-session capabilities don't enable. Currently only the
    /// `thinking.delta` event is gated (clients opt in via
    /// `capabilities.supports_reasoning_stream`). Returns true if the event should reach the
    /// broadcast.
    fn event_passes_capability_filter(&self, event: &FrontendEvent) -> bool {
        match event {
            FrontendEvent::ThinkingDelta(_)
            | FrontendEvent::ThinkingBlock { .. }
            | FrontendEvent::RedactedThinking => self.capabilities.supports_reasoning_stream,
            _ => true,
        }
    }

    /// Record a warn-level notice in the turn's facts (and broadcast it if streaming) without
    /// going through the `Frontend::emit` trait method, so it can be called from a context that
    /// already holds `&self` in a non-async fashion.
    async fn record_warn_notice(&self, notice: Notice) {
        self.emit(FrontendEvent::Notice(notice)).await;
    }

    /// Publish an event to the feed and fold it into the turn's facts. Public so a host can push a
    /// frontend event it assembled itself, such as the prompt of a scheduled fire.
    pub(crate) fn push_event(&self, event: FrontendEvent) {
        // Tool calls begin and end inside a turn, so live output still buffered here belongs to a
        // call that never delivered its completion (a canceled turn, or a stream retried after
        // announcing a tool call). Cleared at the next turn's start rather than at an end, as ACP
        // does: the agent only reports a finished turn when it succeeded, which is exactly when
        // there is nothing to clean up.
        if matches!(event, FrontendEvent::TurnStarted { .. }) {
            crate::sync::lock(&self.live_output).clear();
        }
        if let FrontendEvent::TurnOpened { permission } = event
            && let Some(turn) = crate::sync::lock(&self.feed)
                .as_mut()
                .and_then(|feed| feed.turn.as_mut())
        {
            turn.permission = Some(permission);
        }
        // Push to the broadcast BEFORE folding, so a slow blocking-mode Mutex can't delay live
        // subscribers.
        //
        // The feed lock is held across the entire publish (`ids.next()` + `send`) so concurrent
        // emitters can't reorder monotonic ids. `broadcast::Sender::send` is synchronous, so
        // there's no await-under-lock hazard.
        {
            let mut guard = crate::sync::lock(&self.feed);
            if let Some(feed) = guard.as_mut()
                && self.event_passes_capability_filter(&event)
            {
                for (event_type, data) in self.wire_events(&event) {
                    feed.publish(event_type, data);
                }
            }
        }

        if self.records {
            crate::sync::lock(&self.facts).fold(event);
        }
    }

    /// The wire events one frontend event becomes: none, one, or, for a tool call completing with
    /// output still buffered, that output ahead of the completion.
    ///
    /// A command's output is coalesced per call through [`crate::host::LiveOutput`], as ACP does.
    /// The shell relays every read, and one wire event per read would let a chatty command lag the
    /// feed's readers, which for a `POST /turns` stream with no other reader cancels the turn.
    fn wire_events(&self, event: &FrontendEvent) -> Vec<(SseEventType, serde_json::Value)> {
        let delta = |id: &str, chunk: String| {
            translate(
                FrontendEvent::ToolCallOutputDelta {
                    id: id.to_string(),
                    chunk,
                },
                self.capabilities,
            )
        };
        match event {
            // A live view opens with the call and closes with its completion, as ACP's does. A
            // command run with `background: true` completes at once with its task id and keeps
            // writing for as long as it runs, into turns it has nothing to do with; its output
            // arrives with the task's outcome instead.
            FrontendEvent::ToolCallStarted { id, name, .. } => {
                if crate::host::streams_output(name) {
                    crate::sync::lock(&self.live_output).insert(
                        id.clone(),
                        crate::host::LiveOutput::new(crate::host::LiveOutputMode::Terminal),
                    );
                }
                translate(event.clone(), self.capabilities)
                    .into_iter()
                    .collect()
            }
            FrontendEvent::ToolCallOutputDelta { id, chunk } => {
                // Absent means the call has completed or never opened a view: dropped rather than
                // filed under whatever turn is running now.
                let due = crate::sync::lock(&self.live_output)
                    .get_mut(id)
                    .and_then(|entry| entry.push(chunk, std::time::Instant::now()));
                due.and_then(|text| delta(id, text)).into_iter().collect()
            }
            FrontendEvent::ToolCallCompleted { id, .. } => {
                let pending = crate::sync::lock(&self.live_output)
                    .remove(id)
                    .and_then(|mut entry| entry.take_pending());
                pending
                    .and_then(|text| delta(id, text))
                    .into_iter()
                    .chain(translate(event.clone(), self.capabilities))
                    .collect()
            }
            _ => translate(event.clone(), self.capabilities)
                .into_iter()
                .collect(),
        }
    }
}

#[async_trait]
impl Frontend for HttpFrontend {
    async fn emit(&self, event: FrontendEvent) {
        // Every outcome a turn claims reaches the frontend with the event that puts it in the
        // conversation, a report at a round boundary or the message it rides, whichever door
        // claimed it; the claim took it out of the pool the poller announces from, so the
        // subscribers are told here. On a task of its own, so the event is not held back for a
        // store write, and nothing waits on the delivery anyway.
        let claimed = match &event {
            FrontendEvent::BackgroundReported { tasks, .. } => tasks.as_slice(),
            FrontendEvent::MessageAppended { outcomes, .. } => outcomes.as_slice(),
            _ => &[],
        };
        if !claimed.is_empty() {
            let announcer = crate::sync::lock(&self.wiring)
                .as_ref()
                .and_then(|wiring| Some((wiring.webhooks.clone()?, wiring.background.clone()?)));
            if let Some((webhooks, background)) = announcer {
                let tasks = claimed.to_vec();
                tokio::spawn(async move {
                    webhooks.announce_claimed_tasks(&background, &tasks).await;
                });
            }
        }
        self.push_event(event);
    }

    /// The sub-agent's feed names `tool_call_id` as the call running it whether or not a live
    /// view is open on that call: a call in the background still started it.
    fn for_subagent(
        &self,
        this: Arc<dyn Frontend>,
        child: uuid::Uuid,
        tool_call_id: Option<String>,
        live: bool,
    ) -> Arc<dyn Frontend> {
        let forward = crate::frontend::PermissionForwardingFrontend::new(
            this,
            tool_call_id.clone().filter(|_| live),
            Some(child),
        );
        let wiring = crate::sync::lock(&self.wiring).clone();
        let Some((wiring, children)) = wiring.and_then(|wiring| {
            let children = wiring.children.clone()?;
            Some((wiring, children))
        }) else {
            return Arc::new(forward);
        };
        let feed = Arc::new(HttpFrontend::with_capabilities(self.capabilities).without_facts());
        // A worker's feed mirrors nothing to the server feed, where the registry announces its
        // record changes; a grandchild's feed is wired by this one, the feed above it.
        feed.install_feed(child, &FeedWiring {
            webhooks: None,
            background: None,
            server: None,
            children: Some(Arc::clone(&children)),
            ..wiring
        });
        crate::sync::lock(&children).insert(child, Arc::clone(&feed));
        let parent_id = crate::sync::lock(&self.feed)
            .as_ref()
            .map(|feed| feed.session_id);
        Arc::new(SubagentFeed {
            child,
            feed,
            forward,
            children,
            parent_id,
            tool_call_id,
            reattach_grace: wiring.reattach_grace,
            replay_capacity: wiring.replay_capacity,
        })
    }

    async fn request_permission(&self, request: PermissionRequest) -> PermissionOutcome {
        if let Some(remembered) = self.sticky.remembered(&request.tool_name) {
            return remembered;
        }

        if !self.prompt_answerable() {
            // A streaming client that declared it shows no prompts, or nobody at all.
            let reason = if self.opener().renders && !self.capabilities.supports_permission_prompts
            {
                "the session declared supports_permission_prompts=false; raise its permission \
                 with `PATCH /v1/sessions/{id}`, or attend the feed with `attend=true`"
            } else {
                "no client is attending this turn; open the feed with `attend=true`, or create \
                 the session with `answers_prompts_on_return: true`"
            };
            self.record_warn_notice(Notice::approval_refused_without_asking_because(
                &request.tool_name,
                reason,
            ))
            .await;
            return PermissionOutcome::Deny;
        }

        let request_id = format!("req_{}", uuid::Uuid::new_v4());
        let (sender, receiver) = oneshot::channel::<PermissionResolution>();
        let parked_at = self.now();
        {
            let mut guard = crate::sync::lock(&self.pending);
            guard.insert(request_id.clone(), Pending::Permission(sender));
        }

        // Hold the feed lock across `ids.next()` + `sender.send()` to preserve monotonic id
        // ordering, mirroring `emit()`.
        {
            let mut guard = crate::sync::lock(&self.feed);
            if let Some(feed) = guard.as_mut() {
                let payload = serde_json::to_value(ApprovalRequestedEvent {
                    request_id: request_id.clone(),
                    tool_name: request.tool_name.clone(),
                    input: request.input.clone(),
                    expires_in_seconds: APPROVAL_TIMEOUT.as_secs(),
                    expires_at: (parked_at + APPROVAL_TIMEOUT).to_rfc3339(),
                    subagent_id: request.subagent_id,
                })
                .unwrap_or_else(|error| {
                    tracing::warn!("failed to serialize the approval.requested payload: {error}");
                    serde_json::Value::Null
                });
                // Recorded like any other event: a client that reconnects mid-pause has to learn
                // that the turn is waiting on it, or the turn sits there until the timeout.
                feed.publish(SseEventType::ApprovalRequested, payload.clone());
                drop(guard);
                self.mirror_to_subagent(
                    request.subagent_id,
                    SseEventType::ApprovalRequested,
                    &payload,
                );
            }
        }

        // Poll-based disconnect detection: `broadcast::Sender` has no async "wait for
        // subscriber count change", so we check `prompt_abandoned()` on a short interval.
        // Without this, a client that drops the SSE connection while the turn is parked here
        // leaves the session stuck in `TurnInFlight` until the approval timeout or a manual
        // `POST /cancel`.
        let disconnect_poll = async {
            loop {
                tokio::time::sleep(DISCONNECT_POLL_INTERVAL).await;
                if self.prompt_abandoned() {
                    break;
                }
            }
        };

        // Every exit names how the prompt closed, so the feed can say so to a reader that was
        // not the one who answered.
        let (outcome, closed_as) = tokio::select! {
            biased;
            _ = request.cancellation.cancelled() => (PermissionOutcome::Canceled, "canceled"),
            _ = disconnect_poll => {
                tracing::info!(
                    "nobody is left to answer approval.requested for '{tool}'; auto-canceling",
                    tool = request.tool_name,
                );
                (PermissionOutcome::Canceled, "canceled")
            },
            _ = tokio::time::sleep(APPROVAL_TIMEOUT) => (PermissionOutcome::Deny, "expired"),
            response = receiver => match response {
                Ok(resolution) => {
                    // Recorded by the side that took the answer, so a decision nobody received
                    // sticks to nothing.
                    match resolution {
                        PermissionResolution::AllowAlways => {
                            self.sticky.remember_allow(&request.tool_name);
                        }
                        PermissionResolution::DenyAlways => {
                            self.sticky.remember_deny(&request.tool_name);
                        }
                        PermissionResolution::Allow | PermissionResolution::Deny => {}
                    }
                    (resolution.outcome(), resolution.name())
                }
                Err(_) => (PermissionOutcome::Canceled, "canceled"),
            },
        };
        // Remove the entry if it's still there (timeout, cancellation, or disconnect paths).
        {
            let mut guard = crate::sync::lock(&self.pending);
            guard.remove(&request_id);
        }
        let resolved = serde_json::json!({ "request_id": request_id, "outcome": closed_as });
        self.push_sse(SseEventType::ApprovalResolved, resolved.clone());
        self.mirror_to_subagent(
            request.subagent_id,
            SseEventType::ApprovalResolved,
            &resolved,
        );
        outcome
    }

    /// An approval's half hour on a session whose client answers on return and holds no request
    /// on the turn, as an approval gets there; the minute otherwise. The server's own bound on
    /// its request is the server's, so the longer wait holds only where the server waits too.
    fn elicitation_timeout(&self) -> Duration {
        if self.waits_for_return() {
            APPROVAL_TIMEOUT
        } else {
            ELICITATION_TIMEOUT
        }
    }

    async fn handle_elicitation(&self, prompt: ElicitationPrompt) -> ElicitationResponse {
        // Each decline made on the person's behalf is said in the transcript, since the tool call
        // waiting on the answer fails next and nothing else names the cause.
        if !self.capabilities.supports_elicitation {
            self.emit(FrontendEvent::Notice(Notice::elicitation_declined(
                &prompt.server_name,
                "the session did not declare supports_elicitation",
            )))
            .await;
            return ElicitationResponse::Decline;
        }
        if !self.prompt_answerable() {
            self.emit(FrontendEvent::Notice(Notice::elicitation_declined(
                &prompt.server_name,
                "no client is attending this turn; open the feed with `attend=true`, or create \
                 the session with `answers_prompts_on_return: true`",
            )))
            .await;
            return ElicitationResponse::Decline;
        }

        let request_id = format!("req_{}", uuid::Uuid::new_v4());
        let (sender, receiver) = oneshot::channel::<ElicitationResponse>();
        let parked_at = self.now();
        crate::sync::lock(&self.pending).insert(request_id.clone(), Pending::Elicitation {
            sender,
            form: matches!(prompt.kind, ElicitationKind::Form { .. }),
        });
        let parked = ParkedElicitation {
            frontend: self,
            request_id: request_id.clone(),
            subagent_id: prompt.subagent_id,
            closed_as: None,
        };
        // The deadline is the MCP client's, which declines the prompt for the person when it
        // passes; waited on here as the same instant, so the close this feed reports is the
        // expiry, and not the drop of a wait the client's own timer ended first.
        let remaining = prompt
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let (kind, schema, url) = match &prompt.kind {
            ElicitationKind::Form { schema } => ("form", Some(schema.clone()), None),
            ElicitationKind::Url { url } => ("url", None, Some(url.clone())),
        };
        let payload = serde_json::to_value(ElicitationRequestedEvent {
            request_id,
            server: prompt.server_name.clone(),
            kind,
            message: prompt.message.clone(),
            schema,
            url,
            // Whole seconds, rounded up: the wire says how long the person has, and the minute
            // the client grants is a minute, not the 59 s left of it by the time this is built.
            expires_in_seconds: remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0),
            expires_at: (parked_at + remaining).to_rfc3339(),
            subagent_id: prompt.subagent_id,
        })
        .unwrap_or_else(|error| {
            tracing::warn!("failed to serialize the elicitation.requested payload: {error}");
            serde_json::Value::Null
        });
        // Recorded like any other event: a client that reconnects mid-pause has to learn that
        // the call is waiting on it, or the call sits there until the timeout.
        self.push_sse(SseEventType::ElicitationRequested, payload.clone());
        self.mirror_to_subagent(
            prompt.subagent_id,
            SseEventType::ElicitationRequested,
            &payload,
        );

        // The same poll `request_permission` runs, for the same reason.
        let disconnect_poll = async {
            loop {
                tokio::time::sleep(DISCONNECT_POLL_INTERVAL).await;
                if self.prompt_abandoned() {
                    break;
                }
            }
        };
        let (response, closed_as) = tokio::select! {
            biased;
            _ = disconnect_poll => {
                tracing::info!(
                    "nobody is left to answer elicitation.requested from '{server}'; canceling",
                    server = prompt.server_name,
                );
                (ElicitationResponse::Cancel, "canceled")
            },
            () = tokio::time::sleep_until(prompt.deadline) => (ElicitationResponse::Decline, "expired"),
            answer = receiver => match answer {
                Ok(response) => {
                    let closed_as = response.name();
                    (response, closed_as)
                }
                Err(_) => (ElicitationResponse::Cancel, "canceled"),
            },
        };
        parked.close(closed_as);
        response
    }

    // `delegate_fs_read` / `_fs_write` / `_execute` keep the trait defaults (all answer
    // `Delegation::Local`). The HTTP frontend does not expose client-hosted tool delegation.
    // Returning `None` routes the call to the agent's local I/O path.

    /// Reasoning leaves this frontend only as `thinking.delta`, which the stream tells clients to
    /// concatenate to rebuild the block. A retry that re-sent them would double whatever the client
    /// rebuilt, so a session receiving them has to cost the turn its retry.
    ///
    /// Both halves are needed. The capability alone is the session's *permission* to receive
    /// reasoning, not evidence that it did: a blocking turn has nothing listening, so the deltas
    /// reach nobody and [`super::handlers::turn`] serves whole blocks instead. Answering on the
    /// capability alone refuses the retry on every blocking turn of such a session, for reasoning
    /// nobody was sent, and reasoning is the first thing a turn produces.
    ///
    /// A block *can* complete and the attempt fail after it, so what keeps the whole-block readers
    /// safe is not that they hear nothing: it is that neither emitter of the block can be followed
    /// by a retry. The streaming one marks the turn started in the same branch; the non-streaming
    /// one re-emits a whole message only once the provider call has returned `Ok`, past its own
    /// retry loop.
    ///
    /// The second half is a response that renders the turn or an attending feed reader: both
    /// declared that they render what they are sent. A subscriber that did not attend does not
    /// count, because the feed is always there and a bridge holding it open may well be reading
    /// whole blocks off `GET /history` afterwards; costing every turn its retry for that reader
    /// would be paying for a duplicate it never sees.
    fn retains_reasoning(&self) -> bool {
        self.capabilities.supports_reasoning_stream
            && (self.opener().renders || self.attending() > 0)
    }

    /// SSE-mode disconnect detection, with a reconnect grace period.
    ///
    /// Zero remaining subscribers means the SSE consumer has dropped, and the agent loop
    /// short-circuits so we don't keep burning provider tokens for an audience that has gone away.
    /// It reports the disconnect only once the count has been zero for the turn's reattach grace,
    /// because a client whose connection dropped a moment ago and one that is never coming back
    /// are the same observation until the window expires. A reconnect through
    /// [`Self::attach_stream`] clears the stamp on its next poll.
    ///
    /// Only a held turn can be disconnected from: a turn a driver started, or one a detached
    /// request opened, runs for the session whether or not anybody is reading, so the trait
    /// default `false` stands for it. A held blocking request counts as a listener through the
    /// receiver its handler holds for as long as it waits.
    fn client_disconnected(&self) -> bool {
        let mut guard = crate::sync::lock(&self.feed);
        let Some(feed) = guard.as_mut() else {
            return false;
        };
        let receivers = feed.sender.receiver_count();
        let Some(turn) = feed.turn.as_mut() else {
            return false;
        };
        if !turn.opener.holds {
            return false;
        }
        if receivers > 0 {
            turn.disconnected_since = None;
            return false;
        }
        // Stamped and evaluated in one step so a zero grace means exactly no grace, rather than
        // "one poll interval": the first observation would otherwise always report `false`.
        let since = *turn
            .disconnected_since
            .get_or_insert_with(tokio::time::Instant::now);
        let grace = turn.reattach_grace;
        drop(guard);
        since.elapsed() >= grace
    }
}

/// What a session's feed is built with, and what a sub-agent's feed inherits from it.
#[derive(Clone)]
pub(crate) struct FeedWiring {
    pub(crate) capacity: usize,
    pub(crate) replay_capacity: usize,
    pub(crate) reattach_grace: Duration,
    pub(crate) webhooks: Option<super::webhook::WebhookDispatcher>,
    /// Where a finished task is stamped announced, beside `webhooks`, which announce it.
    pub(crate) background: Option<crate::store::background::BackgroundStore>,
    pub(crate) server: Option<super::feed::SharedServerFeed>,
    /// Where a sub-agent's feed is registered for as long as its run lasts, so the stream route
    /// can attach to it by the sub-agent's id.
    pub(crate) children: Option<ChildFeeds>,
}

/// The feeds of the sub-agents this process is running, by their session id.
pub(crate) type ChildFeeds = Arc<Mutex<HashMap<uuid::Uuid, Arc<HttpFrontend>>>>;

impl FeedWiring {
    /// A feed wired to nothing beyond itself: no webhooks, no server feed, no sub-agent feeds.
    pub(crate) fn bare(capacity: usize, replay_capacity: usize, reattach_grace: Duration) -> Self {
        Self {
            capacity,
            replay_capacity,
            reattach_grace,
            webhooks: None,
            background: None,
            server: None,
            children: None,
        }
    }
}

/// What a sub-agent runs under when its parent is an HTTP session: the forwarding adapter every
/// host uses, so its prompts reach the parent's feed and its calls roll into the `agent_spawn`
/// call's activity, plus a feed of the sub-agent's own, published under its id for as long as
/// the run lasts, which `GET /v1/sessions/{child}/feed` attaches to read-only.
pub(crate) struct SubagentFeed {
    child: uuid::Uuid,
    feed: Arc<HttpFrontend>,
    forward: crate::frontend::PermissionForwardingFrontend,
    children: ChildFeeds,
    parent_id: Option<uuid::Uuid>,
    tool_call_id: Option<String>,
    reattach_grace: Duration,
    replay_capacity: usize,
}

/// The terminal a sub-agent's feed records from the ending its row records: the same three
/// events a session's feed carries, built from the stored facts since no host holds the result.
pub(crate) fn subagent_terminal(
    turn_id: uuid::Uuid,
    session_id: uuid::Uuid,
    ending: &crate::turn::TurnEnding,
) -> (SseEventType, serde_json::Value) {
    use crate::turn::TurnStatus;
    let mut data = serde_json::Map::from_iter([
        ("turn_id".into(), serde_json::json!(turn_id.to_string())),
        (
            "session_id".into(),
            serde_json::json!(session_id.to_string()),
        ),
    ]);
    if let Some(profile) = &ending.profile {
        data.insert("profile".into(), serde_json::Value::from(profile.as_str()));
    }
    match ending.status {
        TurnStatus::Succeeded => {
            data.insert(
                "stop_reason".into(),
                serde_json::Value::from(
                    ending
                        .stop_reason
                        .map(crate::conversation::StopReason::name),
                ),
            );
            data.insert(
                "usage".into(),
                serde_json::to_value(ending.usage).unwrap_or(serde_json::Value::Null),
            );
            (SseEventType::TurnFinished, serde_json::Value::Object(data))
        }
        TurnStatus::Failed => {
            if let Some(error) = &ending.error {
                data.insert(
                    "error".into(),
                    serde_json::json!({
                        "type": error.kind.type_uri(),
                        "title": error.kind.title(),
                        "status": super::errors::status_of(error.kind).as_u16(),
                        "detail": error.failure.sentence(super::errors::api_wording),
                    }),
                );
            }
            (SseEventType::TurnFailed, serde_json::Value::Object(data))
        }
        TurnStatus::Canceled => {
            // A worker stops when its parent's turn stops, whoever stopped that; the row says so.
            let reason = ending.reason.unwrap_or(crate::turn::CancelReason::Parent);
            data.insert("reason".into(), serde_json::Value::from(reason.name()));
            (SseEventType::TurnCanceled, serde_json::Value::Object(data))
        }
    }
}

#[async_trait]
impl Frontend for SubagentFeed {
    async fn emit(&self, event: FrontendEvent) {
        match &event {
            FrontendEvent::TurnStarted { turn_id } => {
                self.feed.begin_turn(
                    *turn_id,
                    TurnStarter::Parent {
                        parent_id: self.parent_id,
                        tool_call_id: self.tool_call_id.clone(),
                    },
                    Opener::DRIVER,
                    self.reattach_grace,
                    self.replay_capacity,
                );
            }
            FrontendEvent::TurnEnded { turn_id, ending } => {
                let (event_type, data) = subagent_terminal(*turn_id, self.child, ending);
                self.feed.record_terminal(event_type, data);
                self.feed.end_turn();
                // The run is over at its terminal, whoever still holds this frontend (a detached
                // tool's task may): the feed leaves the registry so the route stops attaching to
                // it, and ends for whoever is reading, which is how they learn.
                self.unregister();
            }
            _ => self.feed.push_event(event.clone()),
        }
        self.forward.emit(event).await;
    }

    /// A grandchild's feed is wired by this feed, which has the registry, so it is its own and
    /// names this sub-agent as its parent; the default hook would run the grandchild's turn on
    /// this feed.
    fn for_subagent(
        &self,
        this: Arc<dyn Frontend>,
        child: uuid::Uuid,
        tool_call_id: Option<String>,
        live: bool,
    ) -> Arc<dyn Frontend> {
        self.feed.for_subagent(this, child, tool_call_id, live)
    }

    async fn request_permission(&self, request: PermissionRequest) -> PermissionOutcome {
        self.forward.request_permission(request).await
    }

    async fn delegate_fs_read(
        &self,
        path: &std::path::Path,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> crate::frontend::Delegation<String> {
        self.forward.delegate_fs_read(path, line, limit).await
    }

    async fn delegate_fs_write(
        &self,
        path: &std::path::Path,
        content: &str,
    ) -> crate::frontend::Delegation<()> {
        self.forward.delegate_fs_write(path, content).await
    }

    fn accepts_fs_writes(&self) -> bool {
        self.forward.accepts_fs_writes()
    }

    async fn handle_elicitation(&self, prompt: ElicitationPrompt) -> ElicitationResponse {
        self.forward.handle_elicitation(prompt).await
    }

    fn client_disconnected(&self) -> bool {
        self.forward.client_disconnected()
    }
}

impl SubagentFeed {
    /// Take the feed out of the registry and close it. Safe to repeat: the terminal does it, and
    /// the drop does it again for a run that ended without one.
    fn unregister(&self) {
        crate::sync::lock(&self.children).remove(&self.child);
        self.feed.close_feed();
    }
}

impl Drop for SubagentFeed {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wait until `count` approval prompts are parked, rather than sleeping and betting that
    /// the spawned task has registered its entry by then.
    async fn wait_for_pending(frontend: &HttpFrontend, count: usize) {
        for _ in 0..2000 {
            if frontend
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len()
                == count
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("{count} pending permission request(s) never registered");
    }
    use crate::frontend::{ElicitationKind, ElicitationPrompt, Frontend, FrontendEvent};

    /// `subscriber_count` has to see a re-attached second consumer, because that count is the only
    /// thing standing between one slow reader and everyone else's turn.
    ///
    /// The SSE stream task cancels the turn when a consumer lags, and must not do so
    /// unconditionally: turn events are a broadcast, so a re-attached client or a second consumer
    /// is a separate receiver, and one slow reader would kill the turn out from under the client
    /// that is keeping up. The guard is `subscriber_count() <= 1`. This pins the count's semantics,
    /// including the part the guard depends on: the lagging receiver, which is about to be dropped,
    /// is still included while it lives, which is why the threshold is `<= 1` rather than `== 0`.
    #[tokio::test]
    async fn subscriber_count_sees_every_live_consumer_of_a_turn() {
        let frontend = HttpFrontend::new();
        assert_eq!(
            frontend.subscriber_count(),
            0,
            "no stream installed yet, so nobody is reading"
        );

        let (first, _ids) = frontend.install_stream(
            16,
            16,
            Duration::from_secs(1),
            uuid::Uuid::from_u128(0xfeed),
            Opener {
                holds: true,
                renders: true,
            },
        );
        assert_eq!(frontend.subscriber_count(), 1, "the turn's own consumer");

        let second = frontend
            .attach_stream(None, false, false)
            .expect("a live stream accepts a re-attach");
        assert_eq!(
            frontend.subscriber_count(),
            2,
            "a re-attached client is a second receiver; canceling on the first one's lag would \
             take the turn away from it"
        );

        drop(second);
        assert_eq!(
            frontend.subscriber_count(),
            1,
            "and once it goes, the lagging consumer speaks for the whole turn again"
        );
        drop(first);
        assert_eq!(frontend.subscriber_count(), 0);
    }

    /// A turn nobody opened over SSE (an inbox turn here) has nobody to wait on unless a feed
    /// reader said it would answer. A bare subscriber is a bridge or a UI with no prompt to show,
    /// so it is refused without asking; an attendee is asked.
    #[tokio::test]
    async fn a_bare_subscriber_is_refused_where_an_attendee_is_asked() {
        let frontend = Arc::new(HttpFrontend::new());
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x1),
            TurnStarter::Inbox {
                item_ids: Vec::new(),
            },
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let request = || PermissionRequest {
            tool_name: "file_write".into(),
            primary_param: None,
            input: serde_json::Value::Null,
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        };

        let _bare = frontend
            .attach_stream(None, false, false)
            .expect("feed installed");
        let refused = tokio::time::timeout(
            Duration::from_secs(5),
            frontend.request_permission(request()),
        )
        .await
        .expect("a bare subscriber must not park the prompt");
        assert_eq!(refused, PermissionOutcome::Deny);

        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move { frontend.request_permission(request()).await }
        });
        wait_for_pending(&frontend, 1).await;
        let request_id = frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .next()
            .cloned()
            .expect("one parked prompt");
        assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
        assert_eq!(asked.await.expect("join"), PermissionOutcome::Allow);
        drop(attendee);
    }

    /// `supports_permission_prompts` speaks for the streaming client, which is the one a session
    /// declares it for. An attendee made the opposite declaration itself, per connection, so it is
    /// asked on a session whose creator (a bridge, say) said it had nobody to ask.
    #[tokio::test]
    async fn an_attendee_is_asked_on_a_session_that_declared_no_prompts() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            supports_permission_prompts: false,
            ..Default::default()
        }));
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x5),
            TurnStarter::Inbox {
                item_ids: Vec::new(),
            },
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move {
                frontend
                    .request_permission(PermissionRequest {
                        tool_name: "file_write".into(),
                        primary_param: None,
                        input: serde_json::Value::Null,
                        cancellation: tokio_util::sync::CancellationToken::new(),
                        tool_call: None,
                        subagent_id: None,
                    })
                    .await
            }
        });
        wait_for_pending(&frontend, 1).await;
        let request_id = frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .next()
            .cloned()
            .expect("one parked prompt");
        assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
        assert_eq!(asked.await.expect("join"), PermissionOutcome::Allow);
        drop(attendee);
    }

    /// A live view opens with `tool_call.executing` for a command and closes with its completion.
    /// Output arriving after that, which is what a command run with `background: true` produces
    /// for as long as it runs, is dropped rather than stamped with whatever turn is running then;
    /// so is output of a call that never opened a view.
    #[tokio::test]
    async fn output_of_a_completed_or_unopened_call_is_dropped() {
        let frontend = HttpFrontend::new();
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let (mut receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x6),
            TurnStarter::Client,
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let started = |id: &str, name: &str| FrontendEvent::ToolCallStarted {
            id: id.into(),
            name: name.into(),
            input: serde_json::Value::Null,
            display_summary: None,
            unparsed: None,
        };
        let output = |id: &str, chunk: &str| FrontendEvent::ToolCallOutputDelta {
            id: id.into(),
            chunk: chunk.into(),
        };
        let completed = |id: &str, name: &str| FrontendEvent::ToolCallCompleted {
            id: id.into(),
            name: name.into(),
            is_error: false,
            content: Vec::new(),
            metadata: None,
            display: None,
        };
        frontend.push_event(started("tu_1", "shell_execute"));
        frontend.push_event(output("tu_1", "live\n"));
        frontend.push_event(completed("tu_1", "shell_execute"));
        // The detached command keeps writing after its call returned its task id.
        frontend.push_event(output("tu_1", "late\n"));
        // A tool that does not stream never opens a view, so nothing of its id is relayed.
        frontend.push_event(started("tu_2", "file_read"));
        frontend.push_event(output("tu_2", "never\n"));
        frontend.push_event(output("tu_9", "unknown\n"));

        let mut seen = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            seen.push(event);
        }
        let types: Vec<SseEventType> = seen.iter().map(|event| event.event_type).collect();
        assert_eq!(types, vec![
            SseEventType::TurnStarted,
            SseEventType::ToolCallExecuting,
            SseEventType::ToolCallOutputDelta,
            SseEventType::ToolCallCompleted,
            SseEventType::ToolCallExecuting,
        ]);
        assert_eq!(seen[2].data["chunk"], "live\n");
    }

    /// A prompt parked for an attendee is the attendee's to answer. When it leaves while a
    /// streaming client that declared it shows no prompts stays connected, nobody is left who
    /// will look, so once the grace is out the prompt is canceled rather than sat out for the
    /// whole timeout on that client; a zero grace is out at once.
    #[tokio::test]
    async fn a_prompt_parked_for_an_attendee_is_canceled_when_it_leaves_though_a_client_stays() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            supports_permission_prompts: false,
            ..Default::default()
        }));
        // The streaming client's own turn, with its stream held open for the whole test.
        let (_client, _ids) =
            frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::from_u128(0x7), Opener {
                holds: true,
                renders: true,
            });
        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move { frontend.request_permission(prompt_for_test()).await }
        });
        wait_for_pending(&frontend, 1).await;
        drop(attendee);
        let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .expect("nobody left who will look, so the prompt is not sat out")
            .expect("join");
        assert_eq!(outcome, PermissionOutcome::Canceled);
    }

    /// The attendee is the one waiting on the prompt, so its leaving cancels the prompt once the
    /// reattach grace is out, the way a streaming client's disconnect does, rather than parking
    /// the turn for the whole timeout. Under a zero grace, at once.
    #[tokio::test]
    async fn a_parked_prompt_is_canceled_when_the_last_attendee_leaves_and_the_grace_is_out() {
        let frontend = Arc::new(HttpFrontend::new());
        frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x2),
            TurnStarter::Background,
            Opener::DRIVER,
            Duration::ZERO,
            16,
        );
        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move { frontend.request_permission(prompt_for_test()).await }
        });
        wait_for_pending(&frontend, 1).await;
        drop(attendee);
        let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .expect("the prompt is canceled once nobody can answer it")
            .expect("join");
        assert_eq!(outcome, PermissionOutcome::Canceled);
    }

    /// Inside the grace, a parked prompt outlives its attendee: a tab that reloads finds the
    /// prompt still parked and answers it, where cancel-on-disconnect would have failed the
    /// call under it.
    #[tokio::test]
    async fn a_parked_prompt_outlives_its_attendee_inside_the_grace() {
        let frontend = Arc::new(HttpFrontend::new());
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x2),
            TurnStarter::Background,
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move { frontend.request_permission(prompt_for_test()).await }
        });
        wait_for_pending(&frontend, 1).await;
        drop(attendee);
        // Longer than the disconnect poll, so the poll has looked and left the prompt alone.
        tokio::time::sleep(DISCONNECT_POLL_INTERVAL * 3).await;
        assert_eq!(
            frontend.requests_pending(),
            1,
            "still parked inside the grace"
        );
        assert!(!asked.is_finished(), "and still waiting on an answer");

        let _back = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        let request_id = crate::sync::lock(&frontend.pending)
            .keys()
            .next()
            .cloned()
            .expect("the parked prompt");
        frontend.resolve_permission(&request_id, PermissionResolution::Allow);
        let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .expect("answered")
            .expect("join");
        assert_eq!(outcome, PermissionOutcome::Allow);
    }

    /// A prompt parked with no turn live on the feed, as a detached sub-agent's is after the
    /// parent's turn ended, gets the feed's grace rather than none.
    #[tokio::test]
    async fn a_prompt_parked_between_turns_outlives_its_attendee_inside_the_grace() {
        let frontend = Arc::new(HttpFrontend::new());
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move { frontend.request_permission(prompt_for_test()).await }
        });
        wait_for_pending(&frontend, 1).await;
        drop(attendee);
        tokio::time::sleep(DISCONNECT_POLL_INTERVAL * 3).await;
        assert_eq!(
            frontend.requests_pending(),
            1,
            "still parked inside the grace"
        );
        assert!(!asked.is_finished());
        let request_id = crate::sync::lock(&frontend.pending)
            .keys()
            .next()
            .cloned()
            .expect("the parked prompt");
        frontend.resolve_permission(&request_id, PermissionResolution::Deny);
        let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .expect("answered")
            .expect("join");
        assert_eq!(outcome, PermissionOutcome::Deny);
    }

    /// A sub-agent's feed ends with its run, at the terminal, whoever still holds the frontend:
    /// a detached tool's task keeping it alive does not keep a feed open that has nothing left
    /// to say, and the route stops attaching to it.
    #[tokio::test]
    async fn a_sub_agents_feed_leaves_the_registry_at_its_terminal() {
        let children: ChildFeeds = Default::default();
        let root = Arc::new(HttpFrontend::new());
        root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
            children: Some(Arc::clone(&children)),
            ..FeedWiring::bare(16, 16, Duration::from_secs(30))
        });
        let child = uuid::Uuid::from_u128(0x2);
        let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
        let child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), true);
        let turn_id = uuid::Uuid::from_u128(0x20);
        child_frontend
            .emit(FrontendEvent::TurnStarted { turn_id })
            .await;
        let feed = crate::sync::lock(&children)
            .get(&child)
            .cloned()
            .expect("registered while it runs");
        let attachment = feed.attach_stream(None, false, false).expect("attaches");
        child_frontend
            .emit(FrontendEvent::TurnEnded {
                turn_id,
                ending: crate::turn::TurnEnding::succeeded(
                    crate::conversation::StopReason::EndTurn,
                    crate::turn::TurnUsage::default(),
                ),
            })
            .await;
        assert!(
            crate::sync::lock(&children).get(&child).is_none(),
            "gone at the terminal, with the frontend still held"
        );
        let mut receiver = attachment.receiver;
        let mut seen = Vec::new();
        while let Ok(event) = receiver.recv().await {
            seen.push(event.event_type);
        }
        assert!(
            seen.contains(&SseEventType::TurnFinished),
            "a reader attached at the time still gets the terminal: {seen:?}"
        );
        drop(child_frontend);
    }

    /// A sub-agent's turn that failed on a spent login ends its feed with the route that signs the
    /// account in, as every route of this API words it.
    #[test]
    fn a_sub_agent_s_failed_terminal_words_a_spent_login_with_the_login_route() {
        let spent = crate::error::MekaError::AccountLoginSpent {
            account: "sub".to_string(),
            message: "refresh token expired".to_string(),
        };
        let (event_type, data) = subagent_terminal(
            uuid::Uuid::from_u128(0x20),
            uuid::Uuid::from_u128(0x2),
            &crate::turn::TurnEnding::failed(&spent, crate::turn::TurnUsage::default()),
        );
        assert_eq!(event_type, SseEventType::TurnFailed);
        let detail = data["error"]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("POST /v1/accounts/sub/login") && !detail.contains("meka account"),
            "{data}"
        );
    }

    /// The opening is re-issued to a reader that has not had it and to no other: one joining or
    /// resuming from behind it once the ring has let it go, never one the replay hands it to or
    /// one resuming from past it.
    #[tokio::test]
    async fn a_turn_s_opening_is_re_issued_only_to_a_reader_that_has_not_had_it() {
        let opening = || FrontendEvent::MessageAppended {
            message: crate::conversation::Message::turn_opening(
                "[Context]",
                vec![crate::conversation::ContentBlock::Text {
                    text: "hi".into(),
                    provider_fields: None,
                }],
                Vec::new(),
            ),
            outcomes: Vec::new(),
            late: Vec::new(),
        };
        let frontend_with_ring = |ring: usize| {
            let frontend = HttpFrontend::new();
            frontend.install_feed(
                uuid::Uuid::from_u128(0x1),
                &FeedWiring::bare(16, ring, Duration::from_secs(30)),
            );
            frontend.begin_turn(
                uuid::Uuid::from_u128(0x20),
                TurnStarter::Client,
                Opener::DRIVER,
                Duration::from_secs(30),
                ring,
            );
            frontend
        };
        let handed = |frontend: &HttpFrontend, last: Option<u64>| {
            frontend
                .attach_stream(last, false, false)
                .expect("feed installed")
                .turn_opening
                .is_some()
        };

        // Ids from the first: the turn.started, then the opening, then a delta.
        let roomy = frontend_with_ring(16);
        roomy.push_event(opening());
        roomy.push_event(FrontendEvent::AssistantTextDelta("a".into()));
        let first = roomy.first_event_id();
        assert!(!handed(&roomy, None), "the replay carries it to a joiner");
        assert!(
            !handed(&roomy, Some(first)),
            "and to a reader resuming from behind it"
        );
        assert!(
            !handed(&roomy, Some(first + 1)),
            "a reader resuming from it has it"
        );
        assert!(
            !handed(&roomy, Some(first + 2)),
            "and so has one resuming from past it"
        );

        let tight = frontend_with_ring(1);
        tight.push_event(opening());
        tight.push_event(FrontendEvent::AssistantTextDelta("a".into()));
        let first = tight.first_event_id();
        assert!(
            handed(&tight, None),
            "the ring let it go, so a joiner is handed it"
        );
        assert!(
            handed(&tight, Some(first)),
            "and so is a reader resuming from behind it"
        );
        assert!(
            !handed(&tight, Some(first + 1)),
            "a reader resuming from it has it"
        );
        assert!(
            !handed(&tight, Some(first + 2)),
            "and so has one resuming from past it"
        );
    }

    /// A streaming client's turn installs its stream on the session's frontend, and a sub-agent
    /// spawned under it, or under any turn after it, is registered through the wiring the
    /// session was loaded with rather than the stream's bare one.
    #[tokio::test]
    async fn a_sub_agent_spawned_under_a_streaming_turn_has_a_feed() {
        let children: ChildFeeds = Default::default();
        let root = Arc::new(HttpFrontend::new());
        root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
            children: Some(Arc::clone(&children)),
            ..FeedWiring::bare(16, 16, Duration::from_secs(30))
        });
        let (_client, _ids) = root.install_stream(
            16,
            16,
            Duration::from_secs(30),
            uuid::Uuid::from_u128(0x7),
            Opener {
                holds: true,
                renders: true,
            },
        );
        let child = uuid::Uuid::from_u128(0x2);
        let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
        let _child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), true);
        let under_the_stream = crate::sync::lock(&children).get(&child).is_some();
        let (_receiver, _ids) = root.begin_turn(
            uuid::Uuid::from_u128(0x8),
            TurnStarter::Client,
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let later = uuid::Uuid::from_u128(0x3);
        let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
        let _later_frontend = root.for_subagent(root_as_frontend, later, Some("tu_2".into()), true);
        let under_the_next_turn = crate::sync::lock(&children).get(&later).is_some();
        assert!(
            under_the_stream && under_the_next_turn,
            "registered under the streaming turn: {under_the_stream}; under the blocking turn \
             after it: {under_the_next_turn}"
        );
    }

    /// The prompt every parking test parks: a gated write with nothing to show.
    fn prompt_for_test() -> PermissionRequest {
        PermissionRequest {
            tool_name: "file_write".into(),
            primary_param: None,
            input: serde_json::Value::Null,
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        }
    }

    /// An attendee declared that it renders what it is sent, reasoning deltas included, so a turn
    /// it attends pays the same retry cost a streaming client's does. A subscriber that did not
    /// attend keeps the retry.
    #[tokio::test]
    async fn an_attendee_costs_a_reasoning_turn_its_retry() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            supports_reasoning_stream: true,
            ..Default::default()
        }));
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x3),
            TurnStarter::Background,
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let _bare = frontend
            .attach_stream(None, false, false)
            .expect("feed installed");
        assert!(
            !frontend.retains_reasoning(),
            "a bare subscriber keeps the retry"
        );
        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        assert!(frontend.retains_reasoning(), "an attendee is a renderer");
        drop(attendee);
        assert!(!frontend.retains_reasoning());
    }

    /// Output deltas reach whoever is reading now, coalesced per call and flushed ahead of the
    /// call's completion, and leave no trace behind: no id, so the ids around them stay dense, and
    /// no place in the replay, so a reconnecting client gets the durable events alone.
    #[tokio::test]
    async fn a_transient_event_reaches_live_readers_but_never_the_replay() {
        let frontend = HttpFrontend::new();
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let (mut receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x4),
            TurnStarter::Client,
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let output = |chunk: &str| FrontendEvent::ToolCallOutputDelta {
            id: "tu_1".into(),
            chunk: chunk.into(),
        };
        frontend.push_event(FrontendEvent::ToolCallStarted {
            id: "tu_1".into(),
            name: "shell_execute".into(),
            input: serde_json::Value::Null,
            display_summary: None,
            unparsed: None,
        });
        frontend.push_event(output("one\n"));
        // Inside the coalescing interval: buffered, not sent.
        frontend.push_event(output("two\n"));
        frontend.push_event(FrontendEvent::ToolCallCompleted {
            id: "tu_1".into(),
            name: "shell_execute".into(),
            is_error: false,
            content: Vec::new(),
            metadata: None,
            display: None,
        });
        frontend.push_event(FrontendEvent::AssistantTextDelta("done".into()));

        let mut seen = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            seen.push(event);
        }
        let types: Vec<SseEventType> = seen.iter().map(|event| event.event_type).collect();
        assert_eq!(types, vec![
            SseEventType::TurnStarted,
            SseEventType::ToolCallExecuting,
            SseEventType::ToolCallOutputDelta,
            SseEventType::ToolCallOutputDelta,
            SseEventType::ToolCallCompleted,
            SseEventType::AssistantTextDelta,
        ]);
        assert_eq!(seen[2].id, None);
        assert_eq!(seen[2].data["chunk"], "one\n");
        assert_eq!(
            seen[3].data["chunk"], "two\n",
            "the buffered remainder is flushed just ahead of the completion"
        );
        let first = frontend.first_event_id();
        assert_eq!(seen[4].id, Some(first + 2));
        assert_eq!(
            seen[5].id,
            Some(first + 3),
            "ids stay dense across transient events"
        );

        let backlog = frontend
            .attach_stream(None, false, false)
            .expect("feed installed")
            .backlog;
        assert_eq!(
            backlog.len(),
            4,
            "the replay holds the durable events alone"
        );
        assert!(backlog.iter().all(|event| !event.event_type.is_transient()));
    }

    /// A drain hands back what the turn said that its ending is built from, the last of its usages
    /// among it, and leaves nothing of it for the turn after.
    #[tokio::test]
    async fn a_drain_hands_back_the_turn_s_facts_and_starts_over() {
        let frontend = HttpFrontend::new();
        let turn_id = uuid::Uuid::from_u128(0x7);
        let usage = |input_tokens| crate::stats::TokenUsage {
            input_tokens,
            ..Default::default()
        };
        for event in [
            FrontendEvent::TurnStarted { turn_id },
            FrontendEvent::AssistantTextDelta("hello".into()),
            FrontendEvent::TokenUsage(usage(1)),
            FrontendEvent::Notice(Notice::warn("said once")),
            FrontendEvent::TokenUsage(usage(2)),
            FrontendEvent::PromptWithdrawn,
            FrontendEvent::TurnEnded {
                turn_id,
                ending: crate::turn::TurnEnding::succeeded(
                    crate::conversation::StopReason::EndTurn,
                    crate::turn::TurnUsage::default(),
                ),
            },
            FrontendEvent::TurnFinished,
        ] {
            frontend.emit(event).await;
        }
        let facts = frontend.drain();
        assert!(facts.started && facts.prompt_withdrawn);
        assert_eq!(facts.usage.map(|usage| usage.input_tokens), Some(2));
        assert_eq!(facts.notices.len(), 1);
        assert!(facts.endings.contains_key(&turn_id));

        let next = frontend.drain();
        assert!(!next.started && !next.prompt_withdrawn, "{next:?}");
        assert!(next.usage.is_none() && next.notices.is_empty() && next.endings.is_empty());
    }

    #[tokio::test]
    async fn request_permission_returns_deny_and_records_notice() {
        let frontend = HttpFrontend::new();
        let outcome = frontend
            .request_permission(PermissionRequest {
                tool_name: "shell_execute".into(),
                primary_param: Some("rm /tmp/x".into()),
                input: serde_json::Value::Null,
                cancellation: tokio_util::sync::CancellationToken::new(),
                tool_call: None,
                subagent_id: None,
            })
            .await;
        assert_eq!(outcome, PermissionOutcome::Deny);
        let notice_count = frontend
            .drain()
            .notices
            .iter()
            .filter(|notice| {
                notice.text.contains("shell_execute")
                    && notice.text.contains("refused without asking")
                    && notice.text.contains("`attend=true`")
            })
            .count();
        assert_eq!(
            notice_count, 1,
            "blocking-mode deny must surface exactly one diagnostic Notice"
        );
    }

    /// A streaming client that declared it cannot show prompts must be denied immediately rather
    /// than parked: the default path burns the full `APPROVAL_TIMEOUT` before denying anyway,
    /// which is indistinguishable from a hang. Bounded well under that timeout so a regression to
    /// the parking path fails here instead of passing slowly.
    #[tokio::test]
    async fn streaming_denies_immediately_when_prompts_are_unsupported() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            supports_permission_prompts: false,
            ..Default::default()
        }));
        let (_receiver, _ids) =
            frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            frontend.request_permission(PermissionRequest {
                tool_name: "shell_execute".into(),
                primary_param: Some("rm /tmp/x".into()),
                input: serde_json::Value::Null,
                cancellation: tokio_util::sync::CancellationToken::new(),
                tool_call: None,
                subagent_id: None,
            }),
        )
        .await
        .expect("must not park on the SSE channel");

        assert_eq!(outcome, PermissionOutcome::Deny);
        assert!(
            frontend
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "nothing should have been parked"
        );
        assert!(
            frontend
                .drain()
                .notices
                .iter()
                .any(|notice| notice.text.contains("supports_permission_prompts")),
            "the deny must explain itself in the response, not just in the timing"
        );
    }

    /// `meka session import` stores `capabilities_json` verbatim from a user-supplied archive, so
    /// a hand-written or third-party one can be missing a flag. An absent flag has to mean parking:
    /// silently refusing every gated call in an imported session is a worse failure than a
    /// stall the operator can see.
    #[test]
    fn capabilities_json_missing_a_flag_defaults_to_supporting_prompts() {
        let partial: SessionCapabilities =
            serde_json::from_str(r#"{"supports_reasoning_stream":true}"#).expect("deserialize");
        assert!(partial.supports_reasoning_stream);
        assert!(partial.supports_permission_prompts);
    }

    #[tokio::test]
    async fn sticky_allow_short_circuits_subsequent_requests() {
        let frontend = HttpFrontend::new();
        frontend.sticky.remember_allow("file_read");
        let outcome = frontend
            .request_permission(PermissionRequest {
                tool_name: "file_read".into(),
                primary_param: None,
                input: serde_json::Value::Null,
                cancellation: tokio_util::sync::CancellationToken::new(),
                tool_call: None,
                subagent_id: None,
            })
            .await;
        assert_eq!(
            outcome,
            PermissionOutcome::Allow,
            "tools in always_allowed must not re-prompt"
        );
        // No diagnostic notice should be emitted: the sticky path bypasses both the streaming
        // SSE pause and the blocking-mode refusal.
        assert!(
            frontend.drain().notices.is_empty(),
            "sticky allow must not emit a diagnostic Notice"
        );
    }

    #[tokio::test]
    async fn sticky_deny_short_circuits_subsequent_requests() {
        let frontend = HttpFrontend::new();
        frontend.sticky.remember_deny("shell_execute");
        let outcome = frontend
            .request_permission(PermissionRequest {
                tool_name: "shell_execute".into(),
                primary_param: None,
                input: serde_json::Value::Null,
                cancellation: tokio_util::sync::CancellationToken::new(),
                tool_call: None,
                subagent_id: None,
            })
            .await;
        assert_eq!(outcome, PermissionOutcome::Deny);
    }

    #[tokio::test]
    async fn resolve_permission_allow_always_records_sticky() {
        let frontend = HttpFrontend::new();
        // Install a stream so request_permission parks instead of blocking-mode short-circuit.
        let (_receiver, _ids) =
            frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        let _attendance = frontend.attend();

        let pending_handle = {
            let frontend_clone = Arc::new(frontend);
            let frontend_inner = Arc::clone(&frontend_clone);
            let request = PermissionRequest {
                tool_name: "file_write".into(),
                primary_param: Some("/tmp/x".into()),
                input: serde_json::Value::Null,
                cancellation: tokio_util::sync::CancellationToken::new(),
                tool_call: None,
                subagent_id: None,
            };
            let join =
                tokio::spawn(async move { frontend_inner.request_permission(request).await });
            wait_for_pending(&frontend_clone, 1).await;

            // Resolve via the AllowAlways path.
            let pending_request_id = {
                let guard = frontend_clone
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.keys().next().cloned().expect("pending entry exists")
            };
            assert!(
                frontend_clone
                    .resolve_permission(&pending_request_id, PermissionResolution::AllowAlways,)
            );
            let outcome = join.await.expect("join");
            assert_eq!(outcome, PermissionOutcome::Allow);
            assert!(
                frontend_clone.is_always_allowed("file_write"),
                "AllowAlways must record the tool as always allowed, and only that"
            );
            frontend_clone
        };
        drop(pending_handle);
    }

    #[tokio::test]
    async fn thinking_delta_is_filtered_when_capability_is_off() {
        let frontend = HttpFrontend::with_capabilities(SessionCapabilities::default());
        let (mut receiver, _ids) =
            frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        // The delta is what carries reasoning onto the wire, so it is what the capability has to
        // gate. Emitting only the block would leave this passing with the filter deleted, since
        // `sse::translate` drops the block whatever the capability says.
        frontend
            .emit(FrontendEvent::ThinkingDelta("musing".into()))
            .await;
        frontend
            .emit(FrontendEvent::ThinkingBlock {
                content: "musing".into(),
            })
            .await;
        frontend
            .emit(FrontendEvent::AssistantTextDelta("answer".into()))
            .await;
        // Drop the stream to close the broadcast and drain.
        frontend.end_turn();
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        // The feed opens every turn with its `turn.started`; after it, only the assistant delta.
        assert_eq!(
            events.len(),
            2,
            "only the assistant delta should reach the SSE stream when reasoning is off"
        );
        assert_eq!(events[0].event_type, super::SseEventType::TurnStarted);
        assert_eq!(
            events[1].event_type,
            super::SseEventType::AssistantTextDelta
        );
    }

    #[tokio::test]
    async fn thinking_delta_streams_when_capability_is_on() {
        let frontend = HttpFrontend::with_capabilities(SessionCapabilities {
            supports_reasoning_stream: true,
            ..Default::default()
        });
        let (mut receiver, _ids) =
            frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        frontend
            .emit(FrontendEvent::ThinkingDelta("musing".into()))
            .await;
        frontend.end_turn();
        let opening = receiver.try_recv().expect("the turn's opening is first");
        assert_eq!(opening.event_type, super::SseEventType::TurnStarted);
        let event = receiver.try_recv().expect("thinking event should stream");
        assert_eq!(event.event_type, super::SseEventType::ThinkingDelta);
    }

    /// A reply that loses the race must grant nothing.
    ///
    /// `resolve_permission` answers the HTTP caller `404 request-not-found` when the waiter has
    /// already gone (canceled, timed out, or disconnected). Recording the sticky decision before
    /// the send would still write the tool into `always_allowed` for the rest of the session: the
    /// caller told nothing was resolved, the tool call denied, and every later call to that tool
    /// silently approved with no prompt and no SSE event.
    #[tokio::test]
    async fn a_reply_that_arrives_too_late_grants_nothing() {
        let frontend = Arc::new(HttpFrontend::new());
        let (_receiver, _ids) =
            frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        let _attendance = frontend.attend();

        let frontend_inner = Arc::clone(&frontend);
        let cancellation = tokio_util::sync::CancellationToken::new();
        let waiter = cancellation.clone();
        let join = tokio::spawn(async move {
            frontend_inner
                .request_permission(PermissionRequest {
                    tool_name: "shell_execute".into(),
                    primary_param: Some("rm -rf /".into()),
                    input: serde_json::Value::Null,
                    cancellation: waiter,
                    tool_call: None,
                    subagent_id: None,
                })
                .await
        });

        // Let it register, then drop the waiter *without* letting it tidy up.
        //
        // Canceling instead would not reach the race: `request_permission` removes its own entry
        // after the select, so a resolve arriving later finds nothing and returns at the
        // unknown-request arm, never reaching the record at all. Aborting drops the future
        // mid-await -- the receiver dies, the removal never runs -- which leaves exactly
        // the state the fix is about: an entry still in the map whose reader is gone, so
        // `send` fails.
        wait_for_pending(&frontend, 1).await;
        let request_id = frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .next()
            .cloned()
            .expect("the request must be registered before it is answered");
        drop(cancellation);
        join.abort();
        assert!(
            join.await.is_err(),
            "the waiter must be gone before the reply arrives"
        );

        // The user's "always allow" arrives after the waiter is gone.
        let delivered = frontend.resolve_permission(&request_id, PermissionResolution::AllowAlways);
        assert!(
            !delivered,
            "the caller has to be told the reply landed nowhere"
        );
        assert!(
            !frontend.is_always_allowed("shell_execute"),
            "and a reply nobody received must not grant the tool for the rest of the session"
        );
    }

    /// The prompt has to show what is being asked, not only which tool: `input` is what a client
    /// renders for the user to judge, and `expires_in_seconds` is the one figure every host with
    /// a client shares, so a client written against ACP's 30 minutes is not surprised here.
    #[tokio::test]
    async fn a_parked_permission_event_carries_the_arguments_and_the_shared_timeout() {
        let frontend = Arc::new(HttpFrontend::new());
        let (mut receiver, _ids) =
            frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        let _attendance = frontend.attend();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let join = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            let cancellation = cancellation.clone();
            async move {
                frontend
                    .request_permission(PermissionRequest {
                        tool_name: "file_write".into(),
                        primary_param: Some("/tmp/x".into()),
                        input: serde_json::json!({"path": "/tmp/x", "content": "the payload"}),
                        cancellation,
                        tool_call: None,
                        subagent_id: None,
                    })
                    .await
            }
        });
        wait_for_pending(&frontend, 1).await;

        let opening = receiver.try_recv().expect("the turn's opening is first");
        assert_eq!(opening.event_type, SseEventType::TurnStarted);
        let event = receiver
            .try_recv()
            .expect("the pause event is on the stream");
        assert_eq!(event.event_type, SseEventType::ApprovalRequested);
        assert_eq!(event.data["tool_name"], "file_write");
        assert_eq!(
            event.data["input"],
            serde_json::json!({"path": "/tmp/x", "content": "the payload"}),
            "the client must be shown every argument, not only the destination"
        );
        assert_eq!(
            event.data["expires_in_seconds"],
            crate::frontend::APPROVAL_TIMEOUT.as_secs()
        );
        assert_eq!(
            event.data["expires_in_seconds"], 1800,
            "thirty minutes, as on ACP; a shorter figure here is the drift this pins"
        );

        cancellation.cancel();
        assert_eq!(
            join.await.expect("task"),
            PermissionOutcome::Canceled,
            "the parked request follows the turn's stop"
        );
    }

    #[tokio::test]
    async fn request_permission_detects_sse_disconnect() {
        let frontend = Arc::new(HttpFrontend::new());
        // A held stream on a session that shows prompts: the response attends, as the handler
        // makes it, so request_permission takes the park path.
        let (receiver, _ids) =
            frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        let attendance = frontend.attend();

        let frontend_inner = Arc::clone(&frontend);
        let join = tokio::spawn(async move {
            frontend_inner
                .request_permission(PermissionRequest {
                    tool_name: "shell_execute".into(),
                    primary_param: Some("echo hi".into()),
                    input: serde_json::Value::Null,
                    cancellation: tokio_util::sync::CancellationToken::new(),
                    tool_call: None,
                    subagent_id: None,
                })
                .await
        });

        wait_for_pending(&frontend, 1).await;
        assert_eq!(
            frontend
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            1,
            "one pending permission request should be registered"
        );

        // Simulate SSE client disconnect by dropping the response's receiver and attendance.
        drop(receiver);
        drop(attendance);
        assert!(
            frontend.client_disconnected(),
            "client_disconnected() should return true after receiver is dropped"
        );

        // The permission wait should resolve within a few poll intervals.
        let outcome = tokio::time::timeout(Duration::from_secs(5), join)
            .await
            .expect("should resolve well before the approval timeout")
            .expect("task should not panic");
        assert_eq!(
            outcome,
            PermissionOutcome::Canceled,
            "SSE disconnect must resolve the parked permission to Canceled"
        );

        // The pending map should be cleaned up.
        assert_eq!(
            frontend
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            0,
            "pending entry should be cleaned up after disconnect"
        );
    }

    /// A dropped consumer is not immediately a departed one. Re-attach exists because networks
    /// drop connections, and for the first instant those two look identical; reporting a disconnect
    /// straight away would cancel exactly the turns a client is about to rejoin.
    #[tokio::test]
    async fn client_disconnected_waits_out_the_reattach_grace() {
        let frontend = HttpFrontend::new();
        let (receiver, _ids) = frontend.install_stream(
            16,
            16,
            Duration::from_millis(150),
            uuid::Uuid::nil(),
            Opener {
                holds: true,
                renders: true,
            },
        );
        assert!(
            !frontend.client_disconnected(),
            "a live consumer is attached"
        );

        drop(receiver);
        assert!(
            !frontend.client_disconnected(),
            "the first zero-subscriber observation starts the grace period, it does not end it"
        );
        assert!(!frontend.client_disconnected(), "still inside the window");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            frontend.client_disconnected(),
            "past the window with nobody attached, the client really is gone"
        );
    }

    /// Reconnecting inside the window clears the stamp, so the turn keeps running.
    #[tokio::test]
    async fn reattaching_cancels_a_pending_disconnect() {
        let frontend = HttpFrontend::new();
        let (receiver, _ids) = frontend.install_stream(
            16,
            16,
            Duration::from_millis(100),
            uuid::Uuid::nil(),
            Opener {
                holds: true,
                renders: true,
            },
        );
        drop(receiver);
        assert!(!frontend.client_disconnected(), "grace period starts");

        let attachment = frontend
            .attach_stream(None, false, false)
            .expect("a stream is installed");
        let _receiver = attachment.receiver;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !frontend.client_disconnected(),
            "a reconnect inside the window must clear the pending disconnect, not merely delay it"
        );
    }

    /// The ring is what `Last-Event-ID` replay reads. It must drop oldest-first at capacity and
    /// hand back only what the client has not already seen.
    #[tokio::test]
    async fn replay_ring_is_bounded_and_resumes_after_the_given_id() {
        let frontend = HttpFrontend::new();
        let (_receiver, _ids) =
            frontend.install_stream(64, 3, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        for index in 0..5 {
            frontend
                .emit(FrontendEvent::AssistantTextDelta(format!("chunk{index}")))
                .await;
        }

        let all = frontend
            .attach_stream(None, false, false)
            .expect("stream installed");
        assert_eq!(
            all.backlog.len(),
            3,
            "the ring holds its capacity, not the history"
        );
        // The first id is the turn's own `turn.started`; the five chunks follow it.
        let first = frontend.first_event_id();
        assert_eq!(
            all.backlog[0].id,
            Some(first + 3),
            "oldest-first eviction keeps the newest three"
        );
        assert!(
            all.gap.is_none(),
            "a client naming no Last-Event-ID is joining, not resuming, so it has lost nothing"
        );

        let resumed = frontend
            .attach_stream(Some(first + 4), false, false)
            .expect("stream installed");
        let ids: Vec<u64> = resumed
            .backlog
            .iter()
            .filter_map(|event| event.id)
            .collect();
        assert_eq!(
            ids,
            vec![first + 5],
            "resume delivers strictly after the given id"
        );
        assert!(
            resumed.gap.is_none(),
            "the fifth is still buffered, so the replay is contiguous"
        );

        let stale = frontend
            .attach_stream(Some(first), false, false)
            .expect("stream installed");
        assert_eq!(
            stale.gap.and_then(|gap| gap.dropped),
            Some(2),
            "resuming from the first when the ring starts at the fourth skips two, and says so"
        );
    }

    /// A client that reconnects after the turn ended still has to learn how it ended.
    #[tokio::test]
    async fn attach_after_the_turn_ends_yields_the_terminal() {
        let frontend = HttpFrontend::new();
        let (_receiver, _ids) =
            frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        frontend
            .emit(FrontendEvent::AssistantTextDelta("hi".into()))
            .await;
        frontend.record_terminal(
            SseEventType::TurnFinished,
            serde_json::json!({"stop_reason": "end_turn"}),
        );
        frontend.end_turn();

        let attachment = frontend
            .attach_stream(None, false, false)
            .expect("stream retained past the turn");
        assert!(
            attachment.turn_id.is_none(),
            "the turn is over; the feed stays open for the next one"
        );
        let terminal = attachment.terminal.expect("terminal must be retained");
        assert_eq!(terminal.event_type, SseEventType::TurnFinished);
        assert!(
            attachment
                .backlog
                .iter()
                .any(|event| event.event_type.is_terminal()),
            "the terminal is in the ring too, so a replaying client receives it in order"
        );
    }

    /// A pause the client already answered must not come back on reconnect: it would put an
    /// approval prompt on screen for a request that no longer exists, and a decision sent for it
    /// returns 404. Additive events replay; stateful ones only while they are still true.
    #[tokio::test]
    async fn replay_drops_permission_prompts_that_are_no_longer_pending() {
        let frontend = Arc::new(HttpFrontend::new());
        let (_receiver, _ids) =
            frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        let _attendance = frontend.attend();

        let asking = Arc::clone(&frontend);
        let join = tokio::spawn(async move {
            asking
                .request_permission(PermissionRequest {
                    tool_name: "shell_execute".into(),
                    primary_param: Some("echo hi".into()),
                    input: serde_json::Value::Null,
                    cancellation: tokio_util::sync::CancellationToken::new(),
                    tool_call: None,
                    subagent_id: None,
                })
                .await
        });
        wait_for_pending(&frontend, 1).await;

        // While parked, the prompt is real and must be replayed.
        let parked = frontend
            .attach_stream(None, false, false)
            .expect("stream installed");
        assert!(
            parked
                .backlog
                .iter()
                .any(|event| event.event_type == SseEventType::ApprovalRequested),
            "a live prompt must reach a reconnecting client, or the turn stalls until timeout"
        );
        let request_id = parked
            .backlog
            .iter()
            .find(|event| event.event_type == SseEventType::ApprovalRequested)
            .and_then(|event| event.data.get("request_id"))
            .and_then(serde_json::Value::as_str)
            .expect("prompt carries a request_id")
            .to_string();

        assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
        assert_eq!(join.await.expect("task"), PermissionOutcome::Allow);

        let after = frontend
            .attach_stream(None, false, false)
            .expect("stream installed");
        assert!(
            !after
                .backlog
                .iter()
                .any(|event| event.event_type == SseEventType::ApprovalRequested),
            "an answered prompt must not be replayed"
        );
    }

    /// On a session whose client answers prompts on return, a turn no request holds parks its
    /// prompt with nobody attending and keeps it through attenders leaving; only an answer, the
    /// turn's end or the expiry closes it.
    #[tokio::test]
    async fn a_turn_nobody_holds_parks_its_prompt_for_a_client_that_returns() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            answers_prompts_on_return: true,
            ..Default::default()
        }));
        frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x9),
            TurnStarter::Client,
            Opener {
                holds: false,
                renders: false,
            },
            Duration::ZERO,
            16,
        );
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move { frontend.request_permission(prompt_for_test()).await }
        });
        wait_for_pending(&frontend, 1).await;
        // An attendee comes and goes. Under a zero grace its leaving abandons the prompt on any
        // other session.
        let attendee = frontend
            .attach_stream(None, true, false)
            .expect("feed installed");
        drop(attendee);
        tokio::time::sleep(DISCONNECT_POLL_INTERVAL * 3).await;
        assert!(
            !asked.is_finished(),
            "the prompt waits for the client to return"
        );
        let request_id = frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .next()
            .cloned()
            .expect("the prompt is still parked");
        assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
        assert_eq!(asked.await.expect("join"), PermissionOutcome::Allow);
    }

    /// The same session does not wait on a held turn: its request is what the turn runs for, and
    /// absence stops the turn, so a prompt its attendee left behind closes after the grace as it
    /// always did rather than parking the turn for the whole timeout.
    #[tokio::test]
    async fn a_held_turn_s_prompt_is_abandoned_though_the_session_answers_on_return() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            answers_prompts_on_return: true,
            ..Default::default()
        }));
        let (_receiver, _ids) =
            frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        let attendance = frontend.attend();
        let asked = tokio::spawn({
            let frontend = Arc::clone(&frontend);
            async move { frontend.request_permission(prompt_for_test()).await }
        });
        wait_for_pending(&frontend, 1).await;
        drop(attendance);
        let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .expect("a held turn's prompt is not sat out")
            .expect("join");
        assert_eq!(outcome, PermissionOutcome::Canceled);
    }

    /// A held blocking request never sees a `approval.requested`, so it is not an answerer:
    /// with nobody attending, its gated call is refused without asking rather than parked on a
    /// client that cannot look.
    #[tokio::test]
    async fn a_held_blocking_request_is_not_an_answerer() {
        let frontend = HttpFrontend::new();
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0xb),
            TurnStarter::Client,
            Opener {
                holds: true,
                renders: false,
            },
            Duration::from_secs(30),
            16,
        );
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            frontend.request_permission(prompt_for_test()),
        )
        .await
        .expect("must not park on a request that cannot answer");
        assert_eq!(outcome, PermissionOutcome::Deny);
    }

    /// Only a held turn is disconnected from: with no listener for the grace, a held blocking
    /// turn reports its client gone, and a detached one, rendered or not, never does.
    #[tokio::test]
    async fn only_a_held_turn_is_disconnected_from() {
        let cases = [
            (
                Opener {
                    holds: true,
                    renders: false,
                },
                true,
            ),
            (
                Opener {
                    holds: false,
                    renders: true,
                },
                false,
            ),
            (Opener::DRIVER, false),
        ];
        for (opener, expected) in cases {
            let frontend = HttpFrontend::new();
            frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
            let (receiver, _ids) = frontend.begin_turn(
                uuid::Uuid::from_u128(0xc),
                TurnStarter::Client,
                opener,
                Duration::ZERO,
                16,
            );
            drop(receiver);
            assert_eq!(frontend.client_disconnected(), expected, "{opener:?}");
        }
    }

    /// The live turn answers as a record, with the id and source its `turn.started` carried and
    /// no ending, until the turn ends; its level is the session's until the turn opens, and the
    /// one it opened under from then.
    #[tokio::test]
    async fn the_live_turn_is_a_record_until_it_ends() {
        let frontend = HttpFrontend::new();
        frontend.install_feed(
            uuid::Uuid::nil(),
            &FeedWiring::bare(16, 16, Duration::from_secs(30)),
        );
        let turn_id = uuid::Uuid::from_u128(0xa);
        let (_receiver, _ids) = frontend.begin_turn(
            turn_id,
            TurnStarter::Client,
            Opener::DRIVER,
            Duration::from_secs(30),
            16,
        );
        let record = frontend
            .in_flight_turn(crate::permission::Permission::Workspace)
            .expect("a turn is live");
        assert_eq!(record.id, turn_id);
        assert_eq!(record.permission, crate::permission::Permission::Workspace);
        assert_eq!(record.source, crate::turn::TurnSource::Client);
        assert!(record.status.is_none() && record.ended_at.is_none());
        frontend.push_event(FrontendEvent::TurnOpened {
            permission: crate::permission::Permission::Read,
        });
        assert_eq!(
            frontend
                .in_flight_turn(crate::permission::Permission::Workspace)
                .map(|record| record.permission),
            Some(crate::permission::Permission::Read),
            "a level that moved after the opening is not the turn's"
        );
        frontend.end_turn();
        assert!(
            frontend
                .in_flight_turn(crate::permission::Permission::Workspace)
                .is_none()
        );
    }

    /// A finished-but-retained stream must not read as rendering, or the next turn on the
    /// session would pay a renderer's price for reasoning nobody is shown.
    #[tokio::test]
    async fn a_retained_stream_no_longer_renders() {
        let frontend = HttpFrontend::with_capabilities(SessionCapabilities {
            supports_reasoning_stream: true,
            ..Default::default()
        });
        let (_receiver, _ids) =
            frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
                holds: true,
                renders: true,
            });
        assert!(frontend.retains_reasoning());
        frontend.end_turn();
        assert!(
            !frontend.retains_reasoning(),
            "the ring outlives the turn; the renderer must not"
        );
    }

    /// A session that did not declare the capability keeps today's answer: declined, with the
    /// reason in the transcript.
    #[tokio::test]
    async fn handle_elicitation_returns_decline_and_records_notice() {
        let frontend = HttpFrontend::new();
        let prompt = ElicitationPrompt {
            server_name: "github".into(),
            kind: ElicitationKind::Url {
                url: "https://example.com".into(),
            },
            message: "Open this URL?".into(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            subagent_id: None,
        };
        let response = frontend.handle_elicitation(prompt).await;
        assert!(matches!(response, ElicitationResponse::Decline));
        assert!(
            frontend
                .drain()
                .notices
                .iter()
                .any(|notice| notice.text.contains("github")),
            "elicitation decline must surface a diagnostic Notice"
        );
    }

    /// A session whose client answers prompts on return gets an approval's half hour on an
    /// elicitation parked in a turn no request holds; every other session gets the minute.
    #[test]
    fn an_elicitation_waits_for_a_client_that_answers_on_return() {
        assert_eq!(
            HttpFrontend::new().elicitation_timeout(),
            ELICITATION_TIMEOUT
        );

        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            supports_elicitation: true,
            answers_prompts_on_return: true,
            ..Default::default()
        }));
        frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
        assert_eq!(
            frontend.elicitation_timeout(),
            APPROVAL_TIMEOUT,
            "no request holds the turn, so the client is waited for"
        );
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x9),
            TurnStarter::Client,
            Opener {
                holds: true,
                renders: false,
            },
            Duration::ZERO,
            16,
        );
        assert_eq!(
            frontend.elicitation_timeout(),
            ELICITATION_TIMEOUT,
            "a held turn is stopped for absence anyway"
        );
    }

    /// An elicitation already answered is not replayed to a client that reconnects, as an
    /// approval is not: a form for a request that no longer exists would be answered with a 404.
    #[tokio::test]
    async fn replay_drops_elicitations_that_are_no_longer_pending() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            supports_elicitation: true,
            answers_prompts_on_return: true,
            ..Default::default()
        }));
        frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x9),
            TurnStarter::Client,
            Opener {
                holds: false,
                renders: false,
            },
            Duration::ZERO,
            16,
        );
        let asking = Arc::clone(&frontend);
        let join = tokio::spawn(async move {
            asking
                .handle_elicitation(ElicitationPrompt {
                    server_name: "github".into(),
                    kind: ElicitationKind::Url {
                        url: "https://example.com".into(),
                    },
                    message: "Open this URL?".into(),
                    deadline: tokio::time::Instant::now() + Duration::from_secs(60),
                    subagent_id: None,
                })
                .await
        });
        wait_for_pending(&frontend, 1).await;
        let parked = frontend
            .attach_stream(None, false, false)
            .expect("feed installed");
        let request_id = parked
            .backlog
            .iter()
            .find(|event| event.event_type == SseEventType::ElicitationRequested)
            .and_then(|event| event.data.get("request_id"))
            .and_then(serde_json::Value::as_str)
            .expect("a parked elicitation is replayed")
            .to_string();
        assert!(frontend.resolve_elicitation(&request_id, ElicitationResponse::Decline));
        assert!(matches!(
            join.await.expect("task"),
            ElicitationResponse::Decline
        ));
        let after = frontend
            .attach_stream(None, false, false)
            .expect("feed installed");
        assert!(
            !after
                .backlog
                .iter()
                .any(|event| event.event_type == SseEventType::ElicitationRequested),
            "an answered elicitation must not be replayed"
        );
    }

    /// An elicitation nobody answers closes as `expired` on the feed: the wait ends on the
    /// deadline the prompt carries, which is the MCP client's own, so the client's timer ending
    /// the same instant does not turn the expiry into a `canceled`.
    #[tokio::test]
    async fn an_unanswered_elicitation_closes_as_expired_on_the_prompt_s_deadline() {
        let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
            supports_elicitation: true,
            answers_prompts_on_return: true,
            ..Default::default()
        }));
        frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
        let (_receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0x9),
            TurnStarter::Client,
            Opener {
                holds: false,
                renders: false,
            },
            Duration::ZERO,
            16,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        let prompt = ElicitationPrompt {
            server_name: "github".into(),
            kind: ElicitationKind::Url {
                url: "https://example.com".into(),
            },
            message: "Open this URL?".into(),
            deadline,
            subagent_id: None,
        };
        // Bounded as the MCP client bounds it: on the same instant.
        let response = tokio::time::timeout_at(deadline, frontend.handle_elicitation(prompt)).await;
        assert!(
            matches!(response, Ok(ElicitationResponse::Decline)),
            "the frontend's own wait ends the prompt"
        );
        let feed = frontend
            .attach_stream(None, false, false)
            .expect("feed installed");
        let resolved = feed
            .backlog
            .iter()
            .find(|event| event.event_type == SseEventType::ElicitationResolved)
            .expect("the close is on the feed");
        assert_eq!(resolved.data["outcome"], "expired");
    }

    /// A sub-agent run by a call in the background still names that call as the one running it on
    /// its feed: no live view is open on the call, but the call started it.
    #[tokio::test]
    async fn a_background_sub_agents_feed_names_the_call_that_started_it() {
        let children: ChildFeeds = Default::default();
        let root = Arc::new(HttpFrontend::new());
        root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
            children: Some(Arc::clone(&children)),
            ..FeedWiring::bare(16, 16, Duration::from_secs(30))
        });
        let child = uuid::Uuid::from_u128(0x2);
        let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
        let child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), false);
        let turn_id = uuid::Uuid::from_u128(0x20);
        child_frontend
            .emit(FrontendEvent::TurnStarted { turn_id })
            .await;
        let attachment = crate::sync::lock(&children)
            .get(&child)
            .cloned()
            .expect("registered while it runs")
            .attach_stream(None, false, false)
            .expect("attaches");
        assert_eq!(
            attachment.turn_source,
            Some(TurnStarter::Parent {
                parent_id: Some(uuid::Uuid::from_u128(0x1)),
                tool_call_id: Some("tu_1".into()),
            })
        );
    }

    /// A sub-agent's sub-agent gets a feed of its own, registered beside the others and naming
    /// the sub-agent that spawned it as its parent; its turn never opens on the feed above it.
    #[tokio::test]
    async fn a_grandchilds_feed_is_its_own_and_names_the_child_as_its_parent() {
        let children: ChildFeeds = Default::default();
        let root = Arc::new(HttpFrontend::new());
        root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
            children: Some(Arc::clone(&children)),
            ..FeedWiring::bare(16, 16, Duration::from_secs(30))
        });
        let child = uuid::Uuid::from_u128(0x2);
        let grandchild = uuid::Uuid::from_u128(0x3);
        let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
        let child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), true);
        let grandchild_frontend = child_frontend.for_subagent(
            Arc::clone(&child_frontend),
            grandchild,
            Some("tu_2".into()),
            true,
        );
        let feed_of = |id: uuid::Uuid| crate::sync::lock(&children).get(&id).cloned();
        assert!(feed_of(child).is_some(), "the child's feed is registered");
        let grandchild_feed = feed_of(grandchild).expect("the grandchild's feed is registered");

        let turn_id = uuid::Uuid::from_u128(0x30);
        grandchild_frontend
            .emit(FrontendEvent::TurnStarted { turn_id })
            .await;
        let attachment = grandchild_feed
            .attach_stream(None, false, false)
            .expect("the grandchild's feed attaches");
        assert_eq!(attachment.turn_id, Some(turn_id));
        assert_eq!(
            attachment.turn_source,
            Some(TurnStarter::Parent {
                parent_id: Some(child),
                tool_call_id: Some("tu_2".into()),
            }),
            "the grandchild's turn names the child as its parent"
        );
        let child_attachment = feed_of(child)
            .expect("still registered")
            .attach_stream(None, false, false)
            .expect("the child's feed attaches");
        assert_eq!(
            child_attachment.turn_id, None,
            "the grandchild's turn did not open on the child's feed"
        );

        drop(grandchild_frontend);
        assert!(
            feed_of(grandchild).is_none(),
            "the run over, the feed is gone"
        );
        assert!(feed_of(child).is_some(), "and the child's stays");
    }

    /// A reader that fell behind the broadcast is handed what the ring holds after the last id it
    /// delivered, under one lock with its new subscription, so the hole never reaches the client;
    /// when the ring no longer reaches that far, the hole is counted and said.
    #[tokio::test]
    async fn a_reader_that_fell_behind_is_caught_up_from_the_ring() {
        let frontend = HttpFrontend::new();
        let (mut receiver, _ids) = frontend.install_stream(
            4,
            16,
            Duration::from_secs(30),
            uuid::Uuid::from_u128(0x7),
            Opener {
                holds: true,
                renders: true,
            },
        );
        for index in 0..10 {
            frontend
                .emit(FrontendEvent::AssistantTextDelta(format!("chunk{index}")))
                .await;
        }
        assert!(
            matches!(
                receiver.recv().await,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
            ),
            "a channel of four overflows under eleven events"
        );
        // `turn.started` is the first id, the last thing this reader delivered before it fell
        // behind.
        let first = frontend.first_event_id();
        let caught_up = frontend.catch_up(Some(first)).expect("feed installed");
        let ids: Vec<u64> = caught_up
            .backlog
            .iter()
            .filter_map(|event| event.id)
            .map(|id| id - first)
            .collect();
        assert_eq!(
            ids,
            (1..=10).collect::<Vec<u64>>(),
            "everything after the position, in order"
        );
        assert!(
            caught_up.gap.is_none(),
            "the ring reached, so there is no hole to say"
        );
        let mut receiver = caught_up.receiver;
        frontend
            .emit(FrontendEvent::AssistantTextDelta("after".into()))
            .await;
        let next = receiver.recv().await.expect("the new subscription is live");
        assert_eq!(
            next.id,
            Some(first + 11),
            "and continues where the backlog ended"
        );

        let short = HttpFrontend::new();
        let (_receiver, _ids) = short.install_stream(
            4,
            4,
            Duration::from_secs(30),
            uuid::Uuid::from_u128(0x8),
            Opener {
                holds: true,
                renders: true,
            },
        );
        for index in 0..10 {
            short
                .emit(FrontendEvent::AssistantTextDelta(format!("chunk{index}")))
                .await;
        }
        let first = short.first_event_id();
        let caught_up = short.catch_up(Some(first)).expect("feed installed");
        let ids: Vec<u64> = caught_up
            .backlog
            .iter()
            .filter_map(|event| event.id)
            .map(|id| id - first)
            .collect();
        assert_eq!(ids, vec![7, 8, 9, 10], "the four the ring still holds");
        assert_eq!(
            caught_up.gap.and_then(|gap| gap.dropped),
            Some(6),
            "six are gone, and the hole is counted"
        );
    }
}
