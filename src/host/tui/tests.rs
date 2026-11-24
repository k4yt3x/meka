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
