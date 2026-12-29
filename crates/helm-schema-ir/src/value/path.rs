//! Execution paths as immutable prefix links (ADR 0072 §2–3).
//!
//! A path is a chain of links from the render's root to one program point. Forks share their
//! prefix, so a fork is one allocation and a join finds the fork point by walking to the first
//! differing link. Each link carries one of four kinds of condition, which stay separate:
//!
//! - [`LinkKind::Branch`]: a runtime template branch was taken.
//! - [`LinkKind::Activation`]: Helm selected the dependency before rendering.
//! - [`LinkKind::Survival`]: a check passed in the current file. Helm rejects every document that
//!   failed it, so survival refines values, feasibility, and this file's abort/survivor partition,
//!   but never appears in an exported guard.
//! - [`LinkKind::PriorSurvival`]: a survival link carried from an earlier file in the same chart
//!   instance. It refines values and feasibility during execution, but never re-enters a later
//!   file's abort/survivor partition (the earlier file already sealed its own abort proof).
//!
//! Analysis validity is not a link: it is a chain beside the path ([`super::validity`]), which
//! facts conjoin once when they are recorded.
//!
//! Every link memoizes the runtime guard of its whole prefix and of its exported prefix
//! (branches), so export shares prefixes instead of copying conjunctions.

use std::cell::OnceCell;
use std::rc::Rc;

use helm_schema_core::Predicate;

use super::guard::{DecisionStore, RuntimeGuard};
use super::{Coverage, DecisionEdge};

/// What a link's condition means for the facts recorded below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum LinkKind {
    Branch,
    Activation,
    Survival,
    PriorSurvival,
}

impl LinkKind {
    /// Whether the condition is part of the guard exported with a fact.
    pub(super) fn is_exported(self) -> bool {
        match self {
            Self::Branch | Self::Activation => true,
            Self::Survival | Self::PriorSurvival => false,
        }
    }

    /// Whether the link represents a survival condition (either current-file or prior-file).
    pub(super) fn is_survival(self) -> bool {
        match self {
            Self::Branch | Self::Activation => false,
            Self::Survival | Self::PriorSurvival => true,
        }
    }

    /// Whether the link belongs to the current file's abort/survivor partition.
    pub(super) fn in_file_survival(self) -> bool {
        match self {
            Self::Branch | Self::Activation | Self::Survival => true,
            Self::PriorSurvival => false,
        }
    }

    fn kept(self, view: View) -> bool {
        match view {
            View::Exported => self.is_exported(),
            View::Feasibility => true,
        }
    }
}

/// Which links a guard or predicate of a path conjoins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    /// Branches: the guard exported with a fact.
    Exported,
    /// Branches and survivals: the documents that reach the point.
    Feasibility,
}

#[derive(Debug)]
pub(super) struct PathLink {
    parent: Path,
    edge: DecisionEdge,
    kind: LinkKind,
    has_prior_survival: bool,
    depth: usize,
    /// The analysis validity active when this branch or survival link was evaluated.
    validity: super::validity::Heads,
    /// The conjunction of the branch and survival links up to and including this one.
    guard: OnceCell<RuntimeGuard>,
    /// The conjunction of the exported links up to and including this one.
    exported: OnceCell<RuntimeGuard>,
    /// The possible predicate of the exported links.
    exported_predicate: OnceCell<Predicate>,
    /// The possible predicate of the branch and survival links.
    feasible_predicate: OnceCell<Predicate>,
}

impl Drop for PathLink {
    fn drop(&mut self) {
        // Long chains drop iteratively instead of recursing once per link.
        let mut parent = self.parent.head.take();
        while let Some(link) = parent {
            match Rc::try_unwrap(link) {
                Ok(mut link) => parent = link.parent.head.take(),
                Err(_) => break,
            }
        }
    }
}

impl PathLink {
    pub(super) fn edge(&self) -> &DecisionEdge {
        &self.edge
    }

    pub(super) fn kind(&self) -> LinkKind {
        self.kind
    }

    fn same_condition(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.edge.taken == other.edge.taken
            && self.edge.test == other.edge.test
    }
}

