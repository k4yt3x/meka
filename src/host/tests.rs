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

/// The words of `/task` and `/schedule` are read here and no other command's: `/mcp`'s words, which
/// the screen reads by a grammar of its own, are not.
#[test]
fn only_the_task_and_schedule_words_are_read_here() {
    let read: Vec<&str> = COMMANDS
        .iter()
        .map(|command| command.name)
        .filter(|name| CommandWords::is_read_for(name))
        .collect();
    assert_eq!(read, ["schedule", "task"]);
    assert_eq!(CommandWords::read("mcp", "login exa"), None);
}
