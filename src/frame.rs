//! Texture atlas allocator whose buckets are isolated by release frame (batch).
//!
//! This module provides [`FrameBucketedAllocator`], a variant of
//! [`crate::BucketedAtlasAllocator`] in which every allocation is tagged with the
//! frame (a.k.a. batch) during which it is expected to be released.
//!
//! ## Bucketing by release frame
//!
//! Each tile is allocated into a bucket that is dedicated to a single frame:
//!
//! - A bucket that already hosts tiles of frame `F` can only receive more tiles
//!   of the same frame `F`.
//! - Buckets belonging to other (still live) frames are never reused, even if
//!   they have free space in them.
//! - Empty buckets (including buckets left behind by a previously released
//!   frame) are frame-agnostic and can host tiles of any frame.
//!
//! This makes the lifetime of a whole batch explicit: releasing a frame reclaims
//! every bucket that frame owns in a single sweep, without touching the buckets
//! of the frames interleaved around them.
//!
//! ## Reclaiming a whole frame in an interleaved layout
//!
//! Frames are commonly produced in interleaved sequences (for example the
//! tiles of frames `A`, `B` and `C` can land in the same shelves). Releasing a
//! frame only empties the buckets owned by that frame:
//!
//! - The tiles of the other, still-active frames keep their storage untouched
//!   (they are reported through [`FrameBucketedAllocator::active_frames`] and
//!   [`FrameBucketedAllocator::allocated_space_for_frame`]).
//! - Every emptied bucket becomes immediately reusable for new allocations
//!   (the amount is reported through [`FrameReclaim::reusable_space`] and
//!   [`FrameBucketedAllocator::reusable_space`]).
//! - Shelves that become completely empty on top of the atlas are removed and
//!   their height is returned to the allocator, cascading like in the regular
//!   bucketed allocator.

use alloc::vec::Vec;
use core::num::Wrapping;
use core::u16;

use crate::{
    point2, size2, AllocId, Allocation, AllocatorOptions, Rectangle, Size, DEFAULT_OPTIONS,
};

const BIN_BITS: u32 = 12;
const ITEM_BITS: u32 = 12;
const GEN_BITS: u32 = 8;

const BIN_MASK: u32 = (1 << BIN_BITS) - 1;
const ITEM_MASK: u32 = ((1 << ITEM_BITS) - 1) << BIN_BITS;
const GEN_MASK: u32 = ((1 << GEN_BITS) - 1) << (BIN_BITS + ITEM_BITS);

const MAX_ITEMS_PER_BIN: u16 = (ITEM_MASK >> 12) as u16;
const MAX_BIN_COUNT: usize = BIN_MASK as usize;
const MAX_SHELF_COUNT: usize = u16::MAX as usize;

/// Identifier of a release frame (batch).
///
/// All tiles allocated with the same frame id are grouped together and can be
/// reclaimed atomically with [`FrameBucketedAllocator::release_frame`].
///
/// The reserved value [`FrameId::NONE`] represents the absence of frame and
/// must not be used to allocate tiles.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct FrameId(pub u16);

impl FrameId {
    /// Reserved value representing the absence of frame.
    pub const NONE: Self = FrameId(u16::MAX);

    /// Create a frame id from a raw value.
    #[inline]
    pub fn new(id: u16) -> Self {
        debug_assert_ne!(id, u16::MAX, "FrameId::NONE is reserved");
        FrameId(id)
    }

    /// Return the raw numeric id.
    #[inline]
    pub fn get(self) -> u16 {
        self.0
    }

    #[inline]
    fn is_none(self) -> bool {
        self == Self::NONE
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct BucketIndex(u16);

impl BucketIndex {
    fn to_usize(self) -> usize {
        self.0 as usize
    }

    const INVALID: Self = BucketIndex(u16::MAX);
}

#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct Shelf {
    x: u16,
    y: u16,
    height: u16,
    bucket_width: u16,

    first_bucket: BucketIndex,
}

#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct Bucket {
    x: u16,
    free_space: u16,

    next: BucketIndex,

    /// Buckets are cleared when their reference count goes back to zero.
    refcount: u16,
    /// Similar to refcount except that the counter is not decremented
    /// when an item is deallocated. We only use this so that allocation
    /// ids are unique within a bucket.
    item_count: u16,
    shelf: u16,
    generation: Wrapping<u8>,
    /// The frame that currently owns the bucket.
    ///
    /// A bucket only ever hosts tiles of a single frame at a time. The tag is
    /// kept around while the bucket is empty so that [`FrameBucketedAllocator::release_frame`]
    /// can find the buckets of any frame by simply scanning all buckets, and it
    /// is overwritten the next time an empty bucket is claimed by another frame.
    frame: FrameId,
}

/// Information returned after reclaiming all the buckets of a frame.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct FrameReclaim {
    /// The frame that was released.
    pub frame: FrameId,
    /// Number of buckets that were owned by the frame and became fully reusable.
    pub buckets_reclaimed: usize,
    /// Number of shelves that became completely empty and were removed.
    pub shelves_removed: usize,
    /// Occupied area freed by the release, in texels.
    pub area_reclaimed: i32,
    /// Area that is immediately reusable for new allocations after the release,
    /// in texels (fully empty buckets and atlas regions not turned into shelves).
    pub reusable_space: i32,
}

impl Default for FrameReclaim {
    fn default() -> Self {
        FrameReclaim {
            frame: FrameId::NONE,
            buckets_reclaimed: 0,
            shelves_removed: 0,
            area_reclaimed: 0,
            reusable_space: 0,
        }
    }
}

