use super::*;

/// Every shape of `/task`'s words and of `/schedule`'s reads to what it asks: none, or `show` or
/// `cancel` and one word, wherever the spaces fall.
#[test]
fn every_shape_of_the_task_and_schedule_words_reads_to_what_it_asks() {
    for (words, asked) in [
        ("", TaskWords::List),
        ("  ", TaskWords::List),
        ("show 7f3a1c22", TaskWords::Show("7f3a1c22".to_string())),
        ("  show  7f3a1c22 ", TaskWords::Show("7f3a1c22".to_string())),
        (
            "cancel 7f3a1c22",
            TaskWords::Cancel(Some("7f3a1c22".to_string())),
        ),
        ("cancel all", TaskWords::Cancel(None)),
        ("cancel --all", TaskWords::Cancel(None)),
    ] {
        assert_eq!(TaskWords::read(words), Some(asked), "/task {words}");
    }
    for (words, asked) in [
        ("", ScheduleWords::List),
        ("show 1a2b3c4d", ScheduleWords::Show("1a2b3c4d".to_string())),
        (
            "cancel 1a2b3c4d",
            ScheduleWords::Cancel("1a2b3c4d".to_string()),
        ),
        // A schedule has no `all`: the word is an id like any other.
        ("cancel all", ScheduleWords::Cancel("all".to_string())),
    ] {
        assert_eq!(ScheduleWords::read(words), Some(asked), "/schedule {words}");
    }
    assert_eq!(
        CommandWords::read("task", "show 7f3a1c22"),
        Some(Some(CommandWords::Task(TaskWords::Show(
            "7f3a1c22".to_string()
        ))))
    );
    assert_eq!(
        CommandWords::read("schedule", ""),
        Some(Some(CommandWords::Schedule(ScheduleWords::List)))
    );
}

/// Words that are no shape of the command read as none: a verb with no word, a word run into a
/// verb, a verb with two words, a word that is no verb, and a sentence.
#[test]
fn words_that_are_no_shape_of_the_command_read_as_none() {
    for words in [
        "show",
        "cancel",
        "showabc",
        "cancelabc",
        "show a b",
        "cancel a b",
        "list",
        "what is running",
    ] {
        assert_eq!(TaskWords::read(words), None, "/task {words}");
        assert_eq!(ScheduleWords::read(words), None, "/schedule {words}");
        assert_eq!(
            CommandWords::read("task", words),
            Some(None),
            "/task {words}"
        );
        assert_eq!(
            CommandWords::read("schedule", words),
            Some(None),
            "/schedule {words}"
        );
    }
}

/// The words of `/compact`, `/rewind`, `/task` and `/schedule` are read here and no other
/// command's: `/mcp`'s words, which the screen reads by a grammar of its own, are not, nor
/// `/export`'s, which takes none.
#[test]
fn only_the_words_of_the_commands_that_take_them_are_read_here() {
    let read: Vec<&str> = COMMANDS
        .iter()
        .map(|command| command.name)
        .filter(|name| CommandWords::is_read_for(name))
        .collect();
    assert_eq!(read, ["compact", "rewind", "schedule", "task"]);
    assert_eq!(CommandWords::read("mcp", "login exa"), None);
}

/// Every shape of `/rewind`'s words reads to what it asks: none, or one word, a count (0 among
/// them) or a word that is none; and `/compact`'s words are its instructions whole, none when bare.
#[test]
fn every_shape_of_the_rewind_and_compact_words_reads_to_what_it_asks() {
    for (words, asked) in [
        ("", RewindWords::Bare),
        ("  ", RewindWords::Bare),
        ("3", RewindWords::Count(3)),
        (" 3 ", RewindWords::Count(3)),
        ("0", RewindWords::Count(0)),
        ("all", RewindWords::NotACount("all".to_string())),
        ("-1", RewindWords::NotACount("-1".to_string())),
    ] {
        assert_eq!(RewindWords::read(words), Some(asked), "/rewind {words}");
    }
    assert_eq!(
        CommandWords::read("compact", " keep  the decisions "),
        Some(Some(CommandWords::Compact(Some(
            "keep  the decisions".to_string()
        ))))
    );
    assert_eq!(
        CommandWords::read("compact", "  "),
        Some(Some(CommandWords::Compact(None)))
    );
}

/// Two words or more after `/rewind` are no shape of it: a sentence, whatever its first word.
#[test]
fn two_words_after_rewind_are_no_shape_of_it() {
    for words in ["2 turns", "back two turns", "0 0"] {
        assert_eq!(RewindWords::read(words), None, "/rewind {words}");
        assert_eq!(
            CommandWords::read("rewind", words),
            Some(None),
            "/rewind {words}"
        );
    }
}

/// Whether `watch` resolves on its first poll.
#[cfg(unix)]
async fn resolves_at_once(watch: impl std::future::Future<Output = ()>) -> bool {
    let mut watch = std::pin::pin!(watch);
    std::future::poll_fn(|context| std::task::Poll::Ready(watch.as_mut().poll(context).is_ready()))
        .await
}

/// A termination watch whose listener cannot be installed waits for the other one, and with
/// neither never resolves, so a server is not drained that nothing asked to end; a signal heard
/// by either ends the wait.
#[cfg(unix)]
#[tokio::test]
async fn a_termination_watch_resolves_on_a_signal_and_never_on_a_listener_that_failed() {
    type Listening = std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>>>>;
    let failed =
        || -> Listening { Box::pin(async { Err(std::io::Error::other("cannot listen")) }) };
    let silent = || -> Listening { Box::pin(std::future::pending()) };
    let signaled = || -> Listening { Box::pin(async { Ok(()) }) };
    for (ctrl_c, terminate, resolves, case) in [
        (failed(), silent(), false, "Ctrl+C failed"),
        (silent(), failed(), false, "SIGTERM failed"),
        (failed(), failed(), false, "both failed"),
        (signaled(), failed(), true, "Ctrl+C heard"),
        (failed(), signaled(), true, "SIGTERM heard"),
    ] {
        assert_eq!(
            resolves_at_once(first_termination(ctrl_c, terminate)).await,
            resolves,
            "{case}"
        );
    }
}
