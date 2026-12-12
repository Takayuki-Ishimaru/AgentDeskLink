use std::collections::BTreeMap;

const MAX_CANDIDATES: usize = 2_000;
const MAX_SCOPE_DEPTH: usize = 64;

/// Find the next stop in a main-document focus schedule whose indices are
/// listed in DOM order. Positive tabindex precedes zero and ties keep DOM
/// order. Negative indices do not participate in sequential focus navigation.
pub fn next_tab_stop(indices: &[i32], source: usize) -> Option<usize> {
    next_stop(indices, source, |_| true)
}

/// Plan a forward Tab in a document with default-tabindex radio groups.
/// Each radio supplies its document-local group identity and checked state.
pub fn next_tab_stop_with_radios(
    indices: &[i32],
    radios: &[Option<(usize, bool)>],
    source: usize,
) -> Option<usize> {
    if indices.len() != radios.len() || indices.len() > MAX_CANDIDATES {
        return None;
    }
    let mut entries = BTreeMap::new();
    for (index, radio) in radios.iter().enumerate() {
        let Some((group, checked)) = *radio else {
            continue;
        };
        if indices[index] != 0 || group >= indices.len() {
            return None;
        }
        let entry = entries.entry(group).or_insert((index, false));
        if checked {
            if entry.1 {
                return None;
            }
            *entry = (index, true);
        }
    }
    let source_group = radios.get(source)?.map(|(group, _)| group);
    next_stop(indices, source, |index| {
        radios[index]
            .is_none_or(|(group, _)| Some(group) != source_group && entries[&group].0 == index)
    })
}

fn next_stop(indices: &[i32], source: usize, enabled: impl Fn(usize) -> bool) -> Option<usize> {
    if indices.len() > MAX_CANDIDATES
        || indices
            .iter()
            .any(|index| !(-32_768..=32_767).contains(index))
    {
        return None;
    }
    let source = rank(source, *indices.get(source)?)?;
    indices
        .iter()
        .copied()
        .enumerate()
        .filter(|(index, _)| enabled(*index))
        .filter_map(|(index, tabindex)| rank(index, tabindex))
        .filter(|candidate| *candidate > source)
        .min()
        .map(|(_, _, index)| index)
}

type Rank = (bool, i32, usize);

fn rank(index: usize, tabindex: i32) -> Option<Rank> {
    (tabindex >= 0).then_some((tabindex == 0, tabindex, index))
}

/// The role of one entry of a focus-scope tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FocusKind {
    /// A focusable area that is its own tab stop.
    Stop,
    /// A focus navigation scope owner that is not a tab stop itself: a shadow
    /// host that cannot take keyboard focus (or delegates focus), or a slot.
    /// A scope without stops is passed over.
    Scope,
    /// A keyboard-focusable shadow host: the host is a stop and its shadow
    /// tree follows it at the same position.
    FocusableScope,
    /// A nested document. Focus that finds no stop inside rests on the frame
    /// itself, which is not a control and therefore not a provable target.
    Frame,
    /// A scope whose contents cannot be inspected (closed shadow root,
    /// cross-origin or out-of-process frame).
    Opaque,
}

/// One entry of a focus-scope tree. Entries are listed so that an owner
/// precedes its members and the members of one scope appear in that scope's
/// tree order (the flat tree for slots). `parent` is the owning scope, `None`
/// for the top-level document. `tabindex` positions the entry in its owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FocusNode {
    pub parent: Option<usize>,
    pub kind: FocusKind,
    pub tabindex: i32,
    /// Radio buttons carry their group identity and checkedness.
    pub radio: Option<(usize, bool)>,
}

