//! Update lifecycle policy.
//!
//! This module owns the *policy* for the in-app updater: the legal set of
//! phases an update can be in and the transitions between them. It has no
//! knowledge of the network, the Tauri updater plugin, or how bytes are
//! downloaded. The `jotra-tauri` crate drives the *mechanism* (checking,
//! downloading, installing) and feeds observed [`UpdateEvent`]s into
//! [`UpdatePhase::apply`], which rejects any illegal transition.
//!
//! [`UpdatePhase`] is the single source of truth for update state. It
//! serializes to a `status`-tagged object so the frontend can mirror it
//! directly without a parallel state model.
//!
//! One check or install runs at a time. It holds the phase from its start to
//! its end, and the phase says whether another may start
//! ([`UpdatePhase::start_check`], [`UpdatePhase::start_silent_check`],
//! [`UpdatePhase::start_install`]).

use serde::Serialize;
use thiserror::Error;

/// Silent-startup-check gating policy (interval + opt-out).
pub mod auto_check;
/// Whether the running install may replace itself.
pub mod install;

/// A phase in the update lifecycle.
///
/// Serializes with an internal `status` tag, e.g.
/// `{"status":"available","version":"0.9.0"}`,
/// `{"status":"managed","version":"0.9.0"}` or
/// `{"status":"downloading","downloaded":350,"total":2048}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdatePhase {
    /// No update activity. Initial and dismissed state.
    #[default]
    Idle,
    /// A check is in flight.
    Checking {
        /// Nobody asked for the check, so the window is not told of it. Not
        /// serialized: a check the window is told of is never silent.
        #[serde(skip)]
        silent: bool,
    },
    /// A check completed and the running version is current.
    UpToDate,
    /// A newer version is available and awaiting user action.
    Available {
        /// Semver of the available update.
        version: String,
    },
    /// A newer version is available, and the package manager that installed
    /// Jotra delivers it. Nothing is downloaded from this phase.
    Managed {
        /// Semver of the available update.
        version: String,
    },
    /// The update bundle is downloading.
    Downloading {
        /// Bytes downloaded so far.
        downloaded: u64,
        /// Total bytes expected, when the server reported a length.
        total: Option<u64>,
    },
    /// The bundle finished downloading and is being installed.
    Installing,
    /// The update is installed and the app is awaiting a restart. Nothing else
    /// ends this phase: the running version stays the old one until then, and a
    /// check would offer the same update again.
    Ready,
    /// The update flow failed. Carries a sanitized, user-safe message.
    Failed {
        /// Human-readable, secret-free description of the failure.
        message: String,
    },
}

/// An observed event that drives an [`UpdatePhase`] transition.
#[derive(Debug, Clone)]
pub enum UpdateEvent {
    /// A check the person asked for was initiated.
    CheckStarted,
    /// A check found a newer version.
    UpdateFound {
        /// Semver of the discovered update.
        version: String,
        /// The install is managed by a package manager
        /// ([`install::is_managed`]).
        managed: bool,
    },
    /// A check found no newer version.
    NoUpdate,
    /// A download began. `total` is the content length, when known.
    DownloadStarted {
        /// Total bytes expected, when the server reported a length.
        total: Option<u64>,
    },
    /// Download progress was observed.
    DownloadProgressed {
        /// Total bytes downloaded so far.
        downloaded: u64,
        /// Total bytes expected, when the server reported a length.
        total: Option<u64>,
    },
    /// The download completed.
    DownloadCompleted,
    /// Installation completed; the app is staged for restart.
    InstallCompleted,
    /// The flow failed.
    Errored {
        /// What the person is told ([`UpdateFailure::sentence`]).
        message: String,
    },
    /// The user dismissed the update surface.
    Dismissed,
}

/// Why a check or an install failed, as the person is told it. What the
/// updater itself reported goes to the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFailure {
    /// The update server could not be reached, stopped answering, or answered
    /// with no release.
    Unreachable,
    /// The signature of the update is missing, or is not one Jotra accepts for
    /// that version.
    SignatureRefused,
    /// Anything else that ended a check.
    CheckFailed,
    /// Anything else that ended an install.
    InstallFailed,
}

impl UpdateFailure {
    /// The sentence the window shows, which [`UpdateEvent::Errored`] carries.
    pub fn sentence(self) -> &'static str {
        match self {
            UpdateFailure::Unreachable => "Could not reach the update server.",
            UpdateFailure::SignatureRefused => "The update did not pass its signature check.",
            UpdateFailure::CheckFailed => "Jotra could not check for updates.",
            UpdateFailure::InstallFailed => "The update could not be installed.",
        }
    }
}

/// What a start the person asked for leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Start {
    /// The phase from here on, which the window is shown.
    pub phase: UpdatePhase,
    /// Whether the one who asked does the work. When not, the check or install
    /// already under way answers for it, or the phase admits no start.
    pub runs: bool,
}

/// Error returned when an [`UpdateEvent`] is not valid from the current
/// [`UpdatePhase`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("illegal update transition: '{event}' is not valid from '{from}'")]
pub struct IllegalTransition {
    /// Label of the phase the transition was attempted from.
    pub from: &'static str,
    /// Label of the event that was rejected.
    pub event: &'static str,
}

