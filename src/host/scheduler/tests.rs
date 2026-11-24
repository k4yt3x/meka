use super::*;

/// The next attempt waits the backoff for the attempt count, or less when the upstream said it
/// would be back sooner; a stated time never lengthens the wait, and one already past still
/// waits the floor.
#[test]
fn an_inbox_retry_waits_the_backoff_or_the_upstream_s_sooner_word() {
    use std::time::Duration;
    assert_eq!(inbox_retry_delay(0, None), Duration::from_secs(10));
    assert_eq!(inbox_retry_delay(3, None), Duration::from_secs(80));
    assert_eq!(inbox_retry_delay(20, None), Duration::from_secs(300));
    assert_eq!(
        inbox_retry_delay(5, Some(Duration::from_secs(45))),
        Duration::from_secs(45)
    );
    assert_eq!(
        inbox_retry_delay(0, Some(Duration::from_secs(7_200))),
        Duration::from_secs(10)
    );
    assert_eq!(
        inbox_retry_delay(2, Some(Duration::ZERO)),
        Duration::from_secs(10)
    );
    assert!(ceiling_reason(3, Duration::from_secs(3_600)).contains("3 attempt(s)"));
    assert!(ceiling_reason(3, Duration::from_secs(3_600)).contains("1 hour"));
    assert!(ceiling_reason(1, Duration::ZERO).contains("inbox_retry_ceiling"));
}

