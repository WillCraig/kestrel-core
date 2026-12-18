//! Branching undo tree with transaction grouping and selection restore.
//!
//! History is a tree, not a stack: undoing and then editing creates a new
//! branch instead of discarding the redo branch, so no history is ever lost
//! until it is pruned by the memory cap. This module is generic over the
//! edit type ([`Edit`]) and the selection type `S`; it knows nothing about
//! buffers, ropes or the editor model. The caller applies edits to its
//! document, records them here, and applies the [`Step`] edits returned by
//! undo/redo/jump back to the document.
//!
//! # Example
//!
//! ```
//! use kestrel_editor::undo::{Edit, RecordOptions, UndoTree};
//!
//! #[derive(Clone, Debug, PartialEq, Eq)]
//! enum DocEdit {
//!     Insert { pos: usize, ch: char },
//!     Delete { pos: usize, ch: char },
//! }
//!
//! impl Edit for DocEdit {
//!     fn invert(&self) -> Self {
//!         match *self {
//!             DocEdit::Insert { pos, ch } => DocEdit::Delete { pos, ch },
//!             DocEdit::Delete { pos, ch } => DocEdit::Insert { pos, ch },
//!         }
//!     }
//! }
//!
//! fn apply(doc: &mut Vec<char>, edit: &DocEdit) {
//!     match *edit {
//!         DocEdit::Insert { pos, ch } => doc.insert(pos, ch),
//!         DocEdit::Delete { pos, .. } => {
//!             doc.remove(pos);
//!         }
//!     }
//! }
//!
//! let mut doc: Vec<char> = Vec::new();
//! let mut tree = UndoTree::new(0usize); // selection = cursor offset
//!
//! // Two quick keystrokes group into one transaction.
//! apply(&mut doc, &DocEdit::Insert { pos: 0, ch: 'h' });
//! tree.record(
//!     DocEdit::Insert { pos: 0, ch: 'h' },
//!     0,
//!     1,
//!     0,
//!     RecordOptions::typing(),
//! )
//! .unwrap();
//! apply(&mut doc, &DocEdit::Insert { pos: 1, ch: 'i' });
//! tree.record(
//!     DocEdit::Insert { pos: 1, ch: 'i' },
//!     1,
//!     2,
//!     100,
//!     RecordOptions::typing(),
//! )
//! .unwrap();
//! tree.flush_pending();
//!
//! // One undo reverts the whole burst and restores the earlier selection.
//! let step = tree.undo().unwrap();
//! for edit in &step.edits {
//!     apply(&mut doc, edit);
//! }
//! assert!(doc.is_empty());
//! assert_eq!(step.selection, 0);
//!
//! let step = tree.redo().unwrap();
//! for edit in &step.edits {
//!     apply(&mut doc, edit);
//! }
//! assert_eq!(doc, vec!['h', 'i']);
//! assert_eq!(step.selection, 2);
//! ```

use std::error::Error;
use std::fmt;

/// An edit that can be inverted.
///
/// Implementations must guarantee that applying `invert()` after `self`
/// restores the exact state before `self` was applied, selections excluded
/// (selections are stored separately by the undo tree).
pub trait Edit: Clone {
    /// The edit that undoes this edit.
    fn invert(&self) -> Self;
}

/// Default typing-group window: consecutive typing edits this close together
/// (in milliseconds) form one undo step.
pub const GROUP_WINDOW_MS: u64 = 300;

/// Default cap on retained transactions (tree nodes carrying edits).
pub const DEFAULT_MAX_TRANSACTIONS: usize = 1024;

/// Default cap on retained edits across all transactions.
pub const DEFAULT_MAX_EDITS: usize = 65_536;

/// Identifier of a history node. Ids are never reused; the root is `0`.
pub type NodeId = u64;

/// Limits on retained history. When a cap is exceeded the oldest dead
/// branches are pruned first, then the oldest transactions on the current
/// chain (which become an un-undoable floor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndoConfig {
    /// Maximum number of retained transactions. Clamped to at least 1.
    pub max_transactions: usize,
    /// Maximum total retained edits (best effort: a single transaction
    /// larger than this is kept whole). Clamped to at least 1.
    pub max_edits: usize,
    /// Typing-group window in milliseconds.
    pub group_window_ms: u64,
}

impl UndoConfig {
    /// Creates a config with the given caps; zero caps are clamped to 1.
    pub fn new(max_transactions: usize, max_edits: usize, group_window_ms: u64) -> Self {
        Self {
            max_transactions: max_transactions.max(1),
            max_edits: max_edits.max(1),
            group_window_ms,
        }
    }
}

impl Default for UndoConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_TRANSACTIONS, DEFAULT_MAX_EDITS, GROUP_WINDOW_MS)
    }
}

/// How a recorded edit participates in automatic grouping.
///
/// `groupable` edits (typing) merge into the pending group while each
/// arrives within the group window of the previous edit and no cursor jump
/// intervenes. Non-groupable edits always form their own transaction.
/// `cursor_jump` marks a non-edit cursor move (arrow keys, click, search
/// jump, ...); it always breaks the current group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecordOptions {
    /// This edit may group with neighbouring typing edits.
    pub groupable: bool,
    /// The cursor moved without editing since the previous edit.
    pub cursor_jump: bool,
}

impl RecordOptions {
    /// A typing edit that may group with the previous one.
    pub const fn typing() -> Self {
        Self {
            groupable: true,
            cursor_jump: false,
        }
    }

    /// A standalone edit that always forms its own transaction.
    pub const fn standalone() -> Self {
        Self {
            groupable: false,
            cursor_jump: false,
        }
    }

    /// A typing edit recorded right after a cursor jump; breaks the group.
    pub const fn typing_after_jump() -> Self {
        Self {
            groupable: true,
            cursor_jump: true,
        }
    }
}

/// Edits to apply, in order, plus the selection to restore afterwards.
///
/// Returned by `undo`, `redo`, `redo_to`/`switch_branch` and the jump
/// methods. `from` is the node that was current before the move and `to`
/// the node that is current afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step<E, S> {
    /// Edits to apply to the document, in order.
    pub edits: Vec<E>,
    /// Selection to restore after applying `edits`.
    pub selection: S,
    /// Node current before this step.
    pub from: NodeId,
    /// Node current after this step.
    pub to: NodeId,
}

/// One committed transaction: ordered edits plus the selections from
/// before the first edit and after the last edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction<E, S> {
    edits: Vec<E>,
    selection_before: S,
    selection_after: S,
    created_at_ms: u64,
    last_edit_at_ms: u64,
}

impl<E, S> Transaction<E, S> {
    /// The edits, in the order they were applied.
    pub fn edits(&self) -> &[E] {
        &self.edits
    }

    /// Number of edits in this transaction.
    pub fn len(&self) -> usize {
        self.edits.len()
    }

    /// Whether this transaction holds no edits (empty transactions are
    /// normally discarded instead of being committed).
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// Selection before the first edit of this transaction.
    pub fn selection_before(&self) -> &S {
        &self.selection_before
    }

    /// Selection after the last edit of this transaction.
    pub fn selection_after(&self) -> &S {
        &self.selection_after
    }

    /// Timestamp (ms) of the first edit, or of `begin_transaction`.
    pub fn created_at_ms(&self) -> u64 {
        self.created_at_ms
    }

