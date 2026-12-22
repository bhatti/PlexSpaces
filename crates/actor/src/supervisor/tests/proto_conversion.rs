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

//! Tests of building runtime strategies and restart policies from their proto specs.

use plexspaces_proto::supervision::v1::{
    AdaptiveConfig, ChildSpec as ProtoChildSpec, RestartPolicy as ProtoRestartPolicy,
    SupervisionStrategy as ProtoStrategy, SupervisorSpec,
};

use crate::supervisor::{RestartPolicy, SupervisionStrategy, SupervisorError};

fn spec(strategy: i32) -> SupervisorSpec {
    SupervisorSpec {
        strategy,
        max_restarts: 4,
        ..Default::default()
    }
}

#[test]
fn strategy_defaults_window_to_60_seconds() {
    let strategy =
        SupervisionStrategy::try_from(&spec(ProtoStrategy::SupervisionStrategyOneForAll as i32))
            .unwrap();
    assert!(matches!(
        strategy,
        SupervisionStrategy::OneForAll {
            max_restarts: 4,
            within_seconds: 60
        }
    ));
}

#[test]
fn strategy_uses_configured_window() {
    let mut s = spec(ProtoStrategy::SupervisionStrategyRestForOne as i32);
    s.max_restart_window = Some(prost_types::Duration {
        seconds: 7,
        nanos: 0,
    });
    assert!(matches!(
        SupervisionStrategy::try_from(&s).unwrap(),
        SupervisionStrategy::RestForOne {
            max_restarts: 4,
            within_seconds: 7
        }
    ));
}

#[test]
fn unspecified_and_simple_one_for_one_map_to_one_for_one() {
    for raw in [
        ProtoStrategy::SupervisionStrategyUnspecified,
        ProtoStrategy::SupervisionStrategySimpleOneForOne,
    ] {
        assert!(matches!(
            SupervisionStrategy::try_from(&spec(raw as i32)).unwrap(),
            SupervisionStrategy::OneForOne { .. }
        ));
    }
}

#[test]
fn adaptive_reads_learning_rate_with_default() {
    let adaptive = ProtoStrategy::SupervisionStrategyAdaptive as i32;
    let SupervisionStrategy::Adaptive { learning_rate, .. } =
        SupervisionStrategy::try_from(&spec(adaptive)).unwrap()
    else {
        panic!("expected Adaptive");
    };
    assert_eq!(learning_rate, 0.1);

    let mut s = spec(adaptive);
    s.adaptive = Some(AdaptiveConfig {
        learning_rate: 0.5,
        ..Default::default()
    });
    let SupervisionStrategy::Adaptive { learning_rate, .. } =
        SupervisionStrategy::try_from(&s).unwrap()
    else {
        panic!("expected Adaptive");
    };
    assert_eq!(learning_rate, 0.5);
}

#[test]
fn unknown_strategy_is_a_config_error() {
    assert!(matches!(
        SupervisionStrategy::try_from(&spec(999)),
        Err(SupervisorError::ConfigError(_))
    ));
}

fn child(restart: ProtoRestartPolicy) -> ProtoChildSpec {
    ProtoChildSpec {
        restart: restart as i32,
        ..Default::default()
    }
}

#[test]
fn restart_policy_maps_simple_variants() {
    for (proto, expected) in [
        (ProtoRestartPolicy::RestartPolicyUnspecified, "Permanent"),
        (ProtoRestartPolicy::RestartPolicyPermanent, "Permanent"),
        (ProtoRestartPolicy::RestartPolicyTransient, "Transient"),
        (ProtoRestartPolicy::RestartPolicyTemporary, "Temporary"),
    ] {
        let policy = RestartPolicy::try_from(&child(proto)).unwrap();
        assert_eq!(format!("{policy:?}"), expected);
    }
}

