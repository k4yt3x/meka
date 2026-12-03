use super::*;

/// A relative override is refused, and no directory is resolved from it meanwhile, neither the
/// platform's nor one under the working directory; an empty one is unset, and an absolute one
/// is taken as given.
#[test]
fn a_relative_directory_override_is_refused_and_resolves_to_nothing() {
    let absolute = std::env::temp_dir().join("meka-data-dir-test");
    let resolved =
        |value: std::ffi::OsString| directory_of("MEKA_DATA_DIR", Some(value), dirs::data_dir);

    let refused = resolved("relative/data".into()).expect_err("a relative override is refused");
    assert!(refused.contains("`MEKA_DATA_DIR`"), "{refused}");
    assert_eq!(
        resolved("".into()).expect("an empty override is no override"),
        dirs::data_dir().map(|base| base.join("meka")),
        "an empty one is unset"
    );
    assert_eq!(
        resolved(absolute.clone().into_os_string()).expect("an absolute override is honored"),
        Some(absolute),
        "and an absolute one is used verbatim"
    );
}