    /// Timestamp (ms) of the last edit (or transaction end).
    pub fn last_edit_at_ms(&self) -> u64 {
        self.last_edit_at_ms
    }
}

/// Snapshot describing one retained history node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo<S> {
    /// This node's id.
    pub id: NodeId,
    /// Parent node id, or `None` for the retained root.
    pub parent: Option<NodeId>,
    /// Child node ids in creation order.
    pub children: Vec<NodeId>,
    /// Child `redo` follows: the most recently created or navigated-to.
    pub preferred_child: Option<NodeId>,
    /// Timestamp (ms) when this node's transaction began (0 for the root).
    pub created_at_ms: u64,
    /// Edits in this node's transaction (0 for the root).
    pub edit_count: usize,
    /// Selection at this node (after its transaction; the initial
    /// selection for the root).
    pub selection_after: S,
}

/// Errors returned by undo tree operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoError {
    /// `begin_transaction` was called while an explicit transaction is
    /// already open.
    TransactionAlreadyOpen,
    /// An explicit-transaction operation was called with none open.
    NoTransactionOpen,
    /// No node with this id was ever created.
    UnknownNode(NodeId),
    /// This node existed but was pruned by the memory cap.
    PrunedNode(NodeId),
    /// The node is not a child of the current node, so it cannot be
    /// reached by a single redo/branch-switch step.
    NotChildOfCurrent {
        /// Requested node.
        node: NodeId,
        /// Node that was current.
        current: NodeId,
    },
}

impl fmt::Display for UndoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UndoError::TransactionAlreadyOpen => {
                write!(f, "an explicit transaction is already open")
            }
            UndoError::NoTransactionOpen => write!(f, "no explicit transaction is open"),
            UndoError::UnknownNode(id) => write!(f, "unknown undo node {id}"),
            UndoError::PrunedNode(id) => write!(f, "undo node {id} was pruned"),
            UndoError::NotChildOfCurrent { node, current } => {
                write!(f, "node {node} is not a child of current node {current}")
            }
        }
    }
}

impl Error for UndoError {}

#[derive(Debug, Clone)]
struct Node<E, S> {
    parent: Option<NodeId>,
    children: Vec<NodeId>,
    preferred_child: Option<NodeId>,
    transaction: Option<Transaction<E, S>>,
    created_at_ms: u64,
    selection_after: S,
}

#[derive(Debug, Clone)]
struct OpenTransaction<E, S> {
    edits: Vec<E>,
    selection_before: S,
    selection_after: S,
    started_at_ms: u64,
    last_edit_at_ms: u64,
    explicit: bool,
    groupable: bool,
}

/// A branching undo tree over edits `E` with selections of type `S`.
///
/// Committed nodes are immutable — the only mutations after commit are
/// navigation metadata (`preferred_child`) and pruning — which keeps the
/// tree invariants simple. Edits recorded since the last commit live in a
/// pending transaction; `undo`/`redo`/jump first commit it, so one undo
/// reverts a whole typing burst. Timestamps are caller-supplied monotonic
/// milliseconds, which keeps grouping deterministic and testable.
///
/// `S` needs no bounds beyond `Clone`: cursor-jump detection is reported
/// by the caller via [`RecordOptions::cursor_jump`] rather than by
/// comparing selections.
#[derive(Debug, Clone)]
pub struct UndoTree<E: Edit, S: Clone> {
    nodes: Vec<Option<Node<E, S>>>,
    current: NodeId,
    config: UndoConfig,
    pending: Option<OpenTransaction<E, S>>,
    retained_transactions: usize,
    retained_edits: usize,
}

impl<E: Edit, S: Clone> UndoTree<E, S> {
    /// Creates an empty tree whose root selection is `initial_selection`,
    /// with the default [`UndoConfig`].
    pub fn new(initial_selection: S) -> Self {
        Self::with_config(initial_selection, UndoConfig::default())
    }

    /// Creates an empty tree with the given config (caps are clamped to
    /// at least 1).
    pub fn with_config(initial_selection: S, config: UndoConfig) -> Self {
        let config = UndoConfig::new(
            config.max_transactions,
            config.max_edits,
            config.group_window_ms,
        );
        Self {
            nodes: vec![Some(Node {
                parent: None,
                children: Vec::new(),
                preferred_child: None,
                transaction: None,
                created_at_ms: 0,
                selection_after: initial_selection,
            })],
            current: 0,
            config,
            pending: None,
            retained_transactions: 0,
            retained_edits: 0,
        }
    }

    /// The active limits.
    pub fn config(&self) -> &UndoConfig {
        &self.config
    }

    /// The node the document currently corresponds to. Pending (not yet
    /// committed) edits are not reflected until they are flushed.
    pub fn current_node(&self) -> NodeId {
        self.current
    }

    /// The retained root: ancestor of every retained node. After chain
    /// pruning this is the oldest retained transaction's node, stripped
    /// of its transaction, and undo cannot go past it.
    pub fn root_node(&self) -> NodeId {
        let mut id = self.current;
        while let Some(parent) = self.parent_of(id) {
            id = parent;
        }
        id
    }

    /// Parent of a retained node (`None` for the root or unknown ids).
    pub fn parent_of(&self, node: NodeId) -> Option<NodeId> {
        self.slot(node).and_then(|n| n.parent)
    }

    /// Whether this node is retained (created and not pruned).
    pub fn contains(&self, node: NodeId) -> bool {
        self.slot(node).is_some()
    }

    /// Number of retained nodes, including the root.
    pub fn node_count(&self) -> usize {
        self.nodes.iter().filter(|s| s.is_some()).count()
    }

    /// Number of retained transactions (nodes carrying edits).
    pub fn transaction_count(&self) -> usize {
        self.retained_transactions
    }

    /// Total retained edits across all transactions (excludes pending).
    pub fn edit_count(&self) -> usize {
        self.retained_edits
    }

    /// Edits in the pending (uncommitted) transaction, in order. Empty
    /// when nothing is pending.
    pub fn pending_edits(&self) -> &[E] {
        self.pending.as_ref().map_or(&[], |p| p.edits.as_slice())
    }

    /// Edits in the pending (uncommitted) transaction, if any.
    pub fn pending_edit_count(&self) -> usize {
        self.pending.as_ref().map_or(0, |p| p.edits.len())
    }

