use std::path::PathBuf;

use chrono::TimeZone as _;
use crossterm::event::{KeyCode, KeyModifiers};
use meka_runtime::event::{ProfileFit, SessionSettings};

use super::*;
use crate::tests::rows_of;

/// The instant every test's ages are counted back from.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap()
}

fn id(number: u128) -> Uuid {
    Uuid::from_u128(number)
}

/// Session `number` as the catalog lists it: on `project`, last changed `minutes` ago, labeled by
/// its first words.
fn session(number: u128, title: &str, project: &str, minutes: i64) -> SessionRecord {
    let at = (now() - chrono::Duration::minutes(minutes)).to_rfc3339();
    SessionRecord {
        settings: SessionSettings {
            level: meka_base::permission::Permission::Read,
            approvals: false,
            profile: "work".to_string(),
            project: (!project.is_empty()).then(|| project.to_string()),
            directory: PathBuf::from("/srv/notes"),
            roots: Vec::new(),
            title: None,
            pinned: false,
        },
        row: Some(meka_store::SessionSummary {
            id: id(number),
            created_at: at.clone(),
            updated_at: at,
            title: title.to_string(),
            title_set: false,
            cwd: Some(PathBuf::from("/srv/notes")),
            permission: None,
            approvals: false,
            profile: "work".to_string(),
            project: project.to_string(),
            capabilities_json: None,
            additional_roots: Vec::new(),
            parent_id: None,
            pinned_at: None,
            last_turn: None,
            turn_count: 3,
            usage: Default::default(),
        }),
        profile: ProfileFit { reads_images: None },
    }
}

/// `record` pinned `minutes` ago.
fn pinned(mut record: SessionRecord, minutes: i64) -> SessionRecord {
    if let Some(row) = record.row.as_mut() {
        row.pinned_at = Some((now() - chrono::Duration::minutes(minutes)).to_rfc3339());
    }
    record
}

/// `record` with a title a person set.
fn titled(mut record: SessionRecord, title: &str) -> SessionRecord {
    if let Some(row) = record.row.as_mut() {
        row.title = title.to_string();
        row.title_set = true;
    }
    record
}

/// The sessions screen over `records`, opened from session `current`, with `room` lines of list.
fn screen_over(records: &[SessionRecord], current: Option<u128>, room: u16) -> Sessions {
    let mut sessions = Sessions::new(current.map(id));
    sessions.list = Rect::new(0, 0, 100, room);
    sessions.take(records);
    sessions
}

/// The list as it stands, a line each: `[group count]`, or a session's title; the line the
/// cursor is on led by `>`.
fn listed(sessions: &Sessions) -> Vec<String> {
    sessions
        .entries()
        .iter()
        .map(|entry| {
            let line = match entry {
                Entry::Heading { group, sessions } => format!("[{} {sessions}]", group.name()),
                Entry::Session(index) => sessions.rows[*index].shown_title().to_string(),
            };
            match sessions.session_at(entry) {
                Some(id) if Some(id) == sessions.cursor => format!("> {line}"),
                _ => line,
            }
        })
        .collect()
}

/// The title of the session the cursor is on.
fn picked(sessions: &Sessions) -> Option<&str> {
    sessions.row_at_cursor().map(Row::shown_title)
}

/// What `action` does on `sessions` while no session is being removed.
fn act(sessions: &mut Sessions, action: SessionsAction) -> SessionsAsk {
    sessions.act(action, &HashSet::new())
}

fn act_each(sessions: &mut Sessions, actions: &[SessionsAction]) -> SessionsAsk {
    let mut asked = SessionsAsk::Nothing;
    for action in actions {
        asked = act(sessions, *action);
    }
    asked
}

fn type_text(sessions: &mut Sessions, text: &str) {
    for character in text.chars() {
        sessions.type_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }
}

/// Twelve sessions on `alpha`, the first the newest, and two on `beta`, older than all of them.
fn two_projects() -> Vec<SessionRecord> {
    let mut records: Vec<SessionRecord> = (1..=12)
        .map(|number| session(number, &format!("alpha {number}"), "alpha", number as i64))
        .collect();
    records.push(session(21, "beta 1", "beta", 100));
    records.push(session(22, "beta 2", "beta", 200));
    records
}

/// The pinned stand first whatever their project, newest pin on top; then each project by its
/// newest session; then the sessions on none, however new; and each group's sessions newest
/// first. A project whose every session is pinned has no group. The records arrive in no order:
/// the order is the rows' own.
#[test]
fn the_list_is_grouped_by_project_newest_first_under_the_pinned() {
    let records = [
        session(1, "old on none", "", 500),
        session(2, "meka older", "meka", 90),
        pinned(session(3, "pinned first", "studio", 700), 20),
        session(4, "newest on none", "", 5),
        pinned(session(5, "pinned last", "", 1), 5),
        session(6, "meka newest", "meka", 60),
    ];
    let sessions = screen_over(&records, None, 40);
    assert_eq!(listed(&sessions), [
        "[Pinned 2]",
        "> pinned last",
        "pinned first",
        "[meka 2]",
        "meka newest",
        "meka older",
        "[No project 2]",
        "newest on none",
        "old on none",
    ]);
}

