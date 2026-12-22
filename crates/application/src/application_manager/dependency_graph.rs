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

//! Ordering of applications by their declared dependencies.
//!
//! One depth-first walk, [`post_order`], serves both directions. Walked along the edges "depends
//! on" it yields a start order (dependencies first) and finds cycles; walked along the edges "is
//! depended on by" it yields a stop order (dependents first).
//!
//! Design decision: a single iterative walk with an explicit stack and a path set, generic over
//! the item type, with no knowledge of tenants, states or locks. The caller supplies the edges
//! (resolved inside the caller's tenant) and decides what a missing item or a cycle means.
//! Rejected alternatives: Kahn's algorithm over the whole table (touches every application of
//! every tenant for each start, and yields an arbitrary order among independent applications,
//! whereas the walk visits roots and edges in the order given, so the result is deterministic
//! and follows the caller's preference); a recursive walk (stack depth would follow the longest
//! dependency chain).

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::hash::Hash;

/// Why [`post_order`] could not order its roots.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OrderError<K> {
    /// The walk met an item it was still expanding. The path starts at the first occurrence of
    /// the repeated item and ends with the item again.
    Cycle(Vec<K>),
    /// `target` is not known to the caller; `from` is the item whose edge named it, `None` for
    /// a root.
    Unknown { from: Option<K>, target: K },
}

/// An item whose edges are being walked.
struct Frame<K> {
    item: K,
    edges: Vec<K>,
    next: usize,
}

/// The roots and everything reachable from them along `edges`, each item after every item it
/// has an edge to (post-order). Roots and edges are visited in the order given, an item appears
/// once, and a root that was reached from an earlier root is not repeated.
///
/// `edges` returns the items an item points to, or `None` if the item is unknown.
pub(super) fn post_order<K, F>(roots: &[K], edges: F) -> Result<Vec<K>, OrderError<K>>
where
    K: Clone + Eq + Hash,
    F: Fn(&K) -> Option<Vec<K>>,
{
    let mut order = Vec::new();
    let mut done: HashSet<K> = HashSet::new();
    let mut expanding: HashSet<K> = HashSet::new();
    let mut stack: Vec<Frame<K>> = Vec::new();

    for root in roots {
        if done.contains(root) {
            continue;
        }
        let root_edges = edges(root).ok_or_else(|| OrderError::Unknown {
            from: None,
            target: root.clone(),
        })?;
        expanding.insert(root.clone());
        stack.push(Frame {
            item: root.clone(),
            edges: root_edges,
            next: 0,
        });

        while let Some(frame) = stack.last_mut() {
            let Some(target) = frame.edges.get(frame.next).cloned() else {
                if let Some(finished) = stack.pop() {
                    expanding.remove(&finished.item);
                    done.insert(finished.item.clone());
                    order.push(finished.item);
                }
                continue;
            };
            frame.next += 1;
            let from = frame.item.clone();
            if done.contains(&target) {
                continue;
            }
            if expanding.contains(&target) {
                return Err(OrderError::Cycle(cycle_path(&stack, target)));
            }
            let target_edges = edges(&target).ok_or_else(|| OrderError::Unknown {
                from: Some(from),
                target: target.clone(),
            })?;
            expanding.insert(target.clone());
            stack.push(Frame {
                item: target,
                edges: target_edges,
                next: 0,
            });
        }
    }
    Ok(order)
}

/// The items on the stack from the first occurrence of `repeated` to the top, then `repeated`.
fn cycle_path<K: Clone + PartialEq>(stack: &[Frame<K>], repeated: K) -> Vec<K> {
    let start = stack
        .iter()
        .position(|frame| frame.item == repeated)
        .unwrap_or(0);
    stack[start..]
        .iter()
        .map(|frame| frame.item.clone())
        .chain(std::iter::once(repeated))
        .collect()
}

/// Roots that are linked, directly or through shared items, and everything reachable from them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Group<K> {
    /// The roots of the group, in the order given.
    pub(super) roots: Vec<K>,
    /// Every item of the group in discovery order: the roots, what they point to, and items
    /// `edges` does not know (an unknown target belongs to the group that points to it).
    pub(super) members: Vec<K>,
}

/// Union-find over interned items.
struct Components<K> {
    index: HashMap<K, usize>,
    items: Vec<K>,
    parent: Vec<usize>,
}

impl<K: Clone + Eq + Hash> Components<K> {
    /// The index of `item` and whether it was new.
    fn intern(&mut self, item: &K) -> (usize, bool) {
        if let Some(&known) = self.index.get(item) {
            return (known, false);
        }
        let id = self.items.len();
        self.index.insert(item.clone(), id);
        self.items.push(item.clone());
        self.parent.push(id);
        (id, true)
    }

    fn find(&mut self, mut id: usize) -> usize {
        while self.parent[id] != id {
            self.parent[id] = self.parent[self.parent[id]];
            id = self.parent[id];
        }
        id
    }