    /// Whether an explicit transaction is open.
    pub fn is_transaction_open(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.explicit)
    }

    /// Whether `undo` would do something (commits pending edits first).
    pub fn can_undo(&self) -> bool {
        if self.pending_edit_count() > 0 {
            return true;
        }
        self.slot(self.current)
            .and_then(|n| n.transaction.as_ref())
            .is_some()
    }

    /// Whether `redo` would do something (commits pending edits first).
    pub fn can_redo(&self) -> bool {
        if self.pending.is_some() {
            return false;
        }
        match self.slot(self.current).and_then(|n| n.preferred_child) {
            Some(child) => self
                .slot(child)
                .and_then(|n| n.transaction.as_ref())
                .is_some(),
            None => false,
        }
    }

    /// Snapshot of a retained node, or `None` if unknown/pruned.
    pub fn node_info(&self, node: NodeId) -> Option<NodeInfo<S>> {
        let n = self.slot(node)?;
        Some(NodeInfo {
            id: node,
            parent: n.parent,
            children: n.children.clone(),
            preferred_child: n.preferred_child,
            created_at_ms: n.created_at_ms,
            edit_count: n.transaction.as_ref().map_or(0, |t| t.len()),
            selection_after: n.selection_after.clone(),
        })
    }

    /// The transaction committed at a node (`None` for the root and for
    /// unknown/pruned ids).
    pub fn transaction(&self, node: NodeId) -> Option<&Transaction<E, S>> {
        self.slot(node).and_then(|n| n.transaction.as_ref())
    }

    /// Children of a retained node, in creation order.
    pub fn children_of(&self, node: NodeId) -> Option<&[NodeId]> {
        self.slot(node).map(|n| n.children.as_slice())
    }

    /// Selection at a retained node (its `selection_after`).
    pub fn selection_at(&self, node: NodeId) -> Option<&S> {
        self.slot(node).map(|n| &n.selection_after)
    }

    /// All retained node ids in chronological order: by transaction
    /// start time, ties broken by id (creation order).
    pub fn history(&self) -> Vec<NodeId> {
        let mut ids: Vec<NodeId> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|_| i as NodeId))
            .collect();
        ids.sort_by_key(|&id| (self.slot(id).map_or(0, |n| n.created_at_ms), id));
        ids
    }

    /// Path from the retained root down to `node`, both inclusive.
    /// `None` if the node is unknown/pruned.
    pub fn path_from_root(&self, node: NodeId) -> Option<Vec<NodeId>> {
        if !self.contains(node) {
            return None;
        }
        let mut path = vec![node];
        let mut cur = node;
        while let Some(parent) = self.parent_of(cur) {
            path.push(parent);
            cur = parent;
        }
        path.reverse();
        Some(path)
    }

    /// The last node (chronologically) whose transaction started at or
    /// before `at_ms`, including the root. Pending edits are committed
    /// first, matching [`jump_to_time`](Self::jump_to_time).
    pub fn node_at_or_before_time(&mut self, at_ms: u64) -> Option<NodeId> {
        self.commit_open();
        self.history()
            .into_iter()
            .rev()
            .find(|&id| self.slot(id).map_or(0, |n| n.created_at_ms) <= at_ms)
            .or_else(|| self.contains(0).then_some(0))
            .filter(|&id| self.contains(id))
    }

    // -- Recording -------------------------------------------------------

    /// Records an already-applied edit.
    ///
    /// Inside an explicit transaction the edit is simply appended (the
    /// `selection_before`/`options` arguments are ignored). Otherwise a
    /// groupable (typing) edit joins the pending group when it arrives
    /// within the group window of the previous edit with no cursor jump;
    /// any other edit flushes the pending group and starts a new one. A
    /// non-groupable edit is committed immediately.
    ///
    /// Returns the new node id when this edit was committed as its own
    /// transaction by this call, otherwise `None` (the edit is pending).
    pub fn record(
        &mut self,
        edit: E,
        selection_before: S,
        selection_after: S,
        at_ms: u64,
        options: RecordOptions,
    ) -> Result<Option<NodeId>, UndoError> {
        if self.is_transaction_open() {
            let pending = self.pending.as_mut().expect("explicit pending");
            pending.edits.push(edit);
            pending.selection_after = selection_after;
            pending.last_edit_at_ms = at_ms;
            return Ok(None);
        }

        if self.pending.is_some() {
            let joins = options.groupable
                && !options.cursor_jump
                && self.pending.as_ref().is_some_and(|p| {
                    p.groupable
                        && at_ms.saturating_sub(p.last_edit_at_ms) <= self.config.group_window_ms
                });
            if joins {
                let pending = self.pending.as_mut().expect("pending");
                pending.edits.push(edit);
                pending.selection_after = selection_after;
                pending.last_edit_at_ms = at_ms;
                return Ok(None);
            }
            self.commit_open();
        }

        self.pending = Some(OpenTransaction {
            edits: vec![edit],
            selection_before,
            selection_after,
            started_at_ms: at_ms,
            last_edit_at_ms: at_ms,
            explicit: false,
            groupable: options.groupable,
        });
        if options.groupable {
            Ok(None)
        } else {
            Ok(self.commit_open())
        }
    }

    /// Opens an explicit transaction. Any pending implicit group is
    /// committed first. Edits are recorded with
    /// [`record_in_transaction`](Self::record_in_transaction) and the
    /// transaction becomes one undo step at
    /// [`end_transaction`](Self::end_transaction), regardless of timing.
    pub fn begin_transaction(&mut self, selection_before: S, at_ms: u64) -> Result<(), UndoError> {
        if self.is_transaction_open() {
            return Err(UndoError::TransactionAlreadyOpen);
        }
        self.commit_open();
        let selection_after = selection_before.clone();
        self.pending = Some(OpenTransaction {
            edits: Vec::new(),
            selection_before,
            selection_after,
            started_at_ms: at_ms,
            last_edit_at_ms: at_ms,
            explicit: true,
            groupable: false,
        });
        Ok(())
    }

    /// Appends an already-applied edit to the open explicit transaction.
    pub fn record_in_transaction(
        &mut self,
        edit: E,
        selection_after: S,
        at_ms: u64,
    ) -> Result<(), UndoError> {
        if !self.is_transaction_open() {
            return Err(UndoError::NoTransactionOpen);
        }
        let pending = self.pending.as_mut().expect("explicit pending");
        pending.edits.push(edit);
        pending.selection_after = selection_after;
        pending.last_edit_at_ms = at_ms;
        Ok(())
    }

    /// Commits the open explicit transaction as one node and returns its
    /// id. An empty transaction is discarded and returns `None`.
    pub fn end_transaction(&mut self, at_ms: u64) -> Result<Option<NodeId>, UndoError> {
        if !self.is_transaction_open() {
            return Err(UndoError::NoTransactionOpen);
        }
        if let Some(pending) = self.pending.as_mut() {
            if at_ms > pending.last_edit_at_ms {
                pending.last_edit_at_ms = at_ms;
            }
        }
        Ok(self.commit_open())
    }

    /// Discards the open explicit transaction without committing and
    /// returns its edits, so the caller can invert what it applied.
    /// Restoring the pre-transaction selection is the caller's job.
    pub fn abort_transaction(&mut self) -> Result<Vec<E>, UndoError> {
        if !self.is_transaction_open() {
            return Err(UndoError::NoTransactionOpen);
        }
        Ok(self.pending.take().expect("explicit pending").edits)
    }

    /// Commits the pending implicit group (e.g. on focus loss or a
    /// toolbar action), returning its node id. Does nothing while an
    /// explicit transaction is open; use
    /// [`end_transaction`](Self::end_transaction) for that.
    pub fn flush_pending(&mut self) -> Option<NodeId> {
        if self.is_transaction_open() {
            return None;
        }
        self.commit_open()
    }

    // -- Navigation ------------------------------------------------------

    /// Undoes one transaction: moves to the parent node and returns the
    /// inverse edits (in reverse order) plus the selection to restore.
    /// Any pending/open transaction is committed first, so undoing right
    /// after typing reverts the whole burst in one step.
    pub fn undo(&mut self) -> Option<Step<E, S>> {
        self.commit_open();
        let from = self.current;
        let node = self.slot(from)?;
        let transaction = node.transaction.as_ref()?;
        let parent = node.parent?;
        let edits = transaction
            .edits
            .iter()
            .rev()
            .map(Edit::invert)
            .collect::<Vec<_>>();
        let selection = transaction.selection_before.clone();
        self.set_preferred(parent, Some(from));
        self.current = parent;
        Some(Step {
            edits,
            selection,
            from,
            to: parent,
        })
    }

    /// Redoes one transaction, following the preferred (most recently
    /// created or visited) child branch.
    pub fn redo(&mut self) -> Option<Step<E, S>> {
        self.commit_open();
        let child = self.slot(self.current)?.preferred_child?;
        self.step_to_child(child).ok()
    }

    /// Switches to a specific child branch of the current node (one redo
    /// step onto that branch) and makes it the preferred child.
    pub fn redo_to(&mut self, child: NodeId) -> Result<Step<E, S>, UndoError> {
        self.commit_open();
        self.validate(child)?;
        if self.parent_of(child) != Some(self.current) {
            return Err(UndoError::NotChildOfCurrent {
                node: child,
                current: self.current,
            });
        }
        self.step_to_child(child)
    }

    /// Alias for [`redo_to`](Self::redo_to): switch to another branch.
    pub fn switch_branch(&mut self, child: NodeId) -> Result<Step<E, S>, UndoError> {
        self.redo_to(child)
    }

    /// Jumps to any retained node, earlier or later in time. The returned
    /// edits walk up to the lowest common ancestor (inverting each
    /// transaction) and then down to the target (replaying each), with
    /// the target's selection to restore. Preferred-child pointers along
    /// the path are updated so a following `redo` retraces the jump.
    pub fn jump_to(&mut self, target: NodeId) -> Result<Step<E, S>, UndoError> {
        self.commit_open();
        self.validate(target)?;
        let from = self.current;
        if target == from {
            return Ok(Step {
                edits: Vec::new(),
                selection: self.selection_at(from).expect("current").clone(),
                from,
                to: target,
            });
        }

        // Ancestors of current (inclusive) for LCA lookup.
        let mut up_chain: Vec<NodeId> = Vec::new();
        let mut cur = from;
        loop {
            up_chain.push(cur);
            match self.parent_of(cur) {
                Some(parent) => cur = parent,
                None => break,
            }
        }
        // Ancestor ids are ascending root-to-current (a parent is always
        // created before its children), so membership is a binary search.
        let mut ancestors: Vec<NodeId> = up_chain.clone();
        ancestors.reverse();

        // Lowest common ancestor: first node on target's way up that is
        // also an ancestor of current.
        let mut down_chain: Vec<NodeId> = Vec::new();
        let mut cur = target;
        while ancestors.binary_search(&cur).is_err() {
            down_chain.push(cur);
            cur = self.parent_of(cur).expect("retained nodes share a root");
        }
        let lca = cur;

        let mut edits: Vec<E> = Vec::new();
        for &id in up_chain.iter().take_while(|&&id| id != lca) {
            if let Some(tx) = self.transaction(id) {
                edits.extend(tx.edits.iter().rev().map(Edit::invert));
            }
            if let Some(parent) = self.parent_of(id) {
                self.set_preferred(parent, Some(id));
            }
        }
        down_chain.reverse();
        for &id in &down_chain {
            if let Some(tx) = self.transaction(id) {
                edits.extend(tx.edits.iter().cloned());
            }
            if let Some(parent) = self.parent_of(id) {
                self.set_preferred(parent, Some(id));
            }
        }

        let selection = self.selection_at(target).expect("validated").clone();
        self.current = target;
        Ok(Step {
            edits,
            selection,
            from,
            to: target,
        })
    }

    /// Jumps to the chronologically previous retained node, if any.
    pub fn jump_earlier(&mut self) -> Option<Step<E, S>> {
        self.commit_open();
        let history = self.history();
        let pos = history.iter().position(|&id| id == self.current)?;
        let target = *history.get(pos.checked_sub(1)?)?;
        self.jump_to(target).ok()
    }

    /// Jumps to the chronologically next retained node, if any.
    pub fn jump_later(&mut self) -> Option<Step<E, S>> {
        self.commit_open();
        let history = self.history();
        let pos = history.iter().position(|&id| id == self.current)?;
        let target = *history.get(pos + 1)?;
        self.jump_to(target).ok()
    }

    /// Jumps to the last node created at or before `at_ms` (see
    /// [`node_at_or_before_time`](Self::node_at_or_before_time)).
    pub fn jump_to_time(&mut self, at_ms: u64) -> Option<Step<E, S>> {
        let target = self.node_at_or_before_time(at_ms)?;
        self.jump_to(target).ok()
    }

    // -- Internals -------------------------------------------------------

    fn slot(&self, node: NodeId) -> Option<&Node<E, S>> {
        self.nodes.get(node as usize).and_then(|s| s.as_ref())
    }

    fn slot_mut(&mut self, node: NodeId) -> Option<&mut Node<E, S>> {
        self.nodes.get_mut(node as usize).and_then(|s| s.as_mut())
    }

    fn validate(&self, node: NodeId) -> Result<(), UndoError> {
        if self.slot(node).is_some() {
            Ok(())
        } else if (node as usize) < self.nodes.len() {
            Err(UndoError::PrunedNode(node))
        } else {
            Err(UndoError::UnknownNode(node))
        }
    }

    fn set_preferred(&mut self, node: NodeId, child: Option<NodeId>) {
        if let Some(slot) = self.slot_mut(node) {
            slot.preferred_child = child;
        }
    }

    fn step_to_child(&mut self, child: NodeId) -> Result<Step<E, S>, UndoError> {
        let from = self.current;
        let (edits, selection) = {
            let node = self.slot(child).ok_or(UndoError::PrunedNode(child))?;
            let tx = node.transaction.as_ref().expect("child has edits");
            (tx.edits.clone(), tx.selection_after.clone())
        };
        self.set_preferred(from, Some(child));
        self.current = child;
        Ok(Step {
            edits,
            selection,
            from,
            to: child,
        })
    }

    /// Commits any pending/open transaction. Empty transactions (only
    /// possible for explicit ones) are discarded.
    fn commit_open(&mut self) -> Option<NodeId> {
        let open = self.pending.take()?;
        if open.edits.is_empty() {
            return None;
        }
        let tx = Transaction {
            edits: open.edits,
            selection_before: open.selection_before,
            selection_after: open.selection_after.clone(),
            created_at_ms: open.started_at_ms,
            last_edit_at_ms: open.last_edit_at_ms,
        };
        self.retained_transactions += 1;
        self.retained_edits += tx.len();
        let id = self.nodes.len() as NodeId;
        let parent = self.current;
        self.nodes.push(Some(Node {
            parent: Some(parent),
            children: Vec::new(),
            preferred_child: None,
            transaction: Some(tx),
            created_at_ms: open.started_at_ms,
            selection_after: open.selection_after,
        }));
        if let Some(slot) = self.slot_mut(parent) {
            slot.children.push(id);
            slot.preferred_child = Some(id);
        }
        self.current = id;
        self.prune();
        Some(id)
    }

    fn over_cap(&self) -> bool {
        self.retained_transactions > self.config.max_transactions
            || self.retained_edits > self.config.max_edits
    }

    /// Prunes until within both caps or only the minimal current chain
    /// remains. Dead branches go first (oldest leaf first); when the
    /// history is a single chain, the oldest transaction is converted
    /// into the new un-undoable root. Every successful prune removes
    /// exactly one transaction, so the loop terminates.
    fn prune(&mut self) {
        while self.over_cap() && self.retained_transactions > 0 {
            if self.prune_oldest_dead_leaf() {
                continue;
            }
            if self.prune_oldest_on_current_chain() {
                continue;
            }
            // Only the current transaction remains (kept whole even if
            // it alone exceeds max_edits), or a defensive guard tripped.
            break;
        }
    }

    fn prune_oldest_dead_leaf(&mut self) -> bool {
        // Ancestors of current, ascending root-to-current (parent ids
        // always precede child ids), for binary-search membership.
        let mut ancestors: Vec<NodeId> = Vec::new();
        let mut cur = self.current;
        loop {
            ancestors.push(cur);
            match self.parent_of(cur) {
                Some(parent) => cur = parent,
                None => break,
            }
        }
        ancestors.reverse();
        let candidate = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|n| (i as NodeId, n)))
            .filter(|(id, n)| {
                *id != self.current
                    && ancestors.binary_search(id).is_err()
                    && n.children.is_empty()
                    && n.transaction.is_some()
            })
            .min_by_key(|(id, n)| (n.created_at_ms, *id))
            .map(|(id, _)| id);
        let Some(id) = candidate else {
            return false;
        };
        self.detach_and_drop(id)
    }

    fn prune_oldest_on_current_chain(&mut self) -> bool {
        let root = self.root_node();
        if root == self.current {
            return false;
        }
        // Child of the root on the path to current.
        let mut child = self.current;
        while let Some(parent) = self.parent_of(child) {
            if parent == root {
                break;
            }
            child = parent;
        }
        if child == self.current {
            return false; // never drop the current transaction
        }
        // Defensive: only convert when the root has this single child.
        // A root with other subtrees always has a dead leaf, which the
        // caller prunes first, so this should not trigger.
        if self.slot(root).map_or(0, |n| n.children.len()) != 1 {
            return false;
        }
        self.nodes[root as usize] = None;
        if let Some(slot) = self.slot_mut(child) {
            slot.parent = None;
            if let Some(tx) = slot.transaction.take() {
                self.retained_transactions -= 1;
                self.retained_edits -= tx.len();
            }
        }
        true
    }

    /// Removes a node, fixing its parent's child list and preferred
    /// pointer, and updates the retained counters.
    fn detach_and_drop(&mut self, id: NodeId) -> bool {
        let Some(parent) = self.parent_of(id) else {
            return false;
        };
        if let Some(slot) = self.slot_mut(parent) {
            slot.children.retain(|&c| c != id);
            if slot.preferred_child == Some(id) {
                slot.preferred_child = slot.children.last().copied();
            }
        }
        if let Some(node) = self.nodes[id as usize].take() {
            if let Some(tx) = node.transaction {
                self.retained_transactions -= 1;
                self.retained_edits -= tx.len();
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum TextEdit {
        Insert { pos: usize, ch: char },
        Delete { pos: usize, ch: char },
    }

    impl Edit for TextEdit {
        fn invert(&self) -> Self {
            match *self {
                TextEdit::Insert { pos, ch } => TextEdit::Delete { pos, ch },
                TextEdit::Delete { pos, ch } => TextEdit::Insert { pos, ch },
            }
        }
    }

    fn apply(doc: &mut Vec<char>, edit: &TextEdit) {
        match *edit {
            TextEdit::Insert { pos, ch } => doc.insert(pos, ch),
            TextEdit::Delete { pos, ch } => {
                assert_eq!(doc.remove(pos), ch, "delete must name the char");
            }
        }
    }

    fn apply_step(doc: &mut Vec<char>, step: &Step<TextEdit, usize>) {
        for edit in &step.edits {
            apply(doc, edit);
        }
    }

    type TestTree = UndoTree<TextEdit, usize>;

    fn ins(
        tree: &mut TestTree,
        doc: &mut Vec<char>,
        pos: usize,
        ch: char,
        at: u64,
        opts: RecordOptions,
    ) {
        let edit = TextEdit::Insert { pos, ch };
        apply(doc, &edit);
        tree.record(edit, pos, pos + 1, at, opts).unwrap();
    }

    #[track_caller]
    fn assert_tree_invariants<E, S>(tree: &UndoTree<E, S>)
    where
        E: Edit,
        S: Clone + PartialEq + std::fmt::Debug,
    {
        let current = tree.current_node();
        assert!(tree.contains(current), "current retained");
        let history = tree.history();
        let mut sorted = history.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), history.len(), "history ids unique");
        assert!(history.contains(&current));
        // Chronological order.
        for w in history.windows(2) {
            let a = tree.node_info(w[0]).unwrap();
            let b = tree.node_info(w[1]).unwrap();
            assert!(
                (a.created_at_ms, a.id) < (b.created_at_ms, b.id),
                "history chronological"
            );
        }
        // Exactly one root, carrying no transaction.
        let roots: Vec<NodeId> = history
            .iter()
            .copied()
            .filter(|&id| tree.parent_of(id).is_none())
            .collect();
        assert_eq!(roots.len(), 1, "exactly one retained root");
        assert!(tree.transaction(roots[0]).is_none());
        assert_eq!(tree.root_node(), roots[0]);

        let mut txs = 0usize;
        let mut edits = 0usize;
        for &id in &history {
            let info = tree.node_info(id).unwrap();
            for &child in &info.children {
                assert!(tree.contains(child));
                assert_eq!(tree.parent_of(child), Some(id), "child parent link");
            }
            if let Some(pref) = info.preferred_child {
                assert!(info.children.contains(&pref), "preferred is a child");
            }
            if let Some(tx) = tree.transaction(id) {
                txs += 1;
                edits += tx.len();
                assert_eq!(*tx.selection_after(), info.selection_after);
                assert_eq!(tx.created_at_ms(), info.created_at_ms);
            } else {
                assert_eq!(info.edit_count, 0);
            }
            assert_eq!(
                info.edit_count,
                tree.transaction(id).map_or(0, Transaction::len)
            );
        }
        assert_eq!(txs, tree.transaction_count(), "tx counter");
        assert_eq!(edits, tree.edit_count(), "edit counter");
        // Path to current is consistent.
        let path = tree.path_from_root(current).unwrap();
        assert_eq!(path.first(), Some(&roots[0]));
        assert_eq!(path.last(), Some(&current));
    }

    #[test]
    fn invert_roundtrips_through_apply() {
        let mut doc = vec!['a', 'b', 'c'];
        let edit = TextEdit::Delete { pos: 1, ch: 'b' };
        apply(&mut doc, &edit);
        assert_eq!(doc, vec!['a', 'c']);
        apply(&mut doc, &edit.invert());
        assert_eq!(doc, vec!['a', 'b', 'c']);
        assert_eq!(edit.invert().invert(), edit);
    }

    #[test]
    fn typing_within_window_groups_into_one_undo() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::typing());
        ins(&mut tree, &mut doc, 1, 'b', 100, RecordOptions::typing());
        // Exactly at the 300 ms boundary still groups.
        ins(&mut tree, &mut doc, 2, 'c', 400, RecordOptions::typing());
        assert_eq!(tree.pending_edit_count(), 3);
        let step = tree.undo().expect("one undo for the burst");
        apply_step(&mut doc, &step);
        assert!(doc.is_empty());
        assert_eq!(step.selection, 0);
        assert!(!tree.can_undo());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn typing_after_window_starts_new_transaction() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::typing());
        ins(&mut tree, &mut doc, 1, 'b', 301, RecordOptions::typing());
        tree.flush_pending();
        assert_eq!(tree.transaction_count(), 2);
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['a']);
        assert_eq!(step.selection, 1);
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        assert!(doc.is_empty());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn cursor_jump_and_standalone_edits_break_grouping() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::typing());
        // Cursor jump: quick, but a new undo step.
        ins(
            &mut tree,
            &mut doc,
            1,
            'b',
            10,
            RecordOptions::typing_after_jump(),
        );
        // Standalone edit never groups.
        ins(&mut tree, &mut doc, 2, 'c', 20, RecordOptions::standalone());
        ins(&mut tree, &mut doc, 3, 'd', 30, RecordOptions::standalone());
        tree.flush_pending();
        assert_eq!(tree.transaction_count(), 4);
        for expected in ["abc", "ab", "a", ""] {
            let step = tree.undo().unwrap();
            apply_step(&mut doc, &step);
            assert_eq!(doc.iter().collect::<String>(), expected);
        }
        assert_tree_invariants(&tree);
    }

    #[test]
    fn explicit_transaction_is_one_undo_step_regardless_of_timing() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        tree.begin_transaction(0, 0).unwrap();
        assert!(tree.is_transaction_open());
        assert_eq!(
            tree.begin_transaction(0, 1),
            Err(UndoError::TransactionAlreadyOpen)
        );
        for (i, ch) in ['x', 'y', 'z'].iter().enumerate() {
            let edit = TextEdit::Insert { pos: i, ch: *ch };
            apply(&mut doc, &edit);
            tree.record_in_transaction(edit, i + 1, 10_000 + i as u64)
                .unwrap();
        }
        // flush_pending is a no-op mid-transaction.
        assert_eq!(tree.flush_pending(), None);
        let node = tree.end_transaction(20_000).unwrap().unwrap();
        assert_eq!(tree.transaction(node).unwrap().len(), 3);
        assert_eq!(
            tree.end_transaction(20_001),
            Err(UndoError::NoTransactionOpen)
        );
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        assert!(doc.is_empty(), "all three edits undone together");
        assert_eq!(step.selection, 0);
        let step = tree.redo().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['x', 'y', 'z']);
        assert_eq!(step.selection, 3);
        assert_tree_invariants(&tree);
    }

    #[test]
    fn explicit_transaction_guards_and_abort() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        assert_eq!(
            tree.record_in_transaction(TextEdit::Insert { pos: 0, ch: 'a' }, 1, 0),
            Err(UndoError::NoTransactionOpen)
        );
        assert_eq!(tree.abort_transaction(), Err(UndoError::NoTransactionOpen));

        tree.begin_transaction(0, 0).unwrap();
        let edit = TextEdit::Insert { pos: 0, ch: 'a' };
        apply(&mut doc, &edit);
        tree.record_in_transaction(edit.clone(), 1, 5).unwrap();
        let aborted = tree.abort_transaction().unwrap();
        assert_eq!(aborted, vec![edit.clone()]);
        for e in aborted.iter().map(|e| e.invert()).collect::<Vec<_>>() {
            apply(&mut doc, &e);
        }
        assert!(doc.is_empty());
        assert_eq!(tree.transaction_count(), 0);
        assert!(!tree.can_undo());

        // Empty explicit transaction is discarded, not an error.
        tree.begin_transaction(0, 10).unwrap();
        assert_eq!(tree.end_transaction(11), Ok(None));
        assert_eq!(tree.transaction_count(), 0);
        assert_tree_invariants(&tree);
    }

    #[test]
    fn record_inside_explicit_transaction_appends() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        tree.begin_transaction(0, 0).unwrap();
        ins(&mut tree, &mut doc, 0, 'a', 5000, RecordOptions::typing());
        ins(
            &mut tree,
            &mut doc,
            1,
            'b',
            9000,
            RecordOptions::standalone(),
        );
        let node = tree.end_transaction(9001).unwrap().unwrap();
        assert_eq!(tree.transaction(node).unwrap().len(), 2);
        assert_tree_invariants(&tree);
    }

    #[test]
    fn branching_preserves_redo_history_and_switches() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::standalone()); // branch A
        let node_a = tree.current_node();
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        ins(
            &mut tree,
            &mut doc,
            0,
            'b',
            100,
            RecordOptions::standalone(),
        ); // branch B
        let node_b = tree.current_node();
        assert_ne!(node_a, node_b);
        assert_eq!(tree.children_of(0).unwrap(), &[node_a, node_b]);

        // Redo follows the newest branch (B).
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        let step = tree.redo().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['b']);
        assert_eq!(step.to, node_b);

        // Switch back to branch A explicitly.
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        let step = tree.switch_branch(node_a).unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['a']);
        assert_eq!(step.selection, 1);

        // redo_to validates lineage.
        assert_eq!(
            tree.redo_to(node_a),
            Err(UndoError::NotChildOfCurrent {
                node: node_a,
                current: node_a,
            })
        );
        assert_tree_invariants(&tree);
    }

    #[test]
    fn jump_to_moves_across_branches_via_lca() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::standalone());
        ins(&mut tree, &mut doc, 1, 'b', 10, RecordOptions::standalone());
        let deep_a = tree.current_node();
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step); // back to "a"
        ins(&mut tree, &mut doc, 1, 'x', 20, RecordOptions::standalone()); // "ax"
        let deep_b = tree.current_node();

        // Jump from deep_b to deep_a: undo x, redo b (via LCA "a").
        let step = tree.jump_to(deep_a).unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['a', 'b']);
        assert_eq!(step.selection, 2);
        assert_eq!(step.from, deep_b);
        assert_eq!(step.to, deep_a);

        // Jump to root and back down the other branch.
        let step = tree.jump_to(0).unwrap();
        apply_step(&mut doc, &step);
        assert!(doc.is_empty());
        assert_eq!(step.selection, 0);
        let step = tree.jump_to(deep_b).unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['a', 'x']);

        // Jump failures.
        assert_eq!(tree.jump_to(999), Err(UndoError::UnknownNode(999)));
        // Jumping to current is a no-op step.
        let step = tree.jump_to(deep_b).unwrap();
        assert!(step.edits.is_empty());
        assert_eq!(step.selection, 2);
        assert_tree_invariants(&tree);
    }

    #[test]
    fn jump_earlier_later_and_by_time() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(0);
        ins(
            &mut tree,
            &mut doc,
            0,
            'a',
            100,
            RecordOptions::standalone(),
        );
        let n1 = tree.current_node();
        ins(
            &mut tree,
            &mut doc,
            1,
            'b',
            200,
            RecordOptions::standalone(),
        );
        let n2 = tree.current_node();
        ins(
            &mut tree,
            &mut doc,
            2,
            'c',
            300,
            RecordOptions::standalone(),
        );
        let n3 = tree.current_node();

        assert_eq!(tree.node_at_or_before_time(250), Some(n2));
        assert_eq!(tree.node_at_or_before_time(300), Some(n3));
        assert_eq!(tree.node_at_or_before_time(99), Some(0));

        let step = tree.jump_earlier().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(step.to, n2);
        assert_eq!(doc, vec!['a', 'b']);
        let step = tree.jump_to_time(100).unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(step.to, n1);
        assert_eq!(doc, vec!['a']);
        let step = tree.jump_later().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(step.to, n2);
        let step = tree.jump_to_time(10_000).unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(step.to, n3);
        assert!(tree.jump_later().is_none());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn undo_redo_at_ends_return_none_and_selections_restore() {
        let mut doc = Vec::new();
        let mut tree = TestTree::new(5);
        assert!(tree.undo().is_none());
        assert!(tree.redo().is_none());
        // First insert recorded with the true initial selection (5) as
        // "before"; the helper would pass its position (0) instead.
        let edit = TextEdit::Insert { pos: 0, ch: 'a' };
        apply(&mut doc, &edit);
        tree.record(edit, 5, 1, 0, RecordOptions::standalone())
            .unwrap();
        ins(&mut tree, &mut doc, 1, 'b', 10, RecordOptions::standalone());
        assert!(!tree.can_redo());
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(step.selection, 1, "selection before second insert");
        assert!(tree.can_redo());
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(step.selection, 5, "initial selection at root");
        assert!(tree.undo().is_none());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn pruning_removes_oldest_dead_branches_first() {
        let config = UndoConfig::new(3, 100, 300);
        let mut doc = Vec::new();
        let mut tree = TestTree::with_config(0, config);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::standalone());
        let a = tree.current_node();
        ins(&mut tree, &mut doc, 1, 'b', 10, RecordOptions::standalone());
        // Abandon the a->b chain for a competing branch at the root.
        let step = tree.jump_to(0).unwrap();
        apply_step(&mut doc, &step);
        ins(&mut tree, &mut doc, 0, 'x', 20, RecordOptions::standalone());
        let x = tree.current_node();
        ins(&mut tree, &mut doc, 1, 'y', 30, RecordOptions::standalone());
        ins(&mut tree, &mut doc, 2, 'z', 40, RecordOptions::standalone());
        assert!(tree.transaction_count() <= 3, "cap respected");
        assert!(tree.contains(x), "current branch survives");
        assert!(!tree.contains(a), "oldest dead branch pruned");
        assert_eq!(tree.jump_to(a), Err(UndoError::PrunedNode(a)));
        assert_eq!(doc, vec!['x', 'y', 'z']);
        // Undo still works to the retained floor.
        for expected in ["xy", "x"] {
            let step = tree.undo().unwrap();
            apply_step(&mut doc, &step);
            assert_eq!(doc.iter().collect::<String>(), expected);
        }
        assert_tree_invariants(&tree);
    }

    #[test]
    fn pruning_single_chain_creates_new_root() {
        let config = UndoConfig::new(2, 100, 300);
        let mut doc = Vec::new();
        let mut tree = TestTree::with_config(0, config);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::standalone());
        ins(&mut tree, &mut doc, 1, 'b', 10, RecordOptions::standalone());
        let root_before = tree.root_node();
        ins(&mut tree, &mut doc, 2, 'c', 20, RecordOptions::standalone());
        assert_eq!(tree.transaction_count(), 2);
        assert_ne!(tree.root_node(), root_before);
        assert_eq!(tree.transaction(tree.root_node()), None);
        // Can undo twice (to the new root), not three times.
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['a', 'b']);
        let step = tree.undo().unwrap();
        apply_step(&mut doc, &step);
        assert_eq!(doc, vec!['a'], "state at retained root");
        assert_eq!(step.selection, 1);
        assert!(tree.undo().is_none());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn pruning_by_edit_cap_keeps_single_huge_transaction() {
        let config = UndoConfig::new(10, 2, 300);
        let mut doc = Vec::new();
        let mut tree = TestTree::with_config(0, config);
        ins(&mut tree, &mut doc, 0, 'a', 0, RecordOptions::standalone());
        ins(&mut tree, &mut doc, 1, 'b', 10, RecordOptions::standalone());
        assert_eq!(tree.edit_count(), 2);
        // One committed transaction of 3 edits exceeds max_edits=2 but is
        // kept whole rather than dropped.
        tree.begin_transaction(2, 20).unwrap();
        for i in 0..3 {
            let edit = TextEdit::Insert {
                pos: 2 + i,
                ch: char::from(b'c' + i as u8),
            };
            apply(&mut doc, &edit);
            tree.record_in_transaction(edit, 3 + i, 21).unwrap();
        }
        tree.end_transaction(22).unwrap();
        assert_eq!(tree.edit_count(), 3, "single tx kept whole");
        assert_eq!(tree.transaction_count(), 1);
        assert!(tree.can_undo());
        assert_tree_invariants(&tree);
    }

    #[test]
    fn generic_over_selection_type() {
        use std::collections::BTreeSet;
        // A set-of-cursors selection, as an editor model would use.
        let mut doc = Vec::new();
        let mut tree: UndoTree<TextEdit, BTreeSet<usize>> = UndoTree::new(BTreeSet::from([0]));
        let edit = TextEdit::Insert { pos: 0, ch: 'a' };
        apply(&mut doc, &edit);
        tree.record(
            edit,
            BTreeSet::from([0]),
            BTreeSet::from([1]),
            0,
            RecordOptions::standalone(),
        )
        .unwrap();
        let step = tree.undo().unwrap();
        assert_eq!(step.selection, BTreeSet::from([0]));
        assert_tree_invariants(&tree);
    }

    // -- Property tests ----------------------------------------------------

    mod proptest_model {
        use super::*;
        use tear_pbt::prelude::*;

        #[derive(Debug, Clone)]
        enum Op {
            Insert {
                pos: u8,
                ch: u8,
                dt: u16,
                typing: bool,
                jump: bool,
            },
            Delete {
                pos: u8,
                dt: u16,
            },
            Explicit {
                pos: u8,
                ch: u8,
                n: u8,
                dt: u16,
            },
            Undo,
            Redo,
            Flush,
            JumpEarlier,
            JumpLater,
            JumpToIndex(u8),
        }

        fn op_strategy() -> Gen<Op> {
            let any_u8 = || gens::u8_range(u8::MIN..=u8::MAX);
            gens::one_of(vec![
                gens::tuple((
                    any_u8(),
                    any_u8(),
                    gens::u16_range(0..=400),
                    gens::bool(),
                    gens::bool(),
                ))
                .map(|(pos, ch, dt, typing, jump)| Op::Insert {
                    pos,
                    ch,
                    dt,
                    typing,
                    jump,
                }),
                gens::tuple((any_u8(), gens::u16_range(0..=400)))
                    .map(|(pos, dt)| Op::Delete { pos, dt }),
                gens::tuple((
                    any_u8(),
                    any_u8(),
                    gens::u8_range(1..=3),
                    gens::u16_range(0..=400),
                ))
                .map(|(pos, ch, n, dt)| Op::Explicit { pos, ch, n, dt }),
                gens::constant(Op::Undo),
                gens::constant(Op::Redo),
                gens::constant(Op::Flush),
                gens::constant(Op::JumpEarlier),
                gens::constant(Op::JumpLater),
                any_u8().map(Op::JumpToIndex),
            ])
        }

        fn ch_of(b: u8) -> char {
            char::from(b'a' + (b % 26))
        }

        fn run(ops: Vec<Op>, config: UndoConfig, replay: bool) {
            let mut doc: Vec<char> = Vec::new();
            let mut tree = TestTree::with_config(0usize, config);
            let mut sel = 0usize;
            let mut now = 0u64;

            for (i, op) in ops.iter().enumerate() {
                match *op {
                    Op::Insert {
                        pos,
                        ch,
                        dt,
                        typing,
                        jump,
                    } => {
                        now += u64::from(dt);
                        let p = usize::from(pos) % (doc.len() + 1);
                        let c = ch_of(ch);
                        let edit = TextEdit::Insert { pos: p, ch: c };
                        apply(&mut doc, &edit);
                        let opts = if typing {
                            if jump {
                                RecordOptions::typing_after_jump()
                            } else {
                                RecordOptions::typing()
                            }
                        } else {
                            RecordOptions::standalone()
                        };
                        tree.record(edit, sel, p + 1, now, opts).unwrap();
                        sel = p + 1;
                    }
                    Op::Delete { pos, dt } => {
                        now += u64::from(dt);
                        if !doc.is_empty() {
                            let p = usize::from(pos) % doc.len();
                            let edit = TextEdit::Delete { pos: p, ch: doc[p] };
                            apply(&mut doc, &edit);
                            tree.record(edit, sel, p, now, RecordOptions::standalone())
                                .unwrap();
                            sel = p;
                        }
                    }
                    Op::Explicit { pos, ch, n, dt } => {
                        now += u64::from(dt);
                        let c = ch_of(ch);
                        tree.begin_transaction(sel, now).unwrap();
                        for k in 0..usize::from(n) {
                            let p = (usize::from(pos) + k) % (doc.len() + 1);
                            let edit = TextEdit::Insert { pos: p, ch: c };
                            apply(&mut doc, &edit);
                            tree.record_in_transaction(edit, p + 1, now).unwrap();
                            sel = p + 1;
                        }
                        tree.end_transaction(now).unwrap();
                    }
                    Op::Undo => {
                        let doc_before = doc.clone();
                        let sel_before = sel;
                        if let Some(step) = tree.undo() {
                            apply_step(&mut doc, &step);
                            sel = step.selection;
                            assert_eq!(
                                sel,
                                *tree.selection_at(step.to).unwrap(),
                                "op {i}: undo selection"
                            );
                            // Roundtrip probe: redo must restore exactly.
                            let back = tree.redo().expect("redo after undo");
                            apply_step(&mut doc, &back);
                            assert_eq!(doc, doc_before, "op {i} redo roundtrip doc");
                            assert_eq!(back.selection, sel_before, "op {i} redo sel");
                            let again = tree.undo().expect("undo after probe");
                            apply_step(&mut doc, &again);
                            sel = again.selection;
                        }
                    }
                    Op::Redo => {
                        let doc_before = doc.clone();
                        if let Some(step) = tree.redo() {
                            apply_step(&mut doc, &step);
                            sel = step.selection;
                            assert_eq!(
                                sel,
                                *tree.selection_at(step.to).unwrap(),
                                "op {i}: redo selection"
                            );
                            let back = tree.undo().expect("undo after redo");
                            apply_step(&mut doc, &back);
                            assert_eq!(doc, doc_before, "op {i} undo roundtrip doc");
                            let again = tree.redo().expect("redo after probe");
                            apply_step(&mut doc, &again);
                            sel = again.selection;
                        }
                    }
                    Op::Flush => {
                        tree.flush_pending();
                    }
                    Op::JumpEarlier => {
                        if let Some(step) = tree.jump_earlier() {
                            apply_step(&mut doc, &step);
                            sel = step.selection;
                        }
                    }
                    Op::JumpLater => {
                        if let Some(step) = tree.jump_later() {
                            apply_step(&mut doc, &step);
                            sel = step.selection;
                        }
                    }
                    Op::JumpToIndex(idx) => {
                        // Flush first so the snapshot is post-commit; a
                        // commit can prune, and under tight caps the
                        // chosen target may still vanish, which the
                        // harness tolerates as a no-op jump.
                        tree.flush_pending();
                        let history = tree.history();
                        if !history.is_empty() {
                            let target = history[usize::from(idx) % history.len()];
                            match tree.jump_to(target) {
                                Ok(step) => {
                                    apply_step(&mut doc, &step);
                                    sel = step.selection;
                                }
                                Err(UndoError::PrunedNode(_)) => {}
                                Err(e) => panic!("op {i}: unexpected jump error: {e}"),
                            }
                        }
                    }
                }

                assert_tree_invariants(&tree);
                assert!(
                    tree.transaction_count() <= config.max_transactions,
                    "op {i}: tx cap"
                );
                if tree.pending_edit_count() == 0 {
                    assert_eq!(
                        sel,
                        *tree.selection_at(tree.current_node()).unwrap(),
                        "op {i}: selection at current node"
                    );
                }
                if replay {
                    // No pruning in this run (generous caps), so the
                    // document must equal a from-scratch replay of the
                    // root-to-current path.
                    let path = tree.path_from_root(tree.current_node()).unwrap();
                    let mut expected: Vec<char> = Vec::new();
                    for id in path {
                        if let Some(tx) = tree.transaction(id) {
                            for e in tx.edits() {
                                apply(&mut expected, e);
                            }
                        }
                    }
                    // Pending edits are already applied to `doc` but not
                    // yet a committed node on the replay path.
                    for e in tree.pending_edits() {
                        apply(&mut expected, e);
                    }
                    assert_eq!(doc, expected, "op {i} {op:?}: replay");
                }
            }
        }

        /// Model/replay invariant with roomy caps: applying the
        /// returned steps must always land on the exact document a
        /// fresh replay of the current path produces, and selections
        /// must match the current node whenever nothing is pending.
        #[test]
        fn replay_matches_returned_steps() {
            property(gens::vec(op_strategy(), 0..110), |_cx, ops: Vec<Op>| {
                let config = UndoConfig::new(1_000_000, 1_000_000, GROUP_WINDOW_MS);
                run(ops, config, true);
            })
            .runs(192)
            .failure_dir("none")
            .check();
        }

        /// Same operations under tight caps: pruning engages, tree
        /// invariants and the transaction cap must still hold, and
        /// undo/redo roundtrips (probed on every navigation op) must
        /// restore both document and selection exactly.
        #[test]
        fn tight_caps_keep_invariants() {
            property(gens::vec(op_strategy(), 0..110), |_cx, ops: Vec<Op>| {
                let config = UndoConfig::new(8, 24, GROUP_WINDOW_MS);
                run(ops, config, false);
            })
            .runs(192)
            .failure_dir("none")
            .check();
        }
    }
}
