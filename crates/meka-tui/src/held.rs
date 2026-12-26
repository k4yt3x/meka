//! The session the screen holds: opened or created at launch, attached to and read, moved to
//! another from the sessions screen and by `/fork`, driven by what the person types and presses,
//! and let go on the way out. Each command it sends is awaited on a task of its own, which posts
//! the answer to the screen; what the session tells, a reader posts under the generation of the
//! session it reads, so that what a session let go of says late is dropped.

use std::{
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use meka_base::{
    config::{ResolvedConfig, SessionResume},
    conversation::{ContentBlock, InboxClass, PromptRetention},
    error::{MekaError, Result},
    inbox::InboxItem,
    turn::TurnStatus,
};
use meka_host::{
    terminal,
    terminal::{
        BACKGROUND_EXIT_GRACE, Escalation, Heard, Hearing, INTERRUPT_DRAIN_GRACE, Interruption,
        Interruptions, Leaving, Opening, Rung, SIGNALED_EXIT_BOUND, background_cancellation_notice,
        until,
    },
};
use meka_runtime::{
    edits::Fork,
    event::{Answer, Event, ObserverId, PromptId, SessionState, Snapshot, TurnEvent},
    handle::{Enqueued, NewInboxItem, NewTurn, SessionHandle, TurnInput, TurnOrigin, Undelivered},
    observer::{ElicitationKinds, Observer, Subscription},
    process::Runtime,
};
use tokio::{sync::oneshot, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{commands::Request, model::Item};

/// Who the inbox items the screen leaves say sent them.
const TERMINAL_SOURCE: &str = "terminal";

/// The target the lines the screen's way out says are logged under, the screen's own, so a filter
/// on it finds them.
const SCREEN_TARGET: &str = "meka_tui";

/// What the screen says of an image sent while it is busy: on the turn running, whose inbox carries
/// words, or on `waited_on`, what it waits on of its own while no turn runs.
pub(crate) fn an_image_waits(waited_on: Option<&str>) -> String {
    match waited_on {
        Some(waited_on) => {
            format!("An image goes with the next prompt; wait for {waited_on} to end")
        }
        None => "An image goes with the next prompt; wait for the turn to end".to_string(),
    }
}

/// What a start that cannot wait is told to wait for when a rewind, fork or export holds the
/// session and no turn runs.
const AN_EDIT: &str = "a rewind, fork or export";

/// What the screen says of an answer to a prompt that had closed, whatever closed it: the turn's
/// stop, the end of the run that asked, or the deadline of a form.
const ANSWER_DISCARDED: &str = "The question had already closed";

/// What the sessions screen says of a session another process holds, which it can neither move
/// to nor remove. Without a capital, since it also follows a count of the sessions not removed.
const OPEN_ELSEWHERE: &str = "open in another Meka process";

/// What the holder posts to the screen, in the order it happened.
pub(crate) enum Posted {
    /// What the reader of the session held in `generation` read, or said of it. The screen takes
    /// it only while that is the generation it holds.
    Read { generation: u64, read: Read },
    /// A start was admitted as the turn with this id.
    Admitted(Uuid),
    /// A start was refused, whatever said why: what it took from the composer goes back.
    StartRefused,
    /// Words became this inbox item, as the session's inbox holds it: what Enter left during a
    /// turn, a followup held through a switch or a render, or a followup for a start a turn the
    /// session opened an instant earlier took the place of.
    Queued(Box<InboxItem>),
    /// A press's stop was answered with the turn it found running, or the render it stopped, if
    /// any, which the screen hands to [`Held::stopped`].
    Stopped(Option<Uuid>),
    /// The holder has answered the last thing the screen asked of it.
    Done,
    /// What an answer says in Meka's voice: a refusal, a failure.
    Reply(String),
    /// What an answer shows as it is.
    Show(String),
    /// A word above the composer, which a question on screen stays under.
    Hint(String),
    /// A row of the transcript.
    Item(Box<Item>),
    /// A switch has ended: on the session it moved to, which the screen hands to
    /// [`Held::switch_ended`], or, refused, on the session held.
    SwitchEnded(Option<Box<Switched>>),
    /// A session the sessions screen lists is no longer stored: what was asked of it found it
    /// gone.
    Gone(Uuid),
    /// An invocation's render has ended: what it opens a turn on, which the screen hands to
    /// [`Held::rendered`], or, refused, nothing.
    Rendered(Option<Box<Typed>>),
}

/// What a reader posts.
pub(crate) enum Read {
    Event(Arc<Event>),
    /// A note the screen says of what the session told.
    Note(String),
}

/// Where the holder posts: the screen's channel.
pub(crate) type Post = Arc<dyn Fn(Posted) + Send + Sync>;

/// What opens a link: the system's opener, or a test's record of what was opened.
pub(crate) type Opens = Arc<dyn Fn(String) + Send + Sync>;

/// The session a switch moved to.
pub(crate) struct Switched {
    session: SessionHandle,
    observer: ObserverId,
    generation: u64,
    /// The session moved to, as it was when the screen attached.
    pub(crate) snapshot: Box<Snapshot>,
}

/// What a switch is asked to move to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchTo {
    /// A stored session, which the sessions screen asks for.
    Resume(Uuid),
    /// A copy of the session held: `/fork`.
    Fork,
    /// The removal of the session held, which the sessions screen asks for: a new session, as a
    /// run that names none opens one, takes its place, and the screen removes the one left once
    /// it is off it.
    Remove,
}

impl SwitchTo {
    /// What asks for it, as a refusal says it.
    pub(crate) fn request(self) -> Request<'static> {
        match self {
            Self::Resume(_) => Request::Resume,
            Self::Fork => Request::Command("/fork"),
            Self::Remove => Request::Remove,
        }
    }

    /// What it does, as a refusal that says what to stop first names it.
    fn doing(self) -> &'static str {
        match self {
            Self::Resume(_) | Self::Fork => "switching sessions",
            Self::Remove => "removing the active session",
        }
    }
}

