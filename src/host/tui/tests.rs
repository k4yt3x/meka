use super::*;

/// The config's spelling of each class is the inbox's, value for value.
#[test]
fn the_send_classes_spell_the_inbox_classes() {
    for class in crate::config::SendClass::ALL {
        assert_eq!(class.name(), inbox_class(class).name(), "{class:?}");
    }
    assert_eq!(
        crate::config::SendClass::ALL.len(),
        crate::store::inbox::InboxClass::ALL.len()
    );
}
