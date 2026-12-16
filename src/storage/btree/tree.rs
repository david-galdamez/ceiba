//! The B+Tree handle.
//!
//! A [`BTree`] is a small `Copy` value that stores only the page id of the
//! root of one tree. The root page id never changes while the tree lives
//! (ADR 0005, option 4: a root split moves the old root's contents to new
//! pages), so it is also the id of the tree and the catalog can store it.
//!
//! The handle does not own the pager. Every operation takes the pager as an
//! argument: `&dyn PageRead` for reads and `&mut Pager` for writes. Many trees share
//! one pager, and the borrow checker keeps writes and reads apart.
//!
//! This step has [`BTree::create`], [`BTree::open`], [`BTree::get`],
//! [`BTree::put`], [`BTree::delete`] and (in
//! [`cursor`](crate::storage::btree::cursor)) [`BTree::range`]. `put` splits a full leaf and propagates the split up through
//! the breadcrumbs of the descent: a full parent splits too, at any height,
//! and a split root keeps its page id. A value that does not fit inline goes
//! to a chain of overflow pages (see [`crate::storage::btree::overflow`]), and
//! `get` reads it back. `delete` removes a cell and frees its chain, and
//! rebalances underfull nodes up the tree (the private `rebalance` module):
//! it can free pages, rewrite or split the parent, and shrink the tree. No
//! non-root node is left empty (ADR 0005, invariant 8). The descent is shared: `descend` finds the leaf for a key or the
//! first or last leaf of the tree, and the range cursor reuses it to seek.
//!
//! `create`, `put`, `delete` and [`BTree::destroy`] each run as one pager
//! operation ([`Pager::atomic`]): one WAL record, applied whole or not at all
//! (ADR 0006, ADR 0005 amendments 5 and 6). `destroy` frees every page of a
//! tree (nodes and overflow chains) with a post-order walk driven by the same
//! breadcrumbs, and consumes the handle.

use std::cmp::Ordering;
use std::ops::Range;

use crate::storage::btree::{
    error::{BTreeError, NodeError},
    internal::{InternalNode, InternalNodeMut},
    leaf::{LeafNode, LeafNodeMut},
    node::{
        INTERNAL_CELL_HEADER_SIZE, LeafCell, ValueRef, fits_inline, leaf_cell_len, max_key_len,
        page_buffer,
    },
    overflow::{free_chain, read_value, write_chain},
    rebalance::rebalance_leaf,
};
use crate::storage::pager::read::PageRead;
use crate::storage::pager::{
    disk::Pager,
    error::PageError,
    page::{PageType, page_type},
    slotted::SLOT_SIZE,
    types::PageId,
};

/// Maximum number of levels a descent visits, counting the root and the leaf.
///
/// Every internal node has at least one cell (ADR 0005, invariant 8), so it
/// has at least 2 children. A tree of height `h` therefore has at least
/// `2^(h-1)` leaves. Page ids are `u32`, so a file has fewer than `2^32`
/// pages and `h - 1 <= 32`, which gives `h <= 33`. A longer descent can only
/// be a corrupt file, for example a child pointing back up the tree.
pub(super) const MAX_TREE_HEIGHT: usize = 33;

/// One step of a descent: an internal node and the child position taken in it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Crumb {
    /// The internal node that was visited.
    pub(super) page: PageId,
    /// The child position taken in it, in `0..=N` (see
    /// [`InternalNode::child_for`]).
    pub(super) pos: usize,
    /// `true` if the descent took the rightmost child (`pos == N`).
    pub(super) last: bool,
}

/// The breadcrumbs of a descent: the internal nodes from the root down to the
/// parent of the leaf, with the child position taken in each (*Database
/// Internals*, ch. 4, Breadcrumbs).
///
/// It is filled by `BTree::descend` and has no heap allocation: a fixed array
/// of [`MAX_TREE_HEIGHT`] crumbs is enough, because a descent never visits
/// more levels. The path is empty when the root is the leaf. A leaf split reads
/// the crumbs from the bottom up to find the parent that receives the
/// separator, and the grandparent and above if the split propagates.
#[derive(Debug)]
pub(super) struct Path {
    crumbs: [Crumb; MAX_TREE_HEIGHT],
    len: usize,
}

impl Path {
    /// Creates an empty path. `filler` only fills the unused array slots.
    pub(super) const fn new(filler: PageId) -> Self {
        Self {
            crumbs: [Crumb {
                page: filler,
                pos: 0,
                last: false,
            }; MAX_TREE_HEIGHT],
            len: 0,
        }
    }

    /// Removes all the crumbs.
    pub(super) const fn clear(&mut self) {
        self.len = 0;
    }

    /// Appends a crumb at the bottom of the path.
    pub(super) fn push(&mut self, crumb: Crumb) -> Result<(), BTreeError> {
        let slot = self
            .crumbs
            .get_mut(self.len)
            .ok_or(BTreeError::CorruptTree {
                page: crumb.page,
                reason: "tree is deeper than the maximum height",
            })?;
        *slot = crumb;
        self.len = self.len.saturating_add(1);

        Ok(())
    }

    /// Removes and returns the bottom crumb, or `None` if the path is empty.
    pub(super) fn pop(&mut self) -> Option<Crumb> {
        self.len = self.len.checked_sub(1)?;

        self.crumbs.get(self.len).copied()
    }

    /// Returns the bottom crumb, or `None` if the path is empty.
    pub(super) fn last_mut(&mut self) -> Option<&mut Crumb> {
        let bottom = self.len.checked_sub(1)?;

        self.crumbs.get_mut(bottom)
    }

    /// Returns the crumbs from the root down to the parent of the leaf. The
    /// slice is empty when the leaf is the root.
    pub(super) fn as_slice(&self) -> &[Crumb] {
        self.crumbs.get(..self.len).unwrap_or_default()
    }
}

/// Where a descent goes (see [`BTree::descend`]).
#[derive(Debug, Clone, Copy)]
pub(super) enum Target<'k> {
    /// The leaf whose subtree can hold this key (ADR 0005, invariant 4).
    Key(&'k [u8]),
    /// The leftmost leaf: child position 0 at every level.
    First,
    /// The rightmost leaf: child position N at every level.
    Last,
}

/// The cell that `put` wants to insert, and where it goes in the leaf.
#[derive(Debug, Clone, Copy)]
struct Insertion<'a> {
    /// Position of the new cell in the leaf, from `LeafNode::search`.
    index: usize,
    /// `true` if the key already existed. Its old cell is already removed
    /// from the leaf buffer.
    replaced: bool,
    key: &'a [u8],
    value: ValueRef<'a>,
}

