use crate::{
    uia_connection::ComRef,
    uia_read::{acquire, vtable, Out, Raw},
};
use std::{collections::VecDeque, mem::ManuallyDrop};

type NavigateMethod = unsafe extern "system" fn(Raw, Raw, Out) -> i32;

#[repr(C)]
struct TreeWalker {
    unknown: [usize; 3],
    parent: NavigateMethod,
    first_child: NavigateMethod,
    last_child: usize,
    next_sibling: NavigateMethod,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeResult {
    Complete,
    Stopped,
    WalkerUnavailable,
    BoundExceeded,
    FirstChildFailed,
    NextSiblingFailed,
    ParentFailed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    Continue,
    DontPublishChildren,
    Prune,
    Stop,
}

trait Navigation {
    type Node;
    fn first(&self, node: &Self::Node) -> Result<Option<Self::Node>, TreeResult>;
    fn next(&self, node: &Self::Node) -> Result<Option<Self::Node>, TreeResult>;
    fn parent(&self, node: &Self::Node) -> Result<Option<Self::Node>, TreeResult>;
}

impl Navigation for ComRef {
    type Node = ComRef;

    fn first(&self, node: &ComRef) -> Result<Option<ComRef>, TreeResult> {
        acquire(|out| unsafe { ((*vtable::<TreeWalker>(self.0)).first_child)(self.0, node.0, out) })
            .map_err(|_| TreeResult::FirstChildFailed)
    }

    fn next(&self, node: &ComRef) -> Result<Option<ComRef>, TreeResult> {
        acquire(|out| unsafe {
            ((*vtable::<TreeWalker>(self.0)).next_sibling)(self.0, node.0, out)
        })
        .map_err(|_| TreeResult::NextSiblingFailed)
    }