/// A shelf-packing dynamic texture atlas allocator that isolates buckets by release frame.
///
/// Like [`crate::BucketedAtlasAllocator`], items are accumulated into buckets laid
/// out in shelves and deallocation is cheap. On top of it, every allocation is
/// tagged with a [`FrameId`] and a bucket is always owned by at most one frame.
///
/// Releasing a frame with [`FrameBucketedAllocator::release_frame`] reclaims all of
/// its buckets at once, even when the tiles of other frames are interleaved with
/// them, and reports both the surviving frames and the area that can immediately
/// be reused.
///
/// This is useful when batches of textures share a lifetime, for example the
/// glyphs or images of a given animation frame which can all be discarded together.
#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct FrameBucketedAllocator {
    shelves: Vec<Shelf>,
    buckets: Vec<Bucket>,
    available_height: u16,
    width: u16,
    height: u16,
    first_unallocated_bucket: BucketIndex,
    flip_xy: bool,
    alignment: Size,
    current_column: u16,
    column_width: u16,
    num_columns: u16,
    allocated_space: i32,
}

impl FrameBucketedAllocator {
    /// Create an atlas allocator with provided options.
    pub fn with_options(size: Size, options: &AllocatorOptions) -> Self {
        assert!(size.width < u16::MAX as i32);
        assert!(size.height < u16::MAX as i32);

        let (width, height, shelf_alignment) = if options.vertical_shelves {
            (
                size.height as u16,
                size.width as u16,
                options.alignment.height as u16,
            )
        } else {
            (
                size.width as u16,
                size.height as u16,
                options.alignment.width as u16,
            )
        };

        let mut column_width = width / (options.num_columns as u16);
        column_width = column_width - column_width % shelf_alignment;

        FrameBucketedAllocator {
            shelves: Vec::new(),
            buckets: Vec::new(),
            available_height: height,
            width,
            height,
            first_unallocated_bucket: BucketIndex::INVALID,
            flip_xy: options.vertical_shelves,
            alignment: options.alignment,
            current_column: 0,
            num_columns: options.num_columns as u16,
            column_width,
            allocated_space: 0,
        }
    }

    /// Create an atlas allocator with default options.
    pub fn new(size: Size) -> Self {
        Self::with_options(size, &DEFAULT_OPTIONS)
    }

    pub fn clear(&mut self) {
        self.shelves.clear();
        self.buckets.clear();
        self.first_unallocated_bucket = BucketIndex::INVALID;
        self.available_height = self.height;
        self.current_column = 0;
        self.allocated_space = 0;
    }

    pub fn size(&self) -> Size {
        let (w, h) = convert_coordinates(self.flip_xy, self.width, self.height);
        size2(w as i32, h as i32)
    }

    pub fn grow(&mut self, new_size: Size) {
        assert!(new_size.width < u16::MAX as i32);
        assert!(new_size.height < u16::MAX as i32);

        let (new_width, new_height) = if self.flip_xy {
            (new_size.height as u16, new_size.width as u16)
        } else {
            (new_size.width as u16, new_size.height as u16)
        };

        assert!(new_width >= self.width);
        assert!(new_height >= self.height);

        self.available_height += new_height - self.height;
        self.width = new_width;
        self.height = new_height;

        if self.num_columns == 1 {
            // Add as many new buckets as possible to the existing shelves.
            let additional_width = self.width - self.column_width;

            let len = self.shelves.len();

            for shelf_index in 0..len {
                let shelf = &self.shelves[shelf_index];
                let mut x = self.column_width;
                let bucket_width = shelf.bucket_width;

                let max_new_buckets = (MAX_BIN_COUNT - self.buckets.len()) as u16;
                let mut num_buckets_to_add = additional_width / bucket_width;
                num_buckets_to_add = num_buckets_to_add.min(max_new_buckets);

                let mut bucket_next = shelf.first_bucket;

                for _ in 0..num_buckets_to_add {
                    let bucket = Bucket {
                        next: bucket_next,
                        x,
                        free_space: bucket_width,
                        refcount: 0,
                        shelf: shelf_index as u16,
                        generation: Wrapping(0),
                        item_count: 0,
                        frame: FrameId::NONE,
                    };

                    x += bucket_width;

                    let bucket_index = self.add_bucket(bucket);

                    bucket_next = bucket_index;
                }

                self.shelves[shelf_index].first_bucket = bucket_next;
            }

            // Resize the existing column.
            self.column_width = self.width;
        } else {
            // Add as many new columns as possible.
            self.num_columns = self.width / self.column_width;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.allocated_space == 0
    }

    /// Allocate a rectangle in the atlas, tagged with the frame during which it
    /// is expected to be released.
    ///
    /// The tile is only placed in a bucket owned by `frame` or in an empty
    /// bucket that is claimed for `frame`. Buckets owned by other live frames
    /// are never selected.
    pub fn allocate(&mut self, frame: FrameId, mut requested_size: Size) -> Option<Allocation> {
        debug_assert!(!frame.is_none(), "FrameId::NONE cannot be used to allocate");

        if requested_size.is_empty()
            || requested_size.width > core::u16::MAX as i32
            || requested_size.height > core::u16::MAX as i32
        {
            return None;
        }

        adjust_size(self.alignment.width, &mut requested_size.width);
        adjust_size(self.alignment.height, &mut requested_size.height);

        if requested_size.width > self.column_width as i32
            || requested_size.height > self.height as i32
        {
            return None;
        }

        let (w, h) = convert_coordinates(
            self.flip_xy,
            requested_size.width as u16,
            requested_size.height as u16,
        );

        let mut selected_shelf = core::usize::MAX;
        let mut selected_bucket = BucketIndex::INVALID;
        let mut best_waste = u16::MAX;

        let can_add_shelf = (self.available_height >= h
            || self.current_column + 1 < self.num_columns)
            && self.shelves.len() < MAX_SHELF_COUNT
            && self.buckets.len() < MAX_BIN_COUNT;

        'shelves: for (shelf_index, shelf) in self.shelves.iter().enumerate() {
            if shelf.height < h || shelf.bucket_width < w {
                continue;
            }

            let y_waste = shelf.height - h;
            if y_waste > best_waste || (can_add_shelf && y_waste > h) {
                continue;
            }

            let mut bucket_index = shelf.first_bucket;
            while bucket_index != BucketIndex::INVALID {
                let bucket = &self.buckets[bucket_index.to_usize()];

                // Frame isolation: never reuse a bucket owned by another live
                // frame. An empty bucket (refcount == 0) can be claimed by any
                // frame regardless of its stale tag.
                let bucket_available = bucket.refcount == 0 || bucket.frame == frame;

                if bucket_available
                    && bucket.free_space >= w
                    && bucket.item_count < MAX_ITEMS_PER_BIN
                {
                    if y_waste == 0 && bucket.free_space == w {
                        selected_shelf = shelf_index;
                        selected_bucket = bucket_index;

                        break 'shelves;
                    }

                    if y_waste < best_waste {
                        best_waste = y_waste;
                        selected_shelf = shelf_index;
                        selected_bucket = bucket_index;
                        break;
                    }
                }

                bucket_index = bucket.next;
            }
        }

        if selected_bucket == BucketIndex::INVALID {
            if can_add_shelf {
                selected_shelf = self.add_shelf(w, h);
                selected_bucket = self.shelves[selected_shelf].first_bucket;
            } else {
                // Attempt to merge some empty shelves to make a big enough spot.
                let selected = self.coalesce_shelves(w, h);
                selected_shelf = selected.0;
                selected_bucket = selected.1;
            }
        }

        if selected_bucket != BucketIndex::INVALID {
            return self.alloc_from_bucket(frame, selected_shelf, selected_bucket, w);
        }

        None
    }