/// What the screen opens a turn on.
pub(crate) enum Typed {
    /// Words alone: held while a switch or a render is under way, and a followup when a turn the
    /// session opened itself takes the start's place.
    Words(String),
    /// Words with the images attached to them.
    Images(TurnInput),
    /// A skill's or an MCP prompt's invocation, typed as `line`.
    Invocation { input: TurnInput, line: String },
}

/// The start a render's end asked of the session held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenderStarted {
    /// None: the render was refused or stopped, and no words were held through it.
    Nothing,
    /// The invocation, the words held through the render left behind it as followups.
    Invocation,
    /// The first of the words held through the render, as the turn's prompt.
    Words,
}

/// What a start does when a turn the session opened itself an instant earlier refuses it.
enum IfBusy {
    Queue(String),
    Refuse(CannotWait),
}

/// A start that cannot wait for a turn to end: an image prompt, or an invocation typed as its line.
enum CannotWait {
    Image,
    Invocation(String),
}

impl CannotWait {
    /// The refusal while the turn runs, or while `waited_on`, the screen's own wait, is under way.
    fn sentence(&self, waited_on: Option<&str>) -> String {
        match (self, waited_on) {
            (Self::Image, waited_on) => an_image_waits(waited_on),
            (Self::Invocation(line), Some(waited_on)) => {
                Request::Command(line).refusal_while(waited_on)
            }
            (Self::Invocation(line), None) => Request::Command(line).busy_refusal(),
        }
    }
}

/// A switch or an invocation's render under way: what a refusal calls it, and the words said
/// meanwhile, for the session the switch ends on, or for the turn behind the invocation.
struct Switching {
    named: String,
    said: Vec<String>,
}

impl Switching {
    fn new(request: Request<'_>) -> Self {
        Self {
            named: request.named(),
            said: Vec::new(),
        }
    }
}

/// Why the session a run asks for could not be held, and the stored session it named, when it
/// named one: the session a refusal of its recorded profile is about.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) error: anyhow::Error,
    pub(crate) resumed: Option<Uuid>,
}

/// What the run asks of the sessions the screen opens, read off the configuration before the
/// runtime takes it.
#[derive(Clone)]
pub(crate) struct Asked {
    /// Where the shell was: a new session's directory, and where one opens whose recorded
    /// directory is gone.
    launch_directory: PathBuf,
    resume: Option<SessionResume>,
    opening: Opening,
    announce_resume: bool,
    announce_exit: bool,
}

impl Asked {
    /// What `config` asks, for a screen launched in `launch_directory`.
    pub(crate) fn new(config: &ResolvedConfig, launch_directory: PathBuf) -> Self {
        Self {
            launch_directory,
            resume: config.request.session_resume.clone(),
            opening: Opening::new(config),
            announce_resume: config.show_session_id_on_resume,
            announce_exit: config.show_session_id_on_exit,
        }
    }
}

/// The session the screen holds, and what it holds of it: the screen task's alone.
pub(crate) struct Held {
    runtime: Runtime,
    session: SessionHandle,
    /// The observer the screen attached as, which answers the session's prompts.
    observer: ObserverId,
    /// Bumped as the screen takes a switch that moved; see [`Posted::Read`].
    generation: u64,
    asked: Arc<Asked>,
    post: Post,
    /// A switch or an invocation's render under way.
    switching: Option<Switching>,
    /// An invocation's render under way: what a press finds to stop in place of the turn it would
    /// open, and the stop that ends it.
    rendering: Option<(Uuid, CancellationToken)>,
    /// What opens a link an elicitation asks to be visited.
    opens: Opens,
    hearing: Hearing,
    /// The turn whose start a reader read last, which the ladder's count starts over for.
    started: Arc<Mutex<Option<Uuid>>>,
    /// What the last press's task says once it has posted its answer, which the next one posts
    /// after.
    last_press: Option<oneshot::Receiver<()>>,
    /// Past this the way out leaves where it stands, with the grace that set it and what it was
    /// set by: the ladder's last press and a signal each bound it.
    bound: Option<(Instant, Duration, &'static str)>,
    /// The ladder's last press, a signal or a terminal found gone told the screen to leave.
    interrupted: bool,
}

impl Held {
    /// Open the session the run asks for, or create one whose row its first turn writes; attach to
    /// it as the screen; and sweep what has expired once it is held, whose lock is what spares it.
    /// Answers the session as it was when the screen attached; what it tells after that is posted.
    pub(crate) async fn open(
        runtime: Runtime,
        asked: Asked,
        post: Post,
    ) -> std::result::Result<(Self, Box<Snapshot>), Refused> {
        let (session, resumed) = asked
            .opening
            .open(
                &runtime,
                asked.resume.as_ref(),
                asked.launch_directory.clone(),
            )
            .await
            .map_err(|error| Refused {
                error,
                resumed: None,
            })?;
        let refused = |error: MekaError| Refused {
            error: error.into(),
            resumed,
        };
        let (subscription, snapshot) = attach(&session).await.map_err(refused)?;
        runtime.sweep_expired().await.map_err(refused)?;
        let held = Self {
            runtime,
            session,
            observer: subscription.id(),
            generation: 0,
            asked: Arc::new(asked),
            post,
            switching: None,
            rendering: None,
            opens: Arc::new(super::screen::open_in_browser),
            hearing: Hearing::default(),
            started: Arc::default(),
            last_press: None,
            bound: None,
            interrupted: false,
        };
        held.read(held.session.clone(), subscription, held.generation);
        Ok((held, snapshot))
    }