    fn parent(&self, node: &ComRef) -> Result<Option<ComRef>, TreeResult> {
        acquire(|out| unsafe { ((*vtable::<TreeWalker>(self.0)).parent)(self.0, node.0, out) })
            .map_err(|_| TreeResult::ParentFailed)
    }
}

struct DepthScan<F> {
    limit: usize,
    visited: usize,
    visit: F,
}

fn depth<N: Navigation>(
    tree: &N,
    current: &N::Node,
    level: usize,
    hidden: bool,
    scan: &mut DepthScan<impl FnMut(&N::Node, bool) -> Visit>,
) -> Result<(), TreeResult> {
    scan.visited += 1;
    if level > 48 || scan.visited > scan.limit {
        return Err(TreeResult::BoundExceeded);
    }
    let visit = (scan.visit)(current, hidden);
    match visit {
        Visit::Stop => return Err(TreeResult::Stopped),
        Visit::Prune => return Ok(()),
        _ => {}
    }
    let hidden = hidden || visit == Visit::DontPublishChildren;
    let mut child = tree.first(current)?;
    while let Some(node) = child {
        depth(tree, &node, level + 1, hidden, scan)?;
        child = tree.next(&node)?;
    }
    Ok(())
}

fn breadth<N: Navigation>(
    tree: &N,
    root: &N::Node,
    limit: usize,
    mut visit: impl FnMut(&N::Node, bool) -> Visit,
) -> Result<(), TreeResult> {
    let mut pending = VecDeque::new();
    let mut owned = None;
    let mut visited = 0;
    loop {
        let current = owned.as_ref().unwrap_or(root);
        visited += 1;
        if visited > limit {
            return Err(TreeResult::BoundExceeded);
        }
        match visit(current, false) {
            Visit::Stop => return Err(TreeResult::Stopped),
            Visit::Prune => {}
            _ => {
                let mut child = tree.first(current)?;
                while let Some(node) = child {
                    if visited + pending.len() >= limit {
                        return Err(TreeResult::BoundExceeded);
                    }
                    let next = tree.next(&node)?;
                    pending.push_back(node);
                    child = next;
                }
            }
        }
        owned = pending.pop_front();
        if owned.is_none() {
            return Ok(());
        }
    }
}

fn ancestors<N: Navigation>(
    tree: &N,
    root: &N::Node,
    limit: usize,
    mut visit: impl FnMut(&N::Node, bool) -> Visit,
) -> Result<(), TreeResult> {
    let mut owned = None;
    for _ in 0..limit {
        let current = owned.as_ref().unwrap_or(root);
        match visit(current, false) {
            Visit::Stop => return Err(TreeResult::Stopped),
            Visit::Prune => return Ok(()),
            _ => {}
        }
        owned = tree.parent(current)?;
        if owned.is_none() {
            return Err(TreeResult::ParentFailed);
        }
    }
    Err(TreeResult::BoundExceeded)
}

type Visitor = unsafe extern "C" fn(Raw, Raw, bool) -> u8;

/// # Safety
/// The walker and root are borrowed COM interfaces on the calling apartment.
/// The callback uses the element synchronously and AddRefs any pointer it retains.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_scan_tree(
    walker: Raw,
    root: Raw,
    mode: u8,
    limit: usize,
    visitor: Visitor,
    context: Raw,
) -> TreeResult {
    if walker.is_null() || root.is_null() {
        return TreeResult::WalkerUnavailable;
    }
    let walker = ManuallyDrop::new(ComRef(walker));
    let root = ManuallyDrop::new(ComRef(root));
    let visit = |node: &ComRef, hidden| match unsafe { visitor(context, node.0, hidden) } {
        0 => Visit::Continue,
        1 => Visit::DontPublishChildren,
        2 => Visit::Prune,
        _ => Visit::Stop,
    };
    let result = match mode {
        0 => depth(
            &*walker,
            &root,
            0,
            false,
            &mut DepthScan {
                limit,
                visited: 0,
                visit,
            },
        ),
        1 => breadth(&*walker, &root, limit, visit),
        2 => ancestors(&*walker, &root, limit, visit),
        _ => return TreeResult::WalkerUnavailable,
    };
    result.err().unwrap_or(TreeResult::Complete)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree;
    impl Navigation for Tree {
        type Node = u8;
        fn first(&self, node: &u8) -> Result<Option<u8>, TreeResult> {
            Ok(match node {
                1 => Some(2),
                2 => Some(4),
                _ => None,
            })
        }
        fn next(&self, node: &u8) -> Result<Option<u8>, TreeResult> {
            Ok((*node == 2).then_some(3))
        }
        fn parent(&self, node: &u8) -> Result<Option<u8>, TreeResult> {
            Ok(match node {
                4 => Some(2),
                2 | 3 => Some(1),
                _ => None,
            })
        }
    }

    #[test]
    fn navigation_failure_drops_all_owned_children_but_keeps_the_borrowed_root() {
        use std::{cell::Cell, rc::Rc};
        struct Node(u8, Rc<Cell<u8>>);
        impl Drop for Node {
            fn drop(&mut self) {
                self.1.set(self.1.get() + 1);
            }
        }
        struct Fault;
        impl Navigation for Fault {
            type Node = Node;
            fn first(&self, node: &Node) -> Result<Option<Node>, TreeResult> {
                Ok((node.0 == 1).then(|| Node(2, Rc::clone(&node.1))))
            }
            fn next(&self, node: &Node) -> Result<Option<Node>, TreeResult> {
                if node.0 == 2 {
                    return Ok(Some(Node(3, Rc::clone(&node.1))));
                }
                Err(TreeResult::NextSiblingFailed)
            }
            fn parent(&self, _: &Node) -> Result<Option<Node>, TreeResult> {
                unreachable!("breadth scan never reads parents");
            }
        }
        let released = Rc::new(Cell::new(0));
        let root = Node(1, Rc::clone(&released));
        assert_eq!(
            breadth(&Fault, &root, 8, |_, _| Visit::Continue),
            Err(TreeResult::NextSiblingFailed)
        );
        assert_eq!(released.get(), 2);
        drop(root);
        assert_eq!(released.get(), 3);
    }

    #[test]
    fn raw_snapshot_is_preorder_and_carries_only_the_active_suppressed_branch() {
        let mut seen = Vec::new();
        let mut scan = DepthScan {
            limit: 5,
            visited: 0,
            visit: |node: &u8, hidden| {
                seen.push((*node, hidden));
                if *node == 2 {
                    Visit::DontPublishChildren
                } else {
                    Visit::Continue
                }
            },
        };
        assert_eq!(depth(&Tree, &1, 0, false, &mut scan), Ok(()));
        assert_eq!(seen, [(1, false), (2, false), (4, true), (3, false)]);
    }

    #[test]
    fn verification_visits_breadth_first_and_limits_the_pending_queue() {
        let mut seen = Vec::new();
        assert_eq!(
            breadth(&Tree, &1, 4, |node, _| {
                seen.push(*node);
                Visit::Continue
            }),
            Ok(())
        );
        assert_eq!(seen, [1, 2, 3, 4]);
        assert_eq!(
            breadth(&Tree, &1, 2, |_, _| Visit::Continue),
            Err(TreeResult::BoundExceeded)
        );
        seen.clear();
        assert_eq!(
            breadth(&Tree, &1, 4, |node, _| {
                seen.push(*node);
                if *node == 2 {
                    Visit::Prune
                } else {
                    Visit::Continue
                }
            }),
            Ok(())
        );
        assert_eq!(seen, [1, 2, 3]);
    }

    #[test]
    fn ancestor_scan_preserves_stop_missing_parent_and_limit() {
        let mut seen = Vec::new();
        assert_eq!(
            ancestors(&Tree, &4, 3, |node, _| {
                seen.push(*node);
                if *node == 1 {
                    Visit::Stop
                } else {
                    Visit::Continue
                }
            }),
            Err(TreeResult::Stopped)
        );
        assert_eq!(seen, [4, 2, 1]);
        assert_eq!(
            ancestors(&Tree, &4, 2, |_, _| Visit::Continue),
            Err(TreeResult::BoundExceeded)
        );
        assert_eq!(
            ancestors(&Tree, &4, 10, |_, _| Visit::Continue),
            Err(TreeResult::ParentFailed)
        );
    }
}
