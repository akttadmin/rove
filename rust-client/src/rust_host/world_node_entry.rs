//! Keep untouched received instances as a shared record handle. The full host
//! wrapper is created only when a caller actually needs its mutable fields.
//! A property write on an untouched record keeps the record shared and adds
//! only its `NodeData` (an overlay) instead of a full wrapper.

use super::Node;
use crate::engine_world_projection::ProjectedNode;
use rove_client_core::world::ReadOnlyField;
use std::borrow::Cow;
use std::cell::Cell;
use std::marker::PhantomData;

type NodeData = super::super::NodeData;

/// Low two bits of a slot word:
/// - `0b00` (`word != 0`): full `Box<Node>` (`align_of::<Node>() >= 8`).
/// - `0b01` (`OVERLAY`): `Box<AlignedOverlay>`, with 5 entry flag bits in `(word >> 1) & 0x1F`.
/// - `0b10` (`EMPTY_TAG`): empty stub, with 5 entry flag bits in `(word >> 2) & 0x1F`.
const OVERLAY: usize = 0b01;
const EMPTY_TAG: usize = 0b10;
const TAG_MASK: usize = 0b11;
const FLAGS_MASK: usize = 0x1F;
const OVERLAY_ALIGN: usize = 64;
const OVERLAY_PTR_MASK: usize = !(OVERLAY_ALIGN - 1);

/// `size_of::<NodeData>()` is 128 bytes (a multiple of 64), so aligning the
/// overlay allocation to 64 bytes adds zero padding bytes while guaranteeing 6
/// low zero bits for the overlay tag plus all 5 entry flag bits. That packs
/// `NodeEntry` into 24 bytes (40-byte `Rc` allocation instead of 48 bytes).
#[repr(align(64))]
struct AlignedOverlay(NodeData);

/// An entry's expanded state and stub/overlay flags in one word: empty stub, a
/// boxed full `Node`, or a boxed `NodeData` overlay. Under `&self` it only
/// ever goes from empty or overlay to full (`fill`), so a `&Node` it returned
/// stays valid until the next `&mut` access. Overlay references are only handed
/// out under `&mut self`, or briefly under `&self` with no `fill` while they live.
struct Slot {
    word: Cell<usize>,
    _owns: PhantomData<(Box<Node>, Box<AlignedOverlay>)>,
}

