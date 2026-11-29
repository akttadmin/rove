//! Keep hash-table growth small and cache bounded repeated hierarchy reads.

use super::Node;
#[path = "world_node_entry.rs"]
mod world_node_entry;
use hashbrown::{hash_table, HashTable};
use std::{
    borrow::Cow, cell::RefCell, collections::hash_map::RandomState, hash::BuildHasher, ops::Index,
    rc::Rc,
};
pub(super) use world_node_entry::{
    projected_name_matches, projected_parent_matches_opt, NodeEntry,
};

pub(super) struct SavedEntry(Option<Rc<NodeEntry>>);

pub type NodeIter<'a> = std::iter::Map<
    hash_table::Iter<'a, Rc<NodeEntry>>,
    fn(&'a Rc<NodeEntry>) -> (&'a String, &'a Node),
>;
pub type NodeValues<'a> =
    std::iter::Map<hash_table::Iter<'a, Rc<NodeEntry>>, fn(&'a Rc<NodeEntry>) -> &'a Node>;
pub type NodeValuesMut<'a> = std::iter::Map<
    hash_table::IterMut<'a, Rc<NodeEntry>>,
    fn(&'a mut Rc<NodeEntry>) -> &'a mut Node,
>;

#[derive(Default)]
pub struct NodeMap {
    // Node IDs never change while inserted. Hash by that existing ID instead
    // of allocating a second copy in every hash-table entry.
    // Actor snapshots share immutable wrappers; the first mutation detaches
    // only that entry. Each VM still owns its index and hierarchy caches.
    records: HashTable<Rc<NodeEntry>>,
    hashes: RandomState,
    children_cache: RefCell<std::collections::VecDeque<ChildrenCache>>,
    // First live ID per recently queried class (callers alternate between a
    // few singleton classes, e.g. MaterialService and MaterialVariant). A
    // mutation forgets only the entries for the touched node's class.
    class_cache: RefCell<Vec<(Box<str>, Option<Box<str>>)>>,
    // All live IDs per recently queried class, with the same invalidation.
    class_members_cache: RefCell<Vec<(Box<str>, Box<[Box<str>]>)>>,
    orphan_cache: RefCell<Option<OrphanCache>>,
    // Parent -> child positions in the caller's order slice. Built only after
    // repeated full child scans with no mutation in between (scripts that call
    // FindFirstChild/GetChildren on every instance would otherwise be
    // quadratic) and dropped by any mutation. About 4 bytes per live child.
    child_index: RefCell<Option<ChildIndex>>,
    scans_since_mutation: std::cell::Cell<u32>,
    #[cfg(test)]
    child_scans: std::cell::Cell<usize>,
}

/// Full child scans after which `children` builds a `ChildIndex`.
const CHILD_INDEX_AFTER_SCANS: u32 = 4;

struct ChildIndex {
    order_ptr: usize,
    order_len: usize,
    parents: std::collections::HashMap<Box<str>, Box<[u32]>>,
    /// IDs mutated since the build. Their indexed edges may be stale and they
    /// may have gained a parent; child queries re-check them individually.
    dirty: Vec<Box<str>>,
}

/// Mutated IDs a `ChildIndex` tolerates before it is rebuilt.
const CHILD_INDEX_MAX_DIRTY: usize = 256;

const MAX_CHILDREN_CACHE_ENTRIES: usize = 6;
const MAX_CLASS_CACHE_ENTRIES: usize = 8;
const MAX_CHILDREN_CACHE_BYTES: usize = 16_384;
const MAX_CACHED_CHILDREN: usize = 256;
const MAX_DIRTY_IDS: usize = 64;
const MAX_CACHED_ID_BYTES: usize = 256;
const MAX_ORPHAN_CACHE_IDS: usize = 512;
const MAX_ORPHAN_CACHE_BYTES: usize = 16_384;

struct ChildrenCache {
    parent: Box<str>,
    ids: Box<[Box<str>]>,
    dirty: Vec<Box<str>>,
}
#[derive(Clone)]
struct OrphanCache {
    ids: std::collections::HashSet<Box<str>>,
    dirty: Vec<Box<str>>,
}

impl ChildrenCache {
    fn bytes(&self) -> usize {
        self.parent.len()
            + std::mem::size_of_val(&*self.ids)
            + self.ids.iter().map(|id| id.len()).sum::<usize>()
            + self.dirty.capacity() * std::mem::size_of::<Box<str>>()
            + self.dirty.iter().map(|id| id.len()).sum::<usize>()
    }
}

impl Clone for NodeMap {
    fn clone(&self) -> Self {
        Self {
            records: self.records.clone(),
            hashes: self.hashes.clone(),
            orphan_cache: self.orphan_cache.clone(),
            ..Self::default()
        }
    }
}

impl NodeMap {
    fn forget_class(&mut self, class: &str) {
        let class_cache = self.class_cache.get_mut();
        if !class_cache.is_empty() {
            class_cache.retain(|(cached, _)| cached.as_ref() != class);
            if class_cache.is_empty() {
                *class_cache = Vec::new();
            }
        }
        // Member keys are one or more class names joined by NUL.
        let members_cache = self.class_members_cache.get_mut();
        if !members_cache.is_empty() {
            members_cache.retain(|(cached, _)| !cached.split('\0').any(|cached| cached == class));
            if members_cache.is_empty() {
                *members_cache = Vec::new();
            }
        }
    }
    fn forget_class_of(&mut self, id: &str) {
        let class_cache = self.class_cache.get_mut();
        let members_cache = self.class_members_cache.get_mut();
        if class_cache.is_empty() && members_cache.is_empty() {
            return;
        }
        let Some(entry) = self
            .records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
        else {
            return;
        };
        let class = entry.class_name();
        if !class_cache.is_empty() {
            class_cache.retain(|(cached, _)| cached.as_ref() != class);
            if class_cache.is_empty() {
                *class_cache = Vec::new();
            }
        }
        if !members_cache.is_empty() {
            members_cache.retain(|(cached, _)| !cached.split('\0').any(|cached| cached == class));
            if members_cache.is_empty() {
                *members_cache = Vec::new();
            }
        }
    }
    fn maybe_shrink_records(&mut self) {
        let cap = self.records.capacity();
        let len = self.records.len();
        if len == 0 {
            if cap > 0 {
                self.records = HashTable::new();
            }
        } else if cap >= 64 && len.saturating_mul(4) <= cap {
            let target = len.saturating_mul(2).max(16);
            let hashes = &self.hashes;
            self.records
                .shrink_to(target, |entry| hashes.hash_one(entry.id()));
        }
    }
    fn invalidate_child_index(&mut self) {
        *self.child_index.get_mut() = None;
        self.scans_since_mutation.set(0);
    }
    /// A single record may change (or disappear) without moving in the order:
    /// journal it instead of discarding the whole index.
    fn mark_child_index_dirty(&mut self, id: &str) {
        let Some(index) = self.child_index.get_mut() else {
            return;
        };
        if index.dirty.iter().any(|dirty| dirty.as_ref() == id) {
            return;
        }
        if index.dirty.len() >= CHILD_INDEX_MAX_DIRTY {
            self.invalidate_child_index();
        } else {
            index.dirty.push(id.into());
        }
    }
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            records: HashTable::with_capacity(capacity),
            ..Self::default()
        }
    }
    pub fn len(&self) -> usize {
        self.records.len()
    }
    pub fn capacity(&self) -> usize {
        self.records.capacity()
    }
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
    #[inline]
    pub(super) fn entry(&self, id: &str) -> Option<&NodeEntry> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(Rc::as_ref)
    }
    pub(super) fn save_entry(&self, id: &str) -> SavedEntry {
        SavedEntry(
            self.records
                .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                .cloned(),
        )
    }
    pub(super) fn restore_entry(&mut self, id: &str, saved: SavedEntry) {
        self.invalidate_child_index();
        self.orphan_cache.get_mut().take();
        *self.children_cache.get_mut() = std::collections::VecDeque::new();
        self.forget_class_of(id);
        *self.class_members_cache.get_mut() = Vec::new();
        let hash = self.hashes.hash_one(id);
        match saved.0 {
            Some(entry) => {
                self.forget_class(entry.class_name());
                if let Some(slot) = self.records.find_mut(hash, |e| e.id() == id) {
                    *slot = entry;
                } else {
                    let hashes = &self.hashes;
                    self.records
                        .insert_unique(hash, entry, |e| hashes.hash_one(e.id()));
                }
            }
            None => {
                if let Ok(found) = self.records.find_entry(hash, |e| e.id() == id) {
                    found.remove();
                    self.maybe_shrink_records();
                }
            }
        }
    }
    pub(super) fn bootstrap_projected_stub(
        &mut self,
        projected: crate::engine_world_projection::ProjectedNode,
        flags: u8,
    ) {
        let entry = Rc::new(NodeEntry::from_projected_stub(projected, flags));
        let hash = self.hashes.hash_one(entry.id());
        if let Some(slot) = self.records.find_mut(hash, |e| e.id() == entry.id()) {
            *slot = entry;
            return;
        }
        let hashes = &self.hashes;
        self.records
            .insert_unique(hash, entry, |e| hashes.hash_one(e.id()));
    }
    pub(super) fn insert_projected_stub(
        &mut self,
        projected: crate::engine_world_projection::ProjectedNode,
        flags: u8,
    ) {
        self.invalidate_child_index();
        self.orphan_cache.get_mut().take();
        if !self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
        self.forget_class_of(projected.id());
        self.forget_class(projected.class_name());
        if !self.class_members_cache.get_mut().is_empty() {
            *self.class_members_cache.get_mut() = Vec::new();
        }
        let entry = Rc::new(NodeEntry::from_projected_stub(projected, flags));
        let hash = self.hashes.hash_one(entry.id());
        if let Some(slot) = self.records.find_mut(hash, |e| e.id() == entry.id()) {
            *slot = entry;
            return;
        }
        let hashes = &self.hashes;
        self.records
            .insert_unique(hash, entry, |e| hashes.hash_one(e.id()));
    }
    pub(super) fn update_stub_projected(
        &mut self,
        id: &str,
        projected: crate::engine_world_projection::ProjectedNode,
    ) {
        self.note_mutation(id);
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            Rc::make_mut(entry).update_stub_projected(projected);
        }
    }
    pub(super) fn destroy_stub_in_place(&mut self, id: &str) -> bool {
        let is_stub = self
            .records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.is_stub());
        if !is_stub {
            return false;
        }
        self.note_mutation(id);
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            Rc::make_mut(entry).mark_stub_destroyed();
            return true;
        }
        false
    }
    pub fn contains_key(&self, id: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some()
    }
    pub fn get(&self, id: &str) -> Option<&Node> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.node())
    }
    /// Read a node without expanding an untouched received record into a
    /// cached wrapper. Use for read-only paths that run over many instances.
    pub fn with_node<R>(&self, id: &str, read: impl FnOnce(&Node) -> R) -> Option<R> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.with_node(read))
    }
    /// Inspect an existing wrapper without expanding a shared received record.
    pub fn peek(&self, id: &str) -> Option<&Node> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .and_then(|entry| entry.peek_node())
    }
    pub(crate) fn projected(
        &self,
        id: &str,
    ) -> Option<&crate::engine_world_projection::ProjectedNode> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .and_then(|entry| entry.projected())
    }
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Node> {
        self.note_mutation(id);
        self.records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| Rc::make_mut(entry).node_mut())
    }
    /// Local data for a write that changes no header field (not `Name`,
    /// `Parent` or lifecycle flags). An untouched received record keeps its
    /// shared form plus this data, instead of a full wrapper. Same cache
    /// bookkeeping as `get_mut`.
    pub fn data_mut(&mut self, id: &str) -> Option<&mut super::NodeData> {
        self.note_mutation(id);
        self.records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| Rc::make_mut(entry).data_mut())
    }
    /// True when the node has local state (a full wrapper or a write
    /// overlay). Unlike `peek`, this never expands an overlay.
    pub fn is_materialized(&self, id: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.is_materialized())
    }
    /// Run `check` on a node's local data (a full wrapper's `data` or a write
    /// overlay) without expanding the overlay. False when there is none. A
    /// plain `fn` cannot reach this map, so it cannot expand the overlay while
    /// it reads it.
    pub fn local_data_matches(
        &self,
        id: &str,
        check: fn(&super::NodeData, Option<&crate::engine_world_projection::ProjectedNode>) -> bool,
    ) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.local_data_matches(check))
    }
    /// A node's local revision without expanding a write overlay.
    pub fn local_revision(&self, id: &str) -> Option<u64> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.local_revision())
    }
    fn note_mutation(&mut self, id: &str) {
        self.mark_child_index_dirty(id);
        if let Some(cache) = self.orphan_cache.get_mut() {
            if !cache.dirty.iter().any(|v| v.as_ref() == id) {
                if cache.dirty.len() < MAX_DIRTY_IDS && id.len() <= MAX_CACHED_ID_BYTES {
                    cache.dirty.push(id.into());
                } else {
                    self.orphan_cache.get_mut().take();
                }
            }
        }
        self.forget_class_of(id);
        // Most mutable accesses change a property, not the hierarchy. Recheck
        // just those IDs on the next read instead of scanning the whole world.
        self.children_cache.get_mut().retain_mut(|cache| {
            if !cache.dirty.iter().any(|dirty| dirty.as_ref() == id) {
                if cache.dirty.len() < MAX_DIRTY_IDS && id.len() <= MAX_CACHED_ID_BYTES {
                    cache.dirty.push(id.into());
                } else {
                    return false;
                }
            }
            true
        });
        if self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
    }
    pub fn insert(&mut self, id: String, node: Node) -> Option<Node> {
        self.invalidate_child_index();
        self.orphan_cache.get_mut().take();
        assert_eq!(id, node.id, "node index key must match its immutable ID");
        if !self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
        self.forget_class_of(&id);
        self.forget_class(&node.class_name);
        // Growth can rehash and reorder table iteration, which member lists keep.
        if !self.class_members_cache.get_mut().is_empty() {
            *self.class_members_cache.get_mut() = Vec::new();
        }
        let hash = self.hashes.hash_one(&id);
        if let Some(slot) = self.records.find_mut(hash, |entry| entry.id() == id) {
            return Some(
                Rc::unwrap_or_clone(std::mem::replace(slot, Rc::new(NodeEntry::new(node))))
                    .into_node(),
            );
        }
        self.records
            .insert_unique(hash, Rc::new(NodeEntry::new(node)), |entry| {
                self.hashes.hash_one(entry.id())
            });
        None
    }
    /// Drop pristine wrappers for received parts and far decorative/constraint
    /// leaf children further than `keep_radius` (in XZ) from `origin` back to
    /// their shared record. Local overrides, attributes, revisions and nearby
    /// geometry stay fully materialized.
    pub fn prune_far(&mut self, origin: Option<[f64; 3]>, keep_radius: f64, budget: usize) -> usize {
        self.invalidate_child_index();
        let Some(origin) = origin else { return 0 };
        let radius2 = keep_radius * keep_radius;
        let candidates: Vec<String> = self
            .records
            .iter()
            .filter(|entry| {
                // An overlay holds local writes, so it is never pristine; do
                // not expand it just to look.
                if entry.has_overlay() {
                    return false;
                }
                let Some(node) = entry.peek_node() else {
                    return false;
                };
                if is_prunable_part(node) {
                    return is_far_part(node, origin, radius2);
                }
                if is_prunable_leaf(node) {
                    return node.parent.as_deref().is_some_and(|parent_id| {
                        self.records
                            .find(self.hashes.hash_one(parent_id), |parent| {
                                parent.id() == parent_id
                            })
                            .is_some_and(|parent_entry| {
                                if parent_entry.has_overlay() {
                                    return parent_entry
                                        .with_node(|parent_node| is_far_part(parent_node, origin, radius2));
                                }
                                match parent_entry.peek_node() {
                                    None => parent_entry.is_stub() && !parent_entry.destroyed(),
                                    Some(parent_node) => is_far_part(parent_node, origin, radius2),
                                }
                            })
                    });
                }
                false
            })
            .filter(|entry| entry.can_prune_pristine())
            .take(budget)
            .map(|entry| entry.id().to_owned())
            .collect();
        let mut pruned = 0;
        for id in candidates {
            let hash = self.hashes.hash_one(id.as_str());
            let Some(entry) = self
                .records
                .find_mut(hash, |candidate| candidate.id() == id.as_str())
            else {
                continue;
            };
            if entry.is_stub() || !entry.can_prune_pristine() {
                continue;
            }
            if Rc::make_mut(entry).prune_if_pristine() {
                pruned += 1;
            }
        }
        pruned
    }

    pub fn compact_destroyed(&mut self, id: &str) {
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            if entry.can_compact_destroyed() {
                Rc::make_mut(entry).compact_destroyed();
            }
        }
    }
    pub fn remove(&mut self, id: &str) -> Option<Node> {
        self.mark_child_index_dirty(id);
        self.orphan_cache.get_mut().take();
        if !self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
        self.forget_class_of(id);
        if !self.class_members_cache.get_mut().is_empty() {
            *self.class_members_cache.get_mut() = Vec::new();
        }
        let removed = self
            .records
            .find_entry(self.hashes.hash_one(id), |entry| entry.id() == id)
            .ok()
            .map(|entry| Rc::unwrap_or_clone(entry.remove().0).into_node());
        if removed.is_some() {
            self.maybe_shrink_records();
        }
        removed
    }
    pub fn iter(&self) -> NodeIter<'_> {
        self.records.iter().map(|entry| {
            let node = entry.node();
            (&node.id, node)
        })
    }
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.records.iter().map(|entry| &entry.node().id)
    }
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.records.iter().map(|entry| entry.id())
    }
    pub fn shared_id(&self, id: &str) -> Option<std::sync::Arc<str>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.shared_id())
    }
    pub fn class_name(&self, id: &str) -> Option<&str> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.class_name())
    }
    pub fn header_name(&self, id: &str) -> Option<std::borrow::Cow<'_, str>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.header_name())
    }
    pub fn name_matches(&self, id: &str, expected: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.name_matches(expected))
    }
    pub fn server_owned(&self, id: &str) -> Option<bool> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.server_owned())
    }
    pub fn attributes_known(&self, id: &str) -> Option<bool> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.attributes_known())
    }
    pub fn has_tag(&self, id: &str, tag: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.has_tag(tag))
    }
    pub fn attribute(&self, id: &str, key: &str) -> Option<serde_json::Value> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .and_then(|entry| entry.attribute(key))
    }
    pub(crate) fn is_live(&self, id: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| !entry.destroyed())
    }
    /// Distinguish a missing instance from an instance with no parent, without
    /// allocating a mutable wrapper for a received hierarchy notification.
    pub fn parent(&self, id: &str) -> Option<Option<String>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.parent())
    }
    #[inline]
    pub fn parent_str(&self, id: &str) -> Option<Option<Cow<'_, str>>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.parent_str())
    }
    /// A hierarchy traversal needs headers, not materialized property maps.
    pub fn live_parent(&self, id: &str) -> Option<String> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .filter(|entry| !entry.destroyed())
            .and_then(|entry| entry.parent())
    }
    #[inline]
    pub fn live_parent_str(&self, id: &str) -> Option<Cow<'_, str>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .filter(|entry| !entry.destroyed())
            .and_then(|entry| entry.parent_str())
    }
    /// Member fallback keeps received order and compares only the headers.
    pub fn child_named<S: AsRef<str>>(
        &self,
        parent: &str,
        name: &str,
        order: &[S],
    ) -> Option<String> {
        self.children(parent, order).into_iter().find(|id| {
            self.records
                .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                .is_some_and(|entry| entry.matches_child_name(parent, name))
        })
    }
    pub fn first_live_id_of_class(&self, class: &str) -> Option<String> {
        if let Some((_, id)) = self
            .class_cache
            .borrow()
            .iter()
            .find(|(cached, _)| cached.as_ref() == class)
        {
            return id.as_deref().map(str::to_owned);
        }
        let id = self
            .records
            .iter()
            .find(|entry| entry.class_name() == class && !entry.destroyed())
            .map(|entry| entry.id().to_owned());
        if class.len() <= MAX_CACHED_ID_BYTES
            && id.as_ref().is_none_or(|found| found.len() <= MAX_CACHED_ID_BYTES)
        {
            let mut cache = self.class_cache.borrow_mut();
            if cache.len() >= MAX_CLASS_CACHE_ENTRIES {
                cache.remove(0);
            }
            cache.push((class.into(), id.as_deref().map(Into::into)));
        }
        id
    }
    /// IDs of every node of exactly `class` (destroyed ones included, like
    /// `of_class`), in table order. Cached per class until a node of that
    /// class is mutated, inserted or removed, so per-call lookups (LogService
    /// on every `print`, Players during ancestry walks) do not scan the world.
    pub fn class_ids(&self, class: &str) -> Vec<String> {
        self.class_ids_any(&[class])
    }
    /// `class_ids` for several exact classes at once, interleaved in the same
    /// table order a single `matching_class` scan would produce.
    pub fn class_ids_any(&self, classes: &[&str]) -> Vec<String> {
        if let [single] = classes {
            if let Some((_, ids)) = self
                .class_members_cache
                .borrow()
                .iter()
                .find(|(cached, _)| cached.as_ref() == *single)
            {
                return ids.iter().map(|id| (**id).to_owned()).collect();
            }
        }
        let key = classes.join("\0");
        if classes.len() != 1 {
            if let Some((_, ids)) = self
                .class_members_cache
                .borrow()
                .iter()
                .find(|(cached, _)| cached.as_ref() == key)
            {
                return ids.iter().map(|id| (**id).to_owned()).collect();
            }
        }
        let ids: Vec<String> = self
            .records
            .iter()
            .filter(|entry| classes.contains(&entry.class_name()))
            .map(|entry| entry.id().to_owned())
            .collect();
        if key.len() <= MAX_CACHED_ID_BYTES && ids.len() <= MAX_CACHED_CHILDREN {
            let mut cache = self.class_members_cache.borrow_mut();
            if cache.len() >= MAX_CLASS_CACHE_ENTRIES {
                cache.remove(0);
            }
            let compact: Box<[Box<str>]> = ids.iter().map(|id| id.as_str().into()).collect();
            cache.push((key.into(), compact));
        }
        ids
    }
    pub fn first_live_of_class(&self, class: &str) -> Option<&Node> {
        self.first_live_id_of_class(class)
            .and_then(|id| self.get(&id))
    }
    pub fn of_class<'a>(&'a self, class: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.records
            .iter()
            .filter(move |entry| entry.class_name() == class)
            .map(|entry| entry.node())
    }
    pub fn matching_class_ids<'a>(
        &'a self,
        predicate: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.records
            .iter()
            .filter(move |entry| predicate(entry.class_name()))
            .map(|entry| entry.id())
    }
    pub fn matching_class<'a>(
        &'a self,
        predicate: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = &'a Node> + 'a {
        self.records
            .iter()
            .filter(move |entry| predicate(entry.class_name()))
            .map(|entry| entry.node())
    }
    pub fn materialized_count(&self) -> usize {
        self.records
            .iter()
            .filter(|entry| entry.is_materialized())
            .count()
    }
    /// Entries holding only a write overlay over their shared record.
    pub fn overlay_count(&self) -> usize {
        self.records.iter().filter(|entry| entry.has_overlay()).count()
    }
    pub fn materialized_values(&self) -> impl Iterator<Item = &Node> {
        self.records.iter().filter_map(|entry| entry.peek_node())
    }
    pub fn child_ids(&self, parent: &str) -> Vec<String> {
        self.records
            .iter()
            .filter(|entry| entry.is_child(parent))
            .map(|entry| entry.id().to_owned())
            .collect()
    }
    pub fn values(&self) -> NodeValues<'_> {
        self.records.iter().map(|entry| entry.node())
    }
    pub fn values_mut(&mut self) -> NodeValuesMut<'_> {
        self.invalidate_child_index();
        self.orphan_cache.get_mut().take();
        *self.children_cache.get_mut() = std::collections::VecDeque::new();
        *self.class_cache.get_mut() = Vec::new();
        *self.class_members_cache.get_mut() = Vec::new();
        self.records
            .iter_mut()
            .map(|entry| Rc::make_mut(entry).node_mut())
    }

    /// Missing-parent membership changes only with headers/index membership.
    /// Property-only writes recheck their bounded dirty set, not every node.
    pub fn orphan_ids(&self) -> Vec<String> {
        let orphan = |id: &str| {
            self.parent_str(id)
                .flatten()
                .is_some_and(|parent| !self.contains_key(parent.as_ref()))
        };
        let mut slot = self.orphan_cache.borrow_mut();
        if let Some(cache) = slot.as_mut() {
            for id in std::mem::take(&mut cache.dirty) {
                if orphan(&id) {
                    cache.ids.insert(id);
                } else {
                    cache.ids.remove(id.as_ref());
                }
            }
            if cache.ids.is_empty() {
                if cache.ids.capacity() > 0 {
                    cache.ids = std::collections::HashSet::new();
                }
            } else if cache.ids.capacity() > cache.ids.len().saturating_mul(2).max(16) {
                cache.ids.shrink_to_fit();
            }
        } else {
            let mut ids: std::collections::HashSet<Box<str>> = self
                .ids()
                .filter(|id| orphan(id))
                .map(Into::into)
                .collect();
            ids.shrink_to_fit();
            *slot = Some(OrphanCache {
                ids,
                dirty: Vec::new(),
            });
        }
        let cache = slot.as_ref().unwrap();
        let ids = cache
            .ids
            .iter()
            .map(|s| (**s).to_owned())
            .collect::<Vec<_>>();
        if cache.ids.len() > MAX_ORPHAN_CACHE_IDS
            || cache.ids.iter().map(|s| s.len() + 24).sum::<usize>() > MAX_ORPHAN_CACHE_BYTES
        {
            slot.take();
        }
        ids
    }

    /// Validate mutable accesses, including rollback and Actor writes, before
    /// reusing the cache. Returned vectors are independent of cached results.
    pub fn children<S: AsRef<str>>(&self, parent: &str, order: &[S]) -> Vec<String> {
        {
            let mut caches = self.children_cache.borrow_mut();
            if let Some(index) = caches
                .iter()
                .position(|cache| cache.parent.as_ref() == parent)
            {
                let mut cache = caches.remove(index).unwrap();
                if cache.dirty.iter().all(|id| {
                    let id = id.as_ref();
                    let was_child = cache.ids.iter().any(|child| child.as_ref() == id);
                    let is_child = self
                        .records
                        .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                        .is_some_and(|entry| entry.is_child(parent));
                    was_child == is_child
                }) {
                    // Release the dirty journal buffer completely so validated
                    // cache entries never retain transient Vec capacity.
                    cache.dirty = Vec::new();
                    let result = cache.ids.iter().map(|id| (**id).to_owned()).collect();
                    caches.push_back(cache);
                    return result;
                }
            }
        }
        if let Some(result) = self.indexed_children(parent, order) {
            return result;
        }
        #[cfg(test)]
        self.child_scans.set(self.child_scans.get() + 1);
        let mut result = order
            .iter()
            .filter_map(|id| {
                let id = id.as_ref();
                self.records
                    .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                    .filter(|entry| entry.is_child(parent))
                    .map(|entry| entry.id().to_owned())
            })
            .collect::<Vec<_>>();
        result.shrink_to_fit();
        // Keep short repeated paths warm in exact-sized boxed slices without
        // retaining excess Vec capacity or an all-world index.
        let bytes = parent.len()
            + result
                .iter()
                .map(|id| id.len() + std::mem::size_of::<Box<str>>())
                .sum::<usize>();
        if parent.len() <= MAX_CACHED_ID_BYTES
            && result.len() <= MAX_CACHED_CHILDREN
            && bytes <= MAX_CHILDREN_CACHE_BYTES
        {
            let entry = ChildrenCache {
                parent: parent.into(),
                ids: result.iter().map(|id| id.as_str().into()).collect(),
                dirty: Vec::new(),
            };
            let entry_bytes = entry.bytes();
            let mut caches = self.children_cache.borrow_mut();
            while caches.len() >= MAX_CHILDREN_CACHE_ENTRIES
                || entry_bytes + caches.iter().map(ChildrenCache::bytes).sum::<usize>()
                    > MAX_CHILDREN_CACHE_BYTES
            {
                if caches.pop_front().is_none() {
                    break;
                }
            }
            caches.push_back(entry);
            if caches.capacity() > MAX_CHILDREN_CACHE_ENTRIES * 2 {
                caches.shrink_to(MAX_CHILDREN_CACHE_ENTRIES);
            }
        }

        result
    }

    /// Make the child index usable for `order`. Without `force`, it is built
    /// only after repeated full scans with no mutation in between.
    fn ensure_child_index<S: AsRef<str>>(&self, order: &[S], force: bool) -> bool {
        let order_ptr = order.as_ptr() as usize;
        if self
            .child_index
            .borrow()
            .as_ref()
            .is_some_and(|index| index.order_ptr == order_ptr && index.order_len == order.len())
        {
            return true;
        }
        if !force {
            let scans = self.scans_since_mutation.get().saturating_add(1);
            self.scans_since_mutation.set(scans);
            if scans < CHILD_INDEX_AFTER_SCANS {
                return false;
            }
        }
        if order.len() > u32::MAX as usize {
            return false;
        }
        let mut parents: std::collections::HashMap<Box<str>, Vec<u32>> = Default::default();
        for (position, id) in order.iter().enumerate() {
            let id = id.as_ref();
            let Some(entry) = self
                .records
                .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            else {
                continue;
            };
            // Same membership rule as `NodeEntry::is_child` and `live_parent`.
            if entry.destroyed() {
                continue;
            }
            let Some(owner) = entry.parent_str() else {
                continue;
            };
            match parents.get_mut(owner.as_ref()) {
                Some(children) => children.push(position as u32),
                None => {
                    parents.insert(owner.into_owned().into_boxed_str(), vec![position as u32]);
                }
            }
        }
        let mut compact_parents: std::collections::HashMap<Box<str>, Box<[u32]>> = parents
            .into_iter()
            .map(|(owner, children)| (owner, children.into_boxed_slice()))
            .collect();
        compact_parents.shrink_to_fit();
        *self.child_index.borrow_mut() = Some(ChildIndex {
            order_ptr,
            order_len: order.len(),
            parents: compact_parents,
            dirty: Vec::new(),
        });
        true
    }

    fn drop_child_index(&self) {
        *self.child_index.borrow_mut() = None;
    }

    /// Children from the lazily built index, in `order` order. Returns None
    /// (scan instead) while the index is not warranted or cannot be trusted.
    fn indexed_children<S: AsRef<str>>(&self, parent: &str, order: &[S]) -> Option<Vec<String>> {
        if !self.ensure_child_index(order, false) {
            return None;
        }
        let index = self.child_index.borrow();
        let index_ref = index.as_ref()?;
        let positions = index_ref.parents.get(parent).map_or(&[][..], |positions| &positions[..]);
        let is_dirty = |id: &str| index_ref.dirty.iter().any(|dirty| dirty.as_ref() == id);
        let mut result: Vec<(usize, String)> = Vec::with_capacity(positions.len());
        for &position in positions {
            let id = order.get(position as usize)?.as_ref();
            let entry = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
            match entry.filter(|entry| entry.is_child(parent)) {
                Some(entry) => result.push((position as usize, entry.id().to_owned())),
                // A mutated record that left this parent (or was destroyed).
                None if is_dirty(id) => {}
                None => {
                    // The order slice changed without a map mutation.
                    drop(index);
                    self.drop_child_index();
                    return None;
                }
            }
        }
        // Mutated records that became children of `parent` since the build.
        for dirty in &index_ref.dirty {
            let dirty = dirty.as_ref();
            if result.iter().any(|(_, id)| id == dirty) {
                continue;
            }
            let Some(entry) = self.records.find(self.hashes.hash_one(dirty), |entry| entry.id() == dirty) else {
                continue;
            };
            if !entry.is_child(parent) {
                continue;
            }
            // Rare (a reparent into `parent`): place it by its order position.
            let Some(position) = order.iter().position(|id| id.as_ref() == dirty) else {
                drop(index);
                self.drop_child_index();
                return None;
            };
            let at = result.partition_point(|(existing, _)| *existing < position);
            result.insert(at, (position, entry.id().to_owned()));
        }
        Some(result.into_iter().map(|(_, id)| id).collect())
    }

    /// Breadth-first descendants of `root`: each level in `order` order, no ID
    /// twice, IDs for which `skip` is true neither listed nor descended into,
    /// stopping once more than `limit` are listed. This walks only the subtree
    /// instead of grouping the whole world by parent on every call. Returns
    /// None if the index cannot be trusted; the caller then uses its scan.
    pub fn indexed_descendants<S: AsRef<str>>(
        &self,
        root: &str,
        order: &[S],
        skip: impl Fn(&str) -> bool,
        limit: usize,
    ) -> Option<Vec<String>> {
        if self.child_index.borrow().as_ref().is_some_and(|index| !index.dirty.is_empty()) {
            // A subtree walk would have to re-check every dirty record at every
            // level; one rebuild is cheaper and exact.
            self.drop_child_index();
        }
        if !self.ensure_child_index(order, true) {
            return None;
        }
        let index = self.child_index.borrow();
        let parents = &index.as_ref()?.parents;
        // Queue entries: (child position, parent position), ROOT for `root`.
        const ROOT: u32 = u32::MAX;
        let mut queue: Vec<(u32, u32)> = parents
            .get(root)
            .map_or_else(Vec::new, |positions| positions.iter().map(|&position| (position, ROOT)).collect());
        let mut seen = std::collections::HashSet::from([root]);
        let mut result = Vec::new();
        let mut cursor = 0;
        while cursor < queue.len() {
            let (position, parent_position) = queue[cursor];
            cursor += 1;
            let id = order.get(position as usize)?.as_ref();
            let parent = if parent_position == ROOT {
                root
            } else {
                order.get(parent_position as usize)?.as_ref()
            };
            let entry = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
            if !entry.is_some_and(|entry| entry.is_child(parent)) {
                drop(index);
                self.drop_child_index();
                return None;
            }
            if skip(id) || !seen.insert(id) {
                continue;
            }
            result.push(id.to_owned());
            if result.len() > limit {
                break;
            }
            if let Some(positions) = parents.get(id) {
                queue.extend(positions.iter().map(|&child| (child, position)));
            }
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, parent: &str) -> Node {
        Node {
            id: id.into(),
            class_name: "Folder".into(),
            name: id.into(),
            parent: Some(parent.into()),
            destroyed: false,
            server_owned: false,
            received_creation_complete: false,
            attributes_known: true,
            collection_tags_known: true,
            projected: None,
            data: None,
        }
    }

    #[test]
    fn actor_forks_share_untouched_entries_but_detach_all_mutation_paths() {
        use serde_json::json;
        let mut root = NodeMap::default();
        for id in ["a", "b", "c"] {
            let mut n = node(id, "root");
            n.attributes.insert("score".into(), json!(1));
            root.insert(id.into(), n);
        }
        let mut actor = root.clone();
        assert!(std::ptr::eq(
            root.get("a").unwrap(),
            actor.get("a").unwrap()
        ));
        actor
            .get_mut("a")
            .unwrap()
            .attributes
            .insert("score".into(), json!(2));
        assert_eq!(root.get("a").unwrap().attributes["score"], 1);
        assert_eq!(actor.get("a").unwrap().attributes["score"], 2);
        assert!(std::ptr::eq(
            root.get("b").unwrap(),
            actor.get("b").unwrap()
        ));
        let mut removed = actor.remove("b").unwrap();
        removed.attributes.insert("score".into(), json!(3));
        assert_eq!(root.get("b").unwrap().attributes["score"], 1);
        let mut previous = actor.insert("c".into(), node("c", "changed")).unwrap();
        previous.name = "detached".into();
        assert_eq!(root.get("c").unwrap().name, "c");
        assert_eq!(actor.get("c").unwrap().parent.as_deref(), Some("changed"));
        let mut second = root.clone();
        for n in second.values_mut() {
            n.destroyed = true;
        }
        assert!(root.values().all(|n| !n.destroyed));
        assert!(second.values().all(|n| n.destroyed));
        root.get_mut("b").unwrap().name = "root edited".into();
        assert_eq!(second.get("b").unwrap().name, "b");
    }

    #[test]
    fn cached_orphans_follow_parent_arrival_removal_reparent_and_actor_edits() {
        let mut root = NodeMap::default();
        root.insert("a".into(), node("a", "parent"));
        assert_eq!(root.orphan_ids(), vec!["a"]);
        root.insert("parent".into(), node("parent", "parent"));
        assert!(root.orphan_ids().is_empty());
        let mut actor = root.clone();
        actor.get_mut("a").unwrap().parent = Some("missing".into());
        assert_eq!(actor.orphan_ids(), vec!["a"]);
        assert!(root.orphan_ids().is_empty());
        root.remove("parent");
        assert_eq!(root.orphan_ids(), vec!["a"]);
        for n in root.values_mut() {
            n.parent = None;
        }
        assert!(root.orphan_ids().is_empty());
        for i in 0..140 {
            root.get_mut(&format!("absent-{i}"));
        }
        assert!(root.orphan_ids().is_empty());
    }

    #[test]
    fn named_paths_share_a_bounded_cache_and_follow_renames_and_reparents() {
        let mut nodes = NodeMap::default();
        let order = vec!["a", "b", "c", "later"];
        for (id, parent) in [("a", "root"), ("b", "a"), ("c", "b"), ("later", "b")] {
            nodes.insert(id.into(), node(id, parent));
        }
        for _ in 0..100 {
            assert_eq!(nodes.child_named("root", "a", &order).as_deref(), Some("a"));
            assert_eq!(nodes.child_named("a", "b", &order).as_deref(), Some("b"));
            assert_eq!(nodes.child_named("b", "c", &order).as_deref(), Some("c"));
            nodes.get_mut("c").unwrap().name = "c".into();
        }
        assert_eq!(nodes.child_scans.get(), 3);
        nodes.get_mut("later").unwrap().name = "c".into();
        assert_eq!(nodes.child_named("b", "c", &order).as_deref(), Some("c"));
        nodes.get_mut("c").unwrap().name = "renamed".into();
        assert_eq!(
            nodes.child_named("b", "c", &order).as_deref(),
            Some("later")
        );
        nodes.get_mut("c").unwrap().parent = Some("root".into());
        assert!(nodes.child_named("b", "renamed", &order).is_none());
        assert_eq!(
            nodes.child_named("root", "renamed", &order).as_deref(),
            Some("c")
        );
        nodes.get_mut("c").unwrap().destroyed = true;
        assert!(nodes.child_named("root", "renamed", &order).is_none());
        for i in 0..100 {
            nodes.children(&format!("missing-{i}"), &order);
        }
        let caches = nodes.children_cache.borrow();
        assert!(caches.len() <= 8);
        assert!(caches.iter().map(ChildrenCache::bytes).sum::<usize>() <= 65_536);
    }

    #[test]
    fn cached_class_query_tracks_live_membership_and_missing_classes() {
        let mut nodes = NodeMap::default();
        assert!(nodes.first_live_of_class("Folder").is_none());
        nodes.insert("a".into(), node("a", "root"));
        assert_eq!(nodes.first_live_of_class("Folder").unwrap().id, "a");
        nodes.get_mut("a").unwrap().destroyed = true;
        assert!(nodes.first_live_of_class("Folder").is_none());
        nodes.get_mut("a").unwrap().destroyed = false;
        assert_eq!(nodes.first_live_of_class("Folder").unwrap().id, "a");
        nodes.get_mut("a").unwrap().class_name = "Part".into();
        assert!(nodes.first_live_of_class("Folder").is_none());
        assert_eq!(nodes.first_live_of_class("Part").unwrap().id, "a");
        nodes.remove("a");
        assert!(nodes.first_live_of_class("Part").is_none());
    }

    #[test]
    fn property_mutations_keep_cache_but_topology_changes_rebuild_it() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["a".to_owned(), "b".to_owned()];
        nodes.insert("a".into(), node("a", "root"));
        nodes.insert("b".into(), node("b", "elsewhere"));
        assert_eq!(nodes.children("root", &order), vec!["a"]);
        for i in 0..200 {
            nodes.get_mut("a").unwrap().name = format!("name-{i}");
            nodes.get_mut("b").unwrap().name = format!("other-{i}");
            assert_eq!(nodes.children("root", &order), vec!["a"]);
        }
        assert_eq!(
            nodes.child_scans.get(),
            1,
            "property changes do not rescan nodes"
        );
        nodes.get_mut("b").unwrap().parent = Some("root".into());
        assert_eq!(nodes.children("root", &order), vec!["a", "b"]);
        nodes.get_mut("a").unwrap().destroyed = true;
        assert_eq!(nodes.children("root", &order), vec!["b"]);
        nodes.remove("b");
        assert!(nodes.children("root", &order).is_empty());
        nodes.insert("c".into(), node("c", "root"));
        order.push("c".into());
        assert_eq!(nodes.children("root", &order), vec!["c"]);
        // One of the topology queries is answered by the (dirty-journaled)
        // child index instead of a fifth full scan.
        assert_eq!(nodes.child_scans.get(), 4);
    }

    #[test]
    fn dirty_cache_is_bounded_and_reparent_then_restore_is_safe() {
        let mut nodes = NodeMap::default();
        let order = (0..130).map(|i| i.to_string()).collect::<Vec<_>>();
        for id in &order {
            nodes.insert(id.clone(), node(id, "root"));
        }
        assert_eq!(nodes.children("root", &order), order);
        nodes.get_mut("0").unwrap().parent = None;
        nodes.get_mut("0").unwrap().parent = Some("root".into());
        assert_eq!(nodes.children("root", &order), order);
        assert_eq!(nodes.child_scans.get(), 1);
        for id in &order {
            nodes.get_mut(id).unwrap().destroyed = true;
        }
        assert!(nodes.children_cache.borrow().is_empty());
        assert_eq!(nodes.children_cache.borrow().capacity(), 0);
        assert!(nodes.children("root", &order).is_empty());
        assert_eq!(nodes.child_scans.get(), 2);
    }

    #[test]
    fn children_cache_releases_dirty_buffer_and_respects_tight_bounds() {
        let mut nodes = NodeMap::default();
        let order = (0..20).map(|i| format!("child-{i}")).collect::<Vec<_>>();
        for id in &order {
            nodes.insert(id.clone(), node(id, "root"));
        }
        assert_eq!(nodes.children("root", &order), order);
        for id in &order {
            nodes.get_mut(id).unwrap().name = "renamed".into();
        }
        assert_eq!(nodes.children_cache.borrow()[0].dirty.len(), 20);
        assert!(nodes.children_cache.borrow()[0].dirty.capacity() >= 20);
        assert_eq!(nodes.children("root", &order), order);
        assert_eq!(nodes.children_cache.borrow()[0].dirty.capacity(), 0);

        for i in 0..20 {
            let _ = nodes.children(&format!("parent-{i}"), &order);
        }
        let caches = nodes.children_cache.borrow();
        assert!(caches.len() <= MAX_CHILDREN_CACHE_ENTRIES);
        assert!(caches.iter().map(ChildrenCache::bytes).sum::<usize>() <= MAX_CHILDREN_CACHE_BYTES);
    }

    /// The lazy child index must answer exactly like a full scan, before and
    /// after every kind of mutation and when the order slice changes.
    #[test]
    fn child_index_matches_full_scans_across_mutations() {
        fn scan(nodes: &NodeMap, parent: &str, order: &[String]) -> Vec<String> {
            order
                .iter()
                .filter(|id| nodes.records.find(nodes.hashes.hash_one(id.as_str()), |e| e.id() == id.as_str())
                    .is_some_and(|e| e.is_child(parent)))
                .cloned()
                .collect()
        }
        let mut nodes = NodeMap::default();
        let mut order = Vec::new();
        for (id, parent) in [("a", "root"), ("b", "root"), ("a1", "a"), ("a2", "a"), ("b1", "b"), ("c", "root")] {
            nodes.insert(id.into(), node(id, parent));
            order.push(id.to_owned());
        }
        let parents = ["root", "a", "b", "a1", "missing"];
        let check = |nodes: &NodeMap, order: &[String]| {
            // Enough rounds to cross the build threshold and then use the index.
            for _ in 0..(CHILD_INDEX_AFTER_SCANS + 2) {
                for parent in parents {
                    assert_eq!(nodes.children(parent, order), scan(nodes, parent, order), "parent {parent}");
                }
            }
        };
        check(&nodes, &order);
        assert!(nodes.child_index.borrow().is_some(), "repeated scans should build the index");

        // Reparent: the index survives and journals the record as dirty.
        nodes.get_mut("a2").unwrap().parent = Some("b".into());
        assert!(nodes.child_index.borrow().as_ref().unwrap().dirty.iter().any(|id| id.as_ref() == "a2"));
        check(&nodes, &order);
        // Destroy.
        nodes.get_mut("b1").unwrap().destroyed = true;
        check(&nodes, &order);
        // Insert and remove.
        nodes.insert("a3".into(), node("a3", "a"));
        order.push("a3".into());
        check(&nodes, &order);
        nodes.remove("a1");
        check(&nodes, &order);
        // A different order allocation (same content) rebuilds rather than
        // trusting positions recorded for another slice.
        let copy = order.clone();
        check(&nodes, &copy);
        assert_eq!(nodes.child_index.borrow().as_ref().unwrap().order_ptr, copy.as_ptr() as usize);
        check(&nodes, &order);
        // Reparent back and into a parent that had no children yet.
        nodes.get_mut("a2").unwrap().parent = Some("a".into());
        nodes.get_mut("c").unwrap().parent = Some("a1".into());
        check(&nodes, &order);
        // More dirty records than the journal holds drop the index; results stay exact.
        for round in 0..(CHILD_INDEX_MAX_DIRTY + 5) {
            let id = format!("extra{round}");
            nodes.insert(id.clone(), node(&id, "root"));
            order.push(id);
        }
        check(&nodes, &order);
        for round in 0..(CHILD_INDEX_MAX_DIRTY + 5) {
            nodes.get_mut(&format!("extra{round}")).unwrap().parent = Some("b".into());
        }
        check(&nodes, &order);
        // Clones (Actor forks) start without an index.
        assert!(nodes.clone().child_index.borrow().is_none());
    }

    #[test]
    fn class_cache_holds_several_classes_and_forgets_only_the_touched_class() {
        let mut nodes = NodeMap::default();
        let mut service = node("service", "root");
        service.class_name = "MaterialService".into();
        nodes.insert("service".into(), service);
        for index in 0..20 {
            nodes.insert(format!("p{index}"), node(&format!("p{index}"), "root"));
        }
        for _ in 0..3 {
            assert_eq!(nodes.first_live_id_of_class("MaterialService").as_deref(), Some("service"));
            assert_eq!(nodes.first_live_id_of_class("MaterialVariant"), None);
        }
        assert_eq!(nodes.class_cache.borrow().len(), 2);
        // Mutating unrelated Folders keeps both entries.
        nodes.get_mut("p3").unwrap().destroyed = true;
        nodes.remove("p4");
        assert_eq!(nodes.class_cache.borrow().len(), 2);
        // Destroying the cached service forgets its class and the answer changes.
        nodes.get_mut("service").unwrap().destroyed = true;
        assert_eq!(nodes.first_live_id_of_class("MaterialService"), None);
        // Inserting a node of a cached-missing class forgets that entry too.
        let mut variant = node("variant", "root");
        variant.class_name = "MaterialVariant".into();
        nodes.insert("variant".into(), variant);
        assert_eq!(nodes.first_live_id_of_class("MaterialVariant").as_deref(), Some("variant"));
        // class_ids lists every node of the class, destroyed included, and
        // follows inserts and removals of that class.
        assert_eq!(nodes.class_ids("MaterialService"), ["service"]);
        assert_eq!(nodes.class_ids("MaterialService"), ["service"]);
        let mut second = node("second", "root");
        second.class_name = "MaterialService".into();
        nodes.insert("second".into(), second);
        let mut ids = nodes.class_ids("MaterialService");
        ids.sort();
        assert_eq!(ids, ["second", "service"]);
        nodes.remove("service");
        assert_eq!(nodes.class_ids("MaterialService"), ["second"]);
        assert!(nodes.class_ids("Missing").is_empty());
        // The cache stays bounded.
        for index in 0..(MAX_CLASS_CACHE_ENTRIES + 4) {
            let _ = nodes.first_live_id_of_class(&format!("Class{index}"));
            let _ = nodes.class_ids(&format!("Class{index}"));
        }
        assert!(nodes.class_cache.borrow().len() <= MAX_CLASS_CACHE_ENTRIES);
        assert!(nodes.class_members_cache.borrow().len() <= MAX_CLASS_CACHE_ENTRIES);
    }

    /// `indexed_descendants` must equal the whole-world grouping it replaces.
    #[test]
    fn indexed_descendants_match_the_grouping_traversal() {
        fn reference(nodes: &NodeMap, root: &str, order: &[String], skip: &dyn Fn(&str) -> bool, limit: usize) -> Vec<String> {
            let mut by_parent = std::collections::HashMap::<String, Vec<&str>>::new();
            for key in order {
                if skip(key) {
                    continue;
                }
                if let Some(parent) = nodes.live_parent(key) {
                    by_parent.entry(parent).or_default().push(key);
                }
            }
            let mut pending = by_parent.remove(root).unwrap_or_default();
            let mut result = Vec::new();
            let mut seen = std::collections::HashSet::from([root]);
            let mut cursor = 0;
            while cursor < pending.len() {
                let child = pending[cursor];
                cursor += 1;
                if !seen.insert(child) {
                    continue;
                }
                result.push(child.to_owned());
                if result.len() > limit {
                    break;
                }
                if let Some(children) = by_parent.remove(child) {
                    pending.extend(children);
                }
            }
            result
        }
        let mut nodes = NodeMap::default();
        let mut order = Vec::new();
        for (id, parent) in [
            ("m", "root"), ("a", "m"), ("b", "m"), ("a1", "a"), ("skip", "a"), ("under-skip", "skip"),
            ("b1", "b"), ("dead", "m"), ("under-dead", "dead"), ("x", "y"), ("y", "x"), ("c", "root"),
        ] {
            nodes.insert(id.into(), node(id, parent));
            order.push(id.to_owned());
        }
        nodes.get_mut("dead").unwrap().destroyed = true;
        let skip = |id: &str| id == "skip";
        for limit in [400_000, 3, 0] {
            for root in ["root", "m", "a", "x", "dead", "missing"] {
                assert_eq!(
                    nodes.indexed_descendants(root, &order, skip, limit).unwrap(),
                    reference(&nodes, root, &order, &skip, limit),
                    "root {root} limit {limit}"
                );
            }
        }
        // After a reparent the index is rebuilt and still agrees.
        nodes.get_mut("b").unwrap().parent = Some("a1".into());
        for root in ["root", "m", "a"] {
            assert_eq!(nodes.indexed_descendants(root, &order, skip, 400_000).unwrap(), reference(&nodes, root, &order, &skip, 400_000));
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn node_entry_fits_in_24_bytes() {
        assert_eq!(std::mem::size_of::<NodeEntry>(), 24);
    }

    #[test]
    fn bulk_removals_reclaim_hash_table_and_cache_capacity() {
        let mut nodes = NodeMap::default();
        for i in 0..1_024 {
            let id = format!("part-{i}");
            let mut n = node(&id, "workspace");
            n.class_name = if i == 0 {
                "MaterialService".into()
            } else {
                "Part".into()
            };
            nodes.insert(id, n);
        }
        let peak_cap = nodes.capacity();
        assert!(peak_cap >= 1_024);
        assert_eq!(
            nodes.first_live_id_of_class("MaterialService").as_deref(),
            Some("part-0")
        );
        let _ = nodes.class_ids("MaterialService");
        assert_eq!(nodes.orphan_ids().len(), 1_024);

        for i in 16..1_024 {
            nodes.remove(&format!("part-{i}"));
        }
        assert_eq!(nodes.len(), 16);
        assert!(
            nodes.capacity() <= 64,
            "expected shrunk capacity <= 64, got {} (peak {peak_cap})",
            nodes.capacity()
        );

        for i in 0..16 {
            nodes.remove(&format!("part-{i}"));
        }
        assert!(nodes.is_empty());
        assert_eq!(nodes.capacity(), 0);
        assert_eq!(nodes.class_cache.borrow().capacity(), 0);
        assert_eq!(nodes.class_members_cache.borrow().capacity(), 0);
    }

}

impl<Q: ?Sized + AsRef<str>> Index<&Q> for NodeMap {
    type Output = Node;
    fn index(&self, key: &Q) -> &Node {
        self.get(key.as_ref()).expect("no entry found for key")
    }
}

fn is_prunable_part_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Part" | "MeshPart" | "WedgePart" | "CornerWedgePart" | "TrussPart" | "UnionOperation"
    )
}