/// The sessions screen opens with the cursor on the session the screen is on, where Enter closes
/// the sessions screen, since that is where it leads; and on the first session listed while that
/// one is not listed, as one nothing has been said in never is. Enter on any other session
/// resumes it.
#[test]
fn the_cursor_opens_on_the_session_the_screen_is_on() {
    let mut sessions = screen_over(&two_projects(), Some(21), 40);
    assert_eq!(picked(&sessions), Some("beta 1"));
    assert_eq!(
        act(&mut sessions, SessionsAction::Accept),
        SessionsAsk::Close,
        "Enter on the session the screen is on"
    );
    assert_eq!(
        act_each(&mut sessions, &[
            SessionsAction::Next,
            SessionsAction::Accept
        ]),
        SessionsAsk::Resume(id(22)),
        "Enter resumes the session under the cursor"
    );
    for unlisted in [Some(99), None] {
        assert_eq!(
            picked(&screen_over(&two_projects(), unlisted, 40)),
            Some("alpha 1"),
            "{unlisted:?}"
        );
    }
    // The newest session of all is on no project, and so at the foot of the list.
    let mut records = two_projects();
    records.push(session(31, "newest of all, on none", "", 0));
    assert_eq!(picked(&screen_over(&records, None, 40)), Some("alpha 1"));
    // A page that lands behind the first can list a group above the cursor's, or the session
    // the screen is on: the cursor is placed again as each lands, until a key has reached the
    // sessions screen.
    let on_none = [
        session(31, "on none", "", 0),
        session(32, "older, on none", "", 1),
    ];
    let mut sessions = screen_over(&on_none, Some(22), 40);
    assert_eq!(picked(&sessions), Some("on none"));
    sessions.take(&two_projects()[..12]);
    assert_eq!(picked(&sessions), Some("alpha 1"), "the head of the list");
    sessions.take(&two_projects()[12..]);
    assert_eq!(
        picked(&sessions),
        Some("beta 2"),
        "the session the screen is on, once it is listed"
    );
    act(&mut sessions, SessionsAction::Previous);
    sessions.take(&[session(32, "newest, on gamma", "gamma", 0)]);
    assert_eq!(
        picked(&sessions),
        Some("beta 1"),
        "the cursor is the person's"
    );
    // The wheel, a click and what is typed or pasted each count as a key does.
    let touches: [fn(&mut Sessions); 3] = [
        |sessions| sessions.wheel(1),
        |sessions| sessions.click(10, 2),
        |sessions| sessions.paste("x"),
    ];
    for (nth, touch) in touches.into_iter().enumerate() {
        let on_none = [
            session(31, "on none", "", 0),
            session(32, "older, on none", "", 1),
        ];
        let mut sessions = screen_over(&on_none, None, 40);
        touch(&mut sessions);
        let under = picked(&sessions).map(str::to_string);
        sessions.take(&two_projects());
        assert_eq!(picked(&sessions).map(str::to_string), under, "{nth}");
    }
}

/// The cursor moves over sessions, never onto a heading; by the page; to the ends; and from group
/// to group, back first to the head of the group it is in.
#[test]
fn the_cursor_moves_by_row_page_end_and_group() {
    let mut sessions = screen_over(&two_projects(), None, 14);
    assert_eq!(picked(&sessions), Some("alpha 1"));
    act(&mut sessions, SessionsAction::Previous);
    assert_eq!(
        picked(&sessions),
        Some("alpha 1"),
        "nothing above the first"
    );
    act(&mut sessions, SessionsAction::Last);
    assert_eq!(picked(&sessions), Some("beta 2"));
    act(&mut sessions, SessionsAction::Next);
    assert_eq!(picked(&sessions), Some("beta 2"), "nothing below the last");
    act(&mut sessions, SessionsAction::Previous);
    act(&mut sessions, SessionsAction::Previous);
    assert_eq!(
        picked(&sessions),
        Some("alpha 12"),
        "from the first of a group, over its heading, to the session above"
    );
    act(&mut sessions, SessionsAction::First);
    act(&mut sessions, SessionsAction::NextGroup);
    assert_eq!(picked(&sessions), Some("beta 1"));
    act(&mut sessions, SessionsAction::NextGroup);
    assert_eq!(picked(&sessions), Some("beta 1"), "no group after the last");
    act(&mut sessions, SessionsAction::Next);
    act(&mut sessions, SessionsAction::PreviousGroup);
    assert_eq!(
        picked(&sessions),
        Some("beta 1"),
        "to the head of its own group"
    );
    act(&mut sessions, SessionsAction::PreviousGroup);
    assert_eq!(picked(&sessions), Some("alpha 1"), "then of the one before");

    // A page is the rows the list has but one, and half a page half of that: on six rows, five
    // sessions and two.
    let mut short = screen_over(&two_projects(), None, 6);
    act(&mut short, SessionsAction::PageDown);
    assert_eq!(picked(&short), Some("alpha 6"));
    act_each(&mut short, &[SessionsAction::Last, SessionsAction::PageUp]);
    assert_eq!(picked(&short), Some("alpha 9"), "five back from the last");
    act(&mut short, SessionsAction::HalfPageDown);
    assert_eq!(picked(&short), Some("alpha 11"));
    act(&mut short, SessionsAction::HalfPageUp);
    assert_eq!(picked(&short), Some("alpha 9"));
}