    /// The session held, which every read of it without a command reads.
    pub(crate) fn session(&self) -> &SessionHandle {
        &self.session
    }

    /// The process the session is held in, whose doors the screen reads and edits through.
    pub(crate) fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Open the links an elicitation asks to be visited with `opens`, for a test that sees what
    /// is opened.
    #[cfg(test)]
    pub(crate) fn opening_links_with_for_test(&mut self, opens: Opens) {
        self.opens = opens;
    }

    /// The generation of the session held: what the screen takes a [`Posted::Read`] under.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Start a turn on what the screen typed, posting what became of it, then [`Posted::Done`]:
    /// the turn admitted; words a turn the session opened itself took the place of, queued as a
    /// followup; or the refusal. Words said while a switch or a render is under way wait for what
    /// it ends with, and anything else is refused then as it is while a turn runs.
    pub(crate) fn start(&mut self, typed: Typed) {
        self.start_then(typed, Vec::new());
    }

    /// [`Self::start`], then `followups` left for the session once the start has been answered,
    /// in their order.
    fn start_then(&mut self, typed: Typed, followups: Vec<String>) {
        let (input, if_busy) = match typed {
            Typed::Words(words) => {
                let block = ContentBlock::Text {
                    text: words.clone(),
                    provider_fields: None,
                };
                match TurnInput::sent(vec![block], Vec::new()) {
                    Ok(input) => (input, IfBusy::Queue(words)),
                    Err(empty) => {
                        (self.post)(Posted::Item(Box::new(Item::Error(empty.to_string()))));
                        (self.post)(Posted::Done);
                        return;
                    }
                }
            }
            Typed::Images(input) => (input, IfBusy::Refuse(CannotWait::Image)),
            Typed::Invocation { input, line } => {
                (input, IfBusy::Refuse(CannotWait::Invocation(line)))
            }
        };
        if let Some(switching) = &mut self.switching {
            match if_busy {
                IfBusy::Queue(words) => switching.said.push(words),
                IfBusy::Refuse(refused) => {
                    (self.post)(Posted::StartRefused);
                    (self.post)(Posted::Reply(refused.sentence(Some(&switching.named))));
                    (self.post)(Posted::Done);
                }
            }
            return;
        }
        // Sent now, so a command the screen sends after this one is served after it.
        let started = self.session.start(NewTurn {
            input,
            origin: TurnOrigin::Person,
            if_unanswered: PromptRetention::Keep,
            held: true,
        });
        let session = self.session.clone();
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            let _owed = Owed::done(&post);
            match started.await {
                Ok(admitted) => post(Posted::Admitted(admitted.turn_id)),
                // The session opened a turn of its own an instant earlier, on what waited, or an
                // edit of it runs: words go where words typed during a turn go.
                Err(busy @ (MekaError::TurnInFlight { .. } | MekaError::EditInFlight { .. })) => {
                    match if_busy {
                        IfBusy::Queue(words) => {
                            let queued = session.enqueue(item_typed(InboxClass::Followup, words));
                            say_queued(queued.await, &post);
                        }
                        IfBusy::Refuse(refused) => {
                            // An edit is no turn, and the refusal names what to wait for.
                            let waited_on =
                                matches!(busy, MekaError::EditInFlight { .. }).then_some(AN_EDIT);
                            post(Posted::StartRefused);
                            post(Posted::Reply(refused.sentence(waited_on)));
                        }
                    }
                }
                Err(error) => {
                    post(Posted::StartRefused);
                    if let Some(sentence) = refusal(&error) {
                        post(Posted::Item(Box::new(Item::Error(sentence))));
                    }
                }
            }
            for words in followups {
                let queued = session.enqueue(item_typed(InboxClass::Followup, words));
                say_queued(queued.await, &post);
            }
        });
    }

    /// Leave words for the session of `class`, as Enter does while a turn runs: posts the item they
    /// became, or the refusal. Words said while a switch or a render is under way wait for what it
    /// ends with, as a start's do.
    pub(crate) fn enqueue(&mut self, class: InboxClass, words: String) {
        if let Some(switching) = &mut self.switching {
            switching.said.push(words);
            return;
        }
        let queued = self.session.enqueue(item_typed(class, words));
        let post = Arc::clone(&self.post);
        tokio::spawn(async move { say_queued(queued.await, &post) });
    }

    /// Answer the session's prompt `prompt` as the screen: posts why the answer was not taken, and
    /// once the session has taken it posts `said`, the row that says what was answered, and opens
    /// `link`, the link an elicitation asked to be visited: the asker hears what was picked before
    /// a browser can take its time starting.
    pub(crate) fn answer_prompt(
        &self,
        prompt: PromptId,
        answer: Answer,
        link: Option<String>,
        said: Option<Item>,
    ) {
        let answered = self.session.answer(self.observer, prompt, answer);
        let post = Arc::clone(&self.post);
        let opens = Arc::clone(&self.opens);
        tokio::spawn(async move {
            match answered.await {
                Ok(()) => {
                    if let Some(said) = said {
                        post(Posted::Item(Box::new(said)));
                    }
                    if let Some(link) = link {
                        opens(link);
                    }
                }
                Err(MekaError::PromptGone { .. }) => {
                    post(Posted::Hint(ANSWER_DISCARDED.to_string()))
                }
                Err(error) => {
                    if let Some(sentence) = refusal(&error) {
                        post(Posted::Reply(sentence));
                    }
                }
            }
        });
    }

    /// Answer the session's prompt `prompt` the safe way, as a stop withdraws the question: a
    /// prompt the stop closed meanwhile was never the person's to answer, so nothing is said of it.
    pub(crate) fn withdraw_prompt(&self, prompt: PromptId, answer: Answer) {
        let answered = self.session.answer(self.observer, prompt, answer);
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            match answered.await {
                Ok(()) | Err(MekaError::PromptGone { .. }) => {}
                Err(error) => {
                    if let Some(sentence) = refusal(&error) {
                        post(Posted::Reply(sentence));
                    }
                }
            }
        });
    }

    /// Await `answering`, a command of the screen's, on a task of its own: posts what it answers,
    /// then [`Posted::Done`].
    pub(crate) fn answer(&self, answering: impl Future<Output = Vec<Posted>> + Send + 'static) {
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            let _owed = Owed::done(&post);
            for posted in answering.await {
                post(posted);
            }
        });
    }

    /// Open a turn on an invocation typed as `line` whose input takes a wait to render, `render`,
    /// as `/skill` and `/mcp <server>:<prompt>` do, awaited on a task of its own: words said
    /// meanwhile are held as during a switch, and left behind the invocation as followups, in their
    /// order, once its start is answered. Posts what refused the render, [`Posted::Rendered`], then
    /// [`Posted::Done`]. A press meanwhile stops the render, which posts the row of a turn stopped
    /// before it said anything and ends as refused. Asked while a switch or another render is under
    /// way, it is refused as a busy session refuses it.
    pub(crate) fn invoke(
        &mut self,
        line: String,
        render: impl Future<Output = std::result::Result<TurnInput, Option<String>>> + Send + 'static,
    ) {
        if let Some(switching) = &self.switching {
            (self.post)(Posted::Reply(
                Request::Command(&line).refusal_while(&switching.named),
            ));
            (self.post)(Posted::Done);
            return;
        }
        self.switching = Some(Switching::new(Request::Command(&line)));
        let stop = CancellationToken::new();
        self.rendering = Some((Uuid::new_v4(), stop.clone()));
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            let mut owed = Owed::ending(&post, Posted::Rendered(None));
            let rendered = tokio::select! {
                biased;
                () = stop.cancelled() => {
                    post(Posted::Item(Box::new(Item::interrupted())));
                    None
                }
                rendered = render => match rendered {
                    Ok(input) => Some(Box::new(Typed::Invocation { input, line })),
                    Err(reply) => {
                        if let Some(reply) = reply {
                            post(Posted::Reply(reply));
                        }
                        None
                    }
                },
            };
            owed.ended = None;
            post(Posted::Rendered(rendered));
        });
    }

    /// Take what a render posted as it ended: the invocation, started on the session held with the
    /// words said meanwhile left behind it as followups, or none for a render refused, after which
    /// those words start as they do after a switch refused. A render a press stopped after it had
    /// ended is refused here, as one stopped before. Answers which start was asked, if any, which
    /// posts its [`Posted::Done`].
    pub(crate) fn rendered(&mut self, rendered: Option<Box<Typed>>) -> RenderStarted {
        let said = self
            .switching
            .take()
            .map(|switching| switching.said)
            .unwrap_or_default();
        let stopped = self
            .rendering
            .take()
            .is_some_and(|(_, stop)| stop.is_cancelled());
        let words = |started: bool| match started {
            true => RenderStarted::Words,
            false => RenderStarted::Nothing,
        };
        match rendered {
            Some(typed) if !stopped => {
                self.start_then(*typed, said);
                RenderStarted::Invocation
            }
            Some(_) => {
                (self.post)(Posted::Item(Box::new(Item::interrupted())));
                words(self.start_said(said))
            }
            None => words(self.start_said(said)),
        }
    }

    /// Start words held through a switch or a render on the session held: the first as a turn, the
    /// rest as followups once its start is answered, which a turn reads once the one before it has
    /// ended. Answers whether a start was asked.
    fn start_said(&mut self, said: Vec<String>) -> bool {
        let mut said = said.into_iter();
        let Some(first) = said.next() else {
            return false;
        };
        self.start_then(Typed::Words(first), said.collect());
        true
    }

    /// Move the screen to another session, as the sessions screen and `/fork` ask, on a task of its
    /// own: the session moved to is opened first and the one held let go after, and a switch
    /// refused anywhere leaves the session held as it was. Posts what refused it, or
    /// [`Posted::Gone`] for a stored session that is gone, [`Posted::SwitchEnded`], the row that
    /// names the session moved to, then [`Posted::Done`] once the one left is let go. Words said
    /// meanwhile wait for the session the switch ends on; a second switch asked meanwhile is
    /// refused.
    pub(crate) fn switch(&mut self, to: SwitchTo) {
        if let Some(switching) = &self.switching {
            (self.post)(Posted::Reply(to.request().refusal_while(&switching.named)));
            (self.post)(Posted::Done);
            return;
        }
        self.switching = Some(Switching::new(to.request()));
        let runtime = self.runtime.clone();
        let held = self.session.clone();
        let asked = Arc::clone(&self.asked);
        let post = Arc::clone(&self.post);
        let started = Arc::clone(&self.started);
        let generation = self.generation + 1;
        tokio::spawn(async move {
            let mut owed = Owed::ending(&post, Posted::SwitchEnded(None));
            match moved_to(&runtime, &held, to, &asked).await {
                Err(NotMoved::Refused(reply)) => {
                    if let Some(reply) = reply {
                        post(Posted::Reply(reply));
                    }
                }
                Err(NotMoved::Gone(id)) => post(Posted::Gone(id)),
                Ok(Moved {
                    session,
                    subscription,
                    snapshot,
                    said,
                }) => {
                    owed.ended = None;
                    post(Posted::SwitchEnded(Some(Box::new(Switched {
                        session: session.clone(),
                        observer: subscription.id(),
                        generation,
                        snapshot,
                    }))));
                    if let Some(said) = said {
                        post(Posted::Item(Box::new(said)));
                    }
                    read(
                        session,
                        subscription,
                        generation,
                        Arc::clone(&post),
                        started,
                    );
                    // Given up on if it ignores its stop; a turn the session opened on what waited
                    // since leaves it waiting, as any release does.
                    if let Err(error) = held
                        .release_within(BACKGROUND_EXIT_GRACE, Undelivered::Stay)
                        .await
                    {
                        tracing::debug!("the session left went as it was let go: {error}");
                    }
                }
            }
        });
    }

    /// Take what a switch posted as it ended: the session it moved to, held from now on under the
    /// next generation, or none for a switch refused. The words said meanwhile then start on the
    /// session held, as [`Self::start_said`] starts them. Answers whether a start was asked, which
    /// posts its [`Posted::Done`].
    pub(crate) fn switch_ended(&mut self, moved: Option<Box<Switched>>) -> bool {
        if let Some(moved) = moved {
            let Switched {
                session,
                observer,
                generation,
                ..
            } = *moved;
            self.session = session;
            self.observer = observer;
            self.generation = generation;
        }
        let said = self
            .switching
            .take()
            .map(|switching| switching.said)
            .unwrap_or_default();
        self.start_said(said)
    }

    /// Ctrl+C while the screen runs: the stop is sent now and its answer awaited off the screen's
    /// task, posted as [`Posted::Stopped`] in the order the presses were made, which the screen
    /// hands to [`Self::stopped`]. A render under way is stopped too, and found in place of the
    /// turn it would have opened when the session runs none. Answers the rungs climbed now,
    /// oldest press first: none unless the press before this one still waits on its answer.
    pub(crate) fn press(&mut self) -> Vec<Escalation> {
        let stopping = self.session.stop(None);
        let render = self.rendering.as_ref().map(|(render, stop)| {
            stop.cancel();
            *render
        });
        let (posted, after) = oneshot::channel();
        let before = self.last_press.replace(after);
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            let found = terminal::stopped(stopping.await).or(render);
            if let Some(before) = before
                && before.await.is_err()
            {
                tracing::debug!("a press before this one went without posting its answer");
            }
            post(Posted::Stopped(found));
            if posted.send(()).is_err() {
                tracing::trace!("no press waits behind this one");
            }
        });
        self.catch_up_with_starts();
        let climbed = self.hearing.pressed(&self.runtime);
        self.climb(climbed)
    }

    /// Climb the ladder on what a press's stop found, as [`Posted::Stopped`] hands it back. Answers
    /// the rung, which the screen goes on from, unless the press was counted already.
    pub(crate) fn stopped(&mut self, found: Option<Uuid>) -> Option<Escalation> {
        self.catch_up_with_starts();
        let climbed = self.hearing.stopped(&self.runtime, found);
        self.climb(climbed.into_iter().collect()).pop()
    }

    /// What a press or a signal asks of the session held and the runtime, asked now and never
    /// awaited: what the way out hears, and what a signal, or a terminal found gone, which is one,
    /// calls as the screen leaves. A signal begins leaving first and bounds the way out.
    pub(crate) fn hear(&mut self, heard: Interruption) {
        if heard == Interruption::Signal {
            self.runtime.begin_leaving();
            self.leave_within(SIGNALED_EXIT_BOUND, "the signal");
        }
        self.catch_up_with_starts();
        let climbed = self.hearing.hear(&self.runtime, &self.session, heard);
        self.climb(climbed);
    }

    /// Climb the rungs presses reached, oldest first: on the second every background task is
    /// asked to stop, its note posted once it is answered, off the screen's task; past the ladder
    /// the way out is bounded by the drain's grace from now. Answers each press's rung.
    fn climb(&mut self, climbed: Vec<Heard>) -> Vec<Escalation> {
        let mut rungs = Vec::new();
        for heard in climbed {
            let Heard::Press { rung, .. } = heard else {
                continue;
            };
            rungs.push(match rung {
                Rung::Turn => Escalation::CancelTurn,
                Rung::Tasks(stopping) => {
                    let post = Arc::clone(&self.post);
                    tokio::spawn(async move { say_tasks_stopped(&stopping.await, &post) });
                    Escalation::CancelBackgroundTasks
                }
                Rung::Leave => {
                    self.leave_within(INTERRUPT_DRAIN_GRACE, "the last press");
                    Escalation::Leave
                }
            });
        }
        rungs
    }

    /// Start the ladder's count over for a turn a reader has read start since the last press,
    /// whatever the screen has drawn of it.
    fn catch_up_with_starts(&mut self) {
        if let Some(turn) = *meka_base::sync::lock(&self.started) {
            self.hearing.started(turn);
        }
    }

    /// Bound the way out by `grace` from now, as `set_by` sets it, unless an earlier bound stands,
    /// and leave it as an interrupted run.
    fn leave_within(&mut self, grace: Duration, set_by: &'static str) {
        let bound = Instant::now() + grace;
        if self.bound.is_none_or(|(earlier, ..)| bound < earlier) {
            self.bound = Some((bound, grace, set_by));
        }
        self.interrupted = true;
    }

    /// The way out, once the screen has given the terminal back: no turn starts from here on; the
    /// lines the screen's way out says; the session let go, its outcomes left for its next turn,
    /// and its background runs waited for up to their grace; and the runtime shut down. All of it
    /// hears what reaches the process meanwhile, and past the bound a press or a signal set the
    /// process leaves where it stands.
    pub(crate) async fn leave(mut self, interruptions: &mut Interruptions) -> Leaving {
        self.runtime.begin_leaving();
        if self.asked.announce_exit
            && let Some(id) = self.session.id()
        {
            meka_host::render::render_session_id("Leaving session", &id.to_string());
        }
        if let Some(notice) = background_cancellation_notice(self.session.live().tasks_running) {
            meka_host::render::render_annotation(&notice);
        }
        let release = self.session.release(Undelivered::Stay);
        let Some(released) = self.race(interruptions, release).await else {
            return self.overrun();
        };
        match released {
            Ok(released) if released.runs_given_up > 0 => tracing::warn!(
                target: SCREEN_TARGET,
                "background task(s) still running after {seconds}s; leaving them to the next \
                 session open",
                seconds = BACKGROUND_EXIT_GRACE.as_secs()
            ),
            Ok(_) => {}
            Err(error) => tracing::debug!("the session went as it was let go: {error}"),
        }
        let shutdown = self.runtime.clone().shutdown();
        if self.race(interruptions, shutdown).await.is_none() {
            return self.overrun();
        }
        Leaving {
            result: match self.interrupted {
                true => Err(MekaError::Interrupted.into()),
                false => Ok(()),
            },
            now: false,
        }
    }

    /// `future`, hearing what reaches the process meanwhile: none once the bound has passed.
    async fn race<T>(
        &mut self,
        interruptions: &mut Interruptions,
        future: impl Future<Output = T>,
    ) -> Option<T> {
        let mut future = std::pin::pin!(future);
        loop {
            let bound = self.bound.map(|(bound, ..)| bound);
            tokio::select! {
                biased;
                heard = self.hearing.answered(&self.runtime) => {
                    self.climb(vec![heard]);
                }
                heard = interruptions.next() => self.hear(heard),
                () = until(bound), if bound.is_some() => return None,
                output = &mut future => return Some(output),
            }
        }
    }

    /// Leave where the way out stands, its bound passed.
    fn overrun(&self) -> Leaving {
        if let Some((_, grace, set_by)) = self.bound {
            tracing::warn!(
                target: SCREEN_TARGET,
                "{line}",
                line = terminal::not_left_within(grace, set_by)
            );
        }
        Leaving::now()
    }

    /// Hand what `subscription` reads of `session` to the screen under `generation`.
    fn read(&self, session: SessionHandle, subscription: Subscription, generation: u64) {
        read(
            session,
            subscription,
            generation,
            Arc::clone(&self.post),
            Arc::clone(&self.started),
        );
    }
}

