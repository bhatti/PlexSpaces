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

//! Bounded `(tenant_id, namespace)` metric labels.
//!
//! The tenant and namespace of a request are caller input, so using them directly as metric
//! labels lets a caller mint series by choosing names. [`BoundedScopes`] hands out per-scope
//! values (metric handles, label pairs) only for scopes that were *admitted* by trusted code
//! (an actor registering, a group being created, an application starting), at most
//! [`MAX_METRIC_SCOPES`] of them and at most [`MAX_SCOPES_PER_TENANT`] per tenant, so one tenant
//! cannot crowd the others out; every other scope shares one [`OTHER_SCOPE_LABEL`] value. The
//! label cardinality of a series family is therefore bounded by the caps, whatever callers send.
//!
//! Admitted scopes are never evicted: the Prometheus exporter keeps the series of a scope for the
//! life of the process, so evicting a scope would free a slot in this set without freeing its
//! series and the bound would no longer hold.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

/// Most scopes that get their own series; later scopes are counted under `other`.
pub const MAX_METRIC_SCOPES: usize = 2048;

/// Most scopes of one tenant that get their own series.
pub const MAX_SCOPES_PER_TENANT: usize = 64;

/// Label value of the shared scope that counts traffic of scopes without their own series.
/// Tenants and namespaces equal to it are never admitted, so a real scope cannot collide with it.
pub const OTHER_SCOPE_LABEL: &str = "__other__";

/// The label values of one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeLabels {
    /// Value of the `tenant_id` label.
    pub tenant_id: String,
    /// Value of the `namespace` label.
    pub namespace: String,
}

impl ScopeLabels {
    /// The labels of `namespace` in `tenant_id`.
    pub fn new(tenant_id: &str, namespace: &str) -> Self {
        Self {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
        }
    }
}

/// Per-scope values for admitted scopes, and one shared value for all the others.
pub struct BoundedScopes<T> {
    make: fn(&str, &str) -> T,
    scopes: RwLock<Scopes<T>>,
    other: OnceLock<Arc<T>>,
}

struct Scopes<T> {
    by_scope: HashMap<String, HashMap<String, Arc<T>>>,
    count: usize,
}

impl<T> BoundedScopes<T> {
    /// A set that builds the value of a scope with `make(tenant_id, namespace)`.
    pub fn new(make: fn(&str, &str) -> T) -> Self {
        Self {
            make,
            scopes: RwLock::new(Scopes {
                by_scope: HashMap::new(),
                count: 0,
            }),
            other: OnceLock::new(),
        }
    }

    /// The value of `namespace` in `tenant_id`: its own if the scope was admitted, else the
    /// shared `other` value. A lookup never admits a scope.
    pub fn get(&self, tenant_id: &str, namespace: &str) -> Arc<T> {
        let known = self
            .scopes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_scope
            .get(tenant_id)
            .and_then(|namespaces| namespaces.get(namespace))
            .cloned();
        known.unwrap_or_else(|| self.other())
    }

    /// Gives a scope its own value. Call it where trusted code establishes the scope; a scope
    /// beyond [`MAX_METRIC_SCOPES`] (or its tenant's [`MAX_SCOPES_PER_TENANT`]), or one that
    /// is named [`OTHER_SCOPE_LABEL`], stays under the shared `other` value.
    pub fn admit(&self, tenant_id: &str, namespace: &str) {
        if tenant_id == OTHER_SCOPE_LABEL || namespace == OTHER_SCOPE_LABEL {
            return;
        }
        let known = self
            .scopes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_scope
            .get(tenant_id)
            .is_some_and(|namespaces| namespaces.contains_key(namespace));
        if known {
            return;
        }
        let mut scopes = self
            .scopes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if scopes.count >= MAX_METRIC_SCOPES {
            return;
        }
        // Caps are checked before `make` runs and before the tenant gets a map entry, so a
        // rejected scope neither builds a value nor grows the tenant map.
        let tenant_len = scopes.by_scope.get(tenant_id).map_or(0, HashMap::len);
        let already = scopes
            .by_scope
            .get(tenant_id)
            .is_some_and(|namespaces| namespaces.contains_key(namespace));
        if already || tenant_len >= MAX_SCOPES_PER_TENANT {
            return;
        }
        let value = Arc::new((self.make)(tenant_id, namespace));
        scopes
            .by_scope
            .entry(tenant_id.to_string())
            .or_default()
            .insert(namespace.to_string(), value);
        scopes.count += 1;
    }

    /// Admits the scope and returns its value (the `other` value when the cap is reached).
    pub fn admit_and_get(&self, tenant_id: &str, namespace: &str) -> Arc<T> {
        self.admit(tenant_id, namespace);
        self.get(tenant_id, namespace)
    }

    fn other(&self) -> Arc<T> {
        Arc::clone(
            self.other
                .get_or_init(|| Arc::new((self.make)(OTHER_SCOPE_LABEL, OTHER_SCOPE_LABEL))),
        )
    }