impl Slot {
    #[inline]
    const fn empty_with_flags(flags: u8) -> Self {
        Self {
            word: Cell::new(EMPTY_TAG | (((flags as usize) & FLAGS_MASK) << 2)),
            _owns: PhantomData,
        }
    }
    #[inline]
    fn from_node(node: Box<Node>) -> Self {
        let word = Box::into_raw(node) as usize;
        debug_assert_eq!(word & TAG_MASK, 0);
        Self {
            word: Cell::new(word),
            _owns: PhantomData,
        }
    }
    #[inline]
    fn is_empty(&self) -> bool {
        self.word.get() & TAG_MASK == EMPTY_TAG
    }
    #[inline]
    fn is_overlay(&self) -> bool {
        self.word.get() & OVERLAY != 0
    }
    #[inline]
    fn flags(&self) -> u8 {
        let word = self.word.get();
        if word & OVERLAY != 0 {
            ((word >> 1) & FLAGS_MASK) as u8
        } else if word & TAG_MASK == EMPTY_TAG {
            ((word >> 2) & FLAGS_MASK) as u8
        } else {
            0
        }
    }
    #[inline]
    fn set_flags(&mut self, flags: u8) {
        let f = (flags as usize) & FLAGS_MASK;
        let word = self.word.get();
        if word & OVERLAY != 0 {
            self.word.set((word & OVERLAY_PTR_MASK) | OVERLAY | (f << 1));
        } else if word & TAG_MASK == EMPTY_TAG {
            self.word.set(EMPTY_TAG | (f << 2));
        }
    }
    #[inline]
    fn full(&self) -> Option<&Node> {
        let word = self.word.get();
        // SAFETY: a full word is a live `Box<Node>` owned by this slot.
        (word != 0 && word & TAG_MASK == 0).then(|| unsafe { &*(word as *const Node) })
    }
    #[inline]
    fn full_mut(&mut self) -> Option<&mut Node> {
        let word = self.word.get();
        // SAFETY: as in `full`, and `&mut self` makes the access unique.
        (word != 0 && word & TAG_MASK == 0).then(|| unsafe { &mut *(word as *mut Node) })
    }
    /// Only for reads that finish before any `fill` of this slot.
    #[inline]
    fn overlay(&self) -> Option<&NodeData> {
        let word = self.word.get();
        // SAFETY: an overlay word is a live `Box<AlignedOverlay>` owned by this slot.
        (word & OVERLAY != 0)
            .then(|| unsafe { &(*((word & OVERLAY_PTR_MASK) as *const AlignedOverlay)).0 })
    }
    #[inline]
    fn overlay_mut(&mut self) -> Option<&mut NodeData> {
        let word = self.word.get();
        // SAFETY: as in `overlay`, and `&mut self` makes the access unique.
        (word & OVERLAY != 0)
            .then(|| unsafe { &mut (*((word & OVERLAY_PTR_MASK) as *mut AlignedOverlay)).0 })
    }
    fn set_overlay(&mut self, data: NodeData, flags: u8) {
        self.clear(flags);
        let raw = Box::into_raw(Box::new(AlignedOverlay(data))) as usize;
        assert_eq!(raw & !OVERLAY_PTR_MASK, 0);
        self.word
            .set(raw | OVERLAY | (((flags as usize) & FLAGS_MASK) << 1));
    }
    /// The full node, building it (with any overlay data) if needed.
    fn fill(&self, build: impl FnOnce(Option<Box<NodeData>>, u8) -> Box<Node>) -> &Node {
        if let Some(node) = self.full() {
            return node;
        }
        let flags = self.flags();
        let empty_word = EMPTY_TAG | (((flags as usize) & FLAGS_MASK) << 2);
        let word = self.word.replace(empty_word);
        // SAFETY: the overlay box is owned by this slot and was just detached
        // from it; no overlay reference outlives a `fill` (see `overlay`).
        let data = (word & OVERLAY != 0).then(|| unsafe {
            let AlignedOverlay(inner) =
                *Box::from_raw((word & OVERLAY_PTR_MASK) as *mut AlignedOverlay);
            Box::new(inner)
        });
        let raw = Box::into_raw(build(data, flags)) as usize;
        debug_assert_eq!(raw & TAG_MASK, 0);
        self.word.set(raw);
        self.full().unwrap()
    }
    fn take_full(&mut self) -> Option<Box<Node>> {
        self.full()?;
        // SAFETY: a full word is a `Box<Node>` owned by this slot.
        let word = self.word.replace(EMPTY_TAG);
        Some(unsafe { Box::from_raw(word as *mut Node) })
    }
    fn clear(&mut self, flags: u8) {
        let empty_word = EMPTY_TAG | (((flags as usize) & FLAGS_MASK) << 2);
        let word = self.word.replace(empty_word);
        if word == 0 || word & TAG_MASK == EMPTY_TAG {
            return;
        }
        // SAFETY: the word was owned by this slot and is now detached.
        unsafe {
            if word & OVERLAY != 0 {
                drop(Box::from_raw(
                    (word & OVERLAY_PTR_MASK) as *mut AlignedOverlay,
                ));
            } else {
                drop(Box::from_raw(word as *mut Node));
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.clear(0);
    }
}

impl Clone for Slot {
    fn clone(&self) -> Self {
        if let Some(node) = self.full() {
            return Self::from_node(Box::new(node.clone()));
        }
        let flags = self.flags();
        let mut slot = Self::empty_with_flags(flags);
        if let Some(data) = self.overlay() {
            slot.set_overlay(data.clone(), flags);
        }
        slot
    }
}

#[inline]
pub fn projected_name_matches(projected: &ProjectedNode, expected: &str) -> bool {
    match projected.raw().name() {
        ReadOnlyField::Value(name) => name == expected,
        ReadOnlyField::Null => projected.class_name() == expected,
        ReadOnlyField::Missing => match projected.name() {
            Ok(name) => name == expected,
            Err(_) => projected.class_name() == expected,
        },
    }
}

#[inline]
pub fn projected_parent_matches_opt(projected: &ProjectedNode, expected: Option<&str>) -> bool {
    match expected {
        Some(parent) => projected.parent_matches(parent),
        None => !matches!(projected.parent(), ReadOnlyField::Value(_)),
    }
}

#[inline]
fn projected_parent_cow(projected: &ProjectedNode) -> Option<Cow<'_, str>> {
    if let ReadOnlyField::Value(raw_parent) = projected.raw().parent() {
        if projected.parent_matches(raw_parent) {
            return Some(Cow::Borrowed(raw_parent));
        }
    }
    match projected.parent() {
        ReadOnlyField::Value(value) => Some(Cow::Owned(value)),
        ReadOnlyField::Missing | ReadOnlyField::Null => None,
    }
}

#[derive(Clone)]
pub struct NodeEntry {
    node: Slot,
    projected: Option<ProjectedNode>,
}

impl NodeEntry {
    #[inline]
    pub fn from_projected_stub(projected: ProjectedNode, flags: u8) -> Self {
        Self {
            node: Slot::empty_with_flags(flags),
            projected: Some(projected),
        }
    }