/// The cells of a full leaf plus the new cell, in key order, without copying
/// them: entry `j` is read from the leaf or is the new cell, on demand.
struct Combined<'a> {
    leaf: LeafNode<'a>,
    insertion: Insertion<'a>,
}

/// A sequence of leaf cells in key order that is not stored in one place: the
/// cells of a leaf plus a new one ([`Combined`]), or the cells of two sibling
/// leaves (`LeafPair` in the rebalance module). A split or a redistribution
/// chooses where to cut it by bytes, without copying the cells.
pub(super) trait CellSequence {
    /// Number of entries.
    fn len(&self) -> usize;

    /// Entry `j` of the sequence, for `j < len`.
    fn entry(&self, j: usize) -> Result<LeafCell<'_>, NodeError>;

    /// Bytes that entry `j` uses in a page: its cell plus its slot.
    fn entry_bytes(&self, j: usize) -> Result<usize, NodeError> {
        let cell = self.entry(j)?;

        Ok(leaf_cell_len(cell.key.len(), &cell.value).saturating_add(SLOT_SIZE))
    }
}

impl CellSequence for Combined<'_> {
    /// Number of entries: the cells of the leaf plus the new one.
    fn len(&self) -> usize {
        self.leaf.cell_count().saturating_add(1)
    }

    /// Entry `j` of the combined sequence: `j < index` is leaf cell `j`,
    /// `j == index` is the new cell and `j > index` is leaf cell `j - 1`.
    fn entry(&self, j: usize) -> Result<LeafCell<'_>, NodeError> {
        match j.cmp(&self.insertion.index) {
            Ordering::Less => self.leaf.cell(j),
            Ordering::Equal => Ok(LeafCell {
                key: self.insertion.key,
                value: self.insertion.value,
            }),
            Ordering::Greater => self.leaf.cell(j.saturating_sub(1)),
        }
    }
}

/// Handle of one B+Tree: the page id of its root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BTree {
    root: PageId,
}

impl BTree {
    /// Creates a new empty tree: allocates one page, formats it as an empty
    /// leaf with no next leaf (ADR 0005, invariant 1) and writes it. Runs as
    /// one pager operation, so it writes one WAL record (ADR 0006). Does not
    /// sync.
    ///
    /// # Errors
    ///
    /// - [`BTreeError::Pager`] if the page cannot be allocated or written, if
    ///   the commit fails, or if the pager is poisoned (see
    ///   [`Pager::atomic`]).
    /// - [`BTreeError::Node`] if formatting the leaf fails.
    pub fn create(pager: &mut Pager) -> Result<Self, BTreeError> {
        pager.atomic(Self::create_inner)
    }

    /// Body of [`BTree::create`], run inside one pager operation.
    fn create_inner(pager: &mut Pager) -> Result<Self, BTreeError> {
        let root = pager.allocate_page()?;
        let mut buffer = page_buffer(pager);

        LeafNodeMut::init(&mut buffer).map_err(|source| BTreeError::Node { page: root, source })?;
        pager.write_page(root, &mut buffer)?;

        Ok(Self { root })
    }

    /// Opens the tree whose root is `root`. Reads the page and checks that it
    /// is a B+Tree leaf or internal node with a valid slotted header. Does not
    /// walk the tree.
    ///
    /// # Errors
    ///
    /// - [`BTreeError::InvalidRoot`] if `root` is page 0, is not below
    ///   `page_count`, or is a page that is not a B+Tree node.
    /// - [`BTreeError::Pager`] if the read fails or the checksum is wrong.
    /// - [`BTreeError::Node`] if the node has a corrupt slotted header.
    pub fn open(pager: &dyn PageRead, root: PageId) -> Result<Self, BTreeError> {
        if root.get() == 0 {
            return Err(BTreeError::InvalidRoot {
                page: root,
                reason: "page 0 is the file header",
            });
        }

        if root.get() >= pager.header().page_count {
            return Err(BTreeError::InvalidRoot {
                page: root,
                reason: "page is past the end of the file",
            });
        }

        let mut buffer = page_buffer(pager);
        pager.read_page(root, &mut buffer)?;

        let node_error = |source| BTreeError::Node { page: root, source };
        match page_type(&buffer) {
            Ok(PageType::BTreeLeaf) => {
                LeafNode::new(&buffer).map_err(node_error)?;
            }
            Ok(PageType::BTreeInternal) => {
                InternalNode::new(&buffer).map_err(node_error)?;
            }
            _ => {
                return Err(BTreeError::InvalidRoot {
                    page: root,
                    reason: "page is not a B+Tree node",
                });
            }
        }

        Ok(Self { root })
    }