/// A filter keeps the sessions that hold its words in their title, directory, profile or project,
/// whatever the case; the cursor goes to the first match, and Enter resumes it. Esc stops the
/// typing and keeps the filter, clears the filter next, the cursor staying on its session, then
/// the marks, and closes the sessions screen last.
#[test]
fn a_filter_narrows_the_whole_list_and_esc_backs_out_of_it() {
    let mut sessions = screen_over(&two_projects(), None, 14);
    // One session marked, and the filter opened from the end of the list, which the view has
    // scrolled to.
    act_each(&mut sessions, &[
        SessionsAction::Mark,
        SessionsAction::Last,
        SessionsAction::Filter,
    ]);
    assert_eq!(sessions.focus(), Focus::SessionsFilter);
    type_text(&mut sessions, "a");
    assert_eq!(
        picked(&sessions),
        Some("alpha 1"),
        "the cursor goes to the first match, wherever it stood"
    );
    assert_eq!(sessions.top, 0);
    sessions.type_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    type_text(&mut sessions, "ALPHA 12");
    assert_eq!(listed(&sessions), ["[alpha 1]", "> alpha 12"]);
    sessions.type_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(sessions.filter, "ALPHA ", "Ctrl+W takes a word back");
    sessions.type_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut sessions, "beta");
    assert_eq!(listed(&sessions), ["[beta 2]", "> beta 1", "beta 2"]);
    sessions.type_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    sessions.paste("a\n1");
    assert_eq!(sessions.filter, "beta 1", "a paste lands as one line");
    sessions.type_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut sessions, "/srv");
    assert_eq!(
        listed(&sessions).len(),
        16,
        "every session is in that directory"
    );
    sessions.type_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut sessions, "WORK");
    assert_eq!(listed(&sessions).len(), 16, "and on that profile");
    for across in ["1/srv", "1 /srv"] {
        sessions.type_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_text(&mut sessions, across);
        assert!(
            listed(&sessions).is_empty(),
            "no match runs from a title into a directory: {across}"
        );
    }
    sessions.type_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut sessions, "alpha 1");
    assert_eq!(listed(&sessions), [
        "[alpha 4]",
        "> alpha 1",
        "alpha 10",
        "alpha 11",
        "alpha 12"
    ]);
    act(&mut sessions, SessionsAction::Next);
    assert_eq!(
        act(&mut sessions, SessionsAction::Back),
        SessionsAsk::Nothing
    );
    assert_eq!(sessions.focus(), Focus::Sessions, "Esc stops the typing");
    assert_eq!(listed(&sessions).len(), 5, "and the filter stays");
    assert_eq!(
        sessions.footer(100, 0).0,
        "1 marked · /alpha 1",
        "said on the last row"
    );
    act(&mut sessions, SessionsAction::Filter);
    assert_eq!(
        act(&mut sessions, SessionsAction::Accept),
        SessionsAsk::Resume(id(10)),
        "Enter resumes the match under the cursor"
    );
    assert_eq!(
        sessions.focus(),
        Focus::Sessions,
        "and leaves the field, so the keys are the list's while the screen moves"
    );
    assert_eq!(
        act(&mut sessions, SessionsAction::Back),
        SessionsAsk::Nothing
    );
    assert!(sessions.filter.is_empty(), "Esc again clears it");
    assert_eq!(
        listed(&sessions)[10],
        "> alpha 10",
        "the cursor stays on its session"
    );
    assert_eq!(sessions.marked.len(), 1, "the mark outlasts the filter");
    assert_eq!(
        act(&mut sessions, SessionsAction::Back),
        SessionsAsk::Nothing
    );
    assert!(sessions.marked.is_empty(), "Esc again takes the marks");
    assert_eq!(act(&mut sessions, SessionsAction::Back), SessionsAsk::Close);

    // A project holds the words where no title does.
    let records = [session(1, "first", "gamma", 1), session(2, "second", "", 2)];
    let mut sessions = screen_over(&records, None, 14);
    act(&mut sessions, SessionsAction::Filter);
    type_text(&mut sessions, "gam");
    assert_eq!(listed(&sessions), ["[gamma 1]", "> first"]);
}

/// Space marks the session under the cursor and moves on; `d` asks about the marked sessions in
/// the order listed, the ones a filter hides among them, or about the session under the cursor
/// when none is marked; `y` asks for their removal, and they are marked no more, and any other
/// key keeps them.
#[test]
fn marked_sessions_are_asked_about_once_in_the_order_listed() {
    let mut sessions = screen_over(&two_projects(), None, 40);
    act_each(&mut sessions, &[
        SessionsAction::Next,
        SessionsAction::Mark,
        SessionsAction::Mark,
        SessionsAction::Previous,
        SessionsAction::Mark,
    ]);
    assert_eq!(
        sessions.marked,
        HashSet::from([id(2)]),
        "a second mark unmarks"
    );
    act_each(&mut sessions, &[
        SessionsAction::First,
        SessionsAction::Mark,
        SessionsAction::Filter,
    ]);
    type_text(&mut sessions, "beta");
    act_each(&mut sessions, &[
        SessionsAction::Back,
        SessionsAction::Remove,
    ]);
    assert_eq!(sessions.focus(), Focus::SessionsQuestion);
    assert_eq!(
        sessions.footer(100, 0).0,
        "Remove 2 sessions and their sub-agents?",
        "the marked, which the filter does not show"
    );
    assert_eq!(
        sessions.details(),
        None,
        "a question about several names none of them"
    );
    assert_eq!(
        act(&mut sessions, SessionsAction::Back),
        SessionsAsk::Nothing
    );
    assert_eq!(sessions.marked.len(), 2, "any other key keeps them, marked");
    act(&mut sessions, SessionsAction::Remove);
    assert_eq!(
        act(&mut sessions, SessionsAction::Confirm),
        SessionsAsk::Remove(vec![id(1), id(2)]),
        "in the order listed, not the order marked"
    );
    assert!(sessions.marked.is_empty());

    // With nothing marked, `d` asks about the session under the cursor, which the row above
    // the keys describes.
    act(&mut sessions, SessionsAction::Remove);
    assert_eq!(
        sessions.footer(100, 0).0,
        "Remove 'beta 1' and its sub-agents?"
    );
    assert!(
        sessions
            .details()
            .is_some_and(|details| details.starts_with(&id(21).to_string()))
    );
    assert_eq!(
        act(&mut sessions, SessionsAction::Confirm),
        SessionsAsk::Remove(vec![id(21)])
    );
}

/// A session being removed takes no key and is drawn dimmed, and the last row counts the ones
/// under way; once gone it leaves the list, the cursor going on to the next.
#[test]
fn a_session_being_removed_takes_no_key() {
    let mut sessions = screen_over(&two_projects(), None, 40);
    let removing = HashSet::from([id(1), id(2)]);
    for action in [
        SessionsAction::Mark,
        SessionsAction::Accept,
        SessionsAction::Pin,
        SessionsAction::Rename,
        SessionsAction::Remove,
    ] {
        sessions.act(SessionsAction::First, &removing);
        assert_eq!(
            sessions.act(action, &removing),
            SessionsAsk::Nothing,
            "{action:?}"
        );
        assert!(sessions.marked.is_empty(), "{action:?}");
        assert_eq!(sessions.focus(), Focus::Sessions, "{action:?}");
    }
    assert_eq!(
        sessions.footer(100, 2),
        ("2 being removed".to_string(), KEYS)
    );
    let terminal = frame(&mut sessions, 100, 10, &removing);
    let color_of = |row: u16| terminal.backend().buffer()[(5, row)].style().fg;
    assert_eq!(color_of(2), gray().fg, "the title of one being removed");
    assert_ne!(color_of(3), gray().fg, "and of one that is not");

    sessions.removed(&[id(1)]);
    assert_eq!(
        picked(&sessions),
        Some("alpha 2"),
        "the cursor goes on to the next"
    );
    assert_eq!(listed(&sessions)[0], "[alpha 11]");
}