/// One program point's chain of conditions; the empty path is the render's root.
#[derive(Clone, Debug, Default)]
pub(super) struct Path {
    head: Option<Rc<PathLink>>,
}

impl PartialEq for Path {
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        let mut left = self.head.as_ref();
        let mut right = other.head.as_ref();
        while let (Some(left_link), Some(right_link)) = (left, right) {
            if Rc::ptr_eq(left_link, right_link) {
                return true;
            }
            if !left_link.same_condition(right_link) {
                return false;
            }
            left = left_link.parent.head.as_ref();
            right = right_link.parent.head.as_ref();
        }
        left.is_none() && right.is_none()
    }
}
impl Eq for Path {}

impl From<Vec<DecisionEdge>> for Path {
    fn from(edges: Vec<DecisionEdge>) -> Self {
        Self::from_edges(edges)
    }
}

/// The fork point of two paths and the links each took after it, in root-to-leaf order.
pub(super) struct Divergence<'a> {
    pub(super) common: Path,
    pub(super) left: Vec<&'a PathLink>,
    pub(super) right: Vec<&'a PathLink>,
}

impl Path {
    pub(super) fn len(&self) -> usize {
        self.head.as_ref().map_or(0, |link| link.depth)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    /// Whether both paths are the same allocation.
    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.head, &other.head) {
            (Some(left), Some(right)) => Rc::ptr_eq(left, right),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }

    /// The path extended by one condition evaluated under `validity`.
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::counters",
        name = "path_link"
    )]
    pub(super) fn pushed_with_validity(
        &self,
        edge: DecisionEdge,
        kind: LinkKind,
        validity: super::validity::Heads,
    ) -> Self {
        let has_prior_survival = kind == LinkKind::PriorSurvival
            || self
                .head
                .as_ref()
                .is_some_and(|parent| parent.has_prior_survival);
        Self {
            head: Some(Rc::new(PathLink {
                parent: self.clone(),
                edge,
                kind,
                has_prior_survival,
                depth: self.len() + 1,
                validity,
                guard: OnceCell::new(),
                exported: OnceCell::new(),
                exported_predicate: OnceCell::new(),
                feasible_predicate: OnceCell::new(),
            })),
        }
    }

    /// The path extended by one condition.
    pub(super) fn pushed(&self, edge: DecisionEdge, kind: LinkKind) -> Self {
        self.pushed_with_validity(edge, kind, super::validity::Heads::default())
    }

    pub(super) fn push(&mut self, edge: DecisionEdge, kind: LinkKind) {
        *self = self.pushed(edge, kind);
    }

    pub(super) fn push_with_validity(
        &mut self,
        edge: DecisionEdge,
        kind: LinkKind,
        validity: super::validity::Heads,
    ) {
        *self = self.pushed_with_validity(edge, kind, validity);
    }

    /// The analysis validity active when the latest link on this path was evaluated.
    pub(super) fn validity(&self) -> Option<&super::validity::Heads> {
        self.head.as_ref().map(|link| &link.validity)
    }

    pub(super) fn push_branch(&mut self, edge: DecisionEdge) {
        self.push(edge, LinkKind::Branch);
    }

    /// Appends branch links.
    #[cfg(test)]
    pub(super) fn extend(&mut self, edges: impl IntoIterator<Item = DecisionEdge>) {
        for edge in edges {
            self.push_branch(edge);
        }
    }

    /// Drops the last link.
    #[cfg(test)]
    pub(super) fn pop(&mut self) {
        self.truncate(self.len().saturating_sub(1));
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Keeps the prefix of `depth` links.
    pub(super) fn truncate(&mut self, depth: usize) {
        while self.len() > depth {
            let parent = self
                .head
                .as_ref()
                .map(|link| link.parent.clone())
                .unwrap_or_default();
            *self = parent;
        }
    }

    fn newest_first(&self) -> impl Iterator<Item = &PathLink> {
        std::iter::successors(self.head.as_deref(), |link| link.parent.head.as_deref())
    }

    /// A taken edge stays known even when proving it from the whole guard costs too much.
    pub(super) fn selected(&self, test: &super::FrozenTest) -> Option<bool> {
        self.newest_first()
            .find(|link| link.edge.test.id == test.id)
            .map(|link| link.edge.taken)
    }

    /// The links in root-to-leaf order.
    pub(super) fn links(&self) -> Vec<&PathLink> {
        let mut links = Vec::with_capacity(self.len());
        links.extend(self.newest_first());
        links.reverse();
        links
    }

    /// Every edge, whatever its kind, in root-to-leaf order.
    #[cfg(test)]
    pub(super) fn edges(&self) -> Vec<DecisionEdge> {
        self.links()
            .into_iter()
            .map(|link| link.edge.clone())
            .collect()
    }

    /// A path of branch links.
    pub(super) fn from_edges(edges: impl IntoIterator<Item = DecisionEdge>) -> Self {
        let mut path = Self::default();
        for edge in edges {
            path.push_branch(edge);
        }
        path
    }

    /// Whether every test on the path has exact coverage.
    pub(super) fn coverage_exact(&self) -> bool {
        self.all_exact(|_| true)
    }

    /// Whether every exported test on the path has exact coverage.
    pub(super) fn exported_coverage_exact(&self) -> bool {
        self.all_exact(|link| link.kind.is_exported())
    }

    fn all_exact(&self, considered: impl Fn(&PathLink) -> bool) -> bool {
        self.newest_first()
            .all(|link| !considered(link) || link.edge.test.coverage == Coverage::Exact)
    }

    /// The longest shared prefix and the two tails after it.
    pub(super) fn diverge<'a>(&'a self, other: &'a Self) -> Divergence<'a> {
        let left = self.links();
        let right = other.links();
        let common = left
            .iter()
            .zip(&right)
            .take_while(|(left, right)| std::ptr::eq(**left, **right) || left.same_condition(right))
            .count();
        let mut prefix = self.clone();
        prefix.truncate(common);
        Divergence {
            common: prefix,
            left: left.get(common..).unwrap_or_default().to_vec(),
            right: right.get(common..).unwrap_or_default().to_vec(),
        }
    }

    /// Whether the first links of this path are `prefix`.
    pub(super) fn prefix_is(&self, prefix: &Self) -> bool {
        let mut head = self.clone();
        head.truncate(prefix.len());
        head == *prefix
    }

    /// The same conditions with the links at `depths` (1-based) re-kinded as `kind`.
    pub(super) fn relabeled(&self, depths: &[usize], kind: LinkKind) -> Self {
        let Some(lowest) = depths.iter().copied().min() else {
            return self.clone();
        };
        let links = self.links();
        let mut path = self.clone();
        path.truncate(lowest.saturating_sub(1));
        for link in links.get(lowest.saturating_sub(1)..).unwrap_or_default() {
            let link_kind = if depths.contains(&link.depth) {
                kind
            } else {
                link.kind
            };
            path.push_with_validity(link.edge.clone(), link_kind, link.validity.clone());
        }
        path
    }

    /// The same conditions without the survival links (current- or prior-file) after the first
    /// `depth` links, or `None` when none exist.
    pub(super) fn without_survivals(&self, depth: usize) -> Option<Self> {
        self.without(|link| link.depth > depth && link.kind.is_survival())
    }

    /// The same conditions without the checks a loop member passed after the first `depth` links,
    /// or `None` when none exist.
    ///
    /// The next member need not pass them, and no document or later file can state them.
    pub(super) fn without_member_survivals(&self, depth: usize) -> Option<Self> {
        let about_member = super::validity::predicate_about_one_round;
        self.without(|link| {
            let test = &link.edge.test;
            link.depth > depth
                && link.kind.is_survival()
                && (test.is_opaque_choice()
                    || about_member(&test.when_true)
                    || about_member(&test.when_false))
        })
    }

    fn without(&self, dropped: impl Fn(&PathLink) -> bool) -> Option<Self> {
        let links = self.links();
        let first = links.iter().position(|link| dropped(link))?;
        let mut path = self.clone();
        path.truncate(first);
        for link in links.get(first..).unwrap_or_default() {
            if !dropped(link) {
                path.push_with_validity(link.edge.clone(), link.kind, link.validity.clone());
            }
        }
        Some(path)
    }

    /// Marks every current-file survival link as a prior-file survival for subsequent files.
    pub(super) fn archive_survivals(&mut self) {
        let links = self.links();
        let Some(first) = links
            .iter()
            .position(|link| link.kind == LinkKind::Survival)
        else {
            return;
        };
        let mut path = self.clone();
        path.truncate(first);
        for link in links.get(first..).unwrap_or_default() {
            let kind = if link.kind == LinkKind::Survival {
                LinkKind::PriorSurvival
            } else {
                link.kind
            };
            path.push_with_validity(link.edge.clone(), kind, link.validity.clone());
        }
        *self = path;
    }

    /// Branches and current-file survivals only (excludes prior-file survivals).
    pub(super) fn file_survival_edges(&self) -> Vec<DecisionEdge> {
        self.links()
            .into_iter()
            .filter(|link| link.kind.in_file_survival())
            .map(|link| link.edge.clone())
            .collect()
    }
}

