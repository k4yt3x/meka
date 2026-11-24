use super::*;

/// The held-back explanation is a fact about a standing state, so it is said once: an
/// `every = "1m"` schedule would otherwise write it every minute. Restoring the authority arms
/// it again, so the next withdrawal is not swallowed.
#[test]
fn a_schedule_held_back_for_permission_explains_itself_once_per_downgrade() {
    let schedule = format!("schedule-{}", uuid::Uuid::new_v4());
    let gate_bar = "a gate command runs unattended with no sandbox";
    let memory = SchedulerMemory::default();

    assert!(
        memory.declined_for_permission_first_time(&schedule, gate_bar),
        "the first sweep of a downgrade has to say why"
    );
    assert!(
        !memory.declined_for_permission_first_time(&schedule, gate_bar),
        "and the ones after it must not repeat"
    );
    assert!(
        !memory.declined_for_permission_first_time(&schedule, gate_bar),
        "however many there are"
    );

    // A different reason for the same schedule: keyed by schedule alone, dropping a session
    // from `read` to `none` (which stops every schedule, not just the gated one) would arrive
    // with no line.
    assert!(
        memory.declined_for_permission_first_time(&schedule, "unattended-work:none"),
        "a schedule held for a different reason is a different fact, and the remedy differs too"
    );
    assert!(
        !memory.declined_for_permission_first_time(&schedule, "unattended-work:none"),
        "and that one settles into silence in its turn"
    );
    assert!(
        memory.declined_for_permission_first_time(&schedule, gate_bar),
        "including on the way back"
    );

    memory.clear_permission_decline(&schedule);
    assert!(
        memory.declined_for_permission_first_time(&schedule, gate_bar),
        "a later withdrawal is a new fact and is announced again"
    );
}
