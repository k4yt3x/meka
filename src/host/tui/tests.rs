use super::*;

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

/// The screen's session tries an inbox item again for as long as the runtime's default: what
/// `meka serve` gives an item when `[serve].inbox_retry_ceiling` is unset.
#[test]
fn the_screen_retries_an_inbox_item_as_long_as_every_host_does() {
    assert_eq!(
        INBOX_RETRY_CEILING,
        crate::runtime::process::DEFAULT_INBOX_RETRY_CEILING
    );
}