    /// Looks up `key`. If it is found, clears `out`, appends the value to it
    /// (reading the overflow chain if the value is out of line) and returns
    /// `true`. If it is not found, returns `false` and leaves `out` untouched.
    /// If reading an overflow chain fails, `out` is left empty.
    ///
    /// The descent follows ADR 0005, invariant 4, and reuses one page buffer
    /// for all levels.
    ///
    /// # Errors
    ///
    /// - [`BTreeError::Pager`] if a read fails, a checksum is wrong or a child
    ///   is past the end of the file.
    /// - [`BTreeError::Node`] if a node on the path does not decode.
    /// - [`BTreeError::CorruptTree`] if the root or a child is not a B+Tree
    ///   node, or the descent is deeper than the maximum height.
    /// - The errors of [`read_value`] if the value is in an overflow chain
    ///   that is corrupt: [`BTreeError::CorruptTree`] for a bad chain
    ///   structure, [`BTreeError::Node`] for an overflow page that does not
    ///   decode.
    pub fn get(
        self,
        pager: &dyn PageRead,
        key: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<bool, BTreeError> {
        let mut buffer = page_buffer(pager);
        // `get` does not need the breadcrumbs.
        let mut path = Path::new(self.root);
        let leaf_id = self.descend(pager, Target::Key(key), &mut buffer, &mut path)?;

        let node_error = |source| BTreeError::Node {
            page: leaf_id,
            source,
        };
        let leaf = LeafNode::new(&buffer).map_err(node_error)?;
        let Ok(index) = leaf.search(key).map_err(node_error)? else {
            return Ok(false);
        };

        let value = leaf.cell(index).map_err(node_error)?.value;
        out.clear();
        read_value(pager, value, out)?;
        Ok(true)
    }

    /// Inserts `key` with `value`, or replaces the value if `key` exists
    /// (upsert). Returns `true` if a value was replaced and `false` if the key
    /// is new.
    ///
    /// The descent is the one of [`BTree::get`] and works for a tree of any
    /// height. If the leaf has room, the change is made in the leaf's page
    /// buffer and the page is written once, only after the change succeeded.
    ///
    /// If the leaf is full it is split (ADR 0005, invariant 5), and the split
    /// goes up through the breadcrumbs: a parent with no room for the new
    /// separator is split too, and so on up to the root. A root split keeps the
    /// root page id, and the tree grows one level. `put` never fails because a
    /// node is full.
    ///
    /// A value that does not fit inline (`fits_inline` is false) is written
    /// to a new overflow chain first, and the leaf cell then holds its length
    /// and first page. If the key already existed with a value in overflow,
    /// the old chain is freed after the leaf (and any split pages) were
    /// written. Inline to overflow, overflow to inline and overflow to
    /// overflow all work.
    ///
    /// The whole put is one atomic pager operation (ADR 0006, ADR 0005
    /// amendment 5): one WAL record, and a failure at any point changes
    /// nothing. The pages are still written in an order that keeps the tree
    /// readable (new pages first, then the split leaf, then its ancestors
    /// bottom-up, so a modified root comes last), but that order is not
    /// visible after a crash: the operation is applied whole or not at all.
    /// Does not sync.
    ///
    /// # Errors
    ///
    /// - [`BTreeError::KeyTooLarge`] if `key` is longer than `max_key_len`.
    /// - [`BTreeError::ValueTooLarge`] if `value` is longer than `u32::MAX`
    ///   bytes. Nothing is read or written.
    /// - [`BTreeError::Pager`] if a read, an allocation or a write fails, a
    ///   checksum is wrong, the commit fails, or the pager is poisoned (see
    ///   [`Pager::atomic`]).
    /// - [`BTreeError::Node`] if a node on the path does not decode.
    /// - [`BTreeError::CorruptTree`] if the root or a child is not a B+Tree
    ///   node, the descent is deeper than the maximum height, a node that
    ///   must split has too few entries, a parent does not lead to the child
    ///   it was reached through, or the old overflow chain is corrupt. A
    ///   corrupt old chain aborts the put: the new value is not stored.
    pub fn put(self, pager: &mut Pager, key: &[u8], value: &[u8]) -> Result<bool, BTreeError> {
        pager.atomic(|p| self.put_inner(p, key, value))
    }

    /// Body of [`BTree::put`], run inside one pager operation.
    fn put_inner(self, pager: &mut Pager, key: &[u8], value: &[u8]) -> Result<bool, BTreeError> {
        let page_size = pager.page_size();

        let max = max_key_len(page_size);
        if key.len() > max {
            return Err(BTreeError::KeyTooLarge {
                len: key.len(),
                max,
            });
        }
        let value_len = value_len_u32(value.len())?;

        let mut buffer = page_buffer(pager);
        let mut path = Path::new(self.root);
        let leaf_id = self.descend(pager, Target::Key(key), &mut buffer, &mut path)?;

        let node_error = |source| BTreeError::Node {
            page: leaf_id,
            source,
        };
        // The read view's borrow of `buffer` ends after its last use, so the
        // mutable view below can take the buffer afterwards.
        let leaf = LeafNode::new(&buffer).map_err(node_error)?;
        let (index, replaced, old_chain) = match leaf.search(key).map_err(node_error)? {
            Ok(index) => {
                let old_chain = overflow_chain(leaf.cell(index).map_err(node_error)?.value);
                (index, true, old_chain)
            }
            Err(index) => (index, false, None),
        };

        // The new chain is written before the leaf that points to it. The
        // old chain, if any, is freed only after the leaf was written.
        let value = if fits_inline(page_size, key.len(), value.len()) {
            ValueRef::Inline(value)
        } else {
            ValueRef::Overflow {
                len: value_len,
                first_page: write_chain(pager, value)?,
            }
        };

        let mut leaf = LeafNodeMut::new(&mut buffer).map_err(node_error)?;
        if replaced {
            leaf.remove(index).map_err(node_error)?;
        }
        match leaf.insert(index, key, value) {
            Ok(()) => {
                pager.write_page(leaf_id, &mut buffer)?;
                free_old_chain(pager, old_chain)?;
                return Ok(replaced);
            }
            // The leaf is full: split it below. For a replace, the old cell
            // is already out of the buffer, and the split starts from there.
            Err(NodeError::Page(PageError::PageFull { .. })) => {}
            Err(source) => return Err(node_error(source)),
        }

        let insertion = Insertion {
            index,
            replaced,
            key,
            value,
        };
        split_leaf(pager, &path, leaf_id, buffer, insertion)?;
        free_old_chain(pager, old_chain)?;

        Ok(replaced)
    }

    /// Removes `key`. Returns `true` if the key existed and was removed, and
    /// `false` if it was missing (nothing is written then). A key longer than
    /// `max_key_len` cannot be in the tree, so it returns `false` like
    /// [`BTree::get`]. The old value is not returned: call `get` first if it
    /// is needed.
    ///
    /// The descent is the one of [`BTree::get`]. The cell is removed in the
    /// leaf's page buffer and the page is written once. If the value was in an
    /// overflow chain, the chain is freed after the leaf was written (ADR
    /// 0005, invariant 7).
    ///
    /// If the leaf is not the root and ends up underfull (ADR 0005, amendment
    /// 3), it is merged into a sibling with the same parent, or the two are
    /// redistributed. A merge frees a page and removes a cell from the parent,
    /// which is then rebalanced in turn if it is underfull, up to the root. A
    /// merge that empties the root collapses the tree by one level (the root
    /// page id does not change). A redistribution whose new separator does not
    /// fit in the parent splits the parent, which can allocate pages and add a
    /// level.
    ///
    /// The whole delete is one atomic pager operation (ADR 0006, ADR 0005
    /// amendment 5): one WAL record when the key existed, and a failure at any
    /// point changes nothing. The pages are written new pages first, then
    /// changed pages bottom-up with the root last, the emptied pages are freed
    /// after that, and the value's chain last, but that order is not visible
    /// after a crash. Does not sync.
    ///
    /// Like `put`, `delete` needs `&mut Pager`, so it cannot run while a
    /// [`Cursor`](crate::storage::btree::cursor::Cursor) is alive:
    ///
    /// ```compile_fail,E0502
    /// # use std::ops::Bound;
    /// # use storage_engine_rs::storage::btree::{BTree, Direction, error::BTreeError};
    /// # use storage_engine_rs::storage::pager::disk::Pager;
    /// fn demo(tree: BTree, pager: &mut Pager) -> Result<(), BTreeError> {
    ///     let mut cursor =
    ///         tree.range(pager, Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
    ///     tree.delete(pager, b"key")?;
    ///     cursor.next_entry()?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`BTreeError::Pager`] if a read, an allocation or a write fails, a
    ///   checksum is wrong, the commit fails, or the pager is poisoned (see
    ///   [`Pager::atomic`]).
    /// - [`BTreeError::Node`] if a node on the path does not decode.
    /// - [`BTreeError::CorruptTree`] if the root or a child is not a B+Tree
    ///   node, the descent is deeper than the maximum height, an internal node
    ///   has no cells or does not lead to the child it was reached through, or
    ///   the old overflow chain is corrupt. A corrupt chain aborts the
    ///   delete: the key is not removed.
    pub fn delete(self, pager: &mut Pager, key: &[u8]) -> Result<bool, BTreeError> {
        pager.atomic(|p| self.delete_inner(p, key))
    }

    /// Body of [`BTree::delete`], run inside one pager operation.
    fn delete_inner(self, pager: &mut Pager, key: &[u8]) -> Result<bool, BTreeError> {
        if key.len() > max_key_len(pager.page_size()) {
            return Ok(false);
        }

        let mut buffer = page_buffer(pager);
        let mut path = Path::new(self.root);
        let leaf_id = self.descend(pager, Target::Key(key), &mut buffer, &mut path)?;

        let node_error = |source| BTreeError::Node {
            page: leaf_id,
            source,
        };
        let leaf = LeafNode::new(&buffer).map_err(node_error)?;
        let Ok(index) = leaf.search(key).map_err(node_error)? else {
            return Ok(false);
        };
        let old_chain = overflow_chain(leaf.cell(index).map_err(node_error)?.value);

        LeafNodeMut::new(&mut buffer)
            .map_err(node_error)?
            .remove(index)
            .map_err(node_error)?;

        // An underfull non-root leaf is merged or redistributed (it can also
        // be left as it is, see the rebalance module). Either way the pages
        // are written here, and the chain is freed last.
        let mut pending = Pending::default();
        rebalance_leaf(pager, &path, leaf_id, buffer, &mut pending)?;
        pending.write_all(pager)?;
        free_old_chain(pager, old_chain)?;

        Ok(true)
    }

    /// Frees every page of the tree: all its nodes, the root included, and
    /// every overflow chain. Takes the handle by value, so it cannot be used
    /// afterwards. Runs as one pager operation (ADR 0005, amendment 6): all
    /// the pages are freed or none are. Does not sync.
    ///
    /// # Errors
    ///
    /// - [`BTreeError::Pager`] if a page cannot be read or freed, if the
    ///   commit fails (for example `WalError::RecordTooLarge` for a huge tree),
    ///   or if the pager is poisoned (see [`Pager::atomic`]).
    /// - [`BTreeError::Node`], [`BTreeError::CorruptTree`] or the errors of an
    ///   overflow chain walk if a page is corrupt. Nothing is freed.
    pub fn destroy(self, pager: &mut Pager) -> Result<(), BTreeError> {
        pager.atomic(|p| self.destroy_inner(p))
    }

    /// Body of [`BTree::destroy`], run inside one pager operation.
    ///
    /// Post-order walk. `path` holds the internal nodes from the root to the
    /// parent of `current`, each with the child position being visited. A leaf
    /// frees its chains and then itself; then the walk goes up: the parent is
    /// re-read (it is still allocated), the next child is visited, and after
    /// its last child the parent is freed too. A page is read only before it
    /// is freed, because it is freed only after everything below it.
    fn destroy_inner(self, pager: &mut Pager) -> Result<(), BTreeError> {
        let mut buffer = page_buffer(pager);
        let mut path = Path::new(self.root);
        let mut current = self.root;

        loop {
            pager.read_page(current, &mut buffer)?;
            let node_error = |source| BTreeError::Node {
                page: current,
                source,
            };

            match page_type(&buffer) {
                Ok(PageType::BTreeInternal) => {
                    let node = InternalNode::new(&buffer).map_err(node_error)?;
                    let first = node.child_at(0).map_err(node_error)?;
                    path.push(Crumb {
                        page: current,
                        pos: 0,
                        last: node.cell_count() == 0,
                    })?;
                    current = first;
                    continue;
                }
                Ok(PageType::BTreeLeaf) => {
                    let leaf = LeafNode::new(&buffer).map_err(node_error)?;
                    for index in 0..leaf.cell_count() {
                        let cell = leaf.cell(index).map_err(node_error)?;
                        free_old_chain(pager, overflow_chain(cell.value))?;
                    }
                    pager.free_page(current)?;
                }
                _ => {
                    return Err(BTreeError::CorruptTree {
                        page: current,
                        reason: if path.as_slice().is_empty() {
                            "root is not a B+Tree node"
                        } else {
                            "child is not a B+Tree node"
                        },
                    });
                }
            }

            // Go up until a parent has a next child; free the parents that
            // are done. An empty path means the root was just freed.
            current = loop {
                let Some(crumb) = path.pop() else {
                    return Ok(());
                };
                pager.read_page(crumb.page, &mut buffer)?;
                let parent_error = |source| BTreeError::Node {
                    page: crumb.page,
                    source,
                };
                let parent = InternalNode::new(&buffer).map_err(parent_error)?;
                if crumb.last {
                    pager.free_page(crumb.page)?;
                    continue;
                }
                let pos = crumb.pos.saturating_add(1);
                let next = parent.child_at(pos).map_err(parent_error)?;
                path.push(Crumb {
                    page: crumb.page,
                    pos,
                    last: pos == parent.cell_count(),
                })?;
                break next;
            };
        }
    }

    /// Descends from the root to the leaf chosen by `target`: the leaf whose
    /// subtree can hold a key (ADR 0005, invariant 4), the first leaf or the
    /// last leaf. Returns the id of the leaf, whose page is left in `buffer`.
    /// All levels read into the same `buffer`, which must be one page long.
    ///
    /// `path` is cleared and then receives one crumb for each internal node on
    /// the way down, with the child position taken. It stays empty when the
    /// root is the leaf.
    pub(super) fn descend(
        self,
        pager: &dyn PageRead,
        target: Target<'_>,
        buffer: &mut [u8],
        path: &mut Path,
    ) -> Result<PageId, BTreeError> {
        let mut current = self.root;
        path.clear();

        for level in 0..MAX_TREE_HEIGHT {
            pager.read_page(current, buffer)?;

            match page_type(buffer) {
                Ok(PageType::BTreeLeaf) => return Ok(current),
                Ok(PageType::BTreeInternal) => {
                    let node_error = |source| BTreeError::Node {
                        page: current,
                        source,
                    };
                    let node = InternalNode::new(buffer).map_err(node_error)?;
                    let (pos, child) = match target {
                        Target::Key(key) => node.child_for(key).map_err(node_error)?,
                        Target::First => (0, node.child_at(0).map_err(node_error)?),
                        Target::Last => {
                            let last = node.cell_count();
                            (last, node.child_at(last).map_err(node_error)?)
                        }
                    };
                    path.push(Crumb {
                        page: current,
                        pos,
                        last: pos == node.cell_count(),
                    })?;
                    current = child;
                }
                _ => {
                    return Err(BTreeError::CorruptTree {
                        page: current,
                        reason: if level == 0 {
                            "root is not a B+Tree node"
                        } else {
                            "child is not a B+Tree node"
                        },
                    });
                }
            }
        }

        Err(BTreeError::CorruptTree {
            page: current,
            reason: "tree is deeper than the maximum height",
        })
    }

    /// Returns the root page id, which is also the id of the tree. It is
    /// stable for the life of the tree.
    #[must_use]
    pub const fn root(self) -> PageId {
        self.root
    }
}

/// Converts a value length to the `u32` a leaf cell stores.
///
/// # Errors
///
/// Returns [`BTreeError::ValueTooLarge`] if `len` is more than `u32::MAX`.
fn value_len_u32(len: usize) -> Result<u32, BTreeError> {
    u32::try_from(len).map_err(|_| BTreeError::ValueTooLarge {
        len,
        max: usize::try_from(u32::MAX).unwrap_or(usize::MAX),
    })
}

/// The length and first page of the chain of `value`, or `None` if the value
/// is inline.
const fn overflow_chain(value: ValueRef<'_>) -> Option<(u32, PageId)> {
    match value {
        ValueRef::Overflow { len, first_page } => Some((len, first_page)),
        ValueRef::Inline(_) => None,
    }
}

/// Frees the chain of the value that `put` replaced or `delete` removed, if it
/// was in overflow. Called only after the new leaf (and any split pages) were
/// written.
fn free_old_chain(pager: &mut Pager, old_chain: Option<(u32, PageId)>) -> Result<(), BTreeError> {
    match old_chain {
        Some((len, first_page)) => free_chain(pager, len, first_page),
        None => Ok(()),
    }
}

/// Pages planned by a split. Nothing is written until the whole split is
/// planned. The surrounding pager operation rolls everything back if a later
/// step fails.
#[derive(Debug, Default)]
pub(super) struct Pending {
    /// Pages allocated by the split, with their final content.
    pub(super) new_pages: Vec<(PageId, Vec<u8>)>,
    /// Existing pages that change, in the order the split reaches them: the
    /// leaf first, then its ancestors, so a modified root comes last.
    pub(super) changed: Vec<(PageId, Vec<u8>)>,
    /// Node pages that a delete emptied (a merged sibling, or the children of
    /// a collapsed root). They are freed only after every write succeeded.
    pub(super) freed: Vec<PageId>,
}

impl Pending {
    /// Writes the new pages first, then the existing pages bottom-up, then
    /// frees the emptied pages. If a write fails, the surrounding pager
    /// operation aborts and the tree is unchanged. The order keeps the tree
    /// readable as long as possible: until the first existing page is
    /// written, the old tree is intact, and no page is freed while something
    /// still points to it.
    pub(super) fn write_all(self, pager: &mut Pager) -> Result<(), BTreeError> {
        for (id, mut buffer) in self.new_pages.into_iter().chain(self.changed) {
            pager.write_page(id, &mut buffer)?;
        }
        for id in self.freed {
            pager.free_page(id)?;
        }

        Ok(())
    }
}

/// A node that was just split, in memory: `page` is its page id, `left` the
/// left half and `right` the right half. Neither half has a page id yet,
/// except that a non-root `left` keeps `page`.
struct SplitNode {
    page: PageId,
    left: Vec<u8>,
    right: Vec<u8>,
}

/// Splits the full leaf `leaf_id`, whose page is `buffer`, to make room for
/// `insertion`, and propagates the split up the tree (ADR 0005, invariants 4
/// to 6).
///
/// Let `L` be the leaf and `combined` the cells of `L` with the new cell
/// inserted at `insertion.index`. The algorithm:
///
/// 1. Choose `k`: `combined[0..k]` stays in `L` and `combined[k..]` goes to a
///    new right leaf `R`. Both parts are never empty.
///    - Right-only append: if `L` is the last leaf of the tree and the new key
///      goes after its last cell, `R` gets only the new cell and `L` keeps all
///      its cells (so sequential inserts fill leaves completely).
///    - Otherwise `k` is the smallest value for which the left part uses at
///      least half of the bytes of all the entries (cell plus slot).
/// 2. Build `R` in a new buffer. Its `next_leaf` is the old `next_leaf` of `L`.
/// 3. Shrink `L` in its buffer: remove the cells that moved, from the end
///    backwards, and insert the new cell if it belongs to the left part.
/// 4. The separator is the first key of `R`. `propagate_split` puts it in the
///    parent, splitting the parent (and its parent...) if it is full.
///
/// All the pages are planned in memory and written at the end, new pages
/// first and existing pages bottom-up (see [`Pending::write_all`]). A failure
/// midway is rolled back by the surrounding pager operation.
///
/// # Errors
///
/// - [`BTreeError::Pager`] if a read, an allocation or a write fails.
/// - [`BTreeError::Node`] if a node does not decode or a part does not fit in
///   its page, which the size limits (ADR 0005, option 6) rule out in a valid
///   tree.
/// - [`BTreeError::CorruptTree`] if a node that must split has too few
///   entries, or a parent does not point to the child it was reached through.
fn split_leaf(
    pager: &mut Pager,
    path: &Path,
    leaf_id: PageId,
    mut buffer: Vec<u8>,
    insertion: Insertion<'_>,
) -> Result<(), BTreeError> {
    let node_error = |source| BTreeError::Node {
        page: leaf_id,
        source,
    };

    // Steps 1 and 2: choose the split and build the right leaf. `combined`
    // borrows `buffer`, so this block ends before L is changed.
    let mut right = page_buffer(pager);
    let split_at = {
        let leaf = LeafNode::new(&buffer).map_err(node_error)?;
        let old_next = leaf.next_leaf().map_err(node_error)?;
        let combined = Combined { leaf, insertion };
        if combined.len() < 2 {
            return Err(BTreeError::CorruptTree {
                page: leaf_id,
                reason: "a leaf that must split has fewer than two entries",
            });
        }

        let append =
            old_next.is_none() && !insertion.replaced && insertion.index == leaf.cell_count();
        let split_at = choose_split(&combined, append).map_err(node_error)?;

        // The cells are decoded from L and encoded again in R. That costs a
        // little, but it reuses `LeafNodeMut::insert` and its limit checks,
        // with no new raw-cell API in the node layer.
        LeafNodeMut::init(&mut right).map_err(node_error)?;
        let mut node = LeafNodeMut::new(&mut right).map_err(node_error)?;
        for j in split_at..combined.len() {
            let cell = combined.entry(j).map_err(node_error)?;
            node.insert(j.saturating_sub(split_at), cell.key, cell.value)
                .map_err(node_error)?;
        }
        node.set_next_leaf(old_next).map_err(node_error)?;

        split_at
    };

    // Step 3: shrink L.
    shrink_left_leaf(&mut buffer, insertion, split_at).map_err(node_error)?;

    // Step 4: the separator is the first key of R. It is copied into the one
    // owned vector of this `put` (ADR 0005, amendment 1), because `right`
    // moves into the pending writes.
    let mut separator = Vec::new();
    separator.extend_from_slice(first_key(&right).map_err(node_error)?);

    let mut pending = Pending::default();
    let node = SplitNode {
        page: leaf_id,
        left: buffer,
        right,
    };
    propagate_split(pager, path.as_slice(), &mut pending, &mut separator, node)?;

    pending.write_all(pager)
}

/// Chooses the number `k` of entries of `combined` that stay in the left leaf. It
/// is always in `1..len`, so both parts are not empty.
pub(super) fn choose_split<S: CellSequence>(
    combined: &S,
    append: bool,
) -> Result<usize, NodeError> {
    let last = combined.len().saturating_sub(1);
    if append {
        // Right-only append: the right leaf gets only the new cell.
        return Ok(last);
    }

    let mut total = 0usize;
    for j in 0..combined.len() {
        total = total.saturating_add(combined.entry_bytes(j)?);
    }

    // The smallest k whose left part uses at least half of the bytes. The
    // quarter rule (ADR 0005, option 6) means no single entry is more than a
    // quarter, so both parts fit.
    let mut left = 0usize;
    for j in 0..last {
        left = left.saturating_add(combined.entry_bytes(j)?);
        if left.saturating_mul(2) >= total {
            return Ok(j.saturating_add(1));
        }
    }

    Ok(last)
}

/// Removes from the leaf in `buffer` the cells that moved to the right leaf
/// and inserts the new cell if it belongs to the left part, `split_at` being
/// the number of combined entries that stay.
fn shrink_left_leaf(
    buffer: &mut [u8],
    insertion: Insertion<'_>,
    split_at: usize,
) -> Result<(), NodeError> {
    let mut leaf = LeafNodeMut::new(buffer)?;
    let count = leaf.view().cell_count();

    // The new cell is in the left part when its position is below `split_at`.
    // Then it is not in the buffer, so the left part keeps `split_at - 1` of
    // the old cells. Otherwise it keeps `split_at` old cells.
    let new_cell_stays = insertion.index < split_at;
    let keep = if new_cell_stays {
        split_at.saturating_sub(1)
    } else {
        split_at
    };
    for index in (keep..count).rev() {
        leaf.remove(index)?;
    }
    if new_cell_stays {
        leaf.insert(insertion.index, insertion.key, insertion.value)?;
    }

    Ok(())
}

/// Returns the first key of the leaf in `buffer`, borrowed from it: the
/// separator of a new right leaf.
fn first_key(buffer: &[u8]) -> Result<&[u8], NodeError> {
    LeafNode::new(buffer)?.key(0)
}

/// Gives the halves of `node`, which just split, to the tree above it
/// (*Database Internals*, ch. 4, Propagating Splits). `separator` holds the
/// key that divides the halves.
///
/// It walks the breadcrumbs from the parent of `node` up to the root. At each
/// level it inserts (left page, `separator`) in the parent at the crumb
/// position and makes the pointer after it lead to the right page. If the
/// parent has room, the walk ends. If it is full, the parent is split in
/// memory, its promoted key becomes the new `separator`, and the walk goes on
/// with the grandparent. If the crumbs run out, the node that split is the
/// root and [`place_root_split`] gives it a new root.
fn propagate_split(
    pager: &mut Pager,
    crumbs: &[Crumb],
    pending: &mut Pending,
    separator: &mut Vec<u8>,
    mut node: SplitNode,
) -> Result<(), BTreeError> {
    let mut remaining = crumbs;
    while let Some((crumb, above)) = remaining.split_last() {
        let parent_error = |source| BTreeError::Node {
            page: crumb.page,
            source,
        };

        // Check the parent before anything is allocated.
        let mut parent = page_buffer(pager);
        pager.read_page(crumb.page, &mut parent)?;
        let view = InternalNode::new(&parent).map_err(parent_error)?;
        if view.child_at(crumb.pos).map_err(parent_error)? != node.page {
            return Err(BTreeError::CorruptTree {
                page: crumb.page,
                reason: "parent does not lead to the child it was reached through",
            });
        }

        let (left_id, right_id) = place_split(pager, pending, node)?;

        // Insert (left, separator) at the position of the pointer to the left
        // page. The old pointer moves one position to the right and must lead
        // to the right page.
        let mut parent_node = InternalNodeMut::new(&mut parent).map_err(parent_error)?;
        match parent_node.insert(crumb.pos, separator, left_id) {
            Ok(()) => {
                parent_node
                    .set_child_at(crumb.pos.saturating_add(1), right_id)
                    .map_err(parent_error)?;
                pending.changed.push((crumb.page, parent));

                return Ok(());
            }
            Err(NodeError::Page(PageError::PageFull { .. })) => {}
            Err(source) => return Err(parent_error(source)),
        }

        // The parent is full: it splits too. A node is on the rightmost spine
        // when its crumb and all the crumbs above it took the last child.
        let append = crumb.last && above.iter().all(|c| c.last);
        let target = InternalTarget {
            page: crumb.page,
            buffer: &parent,
            pos: crumb.pos,
            left_child: left_id,
            right_child: right_id,
            append,
        };
        let (left, right) = split_internal(&target, separator)?;
        node = SplitNode {
            page: crumb.page,
            left,
            right,
        };
        remaining = above;
    }

    place_root_split(pager, pending, separator, node)
}

/// Gives page ids to the halves of a node that is not the root and plans their
/// writes: the left half keeps the page of the node, the right half gets a new
/// page. For leaves, the left `next_leaf` is set to the right page (the right
/// half already has the old next leaf). Returns the two page ids.
fn place_split(
    pager: &mut Pager,
    pending: &mut Pending,
    node: SplitNode,
) -> Result<(PageId, PageId), BTreeError> {
    let SplitNode {
        page,
        mut left,
        right,
    } = node;
    let right_id = pager.allocate_page()?;
    link_leaves(&mut left, right_id).map_err(|source| BTreeError::Node { page, source })?;

    pending.new_pages.push((right_id, right));
    pending.changed.push((page, left));

    Ok((page, right_id))
}

/// Plans the split of the root. The root page id never changes (ADR 0005,
/// option 4), so both halves go to new pages `a` (left) and `b` (right), and
/// the root page is rewritten as an internal node with the cell
/// (`a`, `separator`) and `b` as rightmost child. For a leaf root, `a` is
/// linked to `b`, and `b` keeps the old next leaf.
fn place_root_split(
    pager: &mut Pager,
    pending: &mut Pending,
    separator: &[u8],
    node: SplitNode,
) -> Result<(), BTreeError> {
    let SplitNode {
        page: root_id,
        mut left,
        right,
    } = node;
    let node_error = |source| BTreeError::Node {
        page: root_id,
        source,
    };

    // If a later step fails, the surrounding operation aborts and gives the
    // two pages back.
    let left_id = pager.allocate_page()?;
    let right_id = pager.allocate_page()?;
    link_leaves(&mut left, right_id).map_err(node_error)?;

    let mut root = page_buffer(pager);
    InternalNodeMut::init(&mut root, right_id).map_err(node_error)?;
    InternalNodeMut::new(&mut root)
        .and_then(|mut node| node.insert(0, separator, left_id))
        .map_err(node_error)?;

    pending.new_pages.push((right_id, right));
    pending.new_pages.push((left_id, left));
    pending.changed.push((root_id, root));

    Ok(())
}

/// If `left` is a leaf, sets its `next_leaf` to `right_id`. Does nothing for an
/// internal node.
fn link_leaves(left: &mut [u8], right_id: PageId) -> Result<(), NodeError> {
    if page_type(left) != Ok(PageType::BTreeLeaf) {
        return Ok(());
    }

    LeafNodeMut::new(left)?.set_next_leaf(Some(right_id))
}

/// The full internal node that has to split, and the cell it must take.
pub(super) struct InternalTarget<'a> {
    /// Page id of the node, for errors.
    pub(super) page: PageId,
    /// The page of the node, unchanged.
    pub(super) buffer: &'a [u8],
    /// Position where the new cell goes, from the crumb.
    pub(super) pos: usize,
    /// The child that split: it is the child of the new cell.
    pub(super) left_child: PageId,
    /// The new right half of that child: it replaces the old pointer, which
    /// moves to position `pos + 1`.
    pub(super) right_child: PageId,
    /// `true` if the node is on the rightmost spine (right-only append).
    pub(super) append: bool,
}