/// The question about one session quotes its title, which gives way on a narrow row so that the
/// question still says what it asks and which key removes.
#[test]
fn the_question_keeps_its_words_and_its_keys_on_a_narrow_row() {
    let long = "a title long enough to take the whole of a narrow row by itself";
    let mut sessions = screen_over(&[session(1, long, "", 1)], None, 10);
    act(&mut sessions, SessionsAction::Remove);
    assert_eq!(
        sessions.footer(100, 0).0,
        "Remove 'a title long enough to take the…' and its sub-agents?"
    );
    assert_eq!(
        sessions.footer(57, 0).0,
        "Remove 'a title…' and its sub-agents?"
    );
    let shown = drawn(&mut sessions, 60, 10);
    assert!(
        shown[9].starts_with(" Remove 'a title…' and its sub-agents?  y to remove"),
        "{shown:#?}"
    );
    let shown = drawn(&mut sessions, 30, 10);
    assert_eq!(
        shown[9], " Remove 'a title…' and its s…",
        "a question too long for its row is cut at its end, where a field is cut at its start"
    );
}

/// The list's keys are said whole, each as `key to act`: on a row of 100 columns while nothing
/// stands ahead of them, and on one of 120 with a count of marks ahead.
#[test]
fn the_list_s_keys_are_said_whole_on_a_row_of_ordinary_width() {
    let keys = "Enter to resume · r to rename · p to pin · Space to mark · d to remove · / to \
                filter · q to close";
    let mut sessions = screen_over(&two_projects(), None, 10);
    assert_eq!(drawn(&mut sessions, 100, 10)[9], format!(" {keys}"));
    act_each(&mut sessions, &[
        SessionsAction::Mark,
        SessionsAction::Mark,
        SessionsAction::Mark,
    ]);
    assert_eq!(
        drawn(&mut sessions, 120, 10)[9],
        format!(" 3 marked  {keys}")
    );
}

/// A cursor whose session leaves the list stays in its place: on the first session after it
/// that is still listed, whatever group that is in and however many went with its own, or on
/// the nearest before it when it was the last. Rows that come or go above it move it nowhere.
#[test]
fn a_cursor_whose_session_leaves_stays_in_its_place() {
    let mut records = two_projects();
    records.push(session(31, "gamma 1", "gamma", 300));
    records.push(session(41, "delta 1", "delta", 400));
    let mut sessions = screen_over(&records, None, 14);
    for _ in 0..8 {
        act(&mut sessions, SessionsAction::Next);
    }
    assert_eq!(picked(&sessions), Some("alpha 9"));
    sessions.removed(&[id(9)]);
    assert_eq!(picked(&sessions), Some("alpha 10"), "the one after it");
    act_each(&mut sessions, &[
        SessionsAction::NextGroup,
        SessionsAction::Next,
    ]);
    sessions.removed(&[id(22)]);
    assert_eq!(
        picked(&sessions),
        Some("gamma 1"),
        "the first of the group below, from the last of its own"
    );
    act(&mut sessions, SessionsAction::Previous);
    sessions.removed(&[id(21), id(31)]);
    assert_eq!(
        picked(&sessions),
        Some("delta 1"),
        "the first after it that is left, the one after it gone with it"
    );
    sessions.removed(&[id(41)]);
    assert_eq!(
        picked(&sessions),
        Some("alpha 12"),
        "the one before it, from the last of the list"
    );

    // The first pin puts a group above every other, which moves no cursor up the list.
    let records = [
        session(1, "alpha 1", "alpha", 1),
        session(2, "alpha 2", "alpha", 2),
        session(3, "beta 1", "beta", 3),
        session(4, "gamma 1", "gamma", 4),
    ];
    let mut sessions = screen_over(&records, None, 14);
    act(&mut sessions, SessionsAction::NextGroup);
    sessions.take(&[pinned(session(3, "beta 1", "beta", 3), 0)]);
    assert_eq!(listed(&sessions)[..2], ["[Pinned 1]", "beta 1"]);
    assert_eq!(picked(&sessions), Some("gamma 1"));
}

/// The session the screen is on is marked and asked about as any other is, and `y` asks for it
/// with the rest, in the order listed.
#[test]
fn the_session_the_screen_is_on_is_asked_about_as_any_other_is() {
    let mut sessions = screen_over(&two_projects(), Some(1), 40);
    act_each(&mut sessions, &[
        SessionsAction::First,
        SessionsAction::Remove,
    ]);
    assert_eq!(sessions.focus(), Focus::SessionsQuestion);
    assert_eq!(sessions.notice, None);
    assert_eq!(
        act(&mut sessions, SessionsAction::Confirm),
        SessionsAsk::Remove(vec![id(1)])
    );
    act_each(&mut sessions, &[
        SessionsAction::Mark,
        SessionsAction::Mark,
        SessionsAction::Remove,
    ]);
    assert_eq!(
        act(&mut sessions, SessionsAction::Confirm),
        SessionsAsk::Remove(vec![id(1), id(2)]),
        "marked with another"
    );
}

/// Once the screen has moved off a session to one that is not listed, the session left is one to
/// resume: Enter no longer closes the sessions screen on it, and its row loses the mark.
#[test]
fn a_session_the_screen_has_left_is_one_to_resume() {
    let mut sessions = screen_over(&two_projects(), Some(1), 40);
    act(&mut sessions, SessionsAction::First);
    assert_eq!(
        act(&mut sessions, SessionsAction::Accept),
        SessionsAsk::Close,
        "Enter on the session the screen is on"
    );
    assert!(drawn(&mut sessions, 100, 20)[1].starts_with(" ● alpha 1"));
    sessions.set_current(None);
    assert_eq!(
        act(&mut sessions, SessionsAction::Accept),
        SessionsAsk::Resume(id(1)),
        "and on the one it has left"
    );
    assert!(drawn(&mut sessions, 100, 20)[1].starts_with("   alpha 1"));
}

