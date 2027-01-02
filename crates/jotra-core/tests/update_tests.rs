use jotra_core::update::{Start, UpdateEvent, UpdateFailure, UpdatePhase};

/// A check the person asked for.
const CHECKING: UpdatePhase = UpdatePhase::Checking { silent: false };
/// A check nobody asked for.
const CHECKING_SILENTLY: UpdatePhase = UpdatePhase::Checking { silent: true };

fn available() -> UpdatePhase {
    UpdatePhase::Available {
        version: "0.9.0".to_string(),
    }
}

fn managed() -> UpdatePhase {
    UpdatePhase::Managed {
        version: "0.9.0".to_string(),
    }
}

fn downloading() -> UpdatePhase {
    UpdatePhase::Downloading {
        downloaded: 10,
        total: Some(20),
    }
}

fn failed(message: &str) -> UpdatePhase {
    UpdatePhase::Failed {
        message: message.to_string(),
    }
}

fn found(managed: bool) -> UpdateEvent {
    UpdateEvent::UpdateFound {
        version: "0.9.0".to_string(),
        managed,
    }
}

fn errored(message: &str) -> UpdateEvent {
    UpdateEvent::Errored {
        message: message.to_string(),
    }
}

#[test]
fn idle_starts_checking() {
    let next = UpdatePhase::Idle.apply(UpdateEvent::CheckStarted).unwrap();
    assert_eq!(next, CHECKING);
}

#[test]
fn checking_found_update_carries_version() {
    let next = CHECKING
        .apply(UpdateEvent::UpdateFound {
            version: "0.9.0".to_string(),
            managed: false,
        })
        .unwrap();
    assert_eq!(
        next,
        UpdatePhase::Available {
            version: "0.9.0".to_string()
        }
    );
}

#[test]
fn checking_no_update_is_up_to_date() {
    let next = CHECKING.apply(UpdateEvent::NoUpdate).unwrap();
    assert_eq!(next, UpdatePhase::UpToDate);
}

#[test]
fn checking_error_carries_message_to_failed() {
    let next = CHECKING
        .apply(UpdateEvent::Errored {
            message: "network down".to_string(),
        })
        .unwrap();
    assert_eq!(
        next,
        UpdatePhase::Failed {
            message: "network down".to_string()
        }
    );
}

#[test]
fn available_starts_download_with_zeroed_progress() {
    let next = UpdatePhase::Available {
        version: "0.9.0".to_string(),
    }
    .apply(UpdateEvent::DownloadStarted { total: Some(2048) })
    .unwrap();
    assert_eq!(
        next,
        UpdatePhase::Downloading {
            downloaded: 0,
            total: Some(2048)
        }
    );
}

#[test]
fn download_progress_reports_absolute_bytes_and_total() {
    let phase = UpdatePhase::Downloading {
        downloaded: 100,
        total: None,
    };
    let next = phase
        .apply(UpdateEvent::DownloadProgressed {
            downloaded: 350,
            total: Some(2048),
        })
        .unwrap();
    assert_eq!(
        next,
        UpdatePhase::Downloading {
            downloaded: 350,
            total: Some(2048)
        }
    );
}

#[test]
fn download_completed_moves_to_installing() {
    let next = UpdatePhase::Downloading {
        downloaded: 2048,
        total: Some(2048),
    }
    .apply(UpdateEvent::DownloadCompleted)
    .unwrap();
    assert_eq!(next, UpdatePhase::Installing);
}

#[test]
fn install_completed_is_ready() {
    let next = UpdatePhase::Installing
        .apply(UpdateEvent::InstallCompleted)
        .unwrap();
    assert_eq!(next, UpdatePhase::Ready);
}

#[test]
fn download_error_moves_to_failed() {
    let next = UpdatePhase::Downloading {
        downloaded: 100,
        total: None,
    }
    .apply(UpdateEvent::Errored {
        message: "checksum mismatch".to_string(),
    })
    .unwrap();
    assert_eq!(
        next,
        UpdatePhase::Failed {
            message: "checksum mismatch".to_string()
        }
    );
}

#[test]
fn up_to_date_can_recheck() {
    let next = UpdatePhase::UpToDate
        .apply(UpdateEvent::CheckStarted)
        .unwrap();
    assert_eq!(next, CHECKING);
}

#[test]
fn failed_can_retry_check() {
    let next = UpdatePhase::Failed {
        message: "boom".to_string(),
    }
    .apply(UpdateEvent::CheckStarted)
    .unwrap();
    assert_eq!(next, CHECKING);
}

#[test]
fn available_can_be_dismissed_to_idle() {
    let next = UpdatePhase::Available {
        version: "0.9.0".to_string(),
    }
    .apply(UpdateEvent::Dismissed)
    .unwrap();
    assert_eq!(next, UpdatePhase::Idle);
}