/// Splits the full internal node `target` and gives its halves to the tree
/// above it, walking `crumbs` (the crumbs above the node) like
/// [`propagate_split`]. `separator` is the new cell's key on entry. The delete
/// rebalancing uses it when a redistribution gives the parent a separator that
/// does not fit.
pub(super) fn split_parent(
    pager: &mut Pager,
    crumbs: &[Crumb],
    pending: &mut Pending,
    target: &InternalTarget<'_>,
    separator: &mut Vec<u8>,
) -> Result<(), BTreeError> {
    let (left, right) = split_internal(target, separator)?;
    let node = SplitNode {
        page: target.page,
        left,
        right,
    };

    propagate_split(pager, crumbs, pending, separator, node)
}

/// A sequence of internal cells in key order that is not stored in one place:
/// the cells of a full node plus a new one ([`CombinedInternal`]), or the cells
/// of two sibling nodes and the separator between them (`InternalPair` in the
/// rebalance module). Cell `j` has a key and a child. The child at position
/// `len` is the rightmost child. A split or a redistribution chooses where to
/// cut it by bytes, without copying the cells.
pub(super) trait InternalSequence {
    /// Number of cells.
    fn len(&self) -> usize;

    /// Key of cell `j`, for `j < len`.
    fn key(&self, j: usize) -> Result<&[u8], NodeError>;