impl super::Arena {
    /// The runtime guard of the branches and survivals on the path: what feasibility and value
    /// refinement may assume.
    pub(super) fn path_guard(&self, path: &Path) -> RuntimeGuard {
        Self::link_guard(path, View::Feasibility, &mut |guard, edge| {
            self.conjoin_edge(guard, edge)
        })
    }

    /// The runtime guard exported with a fact: branches, never survival.
    pub(super) fn exported_path_guard(&self, path: &Path) -> RuntimeGuard {
        Self::link_guard(path, View::Exported, &mut |guard, edge| {
            self.conjoin_edge(guard, edge)
        })
    }

    /// [`Self::path_guard`] while the decision store is already borrowed.
    pub(super) fn path_guard_in(&self, store: &mut DecisionStore, path: &Path) -> RuntimeGuard {
        Self::link_guard(path, View::Feasibility, &mut |guard, edge| {
            Self::conjoin_edge_in(store, guard, edge, &self.next_decision)
        })
    }

    fn link_guard(
        path: &Path,
        view: View,
        conjoin: &mut dyn FnMut(&RuntimeGuard, &DecisionEdge) -> RuntimeGuard,
    ) -> RuntimeGuard {
        // Fill the memo from the deepest computed ancestor down, without recursion.
        let mut pending = Vec::new();
        let mut cursor = path.head.as_ref();
        let mut base = RuntimeGuard::True;
        while let Some(link) = cursor {
            let memo = if view == View::Exported {
                &link.exported
            } else {
                &link.guard
            };
            if let Some(guard) = memo.get() {
                base = guard.clone();
                break;
            }
            pending.push(link);
            cursor = link.parent.head.as_ref();
        }
        for link in pending.into_iter().rev() {
            let guard = if link.kind.kept(view) {
                conjoin(&base, &link.edge)
            } else {
                base
            };
            let memo = if view == View::Exported {
                &link.exported
            } else {
                &link.guard
            };
            base = memo.get_or_init(|| guard).clone();
        }
        base
    }
}

impl Path {
    /// The possible predicate of the exported links: the condition attached to recorded reads.
    pub(super) fn exported_predicate(&self) -> Predicate {
        self.predicate(View::Exported)
    }

    /// The possible predicate of the branches and survivals: what feasibility may assume.
    pub(super) fn feasible_predicate(&self) -> Predicate {
        self.predicate(View::Feasibility)
    }

    /// The possible predicate of branches and current-file survivals (excluding prior-file survivals).
    pub(super) fn file_survival_predicate(&self) -> Predicate {
        let Some(head) = self.head.as_ref() else {
            return Predicate::True;
        };
        if !head.has_prior_survival {
            return self.feasible_predicate();
        }
        Predicate::all(
            self.links()
                .into_iter()
                .filter(|link| link.kind.in_file_survival())
                .map(|link| link.edge.test.possible_predicate(link.edge.taken))
                .collect(),
        )
    }

    /// A proved sufficient condition for taking every exported (branch) link on this path.
    ///
    /// Partial branch links whose certified arm is non-false still prove reachability on the exact
    /// subset of documents independent of unknown effects.
    pub(super) fn sufficient_exported_predicate(&self) -> Option<Predicate> {
        let mut guards = Vec::new();
        for link in self.links() {
            if !link.kind.is_exported() {
                continue;
            }
            let [when_true, when_false] = link.edge.test.certified_guards()?;
            let guard = if link.edge.taken {
                when_true
            } else {
                when_false
            };
            if *guard == Predicate::False {
                return None;
            }
            guards.push(guard.clone());
        }
        Some(Predicate::all(guards))
    }