/// A session that leaves the list leaves its marks: one gone under a mark is not counted as
/// marked, nor asked about.
#[test]
fn a_marked_session_that_leaves_the_list_is_marked_no_more() {
    let mut sessions = screen_over(&two_projects(), None, 40);
    act_each(&mut sessions, &[SessionsAction::Mark, SessionsAction::Mark]);
    assert_eq!(sessions.footer(100, 0).0, "2 marked");
    sessions.removed(&[id(1)]);
    assert_eq!(sessions.footer(100, 0).0, "1 marked");
    act(&mut sessions, SessionsAction::Remove);
    assert_eq!(
        act(&mut sessions, SessionsAction::Confirm),
        SessionsAsk::Remove(vec![id(2)])
    );
}

/// A rename starts from the title a person set, and from nothing where the session is labeled by
/// its first words; Enter takes what was typed without the blanks around it. An empty title
/// labels the session by its first words again, and asks nothing where it is labeled so already.
/// The field takes no more characters than a title may have, and shows its end when it is longer
/// than its row, the terminal's cursor after it. Esc leaves the title as it was.
#[test]
fn a_title_is_typed_and_taken_or_left() {
    let records = [
        titled(session(1, "A set title", "", 1), "A set title"),
        session(2, "first words of the prompt", "", 2),
    ];
    let mut sessions = screen_over(&records, None, 40);
    act(&mut sessions, SessionsAction::Rename);
    assert_eq!(sessions.focus(), Focus::SessionsTitle);
    assert_eq!(sessions.footer(100, 0).0, "Title: A set title");
    frame(&mut sessions, 100, 6, &HashSet::new())
        .backend_mut()
        .assert_cursor_position(Position::new(19, 5));
    type_text(&mut sessions, ", edited  ");
    assert_eq!(
        act(&mut sessions, SessionsAction::SaveTitle),
        SessionsAsk::Change {
            id: id(1),
            change: SettingChange::Title(Some("A set title, edited".to_string()))
        }
    );
    assert_eq!(sessions.focus(), Focus::Sessions);
    act(&mut sessions, SessionsAction::Rename);
    sessions.type_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(
        act(&mut sessions, SessionsAction::SaveTitle),
        SessionsAsk::Change {
            id: id(1),
            change: SettingChange::Title(None)
        },
        "an empty title takes the set one back"
    );
    act_each(&mut sessions, &[
        SessionsAction::Next,
        SessionsAction::Rename,
    ]);
    assert_eq!(
        sessions.footer(100, 0).0,
        "Title: ",
        "first words are not a title to edit"
    );
    assert_eq!(
        act(&mut sessions, SessionsAction::SaveTitle),
        SessionsAsk::Nothing,
        "nothing to take back"
    );
    act(&mut sessions, SessionsAction::Rename);
    type_text(&mut sessions, &"x".repeat(TITLE_CHARS + 30));
    sessions.paste("pasted past the end");
    assert_eq!(
        sessions.footer(1000, 0).0,
        format!("Title: {}", "x".repeat(TITLE_CHARS)),
        "the field takes as many characters as a title may have"
    );
    assert_eq!(
        sessions.footer(20, 0).0,
        format!("…{}", "x".repeat(18)),
        "a field longer than its row shows its end, a column kept for the next key"
    );
    assert_eq!(
        act(&mut sessions, SessionsAction::Back),
        SessionsAsk::Nothing
    );
    assert_eq!(sessions.focus(), Focus::Sessions, "Esc leaves the title");

    // The row above the keys says which session the title is for, which a filter lets go of
    // when a title asked for just before lands under the field.
    act(&mut sessions, SessionsAction::Filter);
    type_text(&mut sessions, "first words");
    act_each(&mut sessions, &[
        SessionsAction::Back,
        SessionsAction::Rename,
    ]);
    sessions.take(&[titled(session(2, "", "", 2), "Named just before")]);
    assert!(listed(&sessions).is_empty());
    assert!(
        sessions
            .details()
            .is_some_and(|details| details.starts_with(&id(2).to_string()))
    );
}

/// A title is what the store holds of it, whatever a row can draw: a rename starts from the
/// stored title and a paste keeps its marks, so Enter writes back no less than was there, and a
/// filter typed in the title's own script finds it.
#[test]
fn a_title_is_renamed_and_found_as_stored() {
    let stored = "हिन्दी ✔\u{fe0f}";
    let mut sessions = screen_over(&[titled(session(1, stored, "", 1), stored)], None, 40);
    assert_ne!(
        picked(&sessions),
        Some(stored),
        "the premise: its row draws what it can measure of it"
    );
    act(&mut sessions, SessionsAction::Rename);
    sessions.paste(" ที่\nนี่");
    assert_eq!(
        act(&mut sessions, SessionsAction::SaveTitle),
        SessionsAsk::Change {
            id: id(1),
            change: SettingChange::Title(Some(format!("{stored} ที่ นี่")))
        }
    );
    act(&mut sessions, SessionsAction::Filter);
    type_text(&mut sessions, "हिन्दी");
    assert_eq!(listed(&sessions).len(), 2, "{:#?}", listed(&sessions));
}