/// Received geometric primitives with a complete shared record are prunable.
/// The projected record has to answer `Size`/`CFrame` because the wrapper that
/// carries them goes away.
fn is_prunable_part(node: &super::Node) -> bool {
    if !node.server_owned
        || !is_prunable_part_class(node.class_name.as_str())
        || node.projected.is_none()
    {
        return false;
    }
    // Attribute holders are separate child nodes; a part whose attributes may
    // be read through those children must keep its wrapper.
    if !node.attributes.is_empty() || !node.local_overrides.is_empty() {
        return false;
    }
    let has = |key: &str| {
        node.properties.contains_key(key)
            || node
                .projected
                .as_ref()
                .is_some_and(|p| p.property(key).ok().flatten().is_some())
    };
    has("Size") && has("CFrame")
}

/// Pristine server-owned decorative/constraint leaf instances whose parent part
/// is already pruned or beyond `keep_radius` can drop back to `ProjectedNode`.
fn is_prunable_leaf(node: &super::Node) -> bool {
    node.server_owned
        && node.projected.is_some()
        && node.attributes.is_empty()
        && node.local_overrides.is_empty()
        && matches!(
            node.class_name.as_str(),
            "Decal"
                | "Texture"
                | "SurfaceAppearance"
                | "SpecialMesh"
                | "BlockMesh"
                | "CylinderMesh"
                | "PointLight"
                | "SpotLight"
                | "SurfaceLight"
                | "ParticleEmitter"
                | "Beam"
                | "Trail"
                | "WeldConstraint"
                | "RigidConstraint"
        )
}

fn is_far_part(node: &super::Node, origin: [f64; 3], radius2: f64) -> bool {
    is_prunable_part_class(node.class_name.as_str())
        && node_position(node).is_some_and(|p| {
            let dx = p[0] - origin[0];
            let dz = p[2] - origin[2];
            dx * dx + dz * dz > radius2
        })
}

/// World-space position of a part, from its received/override CFrame.
fn node_position(node: &super::Node) -> Option<[f64; 3]> {
    if let Some(cframe) = node
        .local_overrides
        .get("CFrame")
        .or_else(|| node.properties.get("CFrame"))
    {
        let p = cframe.get("$cframe")?.get("position")?.as_array()?;
        return Some([
            p.first()?.as_f64()?,
            p.get(1)?.as_f64()?,
            p.get(2)?.as_f64()?,
        ]);
    }
    let projected = node.projected.as_ref()?;
    if let Some((pos, _)) = projected.raw().property_cframe("CFrame") {
        return Some(pos);
    }
    let cframe = projected.property("CFrame").ok().flatten()?;
    let p = cframe.get("$cframe")?.get("position")?.as_array()?;
    Some([
        p.first()?.as_f64()?,
        p.get(1)?.as_f64()?,
        p.get(2)?.as_f64()?,
    ])
}