/// What a task of the holder's owes the screen as it ends, however it ends, a panic included: the
/// end of a switch or a render that has not said how it ended, as refused, then [`Posted::Done`].
struct Owed {
    post: Post,
    /// What the task posts as it ends, until it has posted its own.
    ended: Option<Posted>,
}

impl Owed {
    fn done(post: &Post) -> Self {
        Self {
            post: Arc::clone(post),
            ended: None,
        }
    }

    /// Owing `ended` ahead of [`Posted::Done`].
    fn ending(post: &Post, ended: Posted) -> Self {
        Self {
            post: Arc::clone(post),
            ended: Some(ended),
        }
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if let Some(ended) = self.ended.take() {
            (self.post)(ended);
        }
        (self.post)(Posted::Done);
    }
}

/// A session a switch opened and attached to, and the row that says where the screen went.
struct Moved {
    session: SessionHandle,
    subscription: Subscription,
    snapshot: Box<Snapshot>,
    said: Option<Item>,
}

/// Why a switch did not move.
enum NotMoved {
    /// What refuses the move, said as the screen says it; none for what it says nothing of.
    Refused(Option<String>),
    /// The stored session a resume names is no longer stored.
    Gone(Uuid),
}

impl From<Option<String>> for NotMoved {
    fn from(said: Option<String>) -> Self {
        Self::Refused(said)
    }
}

