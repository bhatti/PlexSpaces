// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Runs in its own process because the `metrics` recorder is process-global: the application's
//! recorder is installed first, as an embedding application would do.

use metrics_util::debugging::DebuggingRecorder;
use plexspaces_actor::ServiceInitError;
use plexspaces_proto::node::v1::{MetricsConfig, ServiceInitErrorCode};
use plexspaces_services::metrics_service::install_metrics_recorder;

#[test]
fn a_foreign_recorder_is_reported_not_panicked_over() {
    DebuggingRecorder::new()
        .install()
        .expect("first recorder in this process");

    let refused = match install_metrics_recorder(&MetricsConfig::default()) {
        Err(e) => e,
        Ok(_) => panic!("a foreign recorder must be refused"),
    };
    assert!(matches!(
        refused,
        ServiceInitError::MetricsRecorderUnavailable(_)
    ));
    assert_eq!(
        refused.code(),
        ServiceInitErrorCode::ServiceInitErrorMetricsRecorderUnavailable
    );
    assert!(
        refused.to_string().contains("external_recorder"),
        "the error names the setting that resolves it: {refused}"
    );

    let external = MetricsConfig {
        external_recorder: true,
        ..Default::default()
    };
    assert!(matches!(install_metrics_recorder(&external), Ok(None)));
}