/// `p` asks for the pin the session does not have. A session that comes back pinned moves to the
/// pinned, newest pin on top, and one unpinned back to its project; the cursor does not follow
/// it there, and goes on to the session that stood after it, unless a title is being typed for
/// the session that moved or a question asked about it.
#[test]
fn a_pin_moves_the_session_and_leaves_the_cursor_behind() {
    let records = [
        pinned(session(1, "pinned before", "alpha", 50), 30),
        session(2, "alpha newest", "alpha", 2),
        session(3, "alpha older", "alpha", 3),
    ];
    let mut sessions = screen_over(&records, None, 40);
    act(&mut sessions, SessionsAction::Next);
    assert_eq!(picked(&sessions), Some("alpha newest"));
    assert_eq!(
        act(&mut sessions, SessionsAction::Pin),
        SessionsAsk::Change {
            id: id(2),
            change: SettingChange::Pinned(true)
        }
    );
    sessions.take(&[pinned(session(2, "alpha newest", "alpha", 2), 0)]);
    assert_eq!(listed(&sessions), [
        "[Pinned 2]",
        "alpha newest",
        "pinned before",
        "[alpha 1]",
        "> alpha older",
    ]);
    act(&mut sessions, SessionsAction::First);
    assert_eq!(
        act(&mut sessions, SessionsAction::Pin),
        SessionsAsk::Change {
            id: id(2),
            change: SettingChange::Pinned(false)
        }
    );
    sessions.take(&[session(2, "alpha newest", "alpha", 2)]);
    assert_eq!(listed(&sessions), [
        "[Pinned 1]",
        "> pinned before",
        "[alpha 2]",
        "alpha newest",
        "alpha older",
    ]);

    // A title being typed is for the session under the cursor, which the answer to a pin asked
    // just before does not take the cursor from.
    act_each(&mut sessions, &[
        SessionsAction::Next,
        SessionsAction::Pin,
        SessionsAction::Rename,
    ]);
    sessions.take(&[pinned(session(2, "alpha newest", "alpha", 2), 0)]);
    assert_eq!(&listed(&sessions)[..2], ["[Pinned 2]", "> alpha newest"]);
    // Nor does the answer to the pin taken back take it from a session asked about.
    act_each(&mut sessions, &[
        SessionsAction::Back,
        SessionsAction::Pin,
        SessionsAction::Remove,
    ]);
    sessions.take(&[session(2, "alpha newest", "alpha", 2)]);
    assert_eq!(&listed(&sessions)[2..4], ["[alpha 2]", "> alpha newest"]);
    assert_eq!(
        sessions.footer(100, 0).0,
        "Remove 'alpha newest' and its sub-agents?"
    );
}

/// A session the listing reaches twice is listed once, as the store has it last: one unpinned
/// while the listing is read falls behind the page that listed it pinned, and is read again.
#[test]
fn a_session_read_twice_is_listed_once() {
    let mut sessions = screen_over(&[pinned(session(1, "moved", "", 300), 1)], None, 40);
    sessions.take(&[session(2, "newer", "", 5), session(1, "moved", "", 300)]);
    assert_eq!(listed(&sessions), ["[No project 2]", "> newer", "moved"]);
    // Once a key has reached the sessions screen, a page that lands leaves the cursor where
    // it is.
    act(&mut sessions, SessionsAction::First);
    sessions.take(&[session(3, "newest of all", "", 1)]);
    assert_eq!(picked(&sessions), Some("newer"));
}

/// The record a change answers with carries fewer of a session's first words than the listing
/// read: the title the row holds is kept, so a pin neither shortens it nor takes the session out
/// of a filter on words further in. A title a person set, or took back, is the record's.
#[test]
fn a_row_keeps_the_first_words_the_listing_read() {
    let read = "first words of the prompt and many more of them after";
    let mut sessions = screen_over(&[session(1, read, "", 1)], None, 40);
    act(&mut sessions, SessionsAction::Filter);
    type_text(&mut sessions, "many more");
    sessions.take(&[pinned(session(1, "first words of the prompt…", "", 1), 0)]);
    assert_eq!(listed(&sessions), [
        "[Pinned 1]",
        format!("> {read}").as_str()
    ]);
    sessions.take(&[titled(session(1, "", "", 1), "Set by hand")]);
    assert!(
        listed(&sessions).is_empty(),
        "a title a person set is the record's, and holds no such words"
    );
    act(&mut sessions, SessionsAction::Back);
    act(&mut sessions, SessionsAction::Back);
    assert_eq!(picked(&sessions), Some("Set by hand"));
    sessions.take(&[session(1, "first words…", "", 1)]);
    assert_eq!(
        picked(&sessions),
        Some("first words…"),
        "a title taken back is the record's first words"
    );
}

/// The fact columns are as wide as their longest values, the directory capped at its share of the
/// row and the profile at a name's width; the title takes what its longest needs of the rest, so
/// the facts follow the titles and not the row's edge. A row too narrow for the title's floor
/// drops the directory column, then the profile.
#[test]
fn the_columns_fit_the_row_and_no_wider_than_their_values() {
    let longest = |title, directory, profile| Longest {
        title,
        directory,
        profile,
    };
    let columns = Columns::fit(180, longest(400, 20, 17), 6);
    assert_eq!(
        (columns.directory, columns.profile, columns.age),
        (20, 17, 6)
    );
    assert_eq!(columns.title, 127, "the rest of the row");
    assert_eq!(
        Columns::fit(180, longest(40, 20, 17), 6).title,
        40,
        "short titles leave the facts beside them"
    );
    assert_eq!(
        Columns::fit(180, longest(400, 80, 17), 6).directory,
        45,
        "a long directory has a quarter of the row"
    );
    assert_eq!(
        Columns::fit(180, longest(400, 20, 40), 6).profile,
        NAME_WIDTH
    );
    let narrow = Columns::fit(60, longest(400, 20, 17), 6);
    assert_eq!(narrow.directory, 0, "too narrow for a directory column");
    assert_eq!(narrow.title, 29);
    let narrower = Columns::fit(26, longest(400, 20, 17), 6);
    assert_eq!((narrower.directory, narrower.profile), (0, 0));
    assert_eq!(
        narrower.title, TITLE_FLOOR,
        "which no row takes the title under"
    );
    assert_eq!(
        Columns::fit(60, longest(8, 20, 17), 6).directory,
        15,
        "titles shorter than the floor ask for no more than they need"
    );
    assert_eq!(
        columns.facts(
            "~/.config/config/usr/local/bin/i3blocks",
            "claude-opus-5-5",
            "1w ago"
        ),
        "…/local/bin/i3blocks  claude-opus-5-5    1w ago"
    );
    assert_eq!(
        narrow.facts("~/.config/config", "claude-opus-5-5", "1w ago"),
        "claude-opus-5-5    1w ago",
        "a dropped column leaves no blank behind"
    );
    assert_eq!(
        columns.facts("", "default", "just now"),
        format!("{:20}  {:17}  just now", "", "default"),
        "a session without a directory keeps its column blank"
    );
}