    /// Child at position `j`, for `j` in `0..=len`.
    fn child_at(&self, j: usize) -> Result<PageId, NodeError>;

    /// Bytes that cell `j` uses in a page: its cell plus its slot.
    fn cell_bytes(&self, j: usize) -> Result<usize, NodeError> {
        Ok(INTERNAL_CELL_HEADER_SIZE
            .saturating_add(self.key(j)?.len())
            .saturating_add(SLOT_SIZE))
    }
}

/// The cells of a full internal node plus the new cell, in key order, without
/// copying them. Entry `j` is read from the node or is the new cell, on
/// demand. The child pointers are shifted the same way: the new cell is
/// (`left_child`, separator) at `pos` and the pointer after it leads to
/// `right_child`.
struct CombinedInternal<'a> {
    node: InternalNode<'a>,
    pos: usize,
    separator: &'a [u8],
    left_child: PageId,
    right_child: PageId,
}

impl InternalSequence for CombinedInternal<'_> {
    /// Number of cells: the cells of the node plus the new one.
    fn len(&self) -> usize {
        self.node.cell_count().saturating_add(1)
    }

    /// Key of cell `j`: `j < pos` is node cell `j`, `j == pos` is the new
    /// separator and `j > pos` is node cell `j - 1`.
    fn key(&self, j: usize) -> Result<&[u8], NodeError> {
        match j.cmp(&self.pos) {
            Ordering::Less => self.node.key(j),
            Ordering::Equal => Ok(self.separator),
            Ordering::Greater => self.node.key(j.saturating_sub(1)),
        }
    }

    /// Child at position `j`, for `j` in `0..=len`: the child of cell `j`, or
    /// the rightmost child for `j == len`.
    fn child_at(&self, j: usize) -> Result<PageId, NodeError> {
        match j.cmp(&self.pos.saturating_add(1)) {
            Ordering::Less if j == self.pos => Ok(self.left_child),
            Ordering::Less => self.node.child_at(j),
            Ordering::Equal => Ok(self.right_child),
            Ordering::Greater => self.node.child_at(j.saturating_sub(1)),
        }
    }
}

