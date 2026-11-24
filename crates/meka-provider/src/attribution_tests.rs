use super::*;

#[test]
fn a_worker_id_takes_claude_code_s_sub_agent_shape() {
    let session = Uuid::parse_str("ad90b2c4-4542-9009-b3d5-9c0258d7ff7a").unwrap();
    let id = WorkerIdentity::agent_id_for(session);
    // `a` and sixteen hex digits, as the client's own sanitizer normalizes every id to; the
    // same session gives the same id, so a worker's turns and follow-ups agree.
    assert_eq!(id, "aad90b2c445429009");
    assert_eq!(id.len(), 17);
    assert_eq!(WorkerIdentity::agent_id_for(session), id);
}

#[test]
fn a_request_is_classed_as_a_compaction_before_a_worker_before_a_turn() {
    let slot = PreviousMessageSlot::default();
    let turn = Attribution {
        previous_message: Some(Arc::clone(&slot)),
        ..Default::default()
    };
    assert_eq!(turn.request_class(), Some("main"));
    let worker = Attribution {
        worker: Some(WorkerIdentity::for_test()),
        ..turn.clone()
    };
    assert_eq!(worker.request_class(), Some("subagent"));
    let compaction = Attribution {
        compaction: Some(CompactionKind::Reactive),
        ..worker.clone()
    };
    assert_eq!(compaction.request_class(), Some("compaction"));
    assert_eq!(Attribution::default().request_class(), None);
}