impl FocusNode {
    /// Decode the compact form produced by the page-side schedule reader.
    pub fn from_wire(
        parent: i64,
        kind: u8,
        tabindex: i32,
        group: Option<usize>,
        checked: bool,
    ) -> Option<Self> {
        let kind = match kind {
            0 => FocusKind::Stop,
            1 => FocusKind::Scope,
            2 => FocusKind::FocusableScope,
            3 => FocusKind::Frame,
            4 => FocusKind::Opaque,
            _ => return None,
        };
        let parent = match parent {
            -1 => None,
            parent => Some(usize::try_from(parent).ok()?),
        };
        if group.is_none() && checked {
            return None;
        }
        Some(Self {
            parent,
            kind,
            tabindex,
            radio: group.map(|group| (group, checked)),
        })
    }

    const fn owns_scope(self) -> bool {
        matches!(
            self.kind,
            FocusKind::Scope | FocusKind::FocusableScope | FocusKind::Frame
        )
    }
}

enum Found {
    Stop(usize),
    /// The scope is exhausted.
    End,
    /// The next focus target exists but cannot be attested.
    Unproven,
}

enum Radio {
    Stop,
    Skipped,
    Unproven,
}

struct Scopes<'nodes> {
    nodes: &'nodes [FocusNode],
    /// Members of the top-level document, then of each owner, in sequential
    /// focus navigation order.
    top: Vec<usize>,
    members: Vec<Vec<usize>>,
    checked: BTreeMap<usize, usize>,
    first: BTreeMap<usize, usize>,
    source_group: Option<usize>,
}

/// Plan a forward Tab across focus navigation scopes.
///
/// HTML's sequential focus navigation order is the flattened
/// tabindex-ordered focus navigation scope of the top-level document: inside
/// each scope positive tabindex values come first in ascending order, then
/// zero, ties in tree order, and every scope owner is replaced in place by its
/// own (recursively flattened) scope. A negative value takes an entry and, for
/// a scope owner, everything it owns out of the order. `None` means that the
/// destination is not proven: the order ends, or it runs into something that
/// cannot be inspected.
pub fn next_focus_stop(nodes: &[FocusNode], source: usize) -> Option<usize> {
    let scopes = Scopes::new(nodes, source)?;
    // Focus placed inside a scope that is itself outside the order (by a
    // pointer or a script) has no attested position to continue from.
    let mut owner = nodes[source].parent;
    while let Some(index) = owner {
        if nodes[index].tabindex < 0 {
            return None;
        }
        owner = nodes[index].parent;
    }
    match nodes[source].kind {
        FocusKind::Stop => {}
        // A focused host continues into its own shadow tree first.
        FocusKind::FocusableScope => match scopes.first_in(Some(source), None) {
            Found::Stop(stop) => return Some(stop),
            Found::Unproven => return None,
            Found::End => {}
        },
        FocusKind::Scope | FocusKind::Frame | FocusKind::Opaque => return None,
    }
    let mut node = source;
    loop {
        // An entry or owner outside the order has no position to continue from.
        let position = rank(node, nodes[node].tabindex)?;
        let owner = nodes[node].parent;
        match scopes.first_in(owner, Some(position)) {
            Found::Stop(stop) => return Some(stop),
            Found::Unproven => return None,
            Found::End => {}
        }
        // Leaving the top-level document hands focus to the browser UI.
        node = owner?;
    }
}

impl<'nodes> Scopes<'nodes> {
    fn new(nodes: &'nodes [FocusNode], source: usize) -> Option<Self> {
        if nodes.len() > MAX_CANDIDATES || source >= nodes.len() {
            return None;
        }
        let mut depth = vec![0_usize; nodes.len()];
        let mut top = Vec::new();
        let mut members = vec![Vec::new(); nodes.len()];
        let mut checked = BTreeMap::new();
        for (index, node) in nodes.iter().enumerate() {
            if !(-32_768..=32_767).contains(&node.tabindex) {
                return None;
            }
            if let Some(parent) = node.parent {
                if parent >= index || !nodes[parent].owns_scope() {
                    return None;
                }
                depth[index] = depth[parent] + 1;
                if depth[index] > MAX_SCOPE_DEPTH {
                    return None;
                }
            }
            if let Some((group, is_checked)) = node.radio {
                if node.kind != FocusKind::Stop || group >= nodes.len() {
                    return None;
                }
                // A checked radio that cannot take sequential focus leaves its
                // group without a usable checked member.
                if is_checked && node.tabindex >= 0 && checked.insert(group, index).is_some() {
                    return None;
                }
            }
            if node.tabindex >= 0 {
                match node.parent {
                    Some(parent) => members[parent].push(index),
                    None => top.push(index),
                }
            }
        }
        for list in members.iter_mut().chain([&mut top]) {
            list.sort_by_key(|&index| rank(index, nodes[index].tabindex));
        }
        let mut scopes = Self {
            nodes,
            top,
            members,
            checked,
            first: BTreeMap::new(),
            source_group: nodes[source].radio.map(|(group, _)| group),
        };
        let mut first = BTreeMap::new();
        scopes.first_members(None, &mut first);
        scopes.first = first;
        Some(scopes)
    }

