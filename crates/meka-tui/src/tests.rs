use super::*;

/// The rows a test's terminal shows, each without the blanks it ends in.
pub(crate) fn rows_of(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// The config's spelling of each class is the inbox's, value for value.
#[test]
fn the_send_classes_spell_the_inbox_classes() {
    for class in meka_base::config::SendClass::ALL {
        assert_eq!(class.name(), inbox_class(class).name(), "{class:?}");
    }
    assert_eq!(
        meka_base::config::SendClass::ALL.len(),
        meka_base::conversation::InboxClass::ALL.len()
    );
}

/// A screen that ended on a failure, a terminal it could not take among them, ends the run with
/// that failure, whatever the way out left with.
#[test]
fn a_screen_that_failed_ends_the_run_with_its_failure() {
    let left = ended(
        Ok(Err(anyhow::anyhow!("failed to take the terminal"))),
        Leaving {
            result: Ok(()),
            now: false,
        },
    );
    let failure = left.result.expect_err("the run fails");
    assert!(
        failure.to_string().contains("failed to take the terminal"),
        "{failure}"
    );
    let left = ended(Ok(Ok(())), Leaving {
        result: Ok(()),
        now: false,
    });
    assert!(
        left.result.is_ok(),
        "a screen that ended well leaves as the way out did"
    );
}