    /// Number of admitted scopes.
    pub fn admitted(&self) -> usize {
        self.scopes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels() -> BoundedScopes<ScopeLabels> {
        BoundedScopes::new(ScopeLabels::new)
    }

    #[test]
    fn an_admitted_scope_resolves_to_one_shared_value() {
        let scopes = labels();
        scopes.admit("t1", "ns");
        scopes.admit("t2", "ns");

        assert!(Arc::ptr_eq(
            &scopes.get("t1", "ns"),
            &scopes.get("t1", "ns")
        ));
        assert!(!Arc::ptr_eq(
            &scopes.get("t1", "ns"),
            &scopes.get("t2", "ns")
        ));
        assert_eq!(*scopes.get("t1", "ns"), ScopeLabels::new("t1", "ns"));
    }

    #[test]
    fn unknown_scopes_share_the_other_value_and_are_never_admitted_by_a_lookup() {
        let scopes = labels();
        scopes.admit("t1", "real");

        let first = scopes.get("t1", "made-up-1");
        let second = scopes.get("t9", "made-up-2");

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(
            *first,
            ScopeLabels::new(OTHER_SCOPE_LABEL, OTHER_SCOPE_LABEL)
        );
        assert_eq!(scopes.admitted(), 1);
    }

    #[test]
    fn the_number_of_admitted_scopes_is_bounded() {
        let scopes = labels();
        let tenants = MAX_METRIC_SCOPES / MAX_SCOPES_PER_TENANT;
        for tenant in 0..tenants + 1 {
            for n in 0..MAX_SCOPES_PER_TENANT {
                scopes.admit(&format!("t{tenant}"), &format!("ns-{n}"));
            }
        }

        assert_eq!(scopes.admitted(), MAX_METRIC_SCOPES);
        let beyond = scopes.admit_and_get(&format!("t{tenants}"), "ns-0");
        assert_eq!(beyond.namespace, OTHER_SCOPE_LABEL);
    }

    #[test]
    fn one_tenant_cannot_crowd_out_the_others() {
        let scopes = labels();
        for n in 0..MAX_METRIC_SCOPES {
            scopes.admit("greedy", &format!("ns-{n}"));
        }

        assert_eq!(scopes.admitted(), MAX_SCOPES_PER_TENANT);
        assert_eq!(
            *scopes.admit_and_get("greedy", "late"),
            ScopeLabels::new(OTHER_SCOPE_LABEL, OTHER_SCOPE_LABEL)
        );
        assert_eq!(
            *scopes.admit_and_get("honest", "ns"),
            ScopeLabels::new("honest", "ns")
        );
    }

    #[test]
    fn a_rejected_scope_builds_no_value() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static MADE: AtomicUsize = AtomicUsize::new(0);
        fn counting(tenant: &str, namespace: &str) -> ScopeLabels {
            MADE.fetch_add(1, Ordering::SeqCst);
            ScopeLabels::new(tenant, namespace)
        }
        let scopes = BoundedScopes::new(counting);
        for n in 0..MAX_SCOPES_PER_TENANT {
            scopes.admit("t", &format!("ns-{n}"));
        }
        let built = MADE.load(Ordering::SeqCst);

        scopes.admit("t", "one-too-many");
        scopes.admit("t", "ns-0");

        assert_eq!(MADE.load(Ordering::SeqCst), built);
        assert_eq!(scopes.admitted(), MAX_SCOPES_PER_TENANT);
    }

    #[test]
    fn concurrent_admissions_never_exceed_the_caps_and_admit_a_scope_once() {
        const THREADS: usize = 8;
        let scopes = labels();
        // Twice as many scopes as the global cap allows, every thread racing over all of them,
        // plus one scope every thread admits.
        let tenants = 2 * MAX_METRIC_SCOPES / MAX_SCOPES_PER_TENANT;
        let start = std::sync::Barrier::new(THREADS);
        std::thread::scope(|threads| {
            for _ in 0..THREADS {
                threads.spawn(|| {
                    start.wait();
                    scopes.admit("shared", "ns");
                    for tenant in 0..tenants {
                        for n in 0..MAX_SCOPES_PER_TENANT {
                            scopes.admit(&format!("t{tenant}"), &format!("ns-{n}"));
                        }
                    }
                });
            }
        });

        assert_eq!(
            scopes.admitted(),
            MAX_METRIC_SCOPES,
            "the global cap holds under contention"
        );
        let per_tenant_admitted = (0..tenants)
            .map(|tenant| {
                (0..MAX_SCOPES_PER_TENANT)
                    .filter(|n| {
                        scopes
                            .get(&format!("t{tenant}"), &format!("ns-{n}"))
                            .tenant_id
                            != OTHER_SCOPE_LABEL
                    })
                    .count()
            })
            .collect::<Vec<_>>();
        assert!(per_tenant_admitted
            .iter()
            .all(|admitted| *admitted <= MAX_SCOPES_PER_TENANT));
        assert_eq!(
            per_tenant_admitted.iter().sum::<usize>()
                + usize::from(scopes.get("shared", "ns").tenant_id == "shared"),
            MAX_METRIC_SCOPES,
            "every admitted scope is counted exactly once"
        );
    }

    #[test]
    fn empty_and_very_long_names_are_ordinary_scopes() {
        let scopes = labels();
        let long = "n".repeat(1 << 16);
        let long_prefix = &long[..long.len() - 1];

        scopes.admit("", "");
        scopes.admit(&long, &long);

        assert_eq!(*scopes.get("", ""), ScopeLabels::new("", ""));
        assert_eq!(*scopes.get(&long, &long), ScopeLabels::new(&long, &long));
        assert_eq!(
            scopes.get(long_prefix, long_prefix).tenant_id,
            OTHER_SCOPE_LABEL,
            "a long name is kept whole, not truncated into a neighbour"
        );
        assert_eq!(scopes.admitted(), 2);
    }

    #[test]
    fn a_scope_named_like_the_shared_value_is_never_admitted() {
        let scopes = labels();
        scopes.admit(OTHER_SCOPE_LABEL, "ns");
        scopes.admit("t1", OTHER_SCOPE_LABEL);

        assert_eq!(scopes.admitted(), 0);
    }
}