    fn scope(&self, owner: Option<usize>) -> &[usize] {
        owner.map_or(&self.top, |owner| &self.members[owner])
    }

    fn first_members(&self, owner: Option<usize>, first: &mut BTreeMap<usize, usize>) {
        for &index in self.scope(owner) {
            let node = self.nodes[index];
            if let Some((group, _)) = node.radio {
                first.entry(group).or_insert(index);
            }
            if node.owns_scope() {
                self.first_members(Some(index), first);
            }
        }
    }

    fn radio(&self, index: usize) -> Radio {
        let Some((group, _)) = self.nodes[index].radio else {
            return Radio::Stop;
        };
        // Tab never moves between two members of one radio group.
        if self.source_group == Some(group) {
            return Radio::Skipped;
        }
        if let Some(&checked) = self.checked.get(&group) {
            // Only the checked member is a stop, whatever tabindex the others carry.
            return if checked == index {
                Radio::Stop
            } else {
                Radio::Skipped
            };
        }
        // Without a usable checked member every member is a candidate and the
        // first one reached takes focus. Chromium caches which members it
        // already passed over, so a later member may or may not be skipped:
        // only the first member of the group is a proven destination.
        if self.first.get(&group) == Some(&index) {
            Radio::Stop
        } else {
            Radio::Unproven
        }
    }