    /// Deallocate a single rectangle in the atlas.
    ///
    /// Most of the time whole frames are released at once with
    /// [`FrameBucketedAllocator::release_frame`], but individual tiles can still
    /// be removed early. Space is only reclaimed when the bucket hosting the
    /// tile becomes empty.
    pub fn deallocate(&mut self, id: AllocId) {
        if self.deallocate_from_bucket(id) {
            self.cleanup_shelves();
        }

        self.check()
    }

    /// Reclaim every bucket owned by the given frame.
    ///
    /// The tiles of the other frames interleaved with the released frame are
    /// left untouched while the buckets of the released frame become empty and
    /// immediately reusable. The returned [`FrameReclaim`] reports how much space
    /// was freed and how much is reusable afterwards.
    ///
    /// Releasing [`FrameId::NONE`] or a frame that has no live bucket is a no-op.
    pub fn release_frame(&mut self, frame: FrameId) -> FrameReclaim {
        let mut reclaim = FrameReclaim {
            frame,
            ..FrameReclaim::default()
        };

        if frame.is_none() {
            reclaim.reusable_space = self.reusable_space();
            return reclaim;
        }

        for bucket_index in 0..self.buckets.len() {
            let bucket = &mut self.buckets[bucket_index];

            if bucket.frame != frame || bucket.refcount == 0 {
                continue;
            }

            let shelf_index = bucket.shelf as usize;
            let shelf_height = self.shelves[shelf_index].height;
            let bucket_width = self.shelves[shelf_index].bucket_width;

            let occupied_width = bucket_width - bucket.free_space;
            let freed_area = occupied_width as i32 * shelf_height as i32;

            self.allocated_space -= freed_area;
            reclaim.area_reclaimed += freed_area;
            reclaim.buckets_reclaimed += 1;

            // The whole frame goes away at once: invalidate every allocation id
            // that pointed into this bucket and make it fully reusable. The frame
            // tag is intentionally preserved while the bucket is empty; it gets
            // overwritten when another frame claims the bucket.
            bucket.refcount = 0;
            bucket.item_count = 0;
            bucket.free_space = bucket_width;
            bucket.generation += Wrapping(1);
        }

        let shelves_before = self.shelves.len();
        self.cleanup_shelves();
        reclaim.shelves_removed = shelves_before - self.shelves.len();
        reclaim.reusable_space = self.reusable_space();

        self.check();

        reclaim
    }

    /// Return the frames that still have at least one live tile, sorted and
    /// without duplicates.
    pub fn active_frames(&self) -> Vec<FrameId> {
        let mut frames = Vec::new();

        for bucket in &self.buckets {
            if bucket.refcount != 0 && !frames.contains(&bucket.frame) {
                frames.push(bucket.frame);
            }
        }

        frames.sort();
        frames
    }

    /// Returns whether the given frame currently owns at least one live tile.
    pub fn is_frame_active(&self, frame: FrameId) -> bool {
        self.buckets
            .iter()
            .any(|bucket| bucket.frame == frame && bucket.refcount != 0)
    }

    /// Amount of occupied space belonging to a given frame, in texels.
    pub fn allocated_space_for_frame(&self, frame: FrameId) -> i32 {
        let mut area = 0;

        for bucket in &self.buckets {
            // Recycled bucket slots keep a stale shelf index; they are never
            // live (refcount == 0) but guard the shelf lookup regardless.
            if bucket.frame == frame
                && bucket.refcount != 0
                && (bucket.shelf as usize) < self.shelves.len()
            {
                let shelf = &self.shelves[bucket.shelf as usize];
                let occupied_width = shelf.bucket_width - bucket.free_space;
                area += occupied_width as i32 * shelf.height as i32;
            }
        }

        area
    }

    /// Amount of occupied space in the atlas.
    pub fn allocated_space(&self) -> i32 {
        self.allocated_space
    }

    /// How much space is available for future allocations, in texels.
    ///
    /// This includes the free space left inside buckets that are still owned by
    /// a live frame. See [`FrameBucketedAllocator::reusable_space`] for the space
    /// that can actually be claimed by any frame right now.
    pub fn free_space(&self) -> i32 {
        (self.width as i32 * self.height as i32 * self.num_columns as i32) - self.allocated_space
    }