/// The terminal `sessions` is drawn on, `columns` by `height`, while `removing` is under way.
fn frame(
    sessions: &mut Sessions,
    columns: u16,
    height: u16,
    removing: &HashSet<Uuid>,
) -> ratatui::Terminal<ratatui::backend::TestBackend> {
    let backend = ratatui::backend::TestBackend::new(columns, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| sessions.draw(frame, frame.area(), now(), removing))
        .expect("a frame");
    terminal
}

/// The rows `sessions` draws on a terminal `columns` by `height` while no session is being
/// removed.
fn drawn(sessions: &mut Sessions, columns: u16, height: u16) -> Vec<String> {
    rows_of(&frame(sessions, columns, height, &HashSet::new()))
}

/// The sessions screen as drawn: a column clear of the left edge, each group under its heading
/// with no row between, a session's mark under the heading's first letter and its title two
/// columns in, the session the screen is on and the marked ones marked, the facts in columns after
/// the longest title, a directory longer than its column cut from its start, the cursor's bar on
/// its row alone, a rule under the list, and the id of the session under the cursor and what the
/// list has no column for on the row above the keys. A group's name is dimmed, so the titles are
/// what the eye finds, and the marks and the keys each have a color of their own. A narrow row
/// gives the directory's column to the title.
#[test]
fn the_sessions_screen_draws_its_groups_its_marks_and_the_details_under_the_cursor() {
    let mut deep = session(3, "a longer title than the others", "meka", 70);
    if let Some(row) = deep.row.as_mut() {
        row.cwd = Some(PathBuf::from("/srv/notes/kept/far/down/a/tree/of/them"));
    }
    let records = [
        pinned(
            titled(
                session(1, "Kept at hand", "studio", 60 * 30),
                "Kept at hand",
            ),
            9,
        ),
        session(2, "the session on screen", "meka", 2),
        deep,
        session(4, "", "", 60 * 24 * 9),
    ];
    let mut sessions = screen_over(&records, Some(2), 10);
    act_each(&mut sessions, &[SessionsAction::Last, SessionsAction::Mark]);
    act(&mut sessions, SessionsAction::First);
    let terminal = frame(&mut sessions, 100, 10, &HashSet::new());
    let shown = rows_of(&terminal);
    assert_eq!(shown[..9], [
        " Pinned  1",
        "   Kept at hand                    /srv/notes                 work  1d ago",
        " meka  2",
        " ● the session on screen           /srv/notes                 work  2m ago",
        "   a longer title than the others  …/far/down/a/tree/of/them  work  1h ago",
        " No project  1",
        " + (untitled)                      /srv/notes                 work  1w ago",
        RULE.repeat(100).as_str(),
        format!(
            " {} · studio · 3 turns · created {}",
            id(1),
            format_timestamp(
                now() - chrono::Duration::minutes(60 * 30),
                Precision::Minutes
            )
        )
        .as_str(),
    ]);
    assert!(
        shown[9].starts_with(" 1 marked  Enter to resume · "),
        "how the list stands, then the keys: {shown:#?}"
    );
    let style = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>, column, row| {
        terminal.backend().buffer()[(column, row)].style()
    };
    let barred: Vec<u16> = (0..10)
        .filter(|row| {
            style(&terminal, 5, *row)
                .add_modifier
                .contains(Modifier::REVERSED)
        })
        .collect();
    assert_eq!(barred, [1], "the bar is on the picked row alone");

    // A group's name stands back from the titles under it, the marks stand out from the titles
    // they mark, and the keys from what each does.
    let color = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>, column, row| {
        style(terminal, column, row).fg.unwrap_or(Color::Reset)
    };
    let plain = Color::Reset;
    let dim = gray().fg.unwrap_or(plain);
    let colors = |cells: &[(u16, u16)]| -> Vec<Color> {
        cells
            .iter()
            .map(|(column, row)| color(&terminal, *column, *row))
            .collect()
    };
    assert_eq!(
        colors(&[(1, 2), (7, 2), (5, 4), (0, 7)]),
        [dim, dim, plain, dim],
        "a group's name, its count, a title, the rule"
    );
    let bold = |column| {
        style(&terminal, column, 2)
            .add_modifier
            .contains(Modifier::BOLD)
    };
    assert!(bold(1) && !bold(7), "the name alone is bold");
    assert_eq!(
        colors(&[(1, 3), (3, 3)]),
        [CURRENT_COLOR, plain],
        "the session the screen is on: its mark alone"
    );
    assert_eq!(
        colors(&[(1, 6), (3, 6)]),
        [MARKED_COLOR, MARKED_COLOR],
        "a marked session: its mark and its title"
    );
    assert_eq!(
        colors(&[(1, 9), (11, 9), (17, 9), (20, 9), (27, 9), (29, 9)]),
        [STATE_COLOR, plain, dim, dim, dim, plain],
        "how the list stands, a key, its `to`, what it does, the dot between, the next key"
    );
    // The bar is of one color, whatever the row under it is drawn in.
    act(&mut sessions, SessionsAction::Last);
    let under_the_bar = frame(&mut sessions, 100, 10, &HashSet::new());
    assert_eq!(color(&under_the_bar, 1, 6), plain);
    assert_eq!(color(&under_the_bar, 3, 6), plain);

    let narrow = drawn(&mut sessions, 44, 10);
    assert_eq!(
        narrow[4], "   a longer title than the o…  work  1h ago",
        "the directory gives way to the title first: {narrow:#?}"
    );
}