/// Splits the full internal node `target` in memory and returns its two
/// halves, built in fresh buffers. `separator` is the new cell's key on
/// entry and the promoted key on return.
///
/// Let `n` be the number of combined cells and `m` the chosen cell. The left
/// half gets the combined cells `0..m` and, as rightmost child, the child of
/// cell `m`. The key of cell `m` is promoted: it goes up and stays in neither
/// half (ADR 0005, invariant 5). The right half gets the cells `m + 1..n` and
/// the rightmost child of the combined node.
fn split_internal(
    target: &InternalTarget<'_>,
    separator: &mut Vec<u8>,
) -> Result<(Vec<u8>, Vec<u8>), BTreeError> {
    let node_error = |source| BTreeError::Node {
        page: target.page,
        source,
    };

    let node = InternalNode::new(target.buffer).map_err(node_error)?;
    let combined = CombinedInternal {
        node,
        pos: target.pos,
        separator: separator.as_slice(),
        left_child: target.left_child,
        right_child: target.right_child,
    };
    let n = combined.len();
    if n < 3 {
        return Err(BTreeError::CorruptTree {
            page: target.page,
            reason: "an internal node that must split has fewer than two cells",
        });
    }

    let m = choose_internal_split(&combined, target.append).map_err(node_error)?;

    // Both halves are built from the virtual sequence, so every borrowed key
    // is still valid while it is copied.
    let (left, right) = build_halves(&combined, m, target.buffer.len()).map_err(node_error)?;

    // The promoted key is either the new separator (already in the vector) or
    // a key of the node. The `combined` borrow of the vector ends here.
    if m != target.pos {
        let old_index = if m < target.pos {
            m
        } else {
            m.saturating_sub(1)
        };
        separator.clear();
        separator.extend_from_slice(node.key(old_index).map_err(node_error)?);
    }

    Ok((left, right))
}