#[test]
fn idle_cannot_skip_to_downloading() {
    let err = UpdatePhase::Idle
        .apply(UpdateEvent::DownloadStarted { total: None })
        .unwrap_err();
    assert_eq!(err.from, "idle");
    assert_eq!(err.event, "download_started");
}

#[test]
fn checking_cannot_skip_download_to_installing() {
    let result = CHECKING.apply(UpdateEvent::DownloadCompleted);
    assert!(result.is_err());
}

#[test]
fn ready_rejects_recheck_until_restart() {
    let result = UpdatePhase::Ready.apply(UpdateEvent::CheckStarted);
    assert!(result.is_err());
}

#[test]
fn an_installed_update_is_ready_until_the_restart_whatever_is_dismissed() {
    let dismissed = UpdatePhase::Ready.apply(UpdateEvent::Dismissed).unwrap();
    assert_eq!(dismissed, UpdatePhase::Ready);
    assert_eq!(dismissed.start_silent_check(), None);
    assert_eq!(
        dismissed.start_check(),
        Start {
            phase: UpdatePhase::Ready,
            runs: false
        },
        "a check offers the restart, not the version just installed"
    );
}

#[test]
fn every_failure_has_a_sentence_of_its_own() {
    let sentences = [
        UpdateFailure::Unreachable,
        UpdateFailure::SignatureRefused,
        UpdateFailure::CheckFailed,
        UpdateFailure::InstallFailed,
    ]
    .map(UpdateFailure::sentence);
    assert_eq!(
        sentences,
        [
            "Could not reach the update server.",
            "The update did not pass its signature check.",
            "Jotra could not check for updates.",
            "The update could not be installed.",
        ]
    );
}

#[test]
fn downloading_cannot_be_dismissed_mid_flight() {
    let result = UpdatePhase::Downloading {
        downloaded: 10,
        total: Some(100),
    }
    .apply(UpdateEvent::Dismissed);
    assert!(result.is_err());
}

#[test]
fn available_phase_serializes_with_tag_and_version() {
    let json = serde_json::to_value(UpdatePhase::Available {
        version: "0.9.0".to_string(),
    })
    .unwrap();
    assert_eq!(json["status"], "available");
    assert_eq!(json["version"], "0.9.0");
}

#[test]
fn downloading_phase_serializes_progress_fields() {
    let json = serde_json::to_value(UpdatePhase::Downloading {
        downloaded: 350,
        total: Some(2048),
    })
    .unwrap();
    assert_eq!(json["status"], "downloading");
    assert_eq!(json["downloaded"], 350);
    assert_eq!(json["total"], 2048);
}

#[test]
fn idle_phase_serializes_as_bare_status() {
    let json = serde_json::to_value(UpdatePhase::Idle).unwrap();
    assert_eq!(json["status"], "idle");
}

#[test]
fn an_update_found_on_a_managed_install_is_managed_not_available() {
    let next = CHECKING
        .apply(UpdateEvent::UpdateFound {
            version: "0.9.0".to_string(),
            managed: true,
        })
        .unwrap();
    assert_eq!(
        next,
        UpdatePhase::Managed {
            version: "0.9.0".to_string()
        }
    );
}

#[test]
fn a_managed_update_never_starts_a_download() {
    let err = UpdatePhase::Managed {
        version: "0.9.0".to_string(),
    }
    .apply(UpdateEvent::DownloadStarted { total: None })
    .unwrap_err();
    assert_eq!(err.from, "managed");
    assert_eq!(err.event, "download_started");
}

#[test]
fn a_managed_update_can_be_dismissed_and_checked_again() {
    let managed = UpdatePhase::Managed {
        version: "0.9.0".to_string(),
    };
    assert_eq!(
        managed.apply(UpdateEvent::Dismissed).unwrap(),
        UpdatePhase::Idle
    );
    assert_eq!(managed.apply(UpdateEvent::CheckStarted).unwrap(), CHECKING);
}

#[test]
fn managed_phase_serializes_with_its_own_status() {
    let json = serde_json::to_value(UpdatePhase::Managed {
        version: "0.9.0".to_string(),
    })
    .unwrap();
    assert_eq!(json["status"], "managed");
    assert_eq!(json["version"], "0.9.0");
}

#[test]
fn a_silent_check_starts_only_when_no_phase_is_showing() {
    assert_eq!(
        UpdatePhase::Idle.start_silent_check(),
        Some(CHECKING_SILENTLY)
    );
    let showing_or_in_flight = [
        CHECKING,
        CHECKING_SILENTLY,
        UpdatePhase::UpToDate,
        UpdatePhase::Available {
            version: "0.9.0".to_string(),
        },
        UpdatePhase::Managed {
            version: "0.9.0".to_string(),
        },
        UpdatePhase::Downloading {
            downloaded: 10,
            total: Some(20),
        },
        UpdatePhase::Installing,
        UpdatePhase::Ready,
        UpdatePhase::Failed {
            message: "Could not reach the update server.".to_string(),
        },
    ];
    for phase in showing_or_in_flight {
        assert_eq!(phase.start_silent_check(), None);
    }
}