    fn union(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            self.parent[b] = a;
        }
    }
}

/// Splits `roots` into groups: roots whose edges lead to a common item, however far, are one
/// group, and an item belongs to exactly one group. Groups are ordered by their first root.
/// Items `edges` does not know are members of the group that points to them, so a group with a
/// missing item can be told apart from the healthy ones.
///
/// Design decision: groups come from the union of the edges that exist, not from validating the
/// whole batch at once, so one bad group (a cycle, a missing item) does not stop the others.
pub(super) fn connected_groups<K, F>(roots: &[K], edges: F) -> Vec<Group<K>>
where
    K: Clone + Eq + Hash,
    F: Fn(&K) -> Option<Vec<K>>,
{
    let mut parts = Components {
        index: HashMap::new(),
        items: Vec::new(),
        parent: Vec::new(),
    };
    for root in roots {
        let (start, is_new) = parts.intern(root);
        let mut pending = if is_new { vec![start] } else { Vec::new() };
        while let Some(id) = pending.pop() {
            let Some(targets) = edges(&parts.items[id].clone()) else {
                continue;
            };
            for target in targets {
                let (target_id, is_new) = parts.intern(&target);
                parts.union(id, target_id);
                if is_new {
                    pending.push(target_id);
                }
            }
        }
    }

    let mut group_of: HashMap<usize, usize> = HashMap::new();
    let mut groups: Vec<Group<K>> = Vec::new();
    let mut seen_roots: HashSet<&K> = HashSet::new();
    for root in roots {
        let rep = parts.find(parts.index[root]);
        let slot = *group_of.entry(rep).or_insert_with(|| {
            groups.push(Group {
                roots: Vec::new(),
                members: Vec::new(),
            });
            groups.len() - 1
        });
        if seen_roots.insert(root) {
            groups[slot].roots.push(root.clone());
        }
    }
    for id in 0..parts.items.len() {
        let rep = parts.find(id);
        if let Some(&slot) = group_of.get(&rep) {
            groups[slot].members.push(parts.items[id].clone());
        }
    }
    groups
}