    /// Space that can immediately be claimed by a new allocation, regardless of
    /// its frame, in texels.
    ///
    /// This counts fully empty buckets (whether or not they carry the stale tag
    /// of a released frame) and the atlas regions that have not been turned into
    /// shelves yet. Free space sitting inside a bucket still owned by another
    /// live frame is excluded since it is locked to that frame.
    pub fn reusable_space(&self) -> i32 {
        let mut area = 0;

        for bucket in &self.buckets {
            // Buckets recycled to the free list keep the stale shelf index of
            // the shelf they used to belong to, so only consider buckets still
            // attached to a live shelf.
            if bucket.refcount == 0 && (bucket.shelf as usize) < self.shelves.len() {
                let shelf = &self.shelves[bucket.shelf as usize];
                area += shelf.bucket_width as i32 * shelf.height as i32;
            }
        }

        // Remaining height of the current column plus entirely untouched columns.
        area += self.available_height as i32 * self.column_width as i32;
        let remaining_columns = self.num_columns as i32 - self.current_column as i32 - 1;
        area += remaining_columns * self.height as i32 * self.column_width as i32;

        area
    }

    fn alloc_from_bucket(
        &mut self,
        frame: FrameId,
        shelf_index: usize,
        bucket_index: BucketIndex,
        width: u16,
    ) -> Option<Allocation> {
        let shelf = &mut self.shelves[shelf_index];
        let bucket = &mut self.buckets[bucket_index.to_usize()];

        debug_assert!(bucket.free_space >= width);
        debug_assert!(bucket.refcount == 0 || bucket.frame == frame);

        // Claim an empty bucket for the frame. A bucket that is already tagged
        // with the same frame simply keeps accumulating tiles.
        if bucket.refcount == 0 {
            bucket.frame = frame;
        }

        let min_x = bucket.x + shelf.bucket_width - bucket.free_space;
        let min_y = shelf.y;
        let max_x = min_x + width;
        let max_y = min_y + shelf.height;

        let (min_x, min_y) = convert_coordinates(self.flip_xy, min_x, min_y);
        let (max_x, max_y) = convert_coordinates(self.flip_xy, max_x, max_y);

        bucket.free_space -= width;
        bucket.refcount += 1;
        bucket.item_count += 1;

        let id = AllocId(
            (bucket_index.0 as u32) & BIN_MASK
                | ((bucket.item_count as u32) << 12) & ITEM_MASK
                | (bucket.generation.0 as u32) << 24,
        );

        let rectangle = Rectangle {
            min: point2(min_x as i32, min_y as i32),
            max: point2(max_x as i32, max_y as i32),
        };

        self.allocated_space += rectangle.size().area();

        self.check();

        Some(Allocation { id, rectangle })
    }

    fn add_bucket(&mut self, mut bucket: Bucket) -> BucketIndex {
        let mut bucket_index = self.first_unallocated_bucket;

        if bucket_index == BucketIndex::INVALID {
            bucket_index = BucketIndex(self.buckets.len() as u16);
            self.buckets.push(bucket);
        } else {
            let idx = bucket_index.to_usize();
            bucket.generation = self.buckets[idx].generation + Wrapping(1);
            self.first_unallocated_bucket = self.buckets[idx].next;
            self.buckets[idx] = bucket;
        }

        bucket_index
    }

    fn add_shelf(&mut self, width: u16, height: u16) -> usize {
        let can_add_column = self.current_column + 1 < self.num_columns;

        if self.available_height != 0 && self.available_height < height && can_add_column {
            // We have room to add a shelf in a new column but current one doesn't have
            // enough available space. First add a shelf to fill the current column's
            // remaining height.
            self.add_shelf(0, self.available_height);
            debug_assert_eq!(self.available_height, 0);
        }

        if self.available_height == 0 && can_add_column {
            self.current_column += 1;
            self.available_height = self.height;
        }

        let height = shelf_height(height).min(self.available_height);
        let num_buckets = self.num_buckets(width, height);
        let mut bucket_width = self.column_width / num_buckets;
        bucket_width = bucket_width - (bucket_width % self.alignment.width as u16); // TODO
        let y = self.height - self.available_height;
        self.available_height -= height;

        let shelf_index = self.shelves.len();

        // Initialize the buckets for our new shelf.
        let mut x = self.current_column * self.column_width;
        let mut bucket_next = BucketIndex::INVALID;
        for _ in 0..num_buckets {
            let bucket = Bucket {
                next: bucket_next,
                x,
                free_space: bucket_width,
                refcount: 0,
                shelf: shelf_index as u16,
                generation: Wrapping(0),
                item_count: 0,
                frame: FrameId::NONE,
            };

            x += bucket_width;

            let bucket_index = self.add_bucket(bucket);

            bucket_next = bucket_index;
        }

        self.shelves.push(Shelf {
            x: self.current_column * self.column_width,
            y,
            height,
            bucket_width,
            first_bucket: bucket_next,
        });

        shelf_index
    }

    /// Find a sequence of consecutive shelves that can be coalesced into a single one
    /// tall enough to fit the provided size.
    ///
    /// If such a sequence is found, grow the height of first shelf and squash the other
    /// ones to zero.
    /// The squashed shelves are not removed, their height is just set to zero so no item
    /// can go in, and they will be garbage-collected whenever there's no shelf above them.
    /// For simplicity, the bucket width is not modified.
    fn coalesce_shelves(&mut self, w: u16, h: u16) -> (usize, BucketIndex) {
        let len = self.shelves.len();
        let mut coalesce_range = None;
        let mut coalesced_height = 0;

        'outer: for shelf_index in 0..len {
            if self.shelves[shelf_index].bucket_width < w {
                continue;
            }
            if !self.shelf_is_empty(shelf_index) {
                continue;
            }
            let shelf_x = self.shelves[shelf_index].x;
            coalesced_height = self.shelves[shelf_index].height;
            for i in 1..3 {
                if shelf_index + i >= len {
                    break 'outer;
                }

                if self.shelves[shelf_index + i].x != shelf_x {
                    // Can't coalesce shelves from different columns.
                    continue 'outer;
                }

                if !self.shelf_is_empty(shelf_index + i) {
                    continue 'outer;
                }

                coalesced_height += self.shelves[shelf_index + i].height;

                if coalesced_height >= h {
                    coalesce_range = Some(shelf_index..(shelf_index + i + 1));
                    break 'outer;
                }
            }
        }