/// Chooses the combined cell `m` that is promoted. It is always in `1..=n - 2`,
/// so both halves have at least one cell.
pub(super) fn choose_internal_split<S: InternalSequence>(
    combined: &S,
    append: bool,
) -> Result<usize, NodeError> {
    let last = combined.len().saturating_sub(2);
    if append {
        // Right-only append: the right half gets only the new cell, and the
        // left half keeps the old cells but the last, which moves up.
        return Ok(last);
    }

    let mut total = 0usize;
    for j in 0..combined.len() {
        total = total.saturating_add(combined.cell_bytes(j)?);
    }

    // The smallest m whose left part (cells `0..m`) uses at least half of the
    // bytes. The quarter rule (ADR 0005, option 6) means no cell is more than
    // a quarter, so both halves fit even though the promoted cell leaves.
    let mut left = 0usize;
    for m in 1..=last {
        left = left.saturating_add(combined.cell_bytes(m.saturating_sub(1))?);
        if left.saturating_mul(2) >= total {
            return Ok(m);
        }
    }

    Ok(last)
}

/// Builds the two halves of a split of `combined` at cell `m`, each in a new
/// buffer of `page_len` bytes. The left half gets the cells `0..m` and, as
/// rightmost child, the child of cell `m`. Cell `m` is in neither half. The
/// right half gets the cells `m + 1..n` and the rightmost child of `combined`.
pub(super) fn build_halves<S: InternalSequence>(
    combined: &S,
    m: usize,
    page_len: usize,
) -> Result<(Vec<u8>, Vec<u8>), NodeError> {
    let n = combined.len();
    let mut left = vec![0u8; page_len];
    let mut right = vec![0u8; page_len];
    fill_internal(&mut left, combined, 0..m, combined.child_at(m)?)?;
    fill_internal(
        &mut right,
        combined,
        m.saturating_add(1)..n,
        combined.child_at(n)?,
    )?;

    Ok((left, right))
}