/// Open the session `to` names, once the session held stops nothing by being let go: the session
/// opened and attached to, or why the switch does not move.
async fn moved_to(
    runtime: &Runtime,
    held: &SessionHandle,
    to: SwitchTo,
    asked: &Asked,
) -> std::result::Result<Moved, NotMoved> {
    let options = asked.opening.options(&asked.launch_directory);
    match to {
        SwitchTo::Resume(id) => {
            if held.id() == Some(id) {
                return Err(Some("Already on this session".to_string()).into());
            }
            what_a_switch_would_stop(held, to).await?;
            let said = asked
                .announce_resume
                .then(|| session_row("Resuming session", id));
            attached(runtime.session_with(id, options), said)
                .await
                .map_err(|error| match error {
                    MekaError::SessionNotFound(_) => NotMoved::Gone(id),
                    error => refusal_about_listed(&error).into(),
                })
        }
        SwitchTo::Fork => {
            let Some(source) = held.id() else {
                return Err(Some("No active session to fork".to_string()).into());
            };
            what_a_switch_would_stop(held, to).await?;
            let opened = runtime
                .catalog()
                .fork_and_open(source, Fork::default(), options.clone())
                .await
                .map_err(|error| match error {
                    // Sub-agents the session started, or a turn it opened, since it was asked.
                    MekaError::ChildrenAtWork { children } => {
                        Some(subagents_still_running(children, to))
                    }
                    MekaError::TurnInFlight { .. } => Some(to.request().busy_refusal()),
                    error => Some(format!("Failed to fork session: {error}")),
                })?;
            // A copy that cannot be opened is the runtime's to take back: the refusal names none.
            let copy = opened.map_err(|error| Some(format!("{error}\nStaying in the original")))?;
            let id = copy.id().ok_or_else(|| {
                Some(format!(
                    "Failed to fork session: {}",
                    MekaError::SessionNotStored
                ))
            })?;
            let said = Some(session_row("Forked session", id));
            // The copy opened, so it stays whatever the attach says: it is named so it can be
            // found.
            attached(runtime.session_with(id, options), said)
                .await
                .map_err(|error| {
                    Some(format!(
                        "{error}\nStaying in the original. The copy exists: {id}"
                    ))
                    .into()
                })
        }
        SwitchTo::Remove => {
            what_a_switch_would_stop(held, to).await?;
            let (session, _) = asked
                .opening
                .open(runtime, None, asked.launch_directory.clone())
                .await
                .map_err(|error| Some(format!("Failed to open a new session: {error}")))?;
            attached(session, None)
                .await
                .map_err(|error| refusal(&error).into())
        }
    }
}

