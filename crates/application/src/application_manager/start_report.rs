// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! The result of a batch start: one typed outcome per application, grouped by dependency group.
//!
//! Design decision: a batch start reports per application instead of returning one error,
//! because the batch is not all-or-nothing: each dependency group (applications linked by
//! dependency edges) starts or rolls back on its own, so some groups can succeed while another
//! fails. A single `start(name)` keeps returning its own error ([`StartReport::into_single_result`]).
//! Rejected alternative: one error for the batch, which cannot say that the healthy groups
//! started.

use crate::ApplicationError;

/// What happened to one application of a batch start.
#[derive(Debug)]
pub enum StartOutcome {
    /// This call started it.
    Started,
    /// It was already running (started earlier or by a concurrent start); left alone.
    SkippedRunning,
    /// Its start failed, timed out or was cancelled; it was cleaned up and is `Failed`.
    Failed(ApplicationError),
    /// This call started it and then stopped it again because another application of its group
    /// failed.
    RolledBack,
    /// This call started it, but stopping it again failed, timed out, was refused because a
    /// dependent of another batch is up, or was not tried because the rollback budget ran out:
    /// it may still be running. The text is the reason.
    RollbackFailed(String),
    /// It was not started.
    NotAttempted(NotAttempted),
}

/// Why an application of a batch was not started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotAttempted {
    /// Its dependency group is invalid (a dependency cycle, a dependency that is not
    /// registered, a target that is not registered); the group's `invalid` error names it.
    InvalidGroup,
    /// An application of its group failed to start before its turn.
    GroupFailed {
        /// The application that failed.
        failed: String,
    },
    /// The node is shutting down.
    ShuttingDown,
}

/// One application of a batch and what happened to it.
#[derive(Debug)]
pub struct AppStart {
    /// Tenant the application is registered under.
    pub tenant_id: String,
    /// Application name.
    pub name: String,
    /// What happened.
    pub outcome: StartOutcome,
}

/// One dependency group: the applications linked by dependency edges, in start order (a
/// dependency before its dependents; applications that were already running included).
#[derive(Debug, Default)]
pub struct GroupReport {
    /// The applications of the group.
    pub apps: Vec<AppStart>,
    /// Set when the group could not be ordered (cycle, missing dependency, unknown target):
    /// every application of the group is `NotAttempted(InvalidGroup)`.
    pub invalid: Option<ApplicationError>,
}

/// The result of `ApplicationManagerImpl::start_many`.
#[derive(Debug, Default)]
pub struct StartReport {
    /// The dependency groups that finished, in the order of their first requested application.
    pub groups: Vec<GroupReport>,
    /// Set when the batch ended abnormally (an application or the batch code panicked): what
    /// the unfinished group had started was rolled back, the groups before it are in `groups`,
    /// and the applications of the unfinished group and of later groups have no entry. The text
    /// says what was rolled back.
    pub abnormal: Option<String>,
}

impl StartReport {
    /// Every application of every group, in report order.
    pub fn apps(&self) -> impl Iterator<Item = &AppStart> {
        self.groups.iter().flat_map(|group| group.apps.iter())
    }

    /// Whether every requested application is running afterwards: nothing failed, was rolled
    /// back, or was left unattempted.
    pub fn is_success(&self) -> bool {
        self.abnormal.is_none()
            && self.groups.iter().all(|group| {
                group.invalid.is_none()
                    && group.apps.iter().all(|app| {
                        matches!(
                            app.outcome,
                            StartOutcome::Started | StartOutcome::SkippedRunning
                        )
                    })
            })
    }

