use super::*;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn idle() -> ComposerState {
    ComposerState {
        empty: true,
        at_first_row: true,
        at_last_row: true,
        walking: false,
        cursor: false,
        busy: false,
    }
}

/// Esc is the interrupt while the host is busy and the way back when it is not; Ctrl+C is the
/// interrupt either way; a panel in front keeps Esc, since closing it is the panel's answer.
#[test]
fn esc_interrupts_while_busy_and_backs_out_when_idle() {
    let busy = ComposerState {
        busy: true,
        ..idle()
    };
    assert_eq!(
        action_for(
            &key(KeyCode::Esc, KeyModifiers::NONE),
            Focus::Composer,
            busy
        ),
        Action::Interrupt
    );
    assert_eq!(
        action_for(
            &key(KeyCode::Esc, KeyModifiers::NONE),
            Focus::Composer,
            idle()
        ),
        Action::Escape
    );
    assert_eq!(
        action_for(
            &key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Focus::Composer,
            busy
        ),
        Action::Interrupt
    );
    assert_eq!(
        action_for(&key(KeyCode::Esc, KeyModifiers::NONE), Focus::Panel, busy),
        Action::Escape
    );
}

/// The keys whose meaning the docs promise, in the composer.
#[test]
fn the_composer_keys_mean_what_the_docs_say() {
    let cases = [
        (KeyCode::Enter, KeyModifiers::NONE, Action::Submit),
        (KeyCode::Enter, KeyModifiers::ALT, Action::Newline),
        (KeyCode::Enter, KeyModifiers::SHIFT, Action::Newline),
        (
            KeyCode::BackTab,
            KeyModifiers::SHIFT,
            Action::CyclePermission,
        ),
        (KeyCode::Char('c'), KeyModifiers::CONTROL, Action::Interrupt),
        (KeyCode::Char('d'), KeyModifiers::CONTROL, Action::Leave),
        (
            KeyCode::Char('r'),
            KeyModifiers::CONTROL,
            Action::RecallSearch,
        ),
        (KeyCode::Tab, KeyModifiers::NONE, Action::Complete),
        (KeyCode::PageUp, KeyModifiers::NONE, Action::ScrollUp),
        (KeyCode::PageDown, KeyModifiers::NONE, Action::ScrollDown),
        (KeyCode::Home, KeyModifiers::CONTROL, Action::ScrollTop),
        (KeyCode::End, KeyModifiers::CONTROL, Action::ScrollBottom),
        (KeyCode::Up, KeyModifiers::ALT, Action::CursorPrevious),
        (KeyCode::Down, KeyModifiers::ALT, Action::CursorNext),
        (KeyCode::Up, KeyModifiers::NONE, Action::RecallPrevious),
        (KeyCode::Down, KeyModifiers::NONE, Action::RecallNext),
        (
            KeyCode::Char('t'),
            KeyModifiers::CONTROL,
            Action::ToggleThinking,
        ),
        (
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
            Action::ToggleTools,
        ),
        (
            KeyCode::Char('s'),
            KeyModifiers::ALT,
            Action::CycleSendClass,
        ),
        (
            KeyCode::Char('s'),
            KeyModifiers::CONTROL,
            Action::OpenSessions,
        ),
        (KeyCode::Char('s'), KeyModifiers::NONE, Action::Edit),
        (KeyCode::Char('l'), KeyModifiers::CONTROL, Action::Redraw),
        (KeyCode::Char('x'), KeyModifiers::NONE, Action::Edit),
    ];
    for (code, modifiers, expected) in cases {
        assert_eq!(
            action_for(&key(code, modifiers), Focus::Composer, idle()),
            expected,
            "{code:?} with {modifiers:?}"
        );
    }
}

