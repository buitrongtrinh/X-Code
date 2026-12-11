//! Shared DAG/tree linearizer for append-only JSONL harnesses (`ClaudeCode` and
//! `CommandCode`).
//!
//! When a user rewinds a conversation (`/rewind`), both harnesses append new
//! nodes pointing their `parentId`/`parentUuid` back to an earlier node instead
//! of rewriting the file. This module reconstructs the active linear branch by
//! locating the newest conversational leaf and walking parent pointers back to
//! the root.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

/// Lightweight descriptor of one JSONL record participating in a parent-linked tree.
#[derive(Debug, Clone, Copy)]
pub struct TreeNode<'a> {
    /// Index of this record in the original file slice.
    pub index: usize,
    /// Node identifier (`uuid` in Claude Code, `id` in Command Code).
    pub id: Option<&'a str>,
    /// Parent node identifier (`parentUuid` / `parentId`).
    pub parent_id: Option<&'a str>,
    /// Record timestamp, used to choose the newest active branch.
    pub timestamp: Option<DateTime<Utc>>,
    /// Whether this node represents an actual conversational turn (`user` / `assistant` / `toolResult`).
    pub is_conversational: bool,
}

/// Returns the indices of records along the active linear branch, ordered from
/// root to latest leaf.
///
/// - If no conversational nodes carry an `id`, falls back to returning all
///   record indices in original file order.
/// - Bookkeeping nodes sitting between two conversational nodes in the
///   `parent_id` chain are traversed seamlessly so the chain never breaks.
/// - Guards against malformed cycles in untrusted files.
#[must_use]
pub fn active_branch_indices(nodes: &[TreeNode<'_>]) -> Vec<usize> {
    if nodes.is_empty() {
        return Vec::new();
    }

    // Map node id -> latest slice index for that id.
    let mut id_to_idx: HashMap<&str, usize> = HashMap::with_capacity(nodes.len());
    for (pos, node) in nodes.iter().enumerate() {
        if let Some(id) = node.id.filter(|s| !s.is_empty()) {
            id_to_idx.insert(id, pos);
        }
    }

    // If the file doesn't use node IDs at all, fall back to linear file order.
    if id_to_idx.is_empty() {
        return nodes.iter().map(|n| n.index).collect();
    }

    let leaves = conversational_leaves(nodes, &id_to_idx);
    let Some(best_leaf_pos) = leaves.into_iter().max_by_key(|&pos| {
        let ts = nodes[pos]
            .timestamp
            .map_or(i64::MIN, |t| t.timestamp_millis());
        (ts, pos)
    }) else {
        return nodes.iter().map(|n| n.index).collect();
    };

    // Walk backward from best_leaf_pos through parent pointers to root.
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = Some(best_leaf_pos);

    while let Some(pos) = cursor {
        if !visited.insert(pos) {
            break; // cycle guard
        }
        chain.push(nodes[pos].index);
        cursor = nodes[pos]
            .parent_id
            .filter(|s| !s.is_empty())
            .and_then(|pid| id_to_idx.get(pid).copied());
    }

    chain.reverse();
    chain
}

/// Finds positions of all conversational leaf nodes (conversational nodes that
/// are not an ancestor of any other conversational node).
fn conversational_leaves(nodes: &[TreeNode<'_>], id_to_idx: &HashMap<&str, usize>) -> Vec<usize> {
    // Mark every node that has at least one conversational descendant.
    let mut has_conv_descendant = vec![false; nodes.len()];

    for (pos, node) in nodes.iter().enumerate() {
        if !node.is_conversational {
            continue;
        }
        let mut visited = HashSet::new();
        visited.insert(pos);
        let mut cursor = node
            .parent_id
            .filter(|s| !s.is_empty())
            .and_then(|pid| id_to_idx.get(pid).copied());

        while let Some(ancestor_pos) = cursor {
            if !visited.insert(ancestor_pos) {
                break;
            }
            if has_conv_descendant[ancestor_pos] {
                break; // already marked all the way up
            }
            has_conv_descendant[ancestor_pos] = true;
            cursor = nodes[ancestor_pos]
                .parent_id
                .filter(|s| !s.is_empty())
                .and_then(|pid| id_to_idx.get(pid).copied());
        }
    }

    nodes
        .iter()
        .enumerate()
        .filter(|(pos, node)| node.is_conversational && !has_conv_descendant[*pos])
        .map(|(pos, _)| pos)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts(secs: i64) -> Option<DateTime<Utc>> {
        Utc.timestamp_opt(secs, 0).single()
    }

    #[test]
    fn picks_newest_branch_and_drops_rewound_branch() {
        // Tree:
        // 0 (m1) -> 1 (m2) -> 2 (m3, abandoned @ t=30)
        //             \-> 3 (bookkeeping @ t=35) -> 4 (m4 @ t=40) -> 5 (m5 @ t=50)
        let nodes = vec![
            TreeNode {
                index: 0,
                id: Some("m1"),
                parent_id: None,
                timestamp: ts(10),
                is_conversational: true,
            },
            TreeNode {
                index: 1,
                id: Some("m2"),
                parent_id: Some("m1"),
                timestamp: ts(20),
                is_conversational: true,
            },
            TreeNode {
                index: 2,
                id: Some("m3"),
                parent_id: Some("m2"),
                timestamp: ts(30),
                is_conversational: true,
            },
            TreeNode {
                index: 3,
                id: Some("sys"),
                parent_id: Some("m2"),
                timestamp: ts(35),
                is_conversational: false,
            },
            TreeNode {
                index: 4,
                id: Some("m4"),
                parent_id: Some("sys"),
                timestamp: ts(40),
                is_conversational: true,
            },
            TreeNode {
                index: 5,
                id: Some("m5"),
                parent_id: Some("m4"),
                timestamp: ts(50),
                is_conversational: true,
            },
        ];

        assert_eq!(active_branch_indices(&nodes), vec![0, 1, 3, 4, 5]);
    }

    #[test]
    fn handles_cycles_without_infinite_loop() {
        let nodes = vec![
            TreeNode {
                index: 0,
                id: Some("a"),
                parent_id: Some("b"),
                timestamp: ts(10),
                is_conversational: true,
            },
            TreeNode {
                index: 1,
                id: Some("b"),
                parent_id: Some("a"),
                timestamp: ts(20),
                is_conversational: true,
            },
        ];

        // Even with a cycle, it terminates safely and returns a bounded path.
        let path = active_branch_indices(&nodes);
        assert!(path.len() <= 2);
    }
}
