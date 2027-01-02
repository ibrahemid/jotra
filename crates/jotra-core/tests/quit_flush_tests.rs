use std::time::Duration;

use jotra_core::recovery::{quit_flush_limit, should_force_exit, QUIT_FLUSH_TIMEOUT};

#[test]
fn should_force_exit_is_false_before_the_timeout_without_confirmation() {
    for limit in [QUIT_FLUSH_TIMEOUT, Duration::from_secs(7)] {
        assert!(!should_force_exit(Duration::from_millis(0), limit, false));
        assert!(!should_force_exit(
            limit - Duration::from_millis(1),
            limit,
            false
        ));
    }
}

#[test]
fn should_force_exit_is_true_at_the_timeout() {
    for limit in [QUIT_FLUSH_TIMEOUT, Duration::from_secs(7)] {
        assert!(should_force_exit(limit, limit, false));
        assert!(should_force_exit(
            limit + Duration::from_millis(1),
            limit,
            false
        ));
    }
}

#[test]
fn should_force_exit_is_true_immediately_once_confirmed() {
    assert!(should_force_exit(
        Duration::from_millis(0),
        QUIT_FLUSH_TIMEOUT,
        true
    ));
}

#[test]
fn a_quit_waits_five_seconds_longer_while_something_is_dictated() {
    assert_eq!(quit_flush_limit(false), Duration::from_secs(2));
    assert_eq!(quit_flush_limit(true), Duration::from_secs(7));
}