/// The keys whose meaning the docs promise, on the view of a sub-agent: the transcript's own, and
/// the two that leave. Esc goes back while a turn runs too, where the composer's Esc would stop
/// it; Enter and Space toggle only with an item picked; and nothing is typed.
#[test]
fn the_sub_agent_view_s_keys_mean_what_the_docs_say() {
    let busy = ComposerState {
        busy: true,
        ..idle()
    };
    let picked = ComposerState {
        cursor: true,
        ..idle()
    };
    let back = Action::Subagent(SubagentAction::Back);
    let close = Action::Subagent(SubagentAction::Close);
    for (code, modifiers, state, expected) in [
        (KeyCode::Esc, KeyModifiers::NONE, idle(), back),
        (KeyCode::Esc, KeyModifiers::NONE, busy, back),
        (KeyCode::Char('q'), KeyModifiers::NONE, idle(), close),
        (KeyCode::Char('q'), KeyModifiers::NONE, busy, close),
        (
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            idle(),
            Action::Interrupt,
        ),
        (
            KeyCode::Char('l'),
            KeyModifiers::CONTROL,
            idle(),
            Action::Redraw,
        ),
        (
            KeyCode::PageUp,
            KeyModifiers::NONE,
            idle(),
            Action::ScrollUp,
        ),
        (
            KeyCode::PageDown,
            KeyModifiers::NONE,
            idle(),
            Action::ScrollDown,
        ),
        (
            KeyCode::Home,
            KeyModifiers::CONTROL,
            idle(),
            Action::ScrollTop,
        ),
        (
            KeyCode::End,
            KeyModifiers::CONTROL,
            idle(),
            Action::ScrollBottom,
        ),
        (
            KeyCode::Up,
            KeyModifiers::ALT,
            idle(),
            Action::CursorPrevious,
        ),
        (KeyCode::Down, KeyModifiers::ALT, idle(), Action::CursorNext),
        (
            KeyCode::Char('t'),
            KeyModifiers::CONTROL,
            idle(),
            Action::ToggleThinking,
        ),
        (
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
            idle(),
            Action::ToggleTools,
        ),
        (
            KeyCode::Enter,
            KeyModifiers::NONE,
            picked,
            Action::ToggleItem,
        ),
        (
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            picked,
            Action::ToggleItem,
        ),
        (KeyCode::Enter, KeyModifiers::NONE, idle(), Action::Edit),
        (KeyCode::Char(' '), KeyModifiers::NONE, idle(), Action::Edit),
        (KeyCode::Char('q'), KeyModifiers::ALT, idle(), Action::Edit),
        (
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
            idle(),
            Action::Edit,
        ),
        (
            KeyCode::Char('s'),
            KeyModifiers::CONTROL,
            idle(),
            Action::Edit,
        ),
        (
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
            idle(),
            Action::Edit,
        ),
        (KeyCode::Char('x'), KeyModifiers::NONE, idle(), Action::Edit),
        (KeyCode::Up, KeyModifiers::NONE, idle(), Action::Edit),
    ] {
        assert_eq!(
            action_for(&key(code, modifiers), Focus::Subagent, state),
            expected,
            "{code:?} with {modifiers:?}"
        );
    }
}

/// The keys whose meaning the docs promise, on the sessions screen: a letter moves or acts, and
/// the same letter under Ctrl or Alt is never that act, so Ctrl+D pages and Alt+D removes nothing.
#[test]
fn the_sessions_screen_s_keys_mean_what_the_docs_say() {
    use SessionsAction as Does;
    let cases = [
        (KeyCode::Enter, KeyModifiers::NONE, Does::Accept),
        (KeyCode::Esc, KeyModifiers::NONE, Does::Back),
        (KeyCode::Char('q'), KeyModifiers::NONE, Does::Close),
        (KeyCode::Char('s'), KeyModifiers::CONTROL, Does::Close),
        (KeyCode::Char('k'), KeyModifiers::NONE, Does::Previous),
        (KeyCode::Up, KeyModifiers::NONE, Does::Previous),
        (KeyCode::Char('j'), KeyModifiers::NONE, Does::Next),
        (KeyCode::Down, KeyModifiers::NONE, Does::Next),
        (KeyCode::Char('u'), KeyModifiers::CONTROL, Does::HalfPageUp),
        (
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
            Does::HalfPageDown,
        ),
        (KeyCode::Char('b'), KeyModifiers::CONTROL, Does::PageUp),
        (KeyCode::PageUp, KeyModifiers::NONE, Does::PageUp),
        (KeyCode::Char('f'), KeyModifiers::CONTROL, Does::PageDown),
        (KeyCode::PageDown, KeyModifiers::NONE, Does::PageDown),
        (KeyCode::Char('g'), KeyModifiers::NONE, Does::First),
        (KeyCode::Home, KeyModifiers::NONE, Does::First),
        (KeyCode::Char('G'), KeyModifiers::SHIFT, Does::Last),
        (KeyCode::End, KeyModifiers::NONE, Does::Last),
        (KeyCode::Char('['), KeyModifiers::NONE, Does::PreviousGroup),
        (KeyCode::BackTab, KeyModifiers::SHIFT, Does::PreviousGroup),
        (KeyCode::Char(']'), KeyModifiers::NONE, Does::NextGroup),
        (KeyCode::Tab, KeyModifiers::NONE, Does::NextGroup),
        (KeyCode::Char('r'), KeyModifiers::NONE, Does::Rename),
        (KeyCode::Char('p'), KeyModifiers::NONE, Does::Pin),
        (KeyCode::Char(' '), KeyModifiers::NONE, Does::Mark),
        (KeyCode::Char('d'), KeyModifiers::NONE, Does::Remove),
        (KeyCode::Char('/'), KeyModifiers::NONE, Does::Filter),
    ];
    for (code, modifiers, expected) in cases {
        assert_eq!(
            action_for(&key(code, modifiers), Focus::Sessions, idle()),
            Action::Sessions(expected),
            "{code:?} with {modifiers:?}"
        );
    }
    for (code, modifiers, expected) in [
        (KeyCode::Char('c'), KeyModifiers::CONTROL, Action::Interrupt),
        (KeyCode::Char('l'), KeyModifiers::CONTROL, Action::Redraw),
        (KeyCode::Char('d'), KeyModifiers::ALT, Action::Edit),
        (KeyCode::Char('d'), KeyModifiers::SUPER, Action::Edit),
        (KeyCode::Char('r'), KeyModifiers::CONTROL, Action::Edit),
        (KeyCode::Char('p'), KeyModifiers::ALT, Action::Edit),
        (KeyCode::Char('s'), KeyModifiers::NONE, Action::Edit),
        (KeyCode::Enter, KeyModifiers::ALT, Action::Edit),
        (KeyCode::Char('x'), KeyModifiers::NONE, Action::Edit),
    ] {
        assert_eq!(
            action_for(&key(code, modifiers), Focus::Sessions, idle()),
            expected,
            "{code:?} with {modifiers:?}"
        );
    }
}