#[test]
fn restart_policy_backoff_defaults_when_unconfigured() {
    let policy =
        RestartPolicy::try_from(&child(ProtoRestartPolicy::RestartPolicyExponentialBackoff))
            .unwrap();
    assert!(matches!(
        policy,
        RestartPolicy::ExponentialBackoff {
            initial_delay_ms: 100,
            max_delay_ms: 30_000,
            factor
        } if factor == 2.0
    ));
}

#[test]
fn restart_policy_backoff_uses_configured_values() {
    let mut c = child(ProtoRestartPolicy::RestartPolicyExponentialBackoff);
    c.exponential_backoff = Some(plexspaces_proto::common::v1::RetryPolicy {
        initial_delay: Some(prost_types::Duration {
            seconds: 2,
            nanos: 500_000_000,
        }),
        max_delay: Some(prost_types::Duration {
            seconds: 60,
            nanos: 0,
        }),
        backoff_multiplier: 3.0,
        ..Default::default()
    });
    assert!(matches!(
        RestartPolicy::try_from(&c).unwrap(),
        RestartPolicy::ExponentialBackoff {
            initial_delay_ms: 2_500,
            max_delay_ms: 60_000,
            factor
        } if factor == 3.0
    ));
}

#[test]
fn unknown_restart_policy_is_a_config_error() {
    let mut c = child(ProtoRestartPolicy::RestartPolicyPermanent);
    c.restart = 999;
    assert!(matches!(
        RestartPolicy::try_from(&c),
        Err(SupervisorError::ConfigError(_))
    ));
}

#[test]
fn restart_policy_to_proto_keeps_kind() {
    assert_eq!(
        RestartPolicy::Transient.to_proto(),
        ProtoRestartPolicy::RestartPolicyTransient
    );
    assert_eq!(
        RestartPolicy::ExponentialBackoff {
            initial_delay_ms: 1,
            max_delay_ms: 2,
            factor: 2.0
        }
        .to_proto(),
        ProtoRestartPolicy::RestartPolicyExponentialBackoff
    );
}

#[test]
fn a_restart_window_outside_one_second_to_one_hour_is_refused() {
    for seconds in [0, -5, 3601] {
        let mut s = spec(ProtoStrategy::SupervisionStrategyOneForOne as i32);
        s.max_restart_window = Some(prost_types::Duration { seconds, nanos: 0 });
        assert!(
            matches!(
                SupervisionStrategy::try_from(&s),
                Err(SupervisorError::ConfigError(_))
            ),
            "{seconds}"
        );
    }
}

#[test]
fn a_backoff_with_a_bad_duration_or_multiplier_is_refused() {
    use plexspaces_proto::common::v1::RetryPolicy as ExponentialBackoff;
    let child = |backoff: ExponentialBackoff| ProtoChildSpec {
        restart: ProtoRestartPolicy::RestartPolicyExponentialBackoff as i32,
        exponential_backoff: Some(backoff),
        ..Default::default()
    };
    let negative = prost_types::Duration {
        seconds: -1,
        nanos: 0,
    };
    let huge = prost_types::Duration {
        seconds: i64::MAX,
        nanos: 0,
    };
    let cases = [
        ExponentialBackoff {
            initial_delay: Some(negative),
            ..Default::default()
        },
        ExponentialBackoff {
            max_delay: Some(huge),
            ..Default::default()
        },
        ExponentialBackoff {
            backoff_multiplier: f64::NAN,
            ..Default::default()
        },
        ExponentialBackoff {
            backoff_multiplier: 0.5,
            ..Default::default()
        },
    ];
    for backoff in cases {
        assert!(matches!(
            RestartPolicy::try_from(&child(backoff)),
            Err(SupervisorError::ConfigError(_))
        ));
    }
    // An unset (0) multiplier takes the default
    let unset = ExponentialBackoff::default();
    assert!(matches!(
        RestartPolicy::try_from(&child(unset)).unwrap(),
        RestartPolicy::ExponentialBackoff { factor, .. } if factor == 2.0
    ));
}