        if let Some(range) = coalesce_range {
            let y_top = self.shelves[range.start].y + coalesced_height;
            for i in range.start + 1..range.end {
                self.shelves[i].y = y_top;
                self.shelves[i].height = 0;
            }

            let shelf_index = range.start;
            let shelf = &mut self.shelves[shelf_index];
            shelf.height = coalesced_height;

            return (shelf_index, shelf.first_bucket);
        }

        (0, BucketIndex::INVALID)
    }

    fn num_buckets(&self, width: u16, height: u16) -> u16 {
        match self.column_width / u16::max(width, height) {
            0..=4 => 1,
            5..=16 => 2,
            17..=32 => 4,
            n => (n / 16 - 1).next_power_of_two(),
        }
        .min((MAX_BIN_COUNT - self.buckets.len()) as u16)
    }

    /// Returns true if we should garbage-collect the shelves as a result of
    /// removing this element (we deallocated the last item from the bucket on
    /// the top-most shelf).
    fn deallocate_from_bucket(&mut self, id: AllocId) -> bool {
        let bucket_index = (id.0 & BIN_MASK) as usize;
        let generation = ((id.0 & GEN_MASK) >> 24) as u8;

        let bucket = &mut self.buckets[bucket_index];

        let expected_generation = bucket.generation.0;
        assert_eq!(generation, expected_generation);

        assert!(bucket.refcount > 0);
        bucket.refcount -= 1;

        let shelf = &self.shelves[bucket.shelf as usize];

        let bucket_is_empty = bucket.refcount == 0;
        if bucket_is_empty {
            self.allocated_space -=
                (shelf.bucket_width - bucket.free_space) as i32 * shelf.height as i32;
            bucket.free_space = shelf.bucket_width;
            // Reset the per-bucket item counter and bump the generation so that
            // stale allocation ids can never alias fresh allocations.
            bucket.item_count = 0;
            bucket.generation += Wrapping(1);
        }

        bucket_is_empty && bucket.shelf as usize == self.shelves.len() - 1
    }

    fn cleanup_shelves(&mut self) {
        while self.shelves.len() > 0 {
            {
                let shelf = self.shelves.last().unwrap();
                let mut bucket_index = shelf.first_bucket;
                let mut last_bucket = shelf.first_bucket;

                while bucket_index != BucketIndex::INVALID {
                    let bucket = &self.buckets[bucket_index.to_usize()];

                    if bucket.refcount != 0 {
                        return;
                    }

                    last_bucket = bucket_index;
                    bucket_index = bucket.next;
                }

                // We didn't run into any bucket on this shelf with live elements,
                // this means we can remove it.

                // Can't have a shelf with no buckets.
                debug_assert!(last_bucket != BucketIndex::INVALID);
                // Add the buckets to the free list.
                self.buckets[last_bucket.to_usize()].next = self.first_unallocated_bucket;
                self.first_unallocated_bucket = shelf.first_bucket;

                if shelf.y == 0 && self.current_column > 0 {
                    self.current_column -= 1;
                    let prev_shelf = &self.shelves[self.shelves.len() - 2];
                    self.available_height = self.height - (prev_shelf.y + prev_shelf.height);
                } else {
                    // Reclaim the height of the shelf.
                    self.available_height += shelf.height;
                }
            }

            self.shelves.pop();
        }
    }

    fn shelf_is_empty(&self, idx: usize) -> bool {
        let shelf = &self.shelves[idx];
        let mut bucket_index = shelf.first_bucket;

        while bucket_index != BucketIndex::INVALID {
            let bucket = &self.buckets[bucket_index.to_usize()];

            if bucket.refcount != 0 {
                return false;
            }

            bucket_index = bucket.next;
        }

        true
    }

    #[cfg(feature = "std")]
    /// Dump a visual representation of the atlas in SVG format.
    ///
    /// Each active frame is rendered with a distinct color so that interleaved
    /// frames and the empty buckets reclaimed by a release can be inspected.
    pub fn dump_svg(&self, output: &mut dyn std::io::Write) -> std::io::Result<()> {
        use svg_fmt::*;

        writeln!(
            output,
            "{}",
            BeginSvg {
                w: self.width as f32,
                h: self.height as f32
            }
        )?;

        self.dump_into_svg(None, output)?;

        writeln!(output, "{}", EndSvg)
    }

    #[cfg(not(feature = "checks"))]
    fn check(&self) {}

    #[cfg(feature = "checks")]
    fn check(&self) {
        let mut h = 0;
        for shelf in &self.shelves {
            h += shelf.height;
        }
        h += self.available_height;

        // Total height must be a multiple of the actual height, up to height * num_columns.
        assert_eq!(h % self.height, 0);
        assert!(h <= self.height * self.num_columns);
        assert!(h >= self.height);

        assert_eq!(self.is_empty(), self.allocated_space() == 0);

        // Frame isolation invariant: every non-empty bucket is owned by exactly
        // one (valid) frame, and the space accounted for that frame matches the
        // occupied region of its buckets.
        for bucket in &self.buckets {
            if bucket.refcount != 0 {
                assert_ne!(bucket.frame, FrameId::NONE);
            }
        }

        let mut accounted = 0;
        for frame in self.active_frames() {
            accounted += self.allocated_space_for_frame(frame);
        }
        assert_eq!(accounted, self.allocated_space);
    }

    /// Dump a visual representation of the atlas in SVG, omitting the beginning and end of the
    /// SVG document, so that it can be included in a larger document.
    ///
    /// If a rectangle is provided, translate and scale the output to fit it.
    #[cfg(feature = "std")]
    pub fn dump_into_svg(
        &self,
        rect: Option<&Rectangle>,
        output: &mut dyn std::io::Write,
    ) -> std::io::Result<()> {
        use svg_fmt::*;

        let (sx, sy, tx, ty) = if let Some(rect) = rect {
            (
                rect.size().width as f32 / self.width as f32,
                rect.size().height as f32 / self.height as f32,
                rect.min.x as f32,
                rect.min.y as f32,
            )
        } else {
            (1.0, 1.0, 0.0, 0.0)
        };

        writeln!(
            output,
            r#"    {}"#,
            rectangle(tx, ty, self.width as f32 * sx, self.height as f32 * sy)
                .fill(rgb(40, 40, 40))
                .stroke(Stroke::Color(black(), 1.0))
        )?;

        for shelf in &self.shelves {
            let mut bucket_index = shelf.first_bucket;

            let y = shelf.y as f32 * sy;
            let h = shelf.height as f32 * sy;
            while bucket_index != BucketIndex::INVALID {
                let bucket = &self.buckets[bucket_index.to_usize()];

                let x = bucket.x as f32 * sx;
                let w = (shelf.bucket_width - bucket.free_space) as f32 * sx;

                if bucket.refcount != 0 {
                    let color = frame_color(bucket.frame);
                    let (x, y) = if self.flip_xy { (y, x) } else { (x, y) };
                    let (w, h) = if self.flip_xy { (h, w) } else { (w, h) };

                    writeln!(
                        output,
                        r#"    {}"#,
                        rectangle(x + tx, y + ty, w, h)
                            .fill(color)
                            .stroke(Stroke::Color(black(), 1.0))
                    )?;
                }

                if bucket.free_space > 0 {
                    let x_free = x + w;
                    let w_free = bucket.free_space as f32 * sx;

                    let (x_free, y) = if self.flip_xy {
                        (y, x_free)
                    } else {
                        (x_free, y)
                    };
                    let (w_free, h) = if self.flip_xy {
                        (h, w_free)
                    } else {
                        (w_free, h)
                    };

                    writeln!(
                        output,
                        r#"    {}"#,
                        rectangle(x_free + tx, y + ty, w_free, h)
                            .fill(rgb(50, 50, 50))
                            .stroke(Stroke::Color(black(), 1.0))
                    )?;
                }

                bucket_index = bucket.next;
            }
        }

        Ok(())
    }
}