/// What of the session held the switch `to` would stop by letting it go, refused, as `status()`
/// says it behind every command sent before it: a turn in flight or another work, then its
/// sub-agents at work, then its background tasks. The one place a switch's reach is read.
async fn what_a_switch_would_stop(
    held: &SessionHandle,
    to: SwitchTo,
) -> std::result::Result<(), Option<String>> {
    let request = to.request();
    let status = held
        .status()
        .await
        .map_err(|error| refusal_of(request, &error))?;
    if matches!(status.state, SessionState::Busy(_)) {
        return Err(Some(request.busy_refusal()));
    }
    if status.children_at_work > 0 {
        return Err(Some(subagents_still_running(status.children_at_work, to)));
    }
    if status.tasks_running > 0 {
        return Err(Some(format!(
            "{running} background task(s) still running; stop them with `/task cancel --all` \
             before {doing}",
            running = status.tasks_running,
            doing = to.doing()
        )));
    }
    Ok(())
}

/// The refusal of the switch `to` while sub-agents run.
fn subagents_still_running(running: usize, to: SwitchTo) -> String {
    format!(
        "{running} sub-agent(s) still running; press Ctrl+C twice to stop them before {doing}",
        doing = to.doing()
    )
}

/// The row that names the session the screen now shows.
fn session_row(label: &str, id: Uuid) -> Item {
    Item::SessionId {
        label: label.to_string(),
        id: id.to_string(),
    }
}