/// The roots and all their transitive dependents, every item before the items it depends on.
/// `dependents` maps an item to the items that directly depend on it; an item it lacks has none.
///
/// A cycle among dependents cannot arise: a start refuses a dependency cycle, so applications
/// of a cycle are never running together. Should one reach this function anyway, shutdown must
/// still make progress, so it logs the cycle and returns the roots as given instead of failing.
pub(super) fn dependents_first<K>(
    roots: &[K],
    dependents: &std::collections::HashMap<K, Vec<K>>,
) -> Vec<K>
where
    K: Clone + Eq + Hash + Debug,
{
    let edges = |item: &K| Some(dependents.get(item).cloned().unwrap_or_default());
    match post_order(roots, edges) {
        Ok(order) => order,
        Err(error) => {
            tracing::error!(
                ?error,
                "Dependency cycle among running applications; stopping them in the given order"
            );
            roots.to_vec()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    type Graph = HashMap<&'static str, Vec<&'static str>>;

    fn graph(edges: &[(&'static str, &[&'static str])]) -> Graph {
        edges
            .iter()
            .map(|(item, to)| (*item, to.to_vec()))
            .collect()
    }

    fn order(
        roots: &[&'static str],
        graph: &Graph,
    ) -> Result<Vec<&'static str>, OrderError<&'static str>> {
        post_order(roots, |item| graph.get(item).cloned())
    }

    #[test]
    fn a_chain_is_ordered_dependencies_first() {
        let g = graph(&[("a", &["b"]), ("b", &["c"]), ("c", &[])]);
        assert_eq!(order(&["a"], &g).unwrap(), ["c", "b", "a"]);
    }

    #[test]
    fn a_diamond_lists_the_shared_item_once_and_before_both_branches() {
        let g = graph(&[("d", &["b", "c"]), ("b", &["a"]), ("c", &["a"]), ("a", &[])]);
        assert_eq!(order(&["d"], &g).unwrap(), ["a", "b", "c", "d"]);
    }

    #[test]
    fn the_order_follows_the_order_of_roots_and_edges() {
        let g = graph(&[("x", &[]), ("y", &[]), ("z", &["y", "x"])]);
        assert_eq!(order(&["z"], &g).unwrap(), ["y", "x", "z"]);
        assert_eq!(order(&["x", "y"], &g).unwrap(), ["x", "y"]);
        assert_eq!(order(&["y", "x"], &g).unwrap(), ["y", "x"]);
    }

    #[test]
    fn a_root_reached_from_an_earlier_root_is_not_repeated() {
        let g = graph(&[("a", &["b"]), ("b", &[])]);
        assert_eq!(order(&["a", "b", "a"], &g).unwrap(), ["b", "a"]);
    }

    #[test]
    fn a_cycle_is_reported_with_its_path_from_the_first_repeated_item() {
        let g = graph(&[("a", &["b"]), ("b", &["c"]), ("c", &["b"])]);
        assert_eq!(
            order(&["a"], &g),
            Err(OrderError::Cycle(vec!["b", "c", "b"]))
        );
    }

    #[test]
    fn a_self_dependency_is_a_cycle() {
        let g = graph(&[("a", &["a"])]);
        assert_eq!(order(&["a"], &g), Err(OrderError::Cycle(vec!["a", "a"])));
    }

    #[test]
    fn an_unknown_edge_target_names_the_item_that_points_to_it() {
        let g = graph(&[("a", &["ghost"])]);
        assert_eq!(
            order(&["a"], &g),
            Err(OrderError::Unknown {
                from: Some("a"),
                target: "ghost"
            })
        );
    }

    #[test]
    fn an_unknown_root_has_no_origin() {
        let g = graph(&[]);
        assert_eq!(
            order(&["ghost"], &g),
            Err(OrderError::Unknown {
                from: None,
                target: "ghost"
            })
        );
    }

    #[test]
    fn a_long_chain_does_not_exhaust_the_stack() {
        let names: Vec<String> = (0..50_000).map(|i| format!("app-{i}")).collect();
        let edges: HashMap<&str, Vec<&str>> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                (
                    name.as_str(),
                    names
                        .get(i + 1)
                        .map(|n| vec![n.as_str()])
                        .unwrap_or_default(),
                )
            })
            .collect();
        let result = post_order(&[names[0].as_str()], |item| edges.get(item).cloned()).unwrap();
        assert_eq!(result.len(), names.len());
        assert_eq!(result[0], names[names.len() - 1]);
    }

    fn groups(
        roots: &[&'static str],
        graph: &Graph,
    ) -> Vec<(Vec<&'static str>, Vec<&'static str>)> {
        connected_groups(roots, |item| graph.get(item).cloned())
            .into_iter()
            .map(|group| (group.roots, group.members))
            .collect()
    }

    #[test]
    fn independent_roots_are_separate_groups_in_the_order_of_their_first_root() {
        let g = graph(&[("a", &["x"]), ("x", &[]), ("b", &[])]);
        assert_eq!(
            groups(&["b", "a"], &g),
            [(vec!["b"], vec!["b"]), (vec!["a"], vec!["a", "x"])]
        );
    }

    #[test]
    fn roots_sharing_a_dependency_are_one_group() {
        let g = graph(&[("a", &["d"]), ("b", &["d"]), ("d", &[]), ("other", &[])]);
        assert_eq!(
            groups(&["a", "other", "b"], &g),
            [
                (vec!["a", "b"], vec!["a", "d", "b"]),
                (vec!["other"], vec!["other"])
            ]
        );
    }

    #[test]
    fn an_unknown_target_belongs_to_the_group_that_points_to_it() {
        let g = graph(&[("a", &["ghost"]), ("b", &[])]);
        assert_eq!(
            groups(&["a", "b"], &g),
            [(vec!["a"], vec!["a", "ghost"]), (vec!["b"], vec!["b"])]
        );
    }

    #[test]
    fn a_cycle_is_one_group_and_does_not_hang() {
        let g = graph(&[("a", &["b"]), ("b", &["a"]), ("c", &[])]);
        assert_eq!(
            groups(&["a", "c"], &g),
            [(vec!["a"], vec!["a", "b"]), (vec!["c"], vec!["c"])]
        );
    }

    #[test]
    fn a_repeated_root_is_listed_once() {
        let g = graph(&[("a", &[])]);
        assert_eq!(groups(&["a", "a"], &g), [(vec!["a"], vec!["a"])]);
    }

    #[test]
    fn dependents_come_before_what_they_depend_on() {
        // Chain a -> b -> c (a depends on b, b on c): stopping c stops a, then b, then c.
        let dependents = graph(&[("c", &["b"]), ("b", &["a"])]);
        assert_eq!(dependents_first(&["c"], &dependents), ["a", "b", "c"]);
    }

    #[test]
    fn dependents_first_of_a_diamond_stops_the_join_before_its_branches() {
        let dependents = graph(&[("a", &["c", "b"]), ("b", &["d"]), ("c", &["d"])]);
        assert_eq!(dependents_first(&["a"], &dependents), ["d", "c", "b", "a"]);
    }

    #[test]
    fn dependents_first_keeps_the_preference_among_independent_roots() {
        let dependents = graph(&[]);
        assert_eq!(
            dependents_first(&["new", "old"], &dependents),
            ["new", "old"]
        );
    }

    #[test]
    fn dependents_first_makes_progress_on_a_cycle_by_returning_the_roots() {
        let dependents = graph(&[("a", &["b"]), ("b", &["a"])]);
        assert_eq!(dependents_first(&["a", "b"], &dependents), ["a", "b"]);
    }
}