    fn first_in(&self, owner: Option<usize>, after: Option<Rank>) -> Found {
        for &index in self.scope(owner) {
            let node = self.nodes[index];
            if after.is_some_and(|after| rank(index, node.tabindex) <= Some(after)) {
                continue;
            }
            match node.kind {
                FocusKind::Stop => match self.radio(index) {
                    Radio::Stop => return Found::Stop(index),
                    Radio::Skipped => {}
                    Radio::Unproven => return Found::Unproven,
                },
                FocusKind::FocusableScope => return Found::Stop(index),
                FocusKind::Scope => match self.first_in(Some(index), None) {
                    Found::End => {}
                    found => return found,
                },
                FocusKind::Frame => match self.first_in(Some(index), None) {
                    Found::End => return Found::Unproven,
                    found => return found,
                },
                FocusKind::Opaque => return Found::Unproven,
            }
        }
        Found::End
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_tabindex_outranks_dom_order() {
        let indices = [2, 1, 0, 3];
        assert_eq!(next_tab_stop(&indices, 1), Some(0));
        assert_eq!(next_tab_stop(&indices, 0), Some(3));
        assert_eq!(next_tab_stop(&indices, 3), Some(2));
    }

    #[test]
    fn duplicate_values_keep_dom_order() {
        let indices = [2, 2, 0, 2];
        assert_eq!(next_tab_stop(&indices, 0), Some(1));
        assert_eq!(next_tab_stop(&indices, 1), Some(3));
        assert_eq!(next_tab_stop(&indices, 3), Some(2));
    }

    #[test]
    fn last_positive_hands_off_to_first_zero() {
        let indices = [1, 0, 0];
        assert_eq!(next_tab_stop(&indices, 0), Some(1));
        assert_eq!(next_tab_stop(&indices, 1), Some(2));
    }

    #[test]
    fn negative_entries_are_skipped() {
        let indices = [0, -1, 0, -32_768];
        assert_eq!(next_tab_stop(&indices, 0), Some(2));
        assert_eq!(next_tab_stop(&indices, 1), None);
        assert_eq!(next_tab_stop(&indices, 3), None);
    }

    #[test]
    fn zero_only_snapshot_follows_dom_order() {
        let indices = [0, 0, 0];
        assert_eq!(next_tab_stop(&indices, 0), Some(1));
        assert_eq!(next_tab_stop(&indices, 1), Some(2));
    }

    #[test]
    fn no_wrap_from_the_last_stop() {
        assert_eq!(next_tab_stop(&[3, 0, -1], 1), None);
        assert_eq!(next_tab_stop(&[3, 0, -1], 0), Some(1));
    }

    #[test]
    fn rejects_invalid_source_and_tabindex() {
        assert_eq!(next_tab_stop(&[0, 1], 2), None);
        assert_eq!(next_tab_stop(&[0, 1], usize::MAX), None);
        assert_eq!(next_tab_stop(&[], 0), None);
        for outside in [32_768, -32_769, i32::MAX, i32::MIN] {
            assert_eq!(next_tab_stop(&[0, outside, 0], 0), None, "{outside}");
        }
        assert_eq!(next_tab_stop(&[32_767, -32_768, 0], 0), Some(2));
    }

    #[test]
    fn snapshot_at_the_cap_is_planned() {
        let at_cap = vec![0; MAX_CANDIDATES];
        assert_eq!(
            next_tab_stop(&at_cap, MAX_CANDIDATES - 2),
            Some(MAX_CANDIDATES - 1)
        );
        assert_eq!(next_tab_stop(&at_cap, MAX_CANDIDATES - 1), None);
        assert_eq!(next_tab_stop(&vec![0; MAX_CANDIDATES + 1], 0), None);
    }

    #[test]
    fn forward_radio_groups_use_the_checked_or_first_member_and_skip_the_current_group() {
        let indices = [1, 0, 0, 0, 0, 0, 0];
        let groups = [
            None,
            Some((1, false)),
            None,
            Some((1, true)),
            Some((4, false)),
            Some((4, false)),
            None,
        ];
        for (source, expected) in [(0, 2), (2, 3), (3, 4), (4, 6), (5, 6), (1, 2)] {
            assert_eq!(
                next_tab_stop_with_radios(&indices, &groups, source),
                Some(expected)
            );
        }
        assert_eq!(next_tab_stop_with_radios(&indices, &groups, 6), None);
    }

    #[test]
    fn forward_radio_groups_reject_unproven_schedules() {
        let radios = [None, Some((1, true)), Some((1, true))];
        assert_eq!(next_tab_stop_with_radios(&[0, 0, 0], &radios, 0), None);
        assert_eq!(next_tab_stop_with_radios(&[0, 0], &radios, 0), None);
        assert_eq!(next_tab_stop_with_radios(&[0, 2], &radios[..2], 0), None);
        assert_eq!(
            next_tab_stop_with_radios(&[0, 0], &[None, Some((2, false))], 0),
            None
        );
    }

    fn node(parent: Option<usize>, kind: FocusKind, tabindex: i32) -> FocusNode {
        FocusNode {
            parent,
            kind,
            tabindex,
            radio: None,
        }
    }

    fn stop(parent: Option<usize>, tabindex: i32) -> FocusNode {
        node(parent, FocusKind::Stop, tabindex)
    }

    fn radio(parent: Option<usize>, tabindex: i32, group: usize, checked: bool) -> FocusNode {
        FocusNode {
            radio: Some((group, checked)),
            ..stop(parent, tabindex)
        }
    }

    /// Follow forward Tab presses until the order ends or is unproven.
    fn tour(nodes: &[FocusNode], mut source: usize) -> Vec<usize> {
        let mut seen = Vec::new();
        while let Some(next) = next_focus_stop(nodes, source) {
            assert!(!seen.contains(&next), "cycle at {next}: {seen:?}");
            seen.push(next);
            source = next;
        }
        seen
    }

    #[test]
    fn scope_planner_matches_the_flat_planner_in_one_document() {
        for indices in [
            vec![2, 1, 0, 3],
            vec![2, 2, 0, 2],
            vec![0, -1, 0, -32_768],
            vec![3, 0, -1],
        ] {
            let nodes: Vec<_> = indices.iter().map(|&index| stop(None, index)).collect();
            for source in 0..indices.len() {
                assert_eq!(
                    next_focus_stop(&nodes, source),
                    next_tab_stop(&indices, source),
                    "{indices:?} from {source}"
                );
            }
        }
    }

    #[test]
    fn shadow_tree_is_navigated_at_the_host_position_with_slots_in_flat_tree_order() {
        // <input a><div host>#shadow(<input s1><slot><input s2>)<input l1></div><input z>
        let nodes = [
            stop(None, 0),                      // 0 a
            node(None, FocusKind::Scope, 0),    // 1 host
            stop(Some(1), 0),                   // 2 s1
            node(Some(1), FocusKind::Scope, 0), // 3 slot
            stop(Some(3), 0),                   // 4 l1, the slotted light child
            stop(Some(1), 0),                   // 5 s2
            stop(None, 0),                      // 6 z
        ];
        assert_eq!(tour(&nodes, 0), [2, 4, 5, 6]);
    }

    #[test]
    fn each_scope_orders_its_own_tabindex_values() {
        // Named slots with positive values in the shadow tree and among the
        // slotted children: s3(1), s1, first[l3(1), l2], s2, second[l1].
        let nodes = [
            stop(None, 0),                      // 0 a
            node(None, FocusKind::Scope, 0),    // 1 host
            stop(Some(1), 0),                   // 2 s1
            node(Some(1), FocusKind::Scope, 0), // 3 slot "first"
            stop(Some(3), 0),                   // 4 l2
            stop(Some(3), 1),                   // 5 l3
            stop(Some(1), 0),                   // 6 s2
            node(Some(1), FocusKind::Scope, 0), // 7 slot "second"
            stop(Some(7), 0),                   // 8 l1
            stop(Some(1), 1),                   // 9 s3
            stop(None, 0),                      // 10 z
        ];
        assert_eq!(tour(&nodes, 0), [9, 2, 5, 4, 6, 8, 10]);
        // A positive value inside the shadow tree never outranks the document.
        let nodes = [
            stop(None, 0),
            node(None, FocusKind::Scope, 0),
            stop(Some(1), 7),
            stop(None, 1),
        ];
        assert_eq!(tour(&nodes, 3), [0, 2]);
    }

    #[test]
    fn focusable_host_precedes_its_shadow_tree_and_takes_its_own_rank() {
        // <input a><input p tabindex=1><div host tabindex=2>#shadow(<input s1><input s0 tabindex=5>)</div><input z>
        let nodes = [
            stop(None, 0),                            // 0 a
            stop(None, 1),                            // 1 p
            node(None, FocusKind::FocusableScope, 2), // 2 host
            stop(Some(2), 0),                         // 3 s1
            stop(Some(2), 5),                         // 4 s0
            stop(None, 0),                            // 5 z
        ];
        assert_eq!(tour(&nodes, 1), [2, 4, 3, 0, 5]);
        // From the focused host the order enters its own tree first.
        assert_eq!(next_focus_stop(&nodes, 2), Some(4));
        let empty = [
            stop(None, 0),
            node(None, FocusKind::FocusableScope, 0),
            stop(None, 0),
        ];
        assert_eq!(tour(&empty, 0), [1, 2]);
    }

    #[test]
    fn delegating_host_is_never_a_stop_and_an_empty_scope_is_passed_over() {
        // delegatesFocus: the first focusable area inside takes the host's place.
        let nodes = [
            stop(None, 0),
            stop(None, 1),
            node(None, FocusKind::Scope, 2),
            stop(Some(2), 0),
            stop(Some(2), 7),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 1), [4, 3, 0, 5]);
        let empty = [
            stop(None, 0),
            node(None, FocusKind::Scope, 0),
            stop(None, 0),
        ];
        assert_eq!(tour(&empty, 0), [2]);
    }