/// While the sessions screen's filter is typed, the letters that act are text; Enter resumes,
/// Esc and Ctrl+C stop the typing, the arrows still move, and Ctrl+S closes the sessions screen
/// as it does from the list. In its title field Enter saves the title, the arrows are no keys of
/// the list, and Ctrl+S is no key at all, which leaves the title typed. At its question a bare
/// `y` alone removes: every other key keeps, Enter and a `y` under a modifier among them.
#[test]
fn the_sessions_screen_s_fields_and_question_take_their_own_keys() {
    use SessionsAction as Does;
    let leaves = Action::Sessions(Does::Back);
    for (code, modifiers, in_filter, in_title) in [
        (
            KeyCode::Enter,
            KeyModifiers::NONE,
            Action::Sessions(Does::Accept),
            Action::Sessions(Does::SaveTitle),
        ),
        (KeyCode::Esc, KeyModifiers::NONE, leaves, leaves),
        (KeyCode::Char('c'), KeyModifiers::CONTROL, leaves, leaves),
        (
            KeyCode::Char('s'),
            KeyModifiers::CONTROL,
            Action::Sessions(Does::Close),
            Action::Edit,
        ),
        (
            KeyCode::Up,
            KeyModifiers::NONE,
            Action::Sessions(Does::Previous),
            Action::Edit,
        ),
        (
            KeyCode::Down,
            KeyModifiers::NONE,
            Action::Sessions(Does::Next),
            Action::Edit,
        ),
        (
            KeyCode::PageUp,
            KeyModifiers::NONE,
            Action::Sessions(Does::PageUp),
            Action::Edit,
        ),
        (
            KeyCode::PageDown,
            KeyModifiers::NONE,
            Action::Sessions(Does::PageDown),
            Action::Edit,
        ),
        (
            KeyCode::Char('d'),
            KeyModifiers::NONE,
            Action::Edit,
            Action::Edit,
        ),
        (
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            Action::Edit,
            Action::Edit,
        ),
        (
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            Action::Edit,
            Action::Edit,
        ),
        (
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
            Action::Edit,
            Action::Edit,
        ),
        (
            KeyCode::Backspace,
            KeyModifiers::NONE,
            Action::Edit,
            Action::Edit,
        ),
    ] {
        for (focus, expected) in [
            (Focus::SessionsFilter, in_filter),
            (Focus::SessionsTitle, in_title),
        ] {
            assert_eq!(
                action_for(&key(code, modifiers), focus, idle()),
                expected,
                "{code:?} with {modifiers:?} in {focus:?}"
            );
        }
    }
    for (code, modifiers, expected) in [
        (KeyCode::Char('y'), KeyModifiers::NONE, Does::Confirm),
        (KeyCode::Char('y'), KeyModifiers::CONTROL, Does::Back),
        (KeyCode::Char('y'), KeyModifiers::ALT, Does::Back),
        (KeyCode::Char('y'), KeyModifiers::SUPER, Does::Back),
        (KeyCode::Char('Y'), KeyModifiers::SHIFT, Does::Back),
        (KeyCode::Enter, KeyModifiers::NONE, Does::Back),
        (KeyCode::Char('d'), KeyModifiers::NONE, Does::Back),
        (KeyCode::Char('c'), KeyModifiers::CONTROL, Does::Back),
        (KeyCode::Char('s'), KeyModifiers::CONTROL, Does::Back),
        (KeyCode::Esc, KeyModifiers::NONE, Does::Back),
    ] {
        assert_eq!(
            action_for(&key(code, modifiers), Focus::SessionsQuestion, idle()),
            Action::Sessions(expected),
            "{code:?} with {modifiers:?}"
        );
    }
}