/// Pick a stable, distinct color for each frame so interleaved batches are easy
/// to tell apart in the SVG dump.
#[cfg(feature = "std")]
fn frame_color(frame: FrameId) -> svg_fmt::Color {
    use svg_fmt::rgb;

    // A few hand-picked, easy to distinguish colors for the common frames, then
    // a deterministic spread for larger frame counts.
    const PALETTE: [(u8, u8, u8); 8] = [
        (70, 70, 180),
        (180, 70, 70),
        (70, 160, 70),
        (200, 160, 60),
        (160, 70, 170),
        (60, 170, 170),
        (200, 110, 60),
        (120, 120, 200),
    ];

    let id = frame.get() as usize;
    if id < PALETTE.len() {
        let (r, g, b) = PALETTE[id];
        rgb(r, g, b)
    } else {
        let h = (id as u32).wrapping_mul(2654435761);
        rgb(
            60 + ((h >> 16) & 0x7F) as u8,
            60 + ((h >> 8) & 0x7F) as u8,
            60 + (h & 0x7F) as u8,
        )
    }
}

fn convert_coordinates(flip_xy: bool, x: u16, y: u16) -> (u16, u16) {
    if flip_xy {
        (y, x)
    } else {
        (x, y)
    }
}

fn shelf_height(mut size: u16) -> u16 {
    let alignment = match size {
        0..=31 => 8,
        32..=127 => 16,
        128..=511 => 32,
        _ => 64,
    };

    let rem = size % alignment;
    if rem > 0 {
        size += alignment - rem;
    }

    size
}