    pub fn new(node: Node) -> Self {
        if let Some(projected) = node.projected.as_ref().filter(|_| node.data.is_none()) {
            // Snapshot sidecars, local headers and clones can differ from the
            // received record. Keep a full wrapper in those cases.
            if node.id == projected.id()
                && node.class_name == projected.class_name()
                && projected_name_matches(projected, &node.name)
                && projected_parent_matches_opt(projected, node.parent.as_deref())
            {
                let flags = u8::from(node.destroyed)
                    | (u8::from(node.server_owned) << 1)
                    | (u8::from(node.attributes_known) << 2)
                    | (u8::from(node.collection_tags_known) << 3);
                return Self::from_projected_stub(projected.clone(), flags);
            }
        }
        Self {
            node: Slot::from_node(Box::new(node)),
            projected: None,
        }
    }
    #[inline]
    pub fn id(&self) -> &str {
        self.node.full().map_or_else(
            || self.projected.as_ref().unwrap().id(),
            |node| node.id.as_str(),
        )
    }
    pub fn shared_id(&self) -> std::sync::Arc<str> {
        if let Some(node) = self.node.full() {
            if let Some(projected) = node.projected.as_ref().filter(|p| p.id() == node.id) {
                return projected.raw().shared_id();
            }
            return std::sync::Arc::from(node.id.as_str());
        }
        self.projected.as_ref().unwrap().raw().shared_id()
    }
    #[inline]
    pub fn class_name(&self) -> &str {
        self.node.full().map_or_else(
            || self.projected.as_ref().unwrap().class_name(),
            |node| node.class_name.as_str(),
        )
    }
    #[inline]
    pub fn destroyed(&self) -> bool {
        self.node
            .full()
            .map_or(self.node.flags() & 1 != 0, |node| node.destroyed)
    }
    #[inline]
    pub fn server_owned(&self) -> bool {
        self.node
            .full()
            .map_or(self.node.flags() & 2 != 0, |node| node.server_owned)
    }
    #[inline]
    pub fn attributes_known(&self) -> bool {
        self.node
            .full()
            .map_or(self.node.flags() & 4 != 0, |node| node.attributes_known)
    }
    #[inline]
    pub fn collection_tags_known(&self) -> bool {
        self.node.full().map_or(
            self.node.flags() & 8 != 0,
            |node| node.collection_tags_known,
        )
    }
    #[inline]
    pub fn is_parent_detached(&self) -> bool {
        self.node.full().is_none() && (self.node.flags() & 16 != 0)
    }
    #[inline]
    pub fn full_node(&self) -> Option<&Node> {
        self.node.full()
    }
    #[inline]
    pub fn overlay_data(&self) -> Option<&NodeData> {
        self.node.overlay()
    }
    pub fn has_tag(&self, tag: &str) -> bool {
        if let Some(node) = self.node.full() {
            if node.collection_tags.iter().any(|item| item == tag) {
                return true;
            }
            if node.local_revision != 0 || node.data.is_some() {
                return false;
            }
        }
        if let Some(data) = self.node.overlay() {
            // An overlay is the node's `data`, so the record is not consulted.
            return data.collection_tags.iter().any(|item| item == tag);
        }
        let Some(projected) = self.projected() else {
            return false;
        };
        match projected.raw().metadata_section("collection_tags") {
            ReadOnlyField::Value(serde_json::Value::Array(items)) => {
                items.iter().any(|item| item.as_str() == Some(tag))
            }
            _ => match projected.section("collection_tags") {
                Ok(ReadOnlyField::Value(serde_json::Value::Array(items))) => {
                    items.iter().any(|item| item.as_str() == Some(tag))
                }
                _ => false,
            },
        }
    }
    pub fn attribute(&self, key: &str) -> Option<serde_json::Value> {
        if let Some(node) = self.node.full() {
            if let Some(value) = node.attributes.get(key) {
                return Some(value.clone());
            }
            if node.local_revision != 0 || (node.data.is_some() && node.attributes_known) {
                return None;
            }
        }
        if let Some(data) = self.node.overlay() {
            if let Some(value) = data.attributes.get(key) {
                return Some(value.clone());
            }
            if data.local_revision != 0 || self.attributes_known() {
                return None;
            }
        }
        let projected = self.projected()?;
        projected
            .raw()
            .metadata_field("attributes", key)
            .or_else(|| match projected.section("attributes") {
                Ok(ReadOnlyField::Value(value)) => value.get(key).cloned(),
                _ => None,
            })
    }
    pub fn header_name(&self) -> Cow<'_, str> {
        if let Some(node) = self.node.full() {
            return Cow::Borrowed(node.name.as_str());
        }
        let projected = self.projected.as_ref().unwrap();
        match projected.raw().name() {
            ReadOnlyField::Value(name) => Cow::Borrowed(name),
            ReadOnlyField::Null => Cow::Borrowed(projected.class_name()),
            ReadOnlyField::Missing => match projected.name() {
                Ok(name) => Cow::Owned(name),
                Err(_) => Cow::Borrowed(projected.class_name()),
            },
        }
    }
    #[inline]
    pub fn name_matches(&self, expected: &str) -> bool {
        if let Some(node) = self.node.full() {
            return node.name == expected;
        }
        projected_name_matches(self.projected.as_ref().unwrap(), expected)
    }
    #[inline]
    pub fn parent_str(&self) -> Option<Cow<'_, str>> {
        if let Some(node) = self.node.full() {
            return node.parent.as_deref().map(Cow::Borrowed);
        }
        if self.node.flags() & 16 != 0 {
            return None;
        }
        projected_parent_cow(self.projected.as_ref().unwrap())
    }
    pub fn parent(&self) -> Option<String> {
        self.parent_str().map(Cow::into_owned)
    }
    pub fn matches_child_name(&self, parent: &str, name: &str) -> bool {
        if let Some(node) = self.node.full() {
            return node.parent.as_deref() == Some(parent) && node.name == name;
        }
        if self.node.flags() & 16 != 0 {
            return false;
        }
        let projected = self.projected.as_ref().unwrap();
        projected.parent_matches(parent) && projected_name_matches(projected, name)
    }
    #[inline]
    pub fn is_child(&self, parent: &str) -> bool {
        if self.destroyed() {
            return false;
        }
        self.node.full().map_or_else(
            || {
                (self.node.flags() & 16 == 0)
                    && self.projected.as_ref().unwrap().parent_matches(parent)
            },
            |node| node.parent.as_deref() == Some(parent),
        )
    }
    pub fn node(&self) -> &Node {
        self.node.fill(|data, flags| self.build_node(data, flags))
    }
    /// Run `read` against this entry's Node without caching an expanded
    /// wrapper: an untouched received record builds the same Node that
    /// `node()` would, and drops it afterwards. An overlay is copied into
    /// that temporary Node, so it stays an overlay.
    pub fn with_node<R>(&self, read: impl FnOnce(&Node) -> R) -> R {
        if let Some(node) = self.node.full() {
            return read(node);
        }
        let data = self.node.overlay().map(|data| Box::new(data.clone()));
        read(&self.build_node(data, self.node.flags()))
    }
    fn build_node(&self, overlay: Option<Box<NodeData>>, flags: u8) -> Box<Node> {
        let projected = self.projected.as_ref().unwrap();
        Box::new(Node {
            id: projected.id().to_owned(),
            class_name: projected.class_name().to_owned(),
            name: projected
                .name()
                .unwrap_or_else(|_| projected.class_name().to_owned()),
            parent: if flags & 16 != 0 {
                None
            } else {
                match projected.parent() {
                    ReadOnlyField::Value(v) => Some(v),
                    _ => None,
                }
            },
            destroyed: flags & 1 != 0,
            server_owned: flags & 2 != 0,
            received_creation_complete: projected
                .raw()
                .record_field("received_creation_complete")
                == Some(serde_json::Value::Bool(true)),
            attributes_known: flags & 4 != 0,
            collection_tags_known: flags & 8 != 0,
            projected: Some(projected.clone()),
            data: if overlay.is_some() {
                overlay
            } else if flags & 16 != 0 {
                let mut data = NodeData::default();
                data.local_overrides
                    .insert("Parent".into(), serde_json::Value::Null);
                Some(Box::new(data))
            } else {
                None
            },
        })
    }
    pub fn node_mut(&mut self) -> &mut Node {
        self.node();
        // A later received update can replace Node.projected. Release this
        // duplicate handle first so the entry cannot pin an obsolete record.
        self.projected = None;
        self.node.full_mut().unwrap()
    }
    /// The node's local data for a write that changes no header field (ID,
    /// class, name, parent, lifecycle flags). An untouched record keeps its
    /// shared form and gains only the `NodeData`, instead of a full wrapper.
    pub fn data_mut(&mut self) -> &mut NodeData {
        let flags = self.node.flags();
        if self.node.is_empty() && self.projected.is_some() && flags & 16 == 0 {
            self.node.set_overlay(NodeData::default(), flags);
        }
        if self.node.is_overlay() {
            return self.node.overlay_mut().unwrap();
        }
        std::ops::DerefMut::deref_mut(self.node_mut())
    }
    /// Update a pristine stub's projected record handle in place.
    pub fn update_stub_projected(&mut self, projected: ProjectedNode) {
        debug_assert!(self.is_stub() && !self.is_parent_detached());
        self.projected = Some(projected);
    }
    /// Mark a pristine stub as destroyed with detached nil Parent without
    /// allocating and then immediately discarding a full `Node` wrapper.
    pub fn mark_stub_destroyed(&mut self) {
        debug_assert!(self.is_stub());
        let flags = self.node.flags() | 1 | 16;
        self.node.set_flags(flags);
    }
    /// `check` on the local data (full wrapper or overlay), without expanding.
    pub fn local_data_matches(&self, check: fn(&NodeData, Option<&ProjectedNode>) -> bool) -> bool {
        if let Some(node) = self.node.full() {
            return node
                .data
                .as_deref()
                .is_some_and(|data| check(data, node.projected.as_ref()));
        }
        self.node
            .overlay()
            .is_some_and(|data| check(data, self.projected.as_ref()))
    }
    /// The node's local revision, without expanding an overlay.
    #[inline]
    pub fn local_revision(&self) -> u64 {
        if let Some(node) = self.node.full() {
            return node.local_revision;
        }
        self.node.overlay().map_or(0, |data| data.local_revision)
    }
    pub fn into_node(mut self) -> Node {
        self.node_mut();
        *self.node.take_full().unwrap()
    }
    pub fn can_compact_destroyed(&self) -> bool {
        let Some(node) = self.node.full() else {
            return false;
        };
        let Some(projected) = node.projected.as_ref() else {
            return false;
        };
        node.destroyed
            && node.parent.is_none()
            && node.properties.is_empty()
            && node.attributes.is_empty()
            && node.revisions.is_empty()
            && node.collection_tags.is_empty()
            && node.local_revision == 0
            && node.local_overrides.len() == 1
            && node.local_overrides.get("Parent") == Some(&serde_json::Value::Null)
            && node.id == projected.id()
            && node.class_name == projected.class_name()
            && projected_name_matches(projected, &node.name)
    }
    /// Destroy does not need a full wrapper solely for a nil Parent override.
    /// Keep the immutable record so surviving Luau handles can still read it.
    pub fn compact_destroyed(&mut self) {
        if !self.can_compact_destroyed() {
            return;
        }
        let node = self.node.full().unwrap();
        let flags = 1
            | 16
            | (u8::from(node.server_owned) << 1)
            | (u8::from(node.attributes_known) << 2)
            | (u8::from(node.collection_tags_known) << 3);
        let projected = node.projected.clone().unwrap();
        self.projected = Some(projected);
        self.node.clear(flags);
    }
    /// The node when it has local state. An overlay is expanded so callers
    /// that walk local state see it.
    pub fn peek_node(&self) -> Option<&Node> {
        if self.node.is_empty() {
            return None;
        }
        Some(self.node())
    }
    /// True when the entry holds only a write overlay over its shared record.
    #[inline]
    pub fn has_overlay(&self) -> bool {
        self.node.is_overlay()
    }
    /// True when the entry has local state (a full wrapper or an overlay).
    #[inline]
    pub fn is_materialized(&self) -> bool {
        !self.node.is_empty()
    }
    #[inline]
    pub fn projected(&self) -> Option<&ProjectedNode> {
        self.node
            .full()
            .and_then(|node| node.projected.as_ref())
            .or(self.projected.as_ref())
    }
    /// True when the wrapper is already just its shared record.
    #[inline]
    pub fn is_stub(&self) -> bool {
        self.node.is_empty() && self.projected.is_some()
    }
    /// Read-only check for whether `prune_if_pristine` can drop the wrapper
    /// without losing any local state. Checked before `Rc::make_mut` so shared
    /// Actor snapshots are never cloned only to be left unpruned.
    pub fn can_prune_pristine(&self) -> bool {
        let Some(node) = self.node.full() else {
            return false;
        };
        let Some(projected) = node.projected.as_ref() else {
            return false;
        };
        if !node.server_owned
            || !node.attributes_known
            || node.destroyed
            || !node.local_overrides.is_empty()
            || !node.attributes.is_empty()
            || !node.revisions.is_empty()
            || !node.collection_tags.is_empty()
            || node.local_revision != 0
            || matches!(
                projected.raw().metadata_section("attributes"),
                ReadOnlyField::Value(serde_json::Value::Object(ref map)) if !map.is_empty()
            )
            || matches!(
                projected.raw().metadata_section("collection_tags"),
                ReadOnlyField::Value(serde_json::Value::Array(ref items)) if !items.is_empty()
            )
            || node.received_creation_complete
                != (projected.raw().record_field("received_creation_complete")
                    == Some(serde_json::Value::Bool(true)))
            || node.id != projected.id()
            || node.class_name != projected.class_name()
            || !projected_name_matches(projected, &node.name)
            || !projected_parent_matches_opt(projected, node.parent.as_deref())
        {
            return false;
        }
        // `node.take()` discards the wrapper's own property map, so each one
        // must be identical in the shared record.
        node.properties.iter().all(|(key, value)| {
            projected
                .property(key)
                .ok()
                .flatten()
                .is_some_and(|shared| shared == *value)
        })
    }
    /// Drop a pristine far node back to its shared record. Anything the script
    /// layer may have touched (local overrides, attributes, revisions, tags,
    /// lifecycle flags) keeps the full wrapper. Returns true iff pruned.
    pub fn prune_if_pristine(&mut self) -> bool {
        if !self.can_prune_pristine() {
            return false;
        }
        let node = self.node.full().unwrap();
        let projected = node.projected.clone().unwrap();
        let flags = (u8::from(node.server_owned) << 1)
            | (u8::from(node.attributes_known) << 2)
            | (u8::from(node.collection_tags_known) << 3);
        self.projected = Some(projected);
        self.node.clear(flags);
        true
    }
}