#[test]
fn a_check_the_person_asks_for_runs_from_every_phase_with_nothing_in_flight() {
    for phase in [
        UpdatePhase::Idle,
        UpdatePhase::UpToDate,
        available(),
        managed(),
        failed("network down"),
    ] {
        assert_eq!(
            phase.start_check(),
            Start {
                phase: CHECKING,
                runs: true
            },
            "{phase:?}"
        );
    }
}

#[test]
fn a_check_the_person_asks_for_over_a_silent_one_joins_it_and_shows_how_it_ends() {
    let joined = CHECKING_SILENTLY.start_check();
    assert!(
        !joined.runs,
        "the silent check has already asked the server"
    );
    assert!(joined.phase.is_shown_after(&CHECKING_SILENTLY));

    for (event, ended) in [
        (UpdateEvent::NoUpdate, UpdatePhase::UpToDate),
        (errored("network down"), failed("network down")),
        (found(false), available()),
        (found(true), managed()),
    ] {
        let next = joined.phase.apply(event).unwrap();
        assert_eq!(next, ended);
        assert!(next.is_shown_after(&joined.phase), "{next:?}");
    }
}

#[test]
fn an_install_runs_from_an_offered_update() {
    assert_eq!(
        available().start_install(),
        Start {
            phase: CHECKING,
            runs: true
        }
    );
    assert!(CHECKING.is_shown_after(&available()));
}

#[test]
fn an_install_is_refused_while_a_check_or_an_install_is_under_way() {
    for phase in [
        CHECKING,
        downloading(),
        UpdatePhase::Installing,
        UpdatePhase::Ready,
    ] {
        assert_eq!(
            phase.start_install(),
            Start {
                phase: phase.clone(),
                runs: false
            }
        );
    }
}

#[test]
fn an_install_is_refused_where_no_update_is_on_offer() {
    for phase in [
        UpdatePhase::Idle,
        UpdatePhase::UpToDate,
        managed(),
        failed("network down"),
    ] {
        assert_eq!(
            phase.start_install(),
            Start {
                phase: phase.clone(),
                runs: false
            }
        );
    }
}

#[test]
fn an_install_over_a_silent_check_waits_for_its_end_to_be_shown() {
    let start = CHECKING_SILENTLY.start_install();
    assert!(!start.runs);
    assert_eq!(start.phase, CHECKING);
}

#[test]
fn a_check_is_refused_while_another_one_or_an_install_is_under_way() {
    for phase in [
        CHECKING,
        downloading(),
        UpdatePhase::Installing,
        UpdatePhase::Ready,
    ] {
        let start = phase.start_check();
        assert!(!start.runs, "{phase:?}");
        assert_eq!(start.phase, phase);
        assert!(start.phase.is_shown_after(&phase), "{phase:?}");
    }
}

#[test]
fn a_silent_check_shows_nothing_until_it_finds_an_update() {
    assert!(!CHECKING_SILENTLY.is_shown_after(&UpdatePhase::Idle));
    for event in [UpdateEvent::NoUpdate, errored("network down")] {
        let ended = CHECKING_SILENTLY.apply(event).unwrap();
        assert_eq!(ended, UpdatePhase::Idle);
        assert!(!ended.is_shown_after(&CHECKING_SILENTLY));
    }
    for (event, offered) in [(found(false), available()), (found(true), managed())] {
        let ended = CHECKING_SILENTLY.apply(event).unwrap();
        assert_eq!(ended, offered);
        assert!(ended.is_shown_after(&CHECKING_SILENTLY));
    }
}

#[test]
fn a_dismissal_is_shown() {
    for phase in [
        UpdatePhase::UpToDate,
        available(),
        managed(),
        failed("network down"),
    ] {
        let next = phase.apply(UpdateEvent::Dismissed).unwrap();
        assert_eq!(next, UpdatePhase::Idle);
        assert!(next.is_shown_after(&phase), "{phase:?}");
    }
}

#[test]
fn a_check_in_flight_cannot_be_dismissed() {
    for phase in [CHECKING, CHECKING_SILENTLY] {
        let err = phase.apply(UpdateEvent::Dismissed).unwrap_err();
        assert_eq!(err.from, "checking");
        assert_eq!(err.event, "dismissed");
    }
}

#[test]
fn a_check_serializes_as_a_bare_status_silent_or_not() {
    for phase in [CHECKING, CHECKING_SILENTLY] {
        assert_eq!(
            serde_json::to_value(phase).unwrap(),
            serde_json::json!({ "status": "checking" })
        );
    }
}
