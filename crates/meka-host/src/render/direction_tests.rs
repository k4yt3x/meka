use super::*;

/// A fire's direction counts the occurrence being delivered among the ones it stands in for,
/// as the prompt the model gets does, and says nothing of a lateness a tick explains.
#[test]
fn a_fires_direction_counts_the_occurrence_it_delivers() {
    let fire = |late_by: chrono::Duration, occurrences: u32| {
        let fired_at = chrono::Utc::now();
        meka_base::inbox::Fire {
            schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
            gate_output: None,
            occurrences,
            due_at: fired_at - late_by,
            fired_at,
        }
    };
    let late = fire(chrono::Duration::hours(2), 3);
    assert_eq!(
        fire_direction(
            &late.schedule_id,
            "remind me to stretch",
            meka_base::frontend::FireLateness::of(&late)
        ),
        "Schedule 1a2b3c4d fired 2h late, replacing 3 missed occurrences: remind me to \
             stretch"
    );
    let on_time = fire(chrono::Duration::seconds(5), 1);
    assert_eq!(
        fire_direction(
            &on_time.schedule_id,
            "remind me to stretch",
            meka_base::frontend::FireLateness::of(&on_time)
        ),
        "Schedule 1a2b3c4d fired: remind me to stretch"
    );
}

/// The direction quotes the opening of the prompt on one line, says nothing of lateness a
/// tick could explain, and says how late and how many occurrences otherwise.
#[test]
fn a_fire_direction_quotes_the_prompt_and_the_material_lateness() {
    let late = |late_by, coalesced| Some(meka_base::frontend::FireLateness { late_by, coalesced });
    assert_eq!(
        fire_direction(
            "1a2b3c4d-0000-4000-8000-000000000000",
            "remind me to stretch",
            None
        ),
        "Schedule 1a2b3c4d fired: remind me to stretch"
    );
    assert_eq!(
        fire_direction(
            "1a2b3c4d",
            "remind me to stretch",
            late(chrono::Duration::hours(2), 2)
        ),
        "Schedule 1a2b3c4d fired 2h late, replacing 3 missed occurrences: remind me to \
             stretch"
    );
    assert!(
        fire_direction("1a2b3c4d", "x", late(chrono::Duration::minutes(5), 0))
            .contains("1 missed occurrence:")
    );
    let long = fire_direction("1a2b3c4d", &"check the build\n".repeat(20), None);
    assert!(!long.contains('\n'), "{long}");
    assert!(
        long.len() < "Schedule 1a2b3c4d fired: ".len() + FIRE_DIRECTION_PROMPT_COLUMNS + 4,
        "{long}"
    );
}