/// Formats `buffer` as an internal node with `rightmost` as its rightmost
/// child and fills it with the combined cells in `cells`.
pub(super) fn fill_internal<S: InternalSequence>(
    buffer: &mut [u8],
    combined: &S,
    cells: Range<usize>,
    rightmost: PageId,
) -> Result<(), NodeError> {
    InternalNodeMut::init(buffer, rightmost)?;
    let mut node = InternalNodeMut::new(buffer)?;

    let start = cells.start;
    for j in cells {
        node.insert(
            j.saturating_sub(start),
            combined.key(j)?,
            combined.child_at(j)?,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_chain_of_an_inline_value_is_none() {
        assert_eq!(overflow_chain(ValueRef::Inline(b"abc")), None);
    }

    #[test]
    fn overflow_chain_of_an_overflow_value_is_its_length_and_first_page() {
        let value = ValueRef::Overflow {
            len: 700,
            first_page: PageId::new(5),
        };
        assert_eq!(overflow_chain(value), Some((700, PageId::new(5))));
    }

    #[test]
    fn value_len_accepts_up_to_u32_max() {
        assert_eq!(value_len_u32(0).ok(), Some(0));
        assert_eq!(
            value_len_u32(usize::try_from(u32::MAX).unwrap_or(0)).ok(),
            Some(u32::MAX)
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn value_len_rejects_more_than_u32_max() {
        let len = usize::try_from(u64::from(u32::MAX).saturating_add(1)).unwrap_or(usize::MAX);
        assert!(matches!(
            value_len_u32(len),
            Err(BTreeError::ValueTooLarge { len: l, max }) if l == len && max == 4_294_967_295
        ));
    }
}