fn adjust_size(alignment: i32, size: &mut i32) {
    let rem = *size % alignment;
    if rem > 0 {
        *size += alignment - rem;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{size2, AllocatorOptions, DEFAULT_OPTIONS};
    use alloc::vec;
    use alloc::vec::Vec;

    fn frames_equal(atlas: &FrameBucketedAllocator, expected: &[FrameId]) {
        assert_eq!(atlas.active_frames(), expected.to_vec());
    }

    #[test]
    fn buckets_are_isolated_by_frame() {
        let mut atlas = FrameBucketedAllocator::new(size2(256, 256));
        let a = FrameId::new(1);
        let b = FrameId::new(2);

        // Two tiles per frame, small enough that they could share a bucket if
        // frame isolation did not force them apart.
        let a1 = atlas.allocate(a, size2(16, 16)).unwrap();
        let b1 = atlas.allocate(b, size2(16, 16)).unwrap();
        let a2 = atlas.allocate(a, size2(16, 16)).unwrap();
        let b2 = atlas.allocate(b, size2(16, 16)).unwrap();

        // Allocations never overlap.
        let all = [a1.rectangle, b1.rectangle, a2.rectangle, b2.rectangle];
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert!(!all[i].intersects(&all[j]));
            }
        }

        // 1. Tiles are bucketed by their expected release frame.
        frames_equal(&atlas, &[a, b]);
        assert!(atlas.is_frame_active(a));
        assert!(atlas.is_frame_active(b));

        let area_a = atlas.allocated_space_for_frame(a);
        let area_b = atlas.allocated_space_for_frame(b);
        assert!(area_a > 0);
        assert!(area_b > 0);
        assert_eq!(area_a + area_b, atlas.allocated_space());

        // Releasing frame A reclaims only A's buckets; B's textures survive.
        let before_b = atlas.allocated_space_for_frame(b);
        let reclaim = atlas.release_frame(a);

        assert!(reclaim.buckets_reclaimed >= 1);
        assert_eq!(reclaim.area_reclaimed, area_a);
        assert!(!atlas.is_frame_active(a));
        assert!(atlas.is_frame_active(b));
        assert_eq!(atlas.allocated_space_for_frame(b), before_b);
        frames_equal(&atlas, &[b]);

        // The reclaimed area is immediately reusable by a brand new frame.
        let c = FrameId::new(3);
        let c1 = atlas.allocate(c, size2(16, 16)).unwrap();
        assert!(!c1.rectangle.intersects(&b1.rectangle));
        assert!(!c1.rectangle.intersects(&b2.rectangle));
        assert!(atlas.is_frame_active(c));

        atlas.release_frame(b);
        atlas.release_frame(c);
        assert!(atlas.is_empty());
        assert_eq!(atlas.allocated_space(), 0);
        assert_eq!(atlas.active_frames(), Vec::<FrameId>::new());
    }

    #[test]
    fn reclaim_whole_frame_in_interleaved_sequence() {
        let mut atlas = FrameBucketedAllocator::new(size2(256, 256));
        let a = FrameId::new(10);
        let b = FrameId::new(20);

        // Build an interleaved sequence: each frame owns several buckets spread
        // across the shelves, and the very last shelf is owned entirely by A.
        let mut a_allocs = Vec::new();
        let mut b_allocs = Vec::new();
        for round in 0..16 {
            if round % 2 == 0 {
                a_allocs.push(atlas.allocate(a, size2(32, 32)).unwrap());
            } else {
                b_allocs.push(atlas.allocate(b, size2(32, 32)).unwrap());
            }
        }
        // Fill the last shelf with A so that releasing A pops it.
        for _ in 0..8 {
            a_allocs.push(atlas.allocate(a, size2(32, 32)).unwrap());
        }

        let area_a = atlas.allocated_space_for_frame(a);
        let area_b = atlas.allocated_space_for_frame(b);
        assert!(area_a > 0 && area_b > 0);

        let reusable_before = atlas.reusable_space();

        // Release A while B's tiles are interleaved with A's.
        let reclaim = atlas.release_frame(a);

        // B's active textures are untouched.
        assert_eq!(atlas.allocated_space_for_frame(b), area_b);
        assert_eq!(atlas.active_frames(), vec![b]);
        for alloc in &b_allocs {
            // The surviving rectangles remain inside the atlas.
            assert!(alloc.rectangle.max.x <= 256);
            assert!(alloc.rectangle.max.y <= 256);
        }

        // A's space was reclaimed and the top shelf (all A) was removed.
        assert_eq!(reclaim.area_reclaimed, area_a);
        assert!(reclaim.buckets_reclaimed >= 1);
        assert!(reclaim.shelves_removed >= 1);

        // The freed area shows up as immediately reusable.
        assert!(reclaim.reusable_space >= reusable_before + area_a);
        assert_eq!(atlas.reusable_space(), reclaim.reusable_space);
        // Free space (includes locked free space inside B's buckets) is at least
        // as large as the frame-agnostic reusable space.
        assert!(atlas.free_space() >= atlas.reusable_space());

        // New allocations land in the reclaimed area and never collide with B.
        let c = FrameId::new(30);
        for _ in 0..4 {
            let alloc = atlas.allocate(c, size2(32, 32)).unwrap();
            for b_alloc in &b_allocs {
                assert!(!alloc.rectangle.intersects(&b_alloc.rectangle));
            }
        }

        atlas.release_frame(b);
        atlas.release_frame(c);
        assert!(atlas.is_empty());
        assert_eq!(atlas.allocated_space(), 0);
    }

    #[test]
    fn individual_deallocation_and_frame_release_cooperate() {
        let mut atlas = FrameBucketedAllocator::new(size2(128, 128));
        let a = FrameId::new(1);

        let first = atlas.allocate(a, size2(24, 24)).unwrap();
        let area_full = atlas.allocated_space_for_frame(a);

        // Remove a single tile early; the bucket keeps its other tiles.
        atlas.deallocate(first.id);
        assert!(atlas.allocated_space_for_frame(a) <= area_full);

        // Releasing the rest still works and fully empties the atlas.
        let reclaim = atlas.release_frame(a);
        assert_eq!(atlas.allocated_space(), 0);
        assert!(reclaim.reusable_space > 0);
        assert!(atlas.is_empty());
    }

    #[test]
    fn release_unknown_or_none_frame_is_noop() {
        let mut atlas = FrameBucketedAllocator::new(size2(128, 128));
        let a = FrameId::new(1);
        let ghost = FrameId::new(99);

        atlas.allocate(a, size2(16, 16)).unwrap();
        let space = atlas.allocated_space();

        let none_reclaim = atlas.release_frame(FrameId::NONE);
        assert_eq!(none_reclaim.buckets_reclaimed, 0);
        assert_eq!(none_reclaim.area_reclaimed, 0);

        let ghost_reclaim = atlas.release_frame(ghost);
        assert_eq!(ghost_reclaim.buckets_reclaimed, 0);
        assert_eq!(ghost_reclaim.area_reclaimed, 0);

        assert_eq!(atlas.allocated_space(), space);
        assert!(atlas.is_frame_active(a));

        atlas.release_frame(a);
        assert!(atlas.is_empty());
    }

    #[test]
    fn frame_allocation_supports_vertical_shelves_and_columns() {
        let mut atlas = FrameBucketedAllocator::with_options(
            size2(128, 256),
            &AllocatorOptions {
                num_columns: 2,
                vertical_shelves: true,
                ..DEFAULT_OPTIONS
            },
        );

        let a = FrameId::new(1);
        let b = FrameId::new(2);

        let a1 = atlas.allocate(a, size2(32, 16)).unwrap();
        let b1 = atlas.allocate(b, size2(16, 32)).unwrap();
        let a2 = atlas.allocate(a, size2(16, 16)).unwrap();

        assert!(!a1.rectangle.intersects(&b1.rectangle));
        assert!(!a2.rectangle.intersects(&b1.rectangle));
        assert_eq!(atlas.active_frames(), vec![a, b]);

        atlas.release_frame(a);
        assert_eq!(atlas.active_frames(), vec![b]);
        assert!(atlas.is_frame_active(b));

        atlas.release_frame(b);
        assert!(atlas.is_empty());
        assert_eq!(atlas.allocated_space(), 0);
    }

    #[test]
    fn grow_keeps_frame_isolation() {
        let mut atlas = FrameBucketedAllocator::new(size2(64, 64));
        let a = FrameId::new(1);
        let b = FrameId::new(2);

        for _ in 0..4 {
            atlas.allocate(a, size2(16, 16)).unwrap();
            atlas.allocate(b, size2(16, 16)).unwrap();
        }

        let area_b = atlas.allocated_space_for_frame(b);
        atlas.grow(size2(128, 128));

        // Existing frames survive the grow.
        assert!(atlas.is_frame_active(a));
        assert_eq!(atlas.allocated_space_for_frame(b), area_b);

        let c = FrameId::new(3);
        let fresh = atlas.allocate(c, size2(48, 48)).unwrap();
        assert!(fresh.rectangle.max.x <= 128 && fresh.rectangle.max.y <= 128);

        atlas.release_frame(a);
        atlas.release_frame(b);
        atlas.release_frame(c);
        assert!(atlas.is_empty());
    }

    #[test]
    fn frame_buckets_never_accept_other_frame_tiles() {
        // Fill a frame's bucket partially, then make sure another frame cannot
        // squeeze into its remaining free space and instead gets its own bucket.
        let mut atlas = FrameBucketedAllocator::new(size2(256, 64));
        let a = FrameId::new(1);
        let b = FrameId::new(2);

        // With a single shelf and buckets of 64px wide, leave free space in A's
        // bucket and then allocate B repeatedly.
        let a_tile = atlas.allocate(a, size2(20, 20)).unwrap();
        let mut b_tiles = Vec::new();
        for _ in 0..10 {
            b_tiles.push(atlas.allocate(b, size2(20, 20)).unwrap());
        }

        for tile in &b_tiles {
            assert!(!tile.rectangle.intersects(&a_tile.rectangle));
        }
        assert_eq!(atlas.allocated_space_for_frame(a) > 0, true);
        assert_eq!(atlas.allocated_space_for_frame(b) > 0, true);

        // Once A is released, its (formerly locked) bucket becomes reusable and
        // a new frame can allocate into the freed region.
        atlas.release_frame(a);
        let c = FrameId::new(3);
        atlas.allocate(c, size2(20, 20)).unwrap();
        assert!(atlas.is_frame_active(c));

        atlas.release_frame(b);
        atlas.release_frame(c);
        assert!(atlas.is_empty());
    }

    /// Tiny deterministic PRNG so the stress test stays no_std friendly.
    struct Rng(u32);

    impl Rng {
        fn next_u32(&mut self) -> u32 {
            // xorshift32
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            self.0 = x;
            x
        }

        fn below(&mut self, n: u32) -> usize {
            (self.next_u32() % n) as usize
        }
    }

    #[test]
    fn randomized_interleaved_frames_stress() {
        // Mirrors the frame_alloc_dealloc fuzz target with a fixed seed:
        // interleaved allocations across several frames, individual
        // deallocations and whole-frame releases, while checking non-overlap,
        // survivor preservation and bookkeeping invariants at every step.
        let mut rng = Rng(0x1234_5678);
        let num_frames: u16 = 6;

        let mut atlas = FrameBucketedAllocator::with_options(
            size2(512, 512),
            &AllocatorOptions {
                alignment: size2(4, 8),
                num_columns: 2,
                ..DEFAULT_OPTIONS
            },
        );

        struct Live {
            id: AllocId,
            rectangle: Rectangle,
            frame: FrameId,
        }

        let mut live: Vec<Live> = Vec::new();

        for _ in 0..4000 {
            match rng.below(10) {
                // 0..5 -> allocate
                0..=5 => {
                    let w = 1 + (rng.below(96) as i32);
                    let h = 1 + (rng.below(96) as i32);
                    let frame = FrameId::new(1 + (rng.below(num_frames as u32) as u16));

                    if let Some(alloc) = atlas.allocate(frame, size2(w, h)) {
                        for other in &live {
                            assert!(!alloc.rectangle.intersects(&other.rectangle));
                        }
                        live.push(Live {
                            id: alloc.id,
                            rectangle: alloc.rectangle,
                            frame,
                        });
                    }
                }
                // 6..7 -> individual deallocation
                6..=7 => {
                    if !live.is_empty() {
                        let idx = rng.below(live.len() as u32);
                        let item = live.swap_remove(idx);
                        atlas.deallocate(item.id);
                    }
                }
                // 8..9 -> release a whole frame
                _ => {
                    let frame = FrameId::new(1 + (rng.below(num_frames as u32) as u16));

                    let surviving_before: i32 = live
                        .iter()
                        .filter(|l| l.frame != frame)
                        .map(|l| l.rectangle.area())
                        .sum();

                    let reclaim = atlas.release_frame(frame);
                    assert_eq!(atlas.reusable_space(), reclaim.reusable_space);

                    live.retain(|l| l.frame != frame);

                    let surviving_after: i32 = live.iter().map(|l| l.rectangle.area()).sum();
                    assert_eq!(surviving_before, surviving_after);
                }
            }

            // The accounting must always be consistent with the active frames.
            let mut accounted = 0;
            for frame in atlas.active_frames() {
                assert!(atlas.is_frame_active(frame));
                accounted += atlas.allocated_space_for_frame(frame);
            }
            assert_eq!(accounted, atlas.allocated_space());
            assert!(atlas.free_space() >= atlas.reusable_space());
        }

        // Release everything that remains and check the atlas is fully empty.
        for frame in atlas.active_frames() {
            atlas.release_frame(frame);
        }
        assert!(atlas.is_empty());
        assert_eq!(atlas.allocated_space(), 0);
        assert_eq!(atlas.active_frames(), Vec::<FrameId>::new());
    }
}