/// The field takes the keys' row, the terminal's cursor at the end of what is typed, and a
/// filter that nothing holds says so in place of the list.
#[test]
fn the_field_is_drawn_on_the_last_row_with_the_terminal_s_cursor_at_its_end() {
    let mut sessions = screen_over(&two_projects(), None, 4);
    act(&mut sessions, SessionsAction::Filter);
    type_text(&mut sessions, "beta");
    let mut terminal = frame(&mut sessions, 100, 6, &HashSet::new());
    let shown = rows_of(&terminal);
    assert_eq!(shown[0], " beta  2");
    assert_eq!(shown[5], " /beta  Enter to resume · Esc to stop filtering");
    assert_eq!(
        terminal.backend().buffer()[(1, 5)].style().fg,
        Some(Color::Reset),
        "what is typed is in the terminal's foreground"
    );
    terminal
        .backend_mut()
        .assert_cursor_position(Position::new(6, 5));
    type_text(&mut sessions, " nothing holds this");
    assert_eq!(drawn(&mut sessions, 100, 6)[0], " No sessions match");
}

/// A list longer than its rows lists every session all the same, and scrolls to keep the cursor
/// in view, a group's heading coming into view with its first session; a click puts the cursor
/// on the line clicked, and the wheel moves it.
#[test]
fn the_list_scrolls_with_the_cursor_and_takes_the_pointer() {
    let mut sessions = screen_over(&two_projects(), None, 7);
    assert_eq!(listed(&sessions).len(), 16, "two headings, every session");
    act_each(&mut sessions, &[SessionsAction::Last]);
    let shown = drawn(&mut sessions, 60, 10);
    assert!(shown[6].starts_with("   beta 2"), "{shown:#?}");
    assert_eq!(shown[4], " beta  2", "{shown:#?}");
    sessions.click(10, 5);
    assert_eq!(
        picked(&sessions),
        Some("beta 1"),
        "a click lands on the row as scrolled"
    );
    act(&mut sessions, SessionsAction::Last);
    act(&mut sessions, SessionsAction::PreviousGroup);
    act(&mut sessions, SessionsAction::PreviousGroup);
    let shown = drawn(&mut sessions, 60, 10);
    assert_eq!(
        shown[0], " alpha  12",
        "the heading above the first session"
    );
    assert!(shown[1].starts_with("   alpha 1 "), "{shown:#?}");
    assert!(shown[6].starts_with("   alpha 6 "), "{shown:#?}");
    for row in [7, 8] {
        sessions.click(10, row);
        assert_eq!(
            picked(&sessions),
            Some("alpha 1"),
            "the rule and the row under it are no lines of the list"
        );
    }
    sessions.click(10, 3);
    assert_eq!(picked(&sessions), Some("alpha 3"));
    sessions.click(10, 0);
    assert_eq!(
        picked(&sessions),
        Some("alpha 3"),
        "a heading takes no cursor"
    );
    sessions.wheel(2);
    assert_eq!(picked(&sessions), Some("alpha 5"));
    sessions.wheel(-1);
    assert_eq!(picked(&sessions), Some("alpha 4"));
    // A title being typed and a question asked are about the session under the cursor, which
    // the pointer does not move meanwhile.
    for asks in [SessionsAction::Rename, SessionsAction::Remove] {
        act(&mut sessions, asks);
        sessions.wheel(2);
        sessions.click(10, 1);
        assert_eq!(picked(&sessions), Some("alpha 4"), "{asks:?}");
        act(&mut sessions, SessionsAction::Back);
    }
    // A list that grows shorter than its rows is shown from its head, the cursor at its end.
    act(&mut sessions, SessionsAction::Last);
    let gone: Vec<Uuid> = (4..=12).map(id).collect();
    sessions.removed(&gone);
    let shown = drawn(&mut sessions, 60, 10);
    assert_eq!(shown[0], " alpha  3", "{shown:#?}");
    assert!(shown[6].starts_with("   beta 2"), "{shown:#?}");
}

/// What the sessions screen is told to say stands in place of the details of the session under
/// the cursor until the next key or act of the pointer. Words longer than the row cover the list's
/// last rows whole, under the rule, and a terminal with no row to spare says what it can without
/// the rule rather than draw past its last row; a list one row high shows the session under the
/// cursor, not the heading above it.
#[test]
fn what_is_said_covers_the_rows_it_takes_and_no_more_than_the_terminal_has() {
    let mut sessions = screen_over(&two_projects(), None, 14);
    sessions.say("Session 2 is locked".to_string());
    assert_eq!(drawn(&mut sessions, 60, 9)[7], " Session 2 is locked");
    act(&mut sessions, SessionsAction::Next);
    assert!(
        drawn(&mut sessions, 60, 9)[7].starts_with(&format!(" {} · ", id(2))),
        "what was said stands until the next key"
    );
    sessions.say("Failed: /srv/notes/held-by-another is locked".to_string());
    let shown = drawn(&mut sessions, 35, 9);
    assert!(shown[3].starts_with("   alpha 3"), "{shown:#?}");
    assert_eq!(
        shown[4..8],
        [
            RULE.repeat(35).as_str(),
            " Failed:",
            " /srv/notes/held-by-another is",
            " locked"
        ],
        "nothing of the rows under it shows beside it: {shown:#?}"
    );
    let shown = drawn(&mut sessions, 35, 2);
    assert_eq!(shown[0], " Failed:");
    assert!(shown[1].starts_with(" Enter to resume"), "{shown:#?}");
    // With one row, the field's: nothing of what is said shows past its keys.
    act(&mut sessions, SessionsAction::Filter);
    sessions.say("Failed: /srv/notes/held-by-another is locked".to_string());
    assert_eq!(drawn(&mut sessions, 100, 1), [
        " /  Enter to resume · Esc to stop filtering"
    ]);
    act(&mut sessions, SessionsAction::Back);

    act(&mut sessions, SessionsAction::NextGroup);
    let shown = drawn(&mut sessions, 60, 4);
    assert!(shown[0].starts_with("   beta 1"), "{shown:#?}");
    assert_eq!(shown[1], RULE.repeat(60), "{shown:#?}");
}