impl UpdatePhase {
    /// Applies an [`UpdateEvent`], returning the next phase or an
    /// [`IllegalTransition`] if the event is not legal from `self`.
    pub fn apply(&self, event: UpdateEvent) -> Result<UpdatePhase, IllegalTransition> {
        use UpdateEvent as E;
        use UpdatePhase as P;

        let from = self.label();
        let attempted = event.label();

        let next = match (self, event) {
            (
                P::Idle | P::UpToDate | P::Available { .. } | P::Managed { .. } | P::Failed { .. },
                E::CheckStarted,
            ) => P::Checking { silent: false },

            (
                P::Checking { .. },
                E::UpdateFound {
                    version,
                    managed: false,
                },
            ) => P::Available { version },
            (
                P::Checking { .. },
                E::UpdateFound {
                    version,
                    managed: true,
                },
            ) => P::Managed { version },
            (P::Checking { silent: true }, E::NoUpdate | E::Errored { .. }) => P::Idle,
            (P::Checking { silent: false }, E::NoUpdate) => P::UpToDate,

            (P::Available { .. }, E::DownloadStarted { total }) => P::Downloading {
                downloaded: 0,
                total,
            },

            (P::Downloading { .. }, E::DownloadProgressed { downloaded, total }) => {
                P::Downloading { downloaded, total }
            }
            (P::Downloading { .. }, E::DownloadCompleted) => P::Installing,

            (P::Installing, E::InstallCompleted) => P::Ready,

            (
                P::Checking { .. } | P::Available { .. } | P::Downloading { .. } | P::Installing,
                E::Errored { message },
            ) => P::Failed { message },

            (
                P::UpToDate | P::Available { .. } | P::Managed { .. } | P::Failed { .. },
                E::Dismissed,
            ) => P::Idle,
            (P::Ready, E::Dismissed) => P::Ready,

            _ => {
                return Err(IllegalTransition {
                    from,
                    event: attempted,
                })
            }
        };

        Ok(next)
    }

    /// The phase a check nobody asked for moves to, or `None` when it must
    /// not start.
    ///
    /// Only [`UpdatePhase::Idle`] admits one. Every other phase is on screen
    /// or in flight, and a silent check tells the frontend nothing until it
    /// finds an update, so the screen would keep showing a phase the backend
    /// had left.
    pub fn start_silent_check(&self) -> Option<UpdatePhase> {
        match self {
            UpdatePhase::Idle => Some(UpdatePhase::Checking { silent: true }),
            _ => None,
        }
    }

    /// What a check the person asked for leaves. It does not run while a check
    /// or an install is under way, or while an installed update waits for its
    /// restart.
    pub fn start_check(&self) -> Start {
        match self.apply(UpdateEvent::CheckStarted) {
            Ok(phase) => Start { phase, runs: true },
            Err(_) => self.turn_down(),
        }
    }

    /// What an install the person asked for leaves. Only an update on offer is
    /// installed, and the install asks the server for it again first, so it
    /// starts as a check.
    pub fn start_install(&self) -> Start {
        match self {
            UpdatePhase::Available { .. } => Start {
                phase: UpdatePhase::Checking { silent: false },
                runs: true,
            },
            _ => self.turn_down(),
        }
    }

    /// The answer to a start this phase does not admit: the phase as it is. A
    /// silent check is the person's from here on, so its end is shown.
    fn turn_down(&self) -> Start {
        let phase = match self {
            UpdatePhase::Checking { .. } => UpdatePhase::Checking { silent: false },
            showing => showing.clone(),
        };
        Start { phase, runs: false }
    }

    /// Whether the window is told of the move from `before` to this phase: of
    /// every one but a silent check starting, and one ending with nothing to
    /// offer.
    pub fn is_shown_after(&self, before: &UpdatePhase) -> bool {
        use UpdatePhase as P;
        !matches!(
            (before, self),
            (_, P::Checking { silent: true }) | (P::Checking { silent: true }, P::Idle)
        )
    }

    fn label(&self) -> &'static str {
        match self {
            UpdatePhase::Idle => "idle",
            UpdatePhase::Checking { .. } => "checking",
            UpdatePhase::UpToDate => "up_to_date",
            UpdatePhase::Available { .. } => "available",
            UpdatePhase::Managed { .. } => "managed",
            UpdatePhase::Downloading { .. } => "downloading",
            UpdatePhase::Installing => "installing",
            UpdatePhase::Ready => "ready",
            UpdatePhase::Failed { .. } => "failed",
        }
    }
}

impl UpdateEvent {
    fn label(&self) -> &'static str {
        match self {
            UpdateEvent::CheckStarted => "check_started",
            UpdateEvent::UpdateFound { .. } => "update_found",
            UpdateEvent::NoUpdate => "no_update",
            UpdateEvent::DownloadStarted { .. } => "download_started",
            UpdateEvent::DownloadProgressed { .. } => "download_progressed",
            UpdateEvent::DownloadCompleted => "download_completed",
            UpdateEvent::InstallCompleted => "install_completed",
            UpdateEvent::Errored { .. } => "errored",
            UpdateEvent::Dismissed => "dismissed",
        }
    }
}
