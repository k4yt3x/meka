use super::*;

#[test]
fn shared_client_state_round_trip() {
    let shared = SharedClientState::default();
    // Default snapshot has every capability false and no client identity recorded.
    let initial = shared.capabilities();
    assert!(!initial.fs.read_text_file);
    assert!(!initial.fs.write_text_file);
    assert!(!initial.terminal);
    assert!(shared.client_info().is_none());

    let updated_caps = ClientCapabilities::new()
        .fs(
            agent_client_protocol::v1::schema::FileSystemCapabilities::new()
                .read_text_file(true)
                .write_text_file(true),
        )
        .terminal(true);
    let updated_info = Implementation::new("test-editor", "9.9.9");
    shared.record_initialize(updated_caps, Some(updated_info));

    let after_caps = shared.capabilities();
    assert!(after_caps.fs.read_text_file);
    assert!(after_caps.fs.write_text_file);
    assert!(after_caps.terminal);
    let after_info = shared.client_info().expect("info present");
    assert_eq!(after_info.name, "test-editor");
    assert_eq!(after_info.version, "9.9.9");
}

#[test]
fn describe_client_formats_known_and_unknown() {
    assert_eq!(describe_client(None), "<unknown> <unknown>");
    let info = Implementation::new("zed", "0.999.0");
    assert_eq!(describe_client(Some(&info)), "zed 0.999.0");
}