    fn predicate(&self, view: View) -> Predicate {
        let path = self;
        let Some(head) = path.head.as_ref() else {
            return Predicate::True;
        };
        let memo = match view {
            View::Exported => &head.exported_predicate,
            View::Feasibility => &head.feasible_predicate,
        };
        memo.get_or_init(|| {
            Predicate::all(
                path.links()
                    .into_iter()
                    .filter(|link| link.kind.kept(view))
                    .map(|link| link.edge.test.possible_predicate(link.edge.taken))
                    .collect(),
            )
        })
        .clone()
    }
}

/// Re-kinds as survival every branch link below the first `entry` links that no continuing
/// path left by its other outcome.
///
/// `paths` must be every continuation of the region that starts after `entry`: Helm rejects
/// every document that took a link's other outcome when none of them continues, so later facts
/// need not carry the link (ADR 0072 §2). A path that does not extend `entry` makes the set
/// incomplete, and then nothing is re-kinded.
///
/// Sibling subtrees describe disjoint documents only where they split on the two outcomes of one
/// test. Elsewhere (a joined link beside an unjoined exit, or more than two branches) a document
/// may continue through a sibling, so nothing below such a node is re-kinded.
pub(super) fn settle_survival(entry: &Path, paths: &mut [&mut Path]) {
    // A trie over the links below the entry: node ids, child counts and paths ending there.
    type Key = (usize, bool, LinkKind);
    let depth = entry.len();
    if paths
        .iter()
        .any(|path| path.len() < depth || !path.prefix_is(entry))
    {
        return;
    }
    let mut children = std::collections::HashMap::<(usize, Key), usize>::new();
    let mut fanout = vec![0_usize];
    let mut ends = vec![false];
    let mut keys = vec![Vec::<Key>::new()];
    let mut nodes = Vec::with_capacity(paths.len());
    for path in paths.iter() {
        let mut node = 0;
        let mut visited = Vec::new();
        for link in path.links().into_iter().skip(depth) {
            let key = (
                Rc::as_ptr(&link.edge.test) as usize,
                link.edge.taken,
                link.kind,
            );
            let next = fanout.len();
            let child = *children.entry((node, key)).or_insert(next);
            if child == next {
                fanout.push(0);
                ends.push(false);
                keys.push(Vec::new());
                if let Some(count) = fanout.get_mut(node) {
                    *count += 1;
                }
                if let Some(node_keys) = keys.get_mut(node) {
                    node_keys.push(key);
                }
            }
            visited.push(node);
            node = child;
        }
        if let Some(end) = ends.get_mut(node) {
            *end = true;
        }
        nodes.push(visited);
    }
    // A node is disjoint when no path ends above it and every split on the way to it is the two
    // outcomes of one test.
    let splits_one_test = |node: usize| {
        ends.get(node) == Some(&false)
            && match keys.get(node).map(Vec::as_slice) {
                Some([_] | []) => true,
                Some([(left, left_taken, _), (right, right_taken, _)]) => {
                    left == right && left_taken != right_taken
                }
                Some(_) | None => false,
            }
    };
    let disjoint = |visited: &[usize], index: usize| {
        visited
            .get(..index)
            .is_some_and(|ancestors| ancestors.iter().all(|node| splits_one_test(*node)))
    };
    for (path, visited) in paths.iter_mut().zip(nodes) {
        let links = path.links();
        let survived = links
            .iter()
            .skip(depth)
            .zip(&visited)
            .enumerate()
            .filter(|(index, (link, parent))| {
                link.kind.is_exported()
                    && fanout.get(**parent) == Some(&1)
                    && ends.get(**parent) == Some(&false)
                    && disjoint(&visited, *index)
            })
            .map(|(_, (link, _))| link.depth)
            .collect::<Vec<_>>();
        drop(links);
        if !survived.is_empty() {
            **path = path.relabeled(&survived, LinkKind::Survival);
        }
    }
}