/// A field of one line takes a character on its end, gives one back to Backspace, a word to
/// Ctrl+W and everything to Ctrl+U, and says whether it changed; a letter held with Ctrl is no
/// text.
#[test]
fn a_one_line_field_is_typed_into_and_erased_by_the_character_the_word_and_whole() {
    let mut text = String::new();
    let typed = |text: &mut String, code, modifiers| edit_line(text, &key(code, modifiers));
    for character in "two words  ".chars() {
        assert!(typed(
            &mut text,
            KeyCode::Char(character),
            KeyModifiers::NONE
        ));
    }
    assert!(typed(&mut text, KeyCode::Char('W'), KeyModifiers::SHIFT));
    assert_eq!(text, "two words  W");
    assert!(!typed(&mut text, KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(!typed(&mut text, KeyCode::Left, KeyModifiers::NONE));
    assert!(typed(&mut text, KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(text, "two words  ");
    assert!(typed(&mut text, KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(text, "two ", "the word, and the blanks after it");
    assert!(typed(&mut text, KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(text, "");
    for erase in [KeyCode::Backspace, KeyCode::Char('w'), KeyCode::Char('u')] {
        assert!(
            !typed(&mut text, erase, KeyModifiers::CONTROL),
            "nothing to take back"
        );
    }
}

/// Ctrl+D leaves only on an empty composer; with text it is an editing key.
/// Up and Down recall entries only at the composer's edges, or from an entry that stands as
/// recalled, wherever its cursor is.
#[test]
fn the_keys_that_depend_on_the_composer_read_it() {
    let typing = ComposerState {
        empty: false,
        at_first_row: false,
        at_last_row: false,
        walking: false,
        cursor: false,
        busy: false,
    };
    assert_eq!(
        action_for(
            &key(KeyCode::Char('d'), KeyModifiers::CONTROL),
            Focus::Composer,
            typing
        ),
        Action::Edit
    );
    assert_eq!(
        action_for(
            &key(KeyCode::Up, KeyModifiers::NONE),
            Focus::Composer,
            typing
        ),
        Action::Edit
    );
    let walking = ComposerState {
        walking: true,
        ..typing
    };
    for (code, expected) in [
        (KeyCode::Up, Action::RecallPrevious),
        (KeyCode::Down, Action::RecallNext),
    ] {
        assert_eq!(
            action_for(&key(code, KeyModifiers::NONE), Focus::Composer, walking),
            expected
        );
    }
    let picked = ComposerState {
        cursor: true,
        ..idle()
    };
    assert_eq!(
        action_for(
            &key(KeyCode::Enter, KeyModifiers::NONE),
            Focus::Composer,
            picked
        ),
        Action::ToggleItem
    );
    assert_eq!(
        action_for(
            &key(KeyCode::Char(' '), KeyModifiers::NONE),
            Focus::Composer,
            picked
        ),
        Action::ToggleItem
    );
}

/// A question takes Enter, Esc and Ctrl+C and nothing else from the table.
#[test]
fn a_question_answers_to_three_keys() {
    assert_eq!(
        action_for(
            &key(KeyCode::Enter, KeyModifiers::NONE),
            Focus::Question,
            idle()
        ),
        Action::Submit
    );
    assert_eq!(
        action_for(
            &key(KeyCode::Esc, KeyModifiers::NONE),
            Focus::Question,
            idle()
        ),
        Action::Escape
    );
    assert_eq!(
        action_for(
            &key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Focus::Question,
            idle()
        ),
        Action::Interrupt
    );
    assert_eq!(
        action_for(
            &key(KeyCode::Tab, KeyModifiers::NONE),
            Focus::Question,
            idle()
        ),
        Action::Edit
    );
}

fn completer() -> Completer {
    Completer {
        mcp_server_names: vec!["exa".into(), "notion".into()],
        skill_names: Arc::new(std::sync::RwLock::new(vec!["review".into()])),
        profile_names: vec!["work".into(), "play".into()],
        project_names: vec!["webdev".into()],
    }
}

/// The directory a test's completions are made in when none of them is a `/cd`.
fn cwd() -> PathBuf {
    std::env::temp_dir()
}

#[test]
fn a_command_word_completes_from_the_table() {
    let rows = completer().suggestions("/he", 3, &cwd());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].value, "/help");
    assert_eq!((rows[0].start, rows[0].end), (0, 3));
    assert!(!rows[0].append_whitespace, "help takes no argument");
}

#[test]
fn an_argument_completes_from_what_the_command_takes() {
    let completer = completer();
    let levels: Vec<String> = completer
        .suggestions("/permission w", 13, &cwd())
        .into_iter()
        .map(|row| row.value)
        .collect();
    assert_eq!(levels, vec!["workspace"]);
    let switches: Vec<String> = completer
        .suggestions("/approvals ", 11, &cwd())
        .into_iter()
        .map(|row| row.value)
        .collect();
    assert_eq!(switches, vec!["on", "off"]);
    let servers: Vec<String> = completer
        .suggestions("/mcp login ", 11, &cwd())
        .into_iter()
        .map(|row| row.value)
        .collect();
    assert_eq!(servers, vec!["exa", "notion"]);
    let skills: Vec<String> = completer
        .suggestions("/skill r", 8, &cwd())
        .into_iter()
        .map(|row| row.value)
        .collect();
    assert_eq!(skills, vec!["review"]);
    assert!(completer.suggestions("/mcp list ", 10, &cwd()).is_empty());
}

#[test]
fn cd_completes_directories_only_and_hides_dotfiles() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(temp.path().join("docs")).expect("dir");
    std::fs::create_dir(temp.path().join(".git")).expect("dir");
    std::fs::write(temp.path().join("notes.txt"), b"x").expect("file");
    let completer = completer();
    let cwd = temp.path().to_path_buf();
    let rows: Vec<String> = completer
        .suggestions("/cd ", 4, &cwd)
        .into_iter()
        .map(|row| row.value)
        .collect();
    assert_eq!(rows, vec!["docs/"]);
    let hidden: Vec<String> = completer
        .suggestions("/cd .", 5, &cwd)
        .into_iter()
        .map(|row| row.value)
        .collect();
    assert_eq!(hidden, vec![".git/"]);
}

/// The list opens as `/` is typed, narrows with every key, keeps the pick by its value, and
/// once Esc has closed it stays closed until the line changes.
#[test]
fn the_list_follows_the_line_and_esc_closes_it_until_the_line_changes() {
    let completer = completer();
    let mut composer = Composer::new(None);
    composer.edit(key(KeyCode::Char('/'), KeyModifiers::NONE));
    composer.suggest(&completer, &cwd());
    let open = composer
        .completion
        .as_ref()
        .expect("the list opens on the slash");
    assert_eq!(open.rows.len(), meka_host::COMMANDS.len());
    composer.pick_next();
    let moved_to = composer.completion.as_ref().unwrap().rows[1].value.clone();
    let narrowing = moved_to.chars().nth(1).unwrap();
    composer.edit(key(KeyCode::Char(narrowing), KeyModifiers::NONE));
    composer.suggest(&completer, &cwd());
    let open = composer
        .completion
        .as_ref()
        .expect("still something to complete");
    assert_eq!(
        open.rows[open.picked].value, moved_to,
        "the pick follows its value through a narrowing"
    );
    composer.close_completion();
    composer.suggest(&completer, &cwd());
    assert!(
        composer.completion.is_none(),
        "closed stays closed while the line stands"
    );
    composer.edit(key(KeyCode::Backspace, KeyModifiers::NONE));
    composer.suggest(&completer, &cwd());
    assert!(
        composer.completion.is_some(),
        "a changed line opens the list again"
    );
    composer.set_text("/nothing-like-this");
    composer.suggest(&completer, &cwd());
    assert!(composer.completion.is_none(), "nothing fits, no list");
}

fn attachment(label: &str) -> Attachment {
    Attachment {
        source: meka_base::image::ImageSource::Base64 {
            media_type: "image/png".into(),
            data: String::new(),
        },
        label: label.into(),
        picture: meka_host::render::tui::Picture::unread(),
    }
}

/// `!` into an empty composer enters the shell mode, which holds the `!` for the text;
/// Backspace on the empty composer leaves it; a recalled `!cmd` comes back in the mode.
#[test]
fn a_leading_bang_is_the_shell_mode() {
    let mut composer = Composer::new(None);
    composer.edit(key(KeyCode::Char('!'), KeyModifiers::NONE));
    assert!(composer.is_shell_mode());
    assert_eq!(composer.text(), "!");
    assert!(composer.is_empty(), "the mode holds no text yet");
    composer.edit(key(KeyCode::Char('l'), KeyModifiers::NONE));
    composer.edit(key(KeyCode::Char('s'), KeyModifiers::NONE));
    assert_eq!(composer.text(), "!ls");
    composer.edit(key(KeyCode::Backspace, KeyModifiers::NONE));
    composer.edit(key(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(composer.is_shell_mode(), "the text goes first");
    composer.edit(key(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(!composer.is_shell_mode(), "then the mode");
    assert_eq!(composer.text(), "");
    composer.set_text("!pwd");
    assert!(composer.is_shell_mode());
    assert_eq!(composer.text(), "!pwd");
    composer.clear();
    assert!(!composer.is_shell_mode());
    composer.set_text("hi!");
    composer.edit(key(KeyCode::Char('!'), KeyModifiers::NONE));
    assert_eq!(composer.text(), "hi!!", "a `!` after text is a character");
}

/// An attachment takes a row above the text, Backspace on an empty composer drops the last
/// one and otherwise edits the text, and sending takes them all.
#[test]
fn attachments_ride_above_the_text_until_sent() {
    let mut composer = Composer::new(None);
    assert_eq!(composer.height(40, 10), 1);
    composer.give_back(vec![attachment("a.png")]);
    assert_eq!(composer.height(40, 10), 2, "the chips' row");
    composer.edit(key(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(
        !composer.has_attachments(),
        "backspace with nothing typed drops the chip"
    );
    composer.give_back(vec![attachment("b.png")]);
    composer.set_text("words");
    composer.edit(key(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(composer.text(), "word");
    assert!(
        composer.has_attachments(),
        "with text, backspace edits the text"
    );
    assert_eq!(composer.take_attachments().len(), 1);
    assert!(!composer.has_attachments());
}

/// An image being read holds its chip's place, so images are sent in the order attached
/// however long each takes to read; one cleared away before it is read is let go, and one
/// that did not read takes its chip with it.
#[test]
fn a_chip_holds_its_place_while_its_image_is_read() {
    let mut composer = Composer::new(None);
    composer.attach_reading(1, "big.png".into());
    composer.attach_reading(2, "small.png".into());
    assert!(composer.attached(2, attachment("small.png")));
    assert!(composer.is_reading());
    assert!(composer.attached(1, attachment("big.png")));
    let labels: Vec<String> = composer
        .attachments()
        .iter()
        .map(|attachment| attachment.label.clone())
        .collect();
    assert_eq!(labels, vec!["big.png", "small.png"]);
    composer.attach_reading(3, "late.png".into());
    composer.clear();
    assert!(!composer.attached(3, attachment("late.png")));
    assert!(!composer.has_attachments());
    composer.attach_reading(4, "broken.png".into());
    assert!(composer.drop_reading(4));
    assert!(!composer.has_attachments());
}

/// Accepting a completion replaces the token under the cursor and leaves the rest alone.
#[test]
fn accepting_a_completion_replaces_the_token_it_completes() {
    let mut composer = Composer::new(None);
    composer.set_text("/perm");
    composer.complete(&completer(), &cwd());
    assert_eq!(composer.text(), "/permission ");
    composer.set_text("/permission w");
    composer.complete(&completer(), &cwd());
    assert_eq!(composer.text(), "/permission workspace ");
}

/// The recall table is the store's, so a migrated store has to exist before the recall can
/// be opened on it.
async fn recall_in(temp: &tempfile::TempDir) -> meka_runtime::doors::Recall {
    let path = temp.path().join("meka.db");
    let store = meka_store::Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("a migrated store");
    meka_runtime::doors::Recall::open_for_test(&store).expect("recall")
}

/// The editing keys are Emacs's: Ctrl+U kills to the start of the line, Ctrl+K to its end,
/// Ctrl+W the word before the cursor, Ctrl+A and Ctrl+E move to the ends.
#[test]
fn the_editing_keys_are_emacs_s() {
    let mut composer = Composer::new(None);
    composer.set_text("one two three");
    composer.edit(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(composer.text(), "one two ");
    composer.edit(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
    composer.edit(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
    assert_eq!(composer.text(), "");
    composer.set_text("kill to the start");
    composer.edit(key(KeyCode::Char('b'), KeyModifiers::ALT));
    composer.edit(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(composer.text(), "start");
    composer.edit(key(KeyCode::Char('e'), KeyModifiers::CONTROL));
    composer.edit(key(KeyCode::Char('!'), KeyModifiers::SHIFT));
    assert_eq!(composer.text(), "start!");
}

/// Draw `composer` at `columns` and eight rows, which is what tells its text area where its
/// lines wrap; where its text went.
fn draw_at(composer: &Composer, columns: u16) -> Option<DrawnText> {
    let backend = ratatui::backend::TestBackend::new(columns, 8);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut text = None;
    terminal
        .draw(|frame| text = composer.draw(frame, frame.area()))
        .expect("a frame");
    text
}

/// Three rows at ten columns, in one line.
const THREE_ROWS: &str = "aaaa bbbb cccc dddd eeee ffff";

/// Up and Down move by the rows the text is drawn in, and recall only from the first and the
/// last of them: a line that wraps is several rows, and the cursor moves through them.
#[test]
fn up_and_down_recall_only_from_the_first_and_last_row_as_drawn() {
    let up = key(KeyCode::Up, KeyModifiers::NONE);
    let down = key(KeyCode::Down, KeyModifiers::NONE);
    let mut composer = Composer::new(None);
    composer.insert(THREE_ROWS);
    draw_at(&composer, 10);
    let actions = |composer: &Composer| {
        let state = composer.state();
        (
            action_for(&up, Focus::Composer, state),
            action_for(&down, Focus::Composer, state),
        )
    };
    assert_eq!(
        actions(&composer),
        (Action::Edit, Action::RecallNext),
        "typed, the cursor is on the last row"
    );
    composer.edit(up);
    assert_eq!(
        actions(&composer),
        (Action::Edit, Action::Edit),
        "Up moved it to the middle row of the one line"
    );
    composer.edit(up);
    assert_eq!(
        actions(&composer),
        (Action::RecallPrevious, Action::Edit),
        "and then to the first"
    );
}

/// `l0` to `l11`, a line each.
fn twelve_lines() -> String {
    (0..12)
        .map(|line| format!("l{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A composer holding more rows than it is drawn in says how many are out of view each way,
/// and scrolls through them as far as either end.
#[test]
fn a_composer_taller_than_its_rows_says_what_is_out_of_view_and_scrolls() {
    let out_of_view = |composer: &Composer| {
        let drawn = draw_at(composer, 10).expect("text to draw");
        (drawn.above, drawn.below)
    };
    let mut short = Composer::new(None);
    short.insert("ab");
    assert_eq!(out_of_view(&short), (0, 0));
    let mut composer = Composer::new(None);
    composer.insert(&twelve_lines());
    let shown = draw_at(&composer, 10).expect("text to draw").area;
    assert_eq!(
        out_of_view(&composer),
        (4, 0),
        "eight rows show the end, where the cursor is"
    );
    composer.scroll_by(-3, shown);
    assert_eq!(out_of_view(&composer), (1, 3));
    composer.scroll_by(-3, shown);
    assert_eq!(
        out_of_view(&composer),
        (0, 4),
        "no further than the first row"
    );
    // Two turns of the wheel between two frames, the second counted from where the first
    // left the text.
    composer.scroll_by(3, shown);
    composer.scroll_by(3, shown);
    assert_eq!(out_of_view(&composer), (4, 0), "nor past the last");
    composer.scroll_by(100, shown);
    assert_eq!(out_of_view(&composer), (4, 0));
}

/// A click puts the cursor on the cell it landed on, in the row as drawn: under the text it
/// lands on the last row, past a row's end at its end, and in a composer scrolled inside,
/// on the rows it shows. A composer with no text reports none to click in.
#[test]
fn a_click_puts_the_cursor_where_it_landed() {
    let mut empty = Composer::new(None);
    empty.set_placeholder("Steer the agent");
    assert_eq!(draw_at(&empty, 10), None, "the placeholder is no text");
    // What the composer holds after `text` is typed, drawn at ten columns and eight rows,
    // clicked, and an `X` typed where the click put the cursor.
    let clicked = |text: &str, row: u16, column: u16| {
        let mut composer = Composer::new(None);
        composer.insert(text);
        assert!(draw_at(&composer, 10).is_some());
        composer.place_cursor(row, column);
        composer.edit(key(KeyCode::Char('X'), KeyModifiers::NONE));
        composer.text()
    };
    assert_eq!(clicked(THREE_ROWS, 0, 0), "Xaaaa bbbb cccc dddd eeee ffff");
    assert_eq!(clicked(THREE_ROWS, 1, 5), "aaaa bbbb cccc Xdddd eeee ffff");
    assert_eq!(
        clicked(THREE_ROWS, 7, 0),
        "aaaa bbbb cccc dddd Xeeee ffff",
        "under the text is its last row"
    );
    assert_eq!(
        clicked("ab", 0, 7),
        "abX",
        "past the end of a row is its end"
    );
    assert!(
        clicked(&twelve_lines(), 0, 0).contains("\nXl4\n"),
        "eight rows show the last eight lines, and a click counts from the first shown"
    );
}

/// An entry that stands as recalled is walked past in one key, however many rows it takes;
/// once the cursor moves into it, or its text changes, Up and Down are the text's.
#[tokio::test]
async fn an_entry_left_as_recalled_is_walked_past_in_one_key() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = recall_in(&temp).await;
    let up = key(KeyCode::Up, KeyModifiers::NONE);
    let mut composer = Composer::new(Some(store));
    composer.remember("first");
    composer.remember(THREE_ROWS);
    composer.recall_previous();
    draw_at(&composer, 10);
    let state = composer.state();
    assert!(
        state.walking && !state.at_first_row,
        "recalled at its end, on the last of its rows"
    );
    assert_eq!(
        action_for(&up, Focus::Composer, state),
        Action::RecallPrevious
    );
    composer.edit(key(KeyCode::Left, KeyModifiers::NONE));
    let state = composer.state();
    assert!(!state.walking, "the cursor moved into the entry");
    assert_eq!(action_for(&up, Focus::Composer, state), Action::Edit);

    composer.recall_previous();
    assert_eq!(composer.text(), "first");
    assert!(composer.state().walking);
    composer.newline();
    assert!(
        !composer.state().walking,
        "a line added to an entry makes it text of its own"
    );
}

/// A walk is over once the text it showed has been changed, by whichever door: a line
/// added, a completion taken, a search's match taken. What stands then is a draft: Down has
/// no entry to go to, the next Up starts from the newest, and Down from there comes back to
/// the draft.
#[tokio::test]
async fn a_walk_ends_when_its_text_is_changed_by_any_door() {
    type Door = fn(&mut Composer);
    let doors: [(&str, Door, &str); 3] = [
        (
            "a line added",
            |composer| {
                composer.edit(key(KeyCode::Home, KeyModifiers::NONE));
                composer.newline();
            },
            "\n/he",
        ),
        (
            "a completion taken",
            |composer| {
                composer.completion = Some(Completion {
                    rows: vec![Suggestion {
                        value: "/help".into(),
                        description: None,
                        append_whitespace: false,
                        start: 0,
                        end: 3,
                    }],
                    picked: 0,
                });
                composer.accept_completion();
            },
            "/help",
        ),
        (
            "a search's match taken",
            |composer| {
                composer.recall_search();
                composer.pick_next();
                composer.pick_next();
                composer.accept_search();
            },
            "first",
        ),
    ];
    for (door, change, changed) in doors {
        // Each key from where the change left the text, on a walk of its own.
        for down_first in [true, false] {
            let temp = tempfile::tempdir().expect("tempdir");
            let store = recall_in(&temp).await;
            let mut composer = Composer::new(Some(store));
            for entry in ["first", "/he", "third"] {
                composer.remember(entry);
            }
            composer.recall_previous();
            composer.recall_previous();
            assert_eq!(composer.text(), "/he", "{door}");
            change(&mut composer);
            assert_eq!(composer.text(), changed, "{door}");
            assert!(!composer.state().walking, "{door}");
            if down_first {
                composer.recall_next();
                assert_eq!(
                    composer.text(),
                    changed,
                    "{door}: Down has no entry to go to"
                );
                continue;
            }
            composer.recall_previous();
            assert_eq!(
                composer.text(),
                "third",
                "{door}: Up starts again from the newest"
            );
            composer.recall_next();
            assert_eq!(
                composer.text(),
                changed,
                "{door}: and Down comes back to it"
            );
        }
    }
}

/// Moving the cursor inside a recalled entry of several lines does not end the walk: the Up
/// that reaches its first line goes on to the entry before it.
#[tokio::test]
async fn the_recall_walk_survives_a_cursor_move_inside_a_recalled_entry() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = recall_in(&temp).await;
    let mut composer = Composer::new(Some(store));
    composer.remember("first");
    composer.remember("a\nb");
    composer.recall_previous();
    assert_eq!(composer.text(), "a\nb");
    assert!(!composer.state().at_first_row, "recalled at its end");
    composer.edit(key(KeyCode::Up, KeyModifiers::NONE));
    assert!(composer.state().at_first_row);
    composer.recall_previous();
    assert_eq!(
        composer.text(),
        "first",
        "the walk went on to the entry before"
    );
    composer.edit(key(KeyCode::Char('!'), KeyModifiers::NONE));
    composer.recall_previous();
    assert_eq!(
        composer.text(),
        "a\nb",
        "typing ends the walk, which starts over"
    );
}

/// Up walks back through what was sent and Down returns to the draft.
#[tokio::test]
async fn the_recall_walk_returns_to_the_draft() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = recall_in(&temp).await;
    let mut composer = Composer::new(Some(store));
    composer.remember("first");
    composer.remember("second");
    composer.set_text("draft");
    composer.recall_previous();
    assert_eq!(composer.text(), "second");
    composer.recall_previous();
    assert_eq!(composer.text(), "first");
    composer.recall_previous();
    assert_eq!(composer.text(), "first", "the oldest entry holds");
    composer.recall_next();
    composer.recall_next();
    assert_eq!(composer.text(), "draft");
}

#[tokio::test]
async fn the_search_finds_by_substring_newest_first() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = recall_in(&temp).await;
    let mut composer = Composer::new(Some(store));
    composer.remember("list the files");
    composer.remember("count the lines");
    composer.remember("list the users");
    composer.recall_search();
    // The query is erased by the word and whole, as any field of one line is.
    for character in "count the".chars() {
        composer.edit_search(key(KeyCode::Char(character), KeyModifiers::NONE));
    }
    composer.edit_search(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(composer.search.as_ref().expect("open").query, "count ");
    composer.edit_search(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for character in "list".chars() {
        composer.edit_search(key(KeyCode::Char(character), KeyModifiers::NONE));
    }
    let search = composer.search.as_ref().expect("open");
    assert_eq!(search.matches, vec!["list the users", "list the files"]);
    composer.recall_search();
    composer.accept_search();
    assert_eq!(composer.text(), "list the files");
}

#[test]
fn cd_moves_the_session_directory_and_not_the_process() {
    let temp = tempfile::tempdir().expect("tempdir");
    let target = meka_base::workspace::canonical_for_test(temp.path());
    let process_cwd = std::env::current_dir().expect("cwd");
    let cwd = PathBuf::from("/this/path/does/not/exist");
    let landed = handle_cd(&cwd, &process_cwd, target.to_str().expect("utf-8"));
    assert_eq!(landed.as_deref(), Ok(target.as_path()));
    assert_eq!(std::env::current_dir().expect("cwd"), process_cwd);
    let file = temp.path().join("not-a-directory");
    std::fs::write(&file, b"x").expect("file");
    assert!(handle_cd(&target, &process_cwd, file.to_str().expect("utf-8")).is_err());
}

#[test]
fn the_home_directory_shortens_to_a_tilde() {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    assert_eq!(shorten_path_with_tilde(&home), "~");
    assert_eq!(
        shorten_path_with_tilde(&home.join("projects")),
        "~/projects"
    );
}

/// A home reached through a link shortens a directory spelled either way: as recorded, in
/// the canonical spelling, or through the link itself.
#[cfg(unix)]
#[test]
fn a_linked_home_still_shortens_to_a_tilde() {
    let temp = tempfile::tempdir().expect("tempdir");
    let real = temp.path().join("real");
    std::fs::create_dir_all(real.join("work")).expect("dirs");
    let real = std::fs::canonicalize(&real).expect("canonical");
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("link");
    let homes = HomeSpellings::of(link.clone());
    assert_eq!(
        shorten_under_home(&real.join("work"), Some(&homes)),
        "~/work"
    );
    assert_eq!(
        shorten_under_home(&link.join("work"), Some(&homes)),
        "~/work"
    );
    assert_eq!(shorten_under_home(&real, Some(&homes)), "~");
    assert_eq!(
        shorten_under_home(&temp.path().join("elsewhere"), Some(&homes)),
        temp.path().join("elsewhere").display().to_string()
    );
}

/// The composer's height is the rows its word wrap takes, not the columns divided by the
/// width: a row that ends ahead of a word that does not fit is a row all the same.
#[test]
fn the_composer_asks_for_the_rows_its_word_wrap_takes() {
    assert_eq!(wrapped_rows("aaaaaa bbbbbb cccccc", 10), 3);
    assert_eq!(wrapped_rows(&"x".repeat(25), 10), 3);
    assert_eq!(wrapped_rows("short", 10), 1);
    assert_eq!(wrapped_rows("", 10), 1);
}