/// The deadline is the enqueue plus the ceiling, and a ceiling too long to add leaves the
/// item never past it rather than failing the arithmetic.
#[test]
fn an_item_s_deadline_is_its_enqueue_plus_the_ceiling() {
    let created_at = chrono::Utc::now();
    let item = meka_base::inbox::InboxItem {
        id: uuid::Uuid::nil(),
        session_id: uuid::Uuid::nil(),
        class: meka_base::conversation::InboxClass::Steer,
        origin: meka_base::inbox::InboxOrigin::Sent { source: None },
        body: "hi".to_string(),
        created_at,
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    let hour = std::time::Duration::from_secs(3600);
    assert_eq!(
        inbox_deadline(&item, hour),
        created_at + chrono::Duration::hours(1)
    );
    assert!(past_ceiling(
        created_at + chrono::Duration::hours(1),
        &item,
        hour
    ));
    assert!(!past_ceiling(
        created_at + chrono::Duration::minutes(59),
        &item,
        hour
    ));
    assert_eq!(
        inbox_deadline(&item, std::time::Duration::ZERO),
        created_at,
        "a zero ceiling expires an item at its enqueue"
    );
    assert_eq!(
        inbox_deadline(&item, std::time::Duration::MAX),
        chrono::DateTime::<chrono::Utc>::MAX_UTC,
        "a ceiling too long to add saturates rather than failing"
    );
    assert!(
        !past_ceiling(
            created_at + chrono::Duration::days(365_000),
            &item,
            std::time::Duration::MAX
        ),
        "and is not reached in a thousand years"
    );
}

/// The notices name a fire as its schedule's, never as a message, and count each kind when a
/// turn opened on several.
#[test]
fn a_notice_names_a_fire_by_its_schedule_and_counts_each_kind() {
    let item = |origin| meka_base::inbox::InboxItem {
        id: uuid::Uuid::new_v4(),
        session_id: uuid::Uuid::nil(),
        class: meka_base::conversation::InboxClass::Steer,
        origin,
        body: "check the deploy".to_string(),
        created_at: chrono::Utc::now(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    let message = || item(InboxOrigin::Sent { source: None });
    let fire = || {
        item(InboxOrigin::Fire(meka_base::inbox::Fire {
            schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
            gate_output: None,
            occurrences: 1,
            due_at: chrono::Utc::now(),
            fired_at: chrono::Utc::now(),
        }))
    };
    let at = chrono::Utc::now();
    let when = meka_base::text::format_timestamp(at, meka_base::text::Precision::Seconds);
    assert_eq!(
        deferral_notice(&[message()], at),
        format!("Trying the message again at {when}")
    );
    assert_eq!(
        deferral_notice(&[fire()], at),
        format!("Trying schedule 1a2b3c4d's fire again at {when}")
    );
    assert_eq!(
        deferral_notice(&[message(), message(), fire()], at),
        format!("Trying the 2 messages and 1 fire again at {when}")
    );
    assert_eq!(
        deferral_notice(&[fire(), fire()], at),
        format!("Trying the 2 fires again at {when}")
    );
    assert_eq!(
        give_up_notice(&message(), "down"),
        "Gave up on a message: down"
    );
    assert_eq!(
        give_up_notice(&fire(), "down"),
        "Gave up on schedule 1a2b3c4d's fire: down"
    );
}

/// Only a failure waiting can change is retried: the upstream's unavailability, a quota
/// refusal, a required MCP server not ready and Meka's own store or disk refusing; a rejected
/// credential, a bad request, a configuration refusal and an overflow fail the item at once.
#[test]
fn only_a_failure_waiting_can_change_is_retried() {
    assert!(inbox_retry_can_help(&MekaError::RetryableProvider {
        message: "529".to_string(),
        retry_after: None,
        server_error_on_completion: false,
    }));
    assert!(inbox_retry_can_help(&MekaError::StreamError(
        "cut".to_string()
    )));
    assert!(inbox_retry_can_help(&MekaError::ProviderExhausted {
        message: "402".to_string(),
        resets_after: None,
    }));
    assert!(inbox_retry_can_help(&MekaError::McpTurnGated {
        servers: vec![("exa".to_string(), "down".to_string())],
    }));
    assert!(inbox_retry_can_help(&MekaError::Database(
        "database is locked".to_string()
    )));
    assert!(inbox_retry_can_help(&MekaError::Io(std::io::Error::other(
        "no space left on device"
    ))));
    assert!(!inbox_retry_can_help(&MekaError::Provider(
        "401".to_string()
    )));
    assert!(!inbox_retry_can_help(&MekaError::InvalidRequest(
        "bad".to_string()
    )));
    assert!(!inbox_retry_can_help(&MekaError::Config(
        "text-only".to_string()
    )));
    assert!(!inbox_retry_can_help(&MekaError::ContextOverflow(
        "too long".to_string()
    )));
}

/// The outcome poller runs every tick on every resident session, so it reads what there is to
/// deliver before it takes the conversation lock, and admits the hold the moment it has it:
/// the lock refuses a client's turn as in flight, and `turn_in_flight` only knows what was
/// admitted.
#[test]
fn the_outcome_poller_takes_the_lock_only_for_what_wakes_a_host() {
    let poller = include_str!("../scheduler.rs")
        .split("pub(crate) async fn deliver_ready_outcomes")
        .nth(1)
        .expect("the poller")
        .split("\n}\n")
        .next()
        .expect("the poller ends");
    let position = |needle: &str| poller.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let listed = position("list_undelivered_background_tasks(");
    let decided = position("wakes_a_host()");
    let locked = position("conversation.try_lock()");
    let admitted = position("hooks.admit(");
    let checked = position("still_resident(");
    let stamped = position("mark_background_tasks_delivered(");
    assert!(
        listed < decided && decided < locked,
        "the read and the decision come first"
    );
    assert!(
        locked < admitted && admitted < checked,
        "admitted as soon as the lock is held"
    );
    assert!(admitted < stamped, "and ahead of the one-way stamp");
}

/// What a test host does between the driver's read and the turn's opening.
enum Meanwhile {
    /// Nothing: the turn opens on what the driver read.
    Nothing,
    /// Withdraw every item waiting, as a client's `DELETE` or a schedule's cancel does.
    Withdraw,
    /// Queue one more occurrence of this fire's schedule, once, which joins the fire that
    /// waits.
    Join(std::sync::Mutex<Option<meka_base::inbox::Fire>>),
}

/// A host holding one session, whose bindings step does something to the inbox between the
/// driver's read and the turn's opening, and which records what it is told of the turn.
struct MeanwhileHooks {
    entry: HeldSession,
    store: Store,
    meanwhile: Meanwhile,
    /// The id the fire has once an occurrence joined it.
    joined: std::sync::Mutex<Option<uuid::Uuid>>,
    closed: std::sync::Mutex<Vec<Result<(), String>>>,
    finished: std::sync::Mutex<usize>,
}

#[derive(Clone)]
struct HeldSession(ResidentSession);

impl std::ops::Deref for HeldSession {
    type Target = ResidentSession;

    fn deref(&self) -> &ResidentSession {
        &self.0
    }
}

#[async_trait]
impl crate::scheduler::ResidentPermissions for MeanwhileHooks {
    async fn live_permission_of(
        &self,
        _session_id: uuid::Uuid,
    ) -> Option<meka_base::permission::Permission> {
        None
    }
}

#[async_trait]
impl HostHooks for MeanwhileHooks {
    type Entry = HeldSession;

    async fn resident(&self, _session_id: uuid::Uuid) -> anyhow::Result<Option<HeldSession>> {
        Ok(Some(self.entry.clone()))
    }

    async fn prepare(&self, entry: &HeldSession) -> anyhow::Result<()> {
        match &self.meanwhile {
            Meanwhile::Nothing => {}
            Meanwhile::Withdraw => {
                let inbox = self.store.inbox_store();
                for item in inbox
                    .take_pending(entry.id, &[], chrono::Utc::now())
                    .await?
                {
                    inbox.withdraw(item.id, None, None).await?;
                }
            }
            Meanwhile::Join(fire) => {
                let fire = meka_base::sync::lock(fire).take();
                if let Some(fire) = fire {
                    let queued = self
                        .store
                        .schedule_store()
                        .queue_fire_for_test(entry.id, "Check.", fire)
                        .await?;
                    *meka_base::sync::lock(&self.joined) = Some(queued.item_id);
                }
            }
        }
        Ok(())
    }

    async fn turn_closed(
        &self,
        _entry: &HeldSession,
        _turn_id: uuid::Uuid,
        _origin: &TurnStarter,
        outcome: &Result<crate::agent::TurnOutcome, MekaError>,
        _cancellation: &crate::agent::TurnCancellation,
    ) {
        meka_base::sync::lock(&self.closed).push(
            outcome
                .as_ref()
                .map(|_| ())
                .map_err(|error| format!("{error:?}")),
        );
    }

    async fn finished(
        &self,
        _entry: &HeldSession,
        _origin: &TurnStarter,
        _outcome: &Result<(), MekaError>,
    ) {
        *meka_base::sync::lock(&self.finished) += 1;
    }

    fn background_enabled(&self) -> bool {
        false
    }

    fn store(&self) -> &Store {
        &self.store
    }
}

/// A turn whose every item was withdrawn while it started opened nothing, and nothing failed:
/// it closes as a turn somebody stopped, and no host is told of a failure, which the screen
/// and an editor would show.
#[tokio::test]
async fn a_turn_whose_items_were_withdrawn_as_it_opened_is_said_to_have_failed_nowhere() {
    let store = Store::for_test().await;
    let (session_id, session) = held_session(&store).await;
    store
        .inbox_store()
        .enqueue(
            crate::store::inbox::NewInboxItem::from_parts(
                session_id,
                meka_base::conversation::InboxClass::Steer,
                None,
                "taken back",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueue");
    let hooks = MeanwhileHooks {
        entry: session,
        store,
        meanwhile: Meanwhile::Withdraw,
        joined: std::sync::Mutex::new(None),
        closed: std::sync::Mutex::new(Vec::new()),
        finished: std::sync::Mutex::new(0),
    };

    assert_eq!(run_inbox_turns(&hooks, session_id).await, InboxDrain::Done);
    assert_eq!(
        *meka_base::sync::lock(&hooks.closed),
        [Err("Interrupted".to_string())],
        "the turn closes as one somebody stopped"
    );
    assert_eq!(
        *meka_base::sync::lock(&hooks.finished),
        0,
        "and no host is told how it went"
    );
}

/// A fire an occurrence joined while its turn was starting has another id by the time the
/// turn fails, and the driver deals with it under that one: it is given up or put off, not
/// left due to open the same turn again at once.
#[tokio::test]
async fn a_fire_joined_while_its_turn_starts_is_dealt_with_under_the_id_it_has_then() {
    let store = Store::for_test().await;
    let (session_id, session) = held_session(&store).await;
    let now = chrono::Utc::now();
    let fire = meka_base::inbox::Fire {
        schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
        gate_output: None,
        occurrences: 1,
        due_at: now,
        fired_at: now,
    };
    let first = store
        .schedule_store()
        .queue_fire_for_test(session_id, "Check.", fire.clone())
        .await
        .expect("queue")
        .item_id;
    let hooks = MeanwhileHooks {
        entry: session,
        store: store.clone(),
        meanwhile: Meanwhile::Join(std::sync::Mutex::new(Some(fire))),
        joined: std::sync::Mutex::new(None),
        closed: std::sync::Mutex::new(Vec::new()),
        finished: std::sync::Mutex::new(0),
    };

    assert_eq!(run_inbox_turns(&hooks, session_id).await, InboxDrain::Done);
    let joined = meka_base::sync::lock(&hooks.joined).expect("an occurrence joined the fire");
    assert_ne!(joined, first, "the joined fire has another id");
    let closed = meka_base::sync::lock(&hooks.closed).clone();
    assert!(
        matches!(closed.as_slice(), [Err(error)] if error != "Interrupted"),
        "the turn opened on the fire and failed: {closed:?}"
    );
    let item = store
        .inbox_store()
        .get(joined)
        .await
        .expect("get")
        .expect("the fire");
    assert!(
        item.state() == meka_base::inbox::InboxState::Withdrawn
            || item.not_before.is_some_and(|at| at > chrono::Utc::now()),
        "the fire is given up or put off, under the id it has now: {item:?}"
    );
}

/// An item whose turn failed in a way waiting can change is put off, and is offered again once
/// the store's clock passes the wait. A store on a clock that follows tokio's paused one is
/// moved by advancing tokio's clock, with no sleep: a second short of the wait the driver
/// still finds no work, and a second past it the session is offered.
#[tokio::test(start_paused = true)]
async fn an_item_put_off_after_a_failed_turn_is_offered_once_the_store_s_clock_passes_its_wait() {
    let start = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
        .expect("a fixed instant")
        .with_timezone(&chrono::Utc);
    let store =
        Store::with_clock_for_test(meka_base::clock::Clock::following_tokio_for_test(start)).await;
    let (session_id, session) = held_session(&store).await;
    // The upstream is out of quota: a failure waiting can change, so the driver puts the item
    // off rather than giving it up.
    session
        .agent
        .set_provider(crate::provider::ResolvedProfile {
            provider: Arc::new(crate::provider::mock::MockProvider::from_rounds(vec![
                vec![crate::provider::mock::MockEvent::FailExhausted {
                    message: "out of quota".to_string(),
                    resets_after_secs: None,
                }],
            ])),
            profile: "test-profile".to_string(),
            context_window: 200_000,
            vision: false,
            max_output_tokens: None,
        });
    let inbox = store.inbox_store();
    let enqueued = inbox
        .enqueue(
            crate::store::inbox::NewInboxItem::from_parts(
                session_id,
                meka_base::conversation::InboxClass::Steer,
                None,
                "Check the build.",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueue");
    let hooks = MeanwhileHooks {
        entry: session,
        store: store.clone(),
        meanwhile: Meanwhile::Nothing,
        joined: std::sync::Mutex::new(None),
        closed: std::sync::Mutex::new(Vec::new()),
        finished: std::sync::Mutex::new(0),
    };

    assert_eq!(run_inbox_turns(&hooks, session_id).await, InboxDrain::Done);
    let item = inbox
        .get(enqueued.id)
        .await
        .expect("get")
        .expect("the item");
    assert_eq!(
        item.state(),
        meka_base::inbox::InboxState::Pending,
        "{item:?}"
    );
    assert_eq!(item.attempts, 1, "the failed attempt is counted: {item:?}");
    let not_before = item.not_before.expect("the item is put off");
    let wait = (not_before - store.clock().now())
        .to_std()
        .expect("the wait is ahead");

    tokio::time::advance(wait - std::time::Duration::from_secs(1)).await;
    assert!(
        inbox
            .sessions_with_work(store.clock().now())
            .await
            .expect("list")
            .is_empty(),
        "a second short of the wait, nothing is offered"
    );

    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    assert_eq!(
        inbox
            .sessions_with_work(store.clock().now())
            .await
            .expect("list"),
        [session_id],
        "a second past it, the session is offered again"
    );
    assert_eq!(
        wait, INBOX_RETRY_BASE,
        "a first retry waits the base backoff, read on the clock the driver stamped it by"
    );
}

/// A session this process holds, with an agent no provider will answer.
async fn held_session(store: &Store) -> (uuid::Uuid, HeldSession) {
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let cells = crate::session::SessionCells::for_test(
        meka_base::permission::SharedPermission::new(
            meka_base::permission::Permission::Unrestricted,
            meka_base::permission::EnabledPermissions::ALL,
        ),
        meka_base::workspace::SharedCwd::new(std::env::temp_dir()),
        meka_base::workspace::SharedRoots::default(),
        std::sync::Arc::new(meka_base::frontend::SilentFrontend),
    );
    let agent = crate::host::assemble_agent(
        crate::session::SessionMaterials::for_test(store.clone()),
        cells,
        crate::session::AgentOptions::for_test(),
    )
    .await
    .expect("the agent builds");
    agent.cells().session_id.set(session_id);
    let session = ResidentSession::from_parts(
        session_id,
        std::sync::Arc::new(agent),
        std::sync::Arc::new(tokio::sync::Mutex::new(
            meka_base::conversation::Conversation::new(),
        )),
        crate::host::CancelCell::default(),
    );
    (session_id, HeldSession(session))
}

/// Asserted against the source, and weaker than a behavioral test: nothing in the suite drives
/// background-outcome delivery through this driver, so this checks *order* rather than mere
/// presence.
///
/// What it defends: `list_undelivered_background_tasks` filters on `delivered_at IS NULL`, so a
/// stamped batch has no re-delivery path. Stamping first lets a provider lookup that comes back
/// `SQLITE_BUSY`, an ordinary occurrence with a second Meka process on the store, destroy a
/// report the user was waiting on, with one `warn!` and nothing else.
#[test]
fn a_background_outcome_is_stamped_only_once_its_turn_can_run() {
    let source = include_str!("../scheduler.rs");
    let body = source
        .split("async fn deliver_ready_outcomes<")
        .nth(1)
        .expect("the function this test is about")
        .split("\n#[cfg(test)]")
        .next()
        .expect("splitting always yields a first part");

    let prepared = body
        .find("hooks.prepare(")
        .expect("the turn must run on the profile the host prepares, the row's");
    let stamp = body
        .find("mark_background_tasks_delivered")
        .expect("the batch is stamped here, or this test is watching the wrong function");
    // The call, not the word: prose above it mentions `run_turn` by name, and matching that
    // put the "turn" earlier in the body than the stamp it is supposed to follow.
    let turn = body
        .find(".run_turn(")
        .expect("the turn this whole ordering is about is no longer in this function");
    assert!(
        prepared < stamp,
        "the host must prepare the runtime before the batch is stamped, so a failure leaves \
             the outcomes for the next sweep instead of destroying them; found prepare@{prepared} \
             stamp@{stamp}"
    );
    // Order alone is not the invariant: deleting the `continue;` leaves the sequence intact
    // while the failure falls through to stamp the batch and run the turn on the wrong
    // profile.
    let arm = body.get(prepared..stamp).expect("ordered above");
    assert!(
        arm.contains("continue;"),
        "a preparation failure must move on before the stamp, not merely be logged before it"
    );
    assert!(
        stamp < turn,
        "but the stamp must still precede the turn: an outcome that reliably wedges the \
             process must not be redelivered on every restart; found stamp@{stamp} turn@{turn}"
    );
}

/// The prompt is admitted before any outcome is claimed to ride on it, in both places that
/// fold a batch into a prompt. Asserted against the source for the reason the test above is:
/// neither a drain nor the editor can produce an empty prompt today, so the refusal is
/// unreachable and a behavioral test cannot see the order. The claim is one-way, so the order
/// is what stops a refused prompt from leaving a batch stamped and never delivered.
#[test]
fn a_prompt_is_admitted_before_the_outcomes_that_ride_it_are_claimed() {
    let drain = include_str!("../scheduler.rs")
        .split("pub(crate) async fn run_inbox_turns<")
        .nth(1)
        .expect("the function this test is about")
        .split("\n}\n")
        .next()
        .expect("splitting always yields a first part");
    let admitted = drain
        .find("TurnInput::inbox(")
        .expect("the drain admits its prompt");
    let claimed = drain
        .find("claim_undelivered_outcomes(")
        .expect("the drain claims the outcomes that ride it");
    assert!(
        admitted < claimed,
        "an inbox turn must admit its prompt before claiming outcomes; found \
             admit@{admitted} claim@{claimed}"
    );

    let typed = include_str!("../tui.rs")
        .split("HostEvent::UserInput { parts, images } => {")
        .nth(1)
        .expect("the screen's typed-prompt arm")
        .split("HostEvent::Command(command) => {")
        .next()
        .expect("splitting always yields a first part");
    let admitted = typed
        .find("TurnInput::sent(")
        .expect("the host admits the typed prompt");
    let claimed = typed
        .find("collect_background_outcomes(")
        .expect("the host claims the outcomes that ride it");
    assert!(
        admitted < claimed,
        "the host must admit a typed prompt before claiming outcomes; found \
             admit@{admitted} claim@{claimed}"
    );
}
