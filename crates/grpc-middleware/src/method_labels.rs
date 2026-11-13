// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Bounded `(service, method)` metric labels derived from gRPC paths.
//!
//! The method path comes from the client, so using it verbatim as a Prometheus label would let
//! a caller create unbounded time series. [`MethodLabels`] admits at most
//! [`MAX_METRIC_LABELS`] distinct pairs and folds every further pair into `other`.

use std::collections::HashSet;
use std::sync::Mutex;

/// Maximum number of distinct `(service, method)` label pairs that are tracked individually.
pub const MAX_METRIC_LABELS: usize = 512;

/// Label value for paths that are not of the form `/service/method`.
const UNKNOWN: &str = "unknown";
/// Label value for pairs seen after the cap was reached.
const OTHER: &str = "other";

/// Thread-safe mapping from gRPC method paths to a bounded set of metric label pairs.
#[derive(Debug, Default)]
pub struct MethodLabels {
    seen: Mutex<HashSet<(String, String)>>,
}

impl MethodLabels {
    /// Creates an empty label registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the `(service, method)` labels for a gRPC path such as
    /// `/plexspaces.actor.v1.ActorService/SpawnActor`.
    ///
    /// The service is reduced to its last dotted segment. Malformed paths map to
    /// `("unknown", "unknown")`; once [`MAX_METRIC_LABELS`] distinct pairs are known, new pairs
    /// map to `("other", "other")`.
    pub fn labels(&self, path: &str) -> (String, String) {
        let Some((service, method)) = Self::parse(path) else {
            return (UNKNOWN.to_string(), UNKNOWN.to_string());
        };
        let pair = (service.to_string(), method.to_string());
        // A poisoned lock only means another thread panicked mid-insert; the set is still valid.
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.contains(&pair) {
            return pair;
        }
        if seen.len() >= MAX_METRIC_LABELS {
            return (OTHER.to_string(), OTHER.to_string());
        }
        seen.insert(pair.clone());
        pair
    }

    fn parse(path: &str) -> Option<(&str, &str)> {
        let rest = path.strip_prefix('/')?;
        let (service_path, method) = rest.split_once('/')?;
        let service = service_path.rsplit('.').next().unwrap_or(service_path);
        if service.is_empty() || method.is_empty() || method.contains('/') {
            return None;
        }
        Some((service, method))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn parses_qualified_and_plain_paths() {
        let l = MethodLabels::new();
        assert_eq!(
            l.labels("/plexspaces.actor.v1.ActorService/SpawnActor"),
            ("ActorService".to_string(), "SpawnActor".to_string())
        );
        assert_eq!(
            l.labels("/ActorService/SpawnActor"),
            ("ActorService".to_string(), "SpawnActor".to_string())
        );
    }

    #[test]
    fn malformed_paths_are_unknown() {
        let l = MethodLabels::new();
        for p in ["", "/", "NoSlash", "/svc", "/svc/", "//m", "/a/b/c"] {
            assert_eq!(l.labels(p), ("unknown".to_string(), "unknown".to_string()), "{p}");
        }
    }

    #[test]
    fn overflow_goes_to_other_but_known_pairs_stay() {
        let l = MethodLabels::new();
        for i in 0..MAX_METRIC_LABELS {
            let (s, _) = l.labels(&format!("/Svc/M{i}"));
            assert_eq!(s, "Svc");
        }
        assert_eq!(l.labels("/Svc/New"), ("other".to_string(), "other".to_string()));
        assert_eq!(l.labels("/Svc/M0"), ("Svc".to_string(), "M0".to_string()));
        assert_eq!(l.seen.lock().unwrap().len(), MAX_METRIC_LABELS);
    }

    #[test]
    fn concurrent_use_never_exceeds_cap() {
        let l = Arc::new(MethodLabels::new());
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let l = l.clone();
                std::thread::spawn(move || {
                    for i in 0..300 {
                        l.labels(&format!("/S{t}/M{i}"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(l.seen.lock().unwrap().len(), MAX_METRIC_LABELS);
    }
}