/// The screen as an observer: a person, who answers approvals and lets none expire, is shown both
/// kinds of elicitation and the reasoning as it streams, keeps the session loaded, and is handed
/// every event, since nothing the screen draws can be read again.
fn the_screen() -> Observer {
    Observer {
        attends: Some(None),
        elicits: Some(ElicitationKinds::BOTH),
        shows_reasoning: true,
        keeps_loaded: true,
        misses_nothing: true,
        ..Observer::default()
    }
}

/// [`attach`] to `session`, which a switch opened: what the switch moved to, with `said`, the row
/// that says where the screen went.
async fn attached(session: SessionHandle, said: Option<Item>) -> Result<Moved> {
    let (subscription, snapshot) = attach(&session).await?;
    Ok(Moved {
        session,
        subscription,
        snapshot,
        said,
    })
}

/// Attach to `session` as the screen, and take the snapshot every subscription opens with.
async fn attach(session: &SessionHandle) -> Result<(Subscription, Box<Snapshot>)> {
    let mut subscription = session.attach(the_screen()).await?;
    let attached = subscription.next().await;
    match attached.as_ref().map(|published| &*published.event) {
        Some(Event::Attached(snapshot)) => Ok((subscription, snapshot.clone())),
        _ => Err(MekaError::SessionClosed),
    }
}

