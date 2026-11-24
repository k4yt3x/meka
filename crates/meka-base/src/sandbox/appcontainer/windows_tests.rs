use super::{drive_roots_from, needs_window_station_grant};

/// Bit 0 is `A:`, each set bit is one root, and the roots come out in letter order.
#[test]
fn the_drive_roots_follow_the_mask() {
    let roots: Vec<String> = drive_roots_from(0b1_1100)
        .iter()
        .map(|root| root.to_string_lossy().into_owned())
        .collect();
    assert_eq!(roots, ["C:\\", "D:\\", "E:\\"]);
    assert!(drive_roots_from(0).is_empty());
    assert_eq!(drive_roots_from(1 << 25).len(), 1, "Z: is the last letter");
}

/// The interactive window station is never touched, whatever its case; every other one is.
#[test]
fn only_the_interactive_window_station_is_left_alone() {
    assert!(!needs_window_station_grant("WinSta0"));
    assert!(!needs_window_station_grant("winsta0"));
    assert!(needs_window_station_grant("Service-0x0-3e7$"));
    assert!(needs_window_station_grant(""));
}