    #[test]
    fn negative_scope_owner_removes_everything_it_owns() {
        let nodes = [
            stop(None, 0),
            node(None, FocusKind::Scope, -1),
            stop(Some(1), 0),
            node(Some(1), FocusKind::Scope, 0),
            stop(Some(3), 0),
            stop(None, 0),
            node(None, FocusKind::Frame, -1),
            stop(Some(6), 0),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 0), [5, 8]);
        // Focus placed inside such a scope has no position to continue from.
        assert_eq!(next_focus_stop(&nodes, 2), None);
        assert_eq!(next_focus_stop(&nodes, 4), None);
        assert_eq!(next_focus_stop(&nodes, 7), None);
    }

    #[test]
    fn nested_scopes_resume_in_the_owner_after_the_last_inner_stop() {
        // host[s1, inner host[n1(2), n2, slot[outer slot[l1(3), l2]]], s2]
        let nodes = [
            stop(None, 0),                      // 0 a
            node(None, FocusKind::Scope, 0),    // 1 host
            stop(Some(1), 0),                   // 2 s1
            node(Some(1), FocusKind::Scope, 0), // 3 inner host
            stop(Some(3), 2),                   // 4 n1
            stop(Some(3), 0),                   // 5 n2
            node(Some(3), FocusKind::Scope, 0), // 6 inner slot
            node(Some(6), FocusKind::Scope, 0), // 7 outer slot, assigned to it
            stop(Some(7), 3),                   // 8 l1
            stop(Some(7), 0),                   // 9 l2
            stop(Some(1), 0),                   // 10 s2
            stop(None, 0),                      // 11 z
        ];
        assert_eq!(tour(&nodes, 0), [2, 4, 5, 8, 9, 10, 11]);
    }

    #[test]
    fn frame_is_a_scope_at_the_frame_element_position() {
        // <input a><iframe tabindex=1>[i1, i2(1)]</iframe><input p tabindex=1><input z>
        let nodes = [
            stop(None, 0),                   // 0 a
            node(None, FocusKind::Frame, 1), // 1 frame
            stop(Some(1), 0),                // 2 i1
            stop(Some(1), 1),                // 3 i2
            stop(None, 1),                   // 4 p
            stop(None, 0),                   // 5 z
        ];
        assert_eq!(next_focus_stop(&nodes, 3), Some(2));
        // Tab out of the frame continues after the frame element.
        assert_eq!(tour(&nodes, 2), [4, 0, 5]);
        // Tab into a frame inside a shadow tree, and into a nested frame.
        let nodes = [
            stop(None, 0),
            node(None, FocusKind::Scope, 0),
            stop(Some(1), 0),
            node(Some(1), FocusKind::Frame, 0),
            stop(Some(3), 0),
            node(Some(3), FocusKind::Frame, 0),
            stop(Some(5), 0),
            stop(Some(3), 0),
            stop(Some(1), 0),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 0), [2, 4, 6, 7, 8, 9]);
    }

    #[test]
    fn unprovable_scopes_refuse_only_when_the_order_reaches_them() {
        for kind in [FocusKind::Opaque, FocusKind::Frame] {
            // A closed shadow root or cross-origin frame, or a frame without
            // any stop (focus would rest on the frame's document).
            let nodes = [
                stop(None, 0),
                stop(None, 0),
                node(None, kind, 0),
                stop(None, 0),
                stop(None, 0),
            ];
            assert_eq!(next_focus_stop(&nodes, 0), Some(1), "{kind:?}");
            assert_eq!(next_focus_stop(&nodes, 1), None, "{kind:?}");
            assert_eq!(next_focus_stop(&nodes, 3), Some(4), "{kind:?}");
            // A positive value moves the unprovable scope ahead of zero entries.
            let nodes = [
                stop(None, 2),
                stop(None, 0),
                node(None, kind, 3),
                stop(None, 0),
            ];
            assert_eq!(next_focus_stop(&nodes, 0), None, "{kind:?}");
            assert_eq!(next_focus_stop(&nodes, 1), Some(3), "{kind:?}");
        }
        // Leaving a nested scope into an unprovable sibling of its owner.
        let nodes = [
            node(None, FocusKind::Scope, 0),
            stop(Some(0), 0),
            node(None, FocusKind::Opaque, 0),
            stop(None, 0),
        ];
        assert_eq!(next_focus_stop(&nodes, 1), None);
        // An unprovable scope with a negative value is outside the order.
        let nodes = [
            stop(None, 0),
            node(None, FocusKind::Opaque, -1),
            stop(None, 0),
        ];
        assert_eq!(next_focus_stop(&nodes, 0), Some(2));
    }

    #[test]
    fn checked_radio_is_the_only_stop_of_its_group_whatever_the_tabindex() {
        // <a><r1><r2 tabindex=2><r3 checked><z>: r2 is never reached.
        let nodes = [
            stop(None, 0),
            radio(None, 0, 1, false),
            radio(None, 2, 1, false),
            radio(None, 0, 1, true),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 0), [3, 4]);
        // <a><r1 tabindex=3><r2 checked><r3 tabindex=3><z>
        let nodes = [
            stop(None, 0),
            radio(None, 3, 1, false),
            radio(None, 0, 1, true),
            radio(None, 3, 1, false),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 0), [2, 4]);
        // A checked member with a positive value keeps that position.
        let nodes = [
            stop(None, 1),
            radio(None, 0, 1, false),
            radio(None, 4, 1, true),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 0), [2, 3]);
    }

    #[test]
    fn group_without_a_usable_checked_member_stops_at_its_first_member() {
        // tabindex=-1 on the first member: the next member is the first stop.
        let nodes = [
            stop(None, 0),
            radio(None, -1, 1, false),
            radio(None, 0, 1, false),
            radio(None, 0, 1, false),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 0), [2, 4]);
        // A checked member with tabindex=-1 does not hold the group's stop.
        let nodes = [
            stop(None, 0),
            radio(None, 0, 1, false),
            radio(None, -1, 1, true),
            radio(None, 0, 1, false),
            stop(None, 0),
        ];
        assert_eq!(tour(&nodes, 0), [1, 4]);
        // Mixed positive values: the first member in focus order, not in tree
        // order, is r2(2), then m(2); r1(3) and r3(3) are unproven.
        let nodes = [
            stop(None, 0),            // 0 a
            radio(None, 3, 1, false), // 1 r1
            radio(None, 2, 1, false), // 2 r2
            stop(None, 2),            // 3 m
            radio(None, 3, 1, false), // 4 r3
            stop(None, 0),            // 5 z
        ];
        assert_eq!(next_focus_stop(&nodes, 2), Some(3));
        assert_eq!(next_focus_stop(&nodes, 3), None);
        assert_eq!(next_focus_stop(&nodes, 0), Some(5));
    }

    #[test]
    fn later_member_of_an_unchecked_group_is_unproven_outside_that_group() {
        // <a><r1><m><r2><z>: whether r2 follows m depends on browser state.
        let nodes = [
            stop(None, 0),
            radio(None, 0, 1, false),
            stop(None, 0),
            radio(None, 0, 1, false),
            stop(None, 0),
        ];
        assert_eq!(next_focus_stop(&nodes, 0), Some(1));
        assert_eq!(next_focus_stop(&nodes, 1), Some(2));
        assert_eq!(next_focus_stop(&nodes, 2), None);
        assert_eq!(next_focus_stop(&nodes, 3), Some(4));
    }

    #[test]
    fn radio_groups_are_tracked_across_scopes() {
        // Document group 1 is split by a shadow tree holding its own group 2.
        let nodes = [
            stop(None, 0),                   // 0 a
            radio(None, 0, 1, false),        // 1 r1
            node(None, FocusKind::Scope, 0), // 2 host
            radio(Some(2), 0, 2, false),     // 3 s1
            radio(Some(2), 0, 2, true),      // 4 s2
            radio(None, 0, 1, false),        // 5 r3
            stop(None, 0),                   // 6 z
        ];
        assert_eq!(tour(&nodes, 0), [1, 4]);
        assert_eq!(next_focus_stop(&nodes, 4), None);
        assert_eq!(next_focus_stop(&nodes, 5), Some(6));
    }

    #[test]
    fn scope_planner_rejects_malformed_trees() {
        let valid = [
            node(None, FocusKind::Scope, 0),
            stop(Some(0), 0),
            stop(None, 0),
        ];
        assert_eq!(next_focus_stop(&valid, 1), Some(2));
        // A source that is not a stop, or out of range.
        assert_eq!(next_focus_stop(&valid, 0), None);
        assert_eq!(next_focus_stop(&valid, 3), None);
        // Owners must precede their members and be scope owners.
        assert_eq!(
            next_focus_stop(&[stop(Some(1), 0), node(None, FocusKind::Scope, 0)], 0),
            None
        );
        assert_eq!(next_focus_stop(&[stop(None, 0), stop(Some(0), 0)], 0), None);
        assert_eq!(
            next_focus_stop(&[node(None, FocusKind::Opaque, 0), stop(Some(0), 0)], 1),
            None
        );
        assert_eq!(next_focus_stop(&[stop(Some(0), 0), stop(None, 0)], 1), None);
        // Tabindex range and radio groups.
        assert_eq!(
            next_focus_stop(&[stop(None, 0), stop(None, 32_768)], 0),
            None
        );
        let two_checked = [
            stop(None, 0),
            radio(None, 0, 1, true),
            radio(None, 0, 1, true),
        ];
        assert_eq!(next_focus_stop(&two_checked, 0), None);
        assert_eq!(
            next_focus_stop(&[stop(None, 0), radio(None, 0, 2, false)], 0),
            None
        );
        let radio_scope = FocusNode {
            radio: Some((0, false)),
            ..node(None, FocusKind::Scope, 0)
        };
        assert_eq!(next_focus_stop(&[stop(None, 0), radio_scope], 0), None);
    }

    #[test]
    fn scope_planner_bounds_depth_and_size() {
        let chain = |depth: usize| {
            let mut nodes = vec![node(None, FocusKind::Scope, 0)];
            for parent in 0..depth - 1 {
                nodes.push(node(Some(parent), FocusKind::Scope, 0));
            }
            nodes.push(stop(Some(depth - 1), 0));
            nodes.push(stop(None, 0));
            nodes
        };
        let deep = chain(MAX_SCOPE_DEPTH);
        assert_eq!(
            next_focus_stop(&deep, deep.len() - 2),
            Some(deep.len() - 1)
        );
        let deeper = chain(MAX_SCOPE_DEPTH + 1);
        assert_eq!(next_focus_stop(&deeper, deeper.len() - 2), None);
        assert_eq!(
            next_focus_stop(&vec![stop(None, 0); MAX_CANDIDATES], 0),
            Some(1)
        );
        assert_eq!(
            next_focus_stop(&vec![stop(None, 0); MAX_CANDIDATES + 1], 0),
            None
        );
    }

    #[test]
    fn wire_form_rejects_unknown_kinds_and_inconsistent_radios() {
        assert_eq!(
            FocusNode::from_wire(-1, 0, 3, None, false),
            Some(stop(None, 3))
        );
        assert_eq!(
            FocusNode::from_wire(4, 0, 0, Some(2), true),
            Some(radio(Some(4), 0, 2, true))
        );
        assert_eq!(
            FocusNode::from_wire(0, 3, 0, None, false),
            Some(node(Some(0), FocusKind::Frame, 0))
        );
        assert_eq!(FocusNode::from_wire(-2, 0, 0, None, false), None);
        assert_eq!(FocusNode::from_wire(-1, 5, 0, None, false), None);
        assert_eq!(FocusNode::from_wire(-1, 0, 0, None, true), None);
    }
}