/// Hand what `subscription` reads of `session` to the screen under `generation`, on a task of its
/// own, to the subscription's end, and keep in `started` the turn it read start last. After a turn
/// that was stopped it says what the stop left running.
fn read(
    session: SessionHandle,
    mut subscription: Subscription,
    generation: u64,
    post: Post,
    started: Arc<Mutex<Option<Uuid>>>,
) {
    tokio::spawn(async move {
        while let Some(published) = subscription.next().await {
            let event = published.event;
            if let Event::Turn(TurnEvent::Started(opening)) = &*event {
                *meka_base::sync::lock(&started) = Some(opening.turn_id);
            }
            post(Posted::Read {
                generation,
                read: Read::Event(Arc::clone(&event)),
            });
            let Event::Turn(TurnEvent::Ended(closing)) = &*event else {
                continue;
            };
            if closing.ending.status != TurnStatus::Canceled {
                continue;
            }
            // A stop reaches the turn, not the work it detached, which the person may not know of.
            let running = session.live().tasks_running;
            if running > 0 {
                post(Posted::Read {
                    generation,
                    read: Read::Note(format!(
                        "{running} background task(s) still running; stop them with `/task \
                         cancel --all`"
                    )),
                });
            }
        }
    });
}

/// Words the screen leaves for a session, of `class`.
fn item_typed(class: InboxClass, words: String) -> NewInboxItem {
    NewInboxItem {
        class,
        source: Some(TERMINAL_SOURCE.to_string()),
        body: words,
        key: None,
    }
}

/// Post what an enqueue answered: the item, or the refusal.
fn say_queued(queued: Result<Enqueued>, post: &Post) {
    match queued {
        Ok(enqueued) => post(Posted::Queued(Box::new(enqueued.item))),
        Err(error) => {
            if let Some(sentence) = refusal(&error) {
                post(Posted::Reply(sentence));
            }
        }
    }
}

/// Post what the second rung's stop of every background task answered: its note, or the failure.
fn say_tasks_stopped(stopped: &Result<usize>, post: &Post) {
    match stopped {
        Ok(stopped) => {
            if let Some(notice) = background_cancellation_notice(*stopped) {
                post(Posted::Item(Box::new(Item::note(notice))));
            }
        }
        Err(error) => tracing::warn!("failed to stop the background tasks: {error}"),
    }
}

/// The sentence the screen says for a refusal the runtime answers something it asked with, in the
/// screen's own words; none for one it says nothing of.
pub(crate) fn refusal(error: &MekaError) -> Option<String> {
    Some(match error {
        MekaError::SessionNotStored => "No active session yet".to_string(),
        MekaError::ScheduleNotFound { id } => format!("No schedule matching '{id}'"),
        MekaError::TaskNotFound { task } => format!("No background task matching '{task}'"),
        MekaError::UnknownMcpServer { known, .. } if known.is_empty() => {
            "No MCP servers".to_string()
        }
        // What the process refuses once it is leaving, the screen with it: nothing is said.
        MekaError::Leaving => return None,
        other => other.to_string(),
    })
}

/// [`refusal`] of `request`, which a refusal while a turn runs names.
pub(crate) fn refusal_of(request: Request<'_>, error: &MekaError) -> Option<String> {
    match error {
        MekaError::TurnInFlight { .. } => Some(request.busy_refusal()),
        other => refusal(other),
    }
}

/// [`refusal`] of something the sessions screen asks of a session it lists, without the id the
/// session's row shows: for where the row, or a count of such sessions, says which it is about.
pub(crate) fn refusal_about_listed(error: &MekaError) -> Option<String> {
    match error {
        MekaError::SessionLocked(_) => Some(OPEN_ELSEWHERE.to_string()),
        other => refusal(other),
    }
}

#[cfg(test)]
mod tests;