    /// The report of a start of one requested application, as the error `start` returns.
    ///
    /// An invalid group returns its error. When the failing application was the only one to
    /// start, its own error is returned; otherwise `StartAborted` names it, with the
    /// applications rolled back (last started first) and those that could not be.
    pub(super) fn into_single_result(self) -> Result<(), ApplicationError> {
        if let Some(message) = self.abnormal {
            return Err(ApplicationError::LifecycleTaskFailed(message));
        }
        let Some(group) = self.groups.into_iter().next() else {
            return Ok(());
        };
        if let Some(invalid) = group.invalid {
            return Err(invalid);
        }
        // Applications this start actually tried: not the ones left running or left unattempted.
        let planned = group
            .apps
            .iter()
            .filter(|app| {
                matches!(
                    app.outcome,
                    StartOutcome::Started
                        | StartOutcome::Failed(_)
                        | StartOutcome::RolledBack
                        | StartOutcome::RollbackFailed(_)
                )
            })
            .count();
        let (mut rolled_back, mut rollback_failed) = (Vec::new(), Vec::new());
        for app in group.apps.iter().rev() {
            match app.outcome {
                StartOutcome::RolledBack => rolled_back.push(app.name.clone()),
                StartOutcome::RollbackFailed(_) => rollback_failed.push(app.name.clone()),
                _ => {}
            }
        }
        if group.apps.iter().any(|app| {
            matches!(
                app.outcome,
                StartOutcome::NotAttempted(NotAttempted::ShuttingDown)
            )
        }) {
            return Err(ApplicationError::ShuttingDown);
        }
        for app in group.apps {
            if let StartOutcome::Failed(cause) = app.outcome {
                return Err(if planned == 1 {
                    cause
                } else {
                    ApplicationError::StartAborted {
                        application: app.name,
                        cause: Box::new(cause),
                        rolled_back,
                        rollback_failed,
                    }
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, outcome: StartOutcome) -> AppStart {
        AppStart {
            tenant_id: "t".to_string(),
            name: name.to_string(),
            outcome,
        }
    }

    fn failure() -> ApplicationError {
        ApplicationError::StartupFailed("refused".to_string())
    }

    fn report(apps: Vec<AppStart>) -> StartReport {
        StartReport {
            groups: vec![GroupReport {
                apps,
                invalid: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_report_of_started_and_running_applications_is_a_success() {
        let report = report(vec![
            app("db", StartOutcome::SkippedRunning),
            app("web", StartOutcome::Started),
        ]);
        assert!(report.is_success());
        assert!(report.into_single_result().is_ok());
    }

    #[test]
    fn one_failed_group_makes_the_report_unsuccessful_whatever_the_others_did() {
        let report = StartReport {
            groups: vec![
                GroupReport {
                    apps: vec![app("a", StartOutcome::Started)],
                    invalid: None,
                },
                GroupReport {
                    apps: vec![app("b", StartOutcome::Failed(failure()))],
                    invalid: None,
                },
            ],
            ..Default::default()
        };
        assert!(!report.is_success());
        assert_eq!(report.apps().count(), 2);
    }

    /// The dependent was never tried, so a failing first dependency is the only application
    /// that started: its own error comes back, not `StartAborted`.
    #[test]
    fn a_dependency_that_fails_first_returns_its_own_error_whatever_waited_behind_it() {
        let report = report(vec![
            app("db", StartOutcome::Failed(failure())),
            app(
                "web",
                StartOutcome::NotAttempted(NotAttempted::GroupFailed {
                    failed: "db".to_string(),
                }),
            ),
        ]);
        assert!(matches!(
            report.into_single_result(),
            Err(ApplicationError::StartupFailed(_))
        ));
    }

    #[test]
    fn an_abnormal_batch_is_not_a_success_and_its_single_result_is_an_error() {
        let report = StartReport {
            groups: vec![GroupReport {
                apps: vec![app("a", StartOutcome::Started)],
                invalid: None,
            }],
            abnormal: Some("panicked".to_string()),
        };
        assert!(!report.is_success());
        assert!(
            matches!(report.into_single_result(), Err(ApplicationError::LifecycleTaskFailed(message)) if message == "panicked")
        );
    }

    #[test]
    fn a_failure_of_the_only_application_returns_its_own_error() {
        let report = report(vec![app("only", StartOutcome::Failed(failure()))]);
        assert!(matches!(
            report.into_single_result(),
            Err(ApplicationError::StartupFailed(_))
        ));
    }

    #[test]
    fn a_failure_after_other_applications_started_names_it_and_lists_the_rollback_newest_first() {
        let report = report(vec![
            app("x", StartOutcome::RolledBack),
            app("y", StartOutcome::RolledBack),
            app("z", StartOutcome::RollbackFailed("busy".to_string())),
            app("top", StartOutcome::Failed(failure())),
        ]);
        match report.into_single_result() {
            Err(ApplicationError::StartAborted {
                application,
                rolled_back,
                rollback_failed,
                ..
            }) => {
                assert_eq!(application, "top");
                assert_eq!(rolled_back, ["y", "x"]);
                assert_eq!(rollback_failed, ["z"]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_invalid_group_returns_its_error() {
        let report = StartReport {
            groups: vec![GroupReport {
                apps: vec![app(
                    "a",
                    StartOutcome::NotAttempted(NotAttempted::InvalidGroup),
                )],
                invalid: Some(ApplicationError::DependencyCycle(vec![
                    "a".into(),
                    "a".into(),
                ])),
            }],
            ..Default::default()
        };
        assert!(matches!(
            report.into_single_result(),
            Err(ApplicationError::DependencyCycle(_))
        ));
    }
}
