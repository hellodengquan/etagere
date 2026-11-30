use core::num::Wrapping;
use core::u16;
use alloc::vec::Vec;

use crate::{AllocatorOptions, DEFAULT_OPTIONS, Allocation, AllocId, Size, Rectangle, point2, size2};

const BIN_BITS: u32 = 12;
const ITEM_BITS: u32 = 12;
const GEN_BITS: u32 = 8;

const BIN_MASK: u32   = (1 << BIN_BITS) - 1;
const ITEM_MASK: u32  = ((1 << ITEM_BITS) - 1) << BIN_BITS;
const GEN_MASK: u32   = ((1 << GEN_BITS) - 1) << (BIN_BITS + ITEM_BITS);

const MAX_ITEMS_PER_BIN: u16 = (ITEM_MASK >> 12) as u16;
const MAX_BIN_COUNT: usize = BIN_MASK as usize;
const MAX_SHELF_COUNT: usize = u16::MAX as usize;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct BucketIndex(u16);

impl BucketIndex {
    fn to_usize(self) -> usize {
        self.0 as usize
    }

    const INVALID: Self = BucketIndex(u16::MAX);
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct Shelf {
    x: u16,
    y: u16,
    height: u16,
    bucket_width: u16,

    first_bucket: BucketIndex,
}

#[derive(Clone, Debug, PartialEq)]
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
}

/// A faster but less precise Shelf-packing dynamic texture atlas allocator, inspired by https://github.com/mapbox/shelf-pack/
///
/// Items are accumulated into buckets which are laid out in rows (shelves) of variable height.
/// When allocating we first look for a suitable bucket. If none is found, a new shelf of the desired height
/// is pushed.
///
/// Lifetime isn't tracked at item granularity. Instead, items are grouped into buckets and deallocation happens
/// per bucket when all items of the buckets are removed.
/// When the top-most shelf is empty, it is removed, potentially cascading into garbage-collecting the next
/// shelf, etc.
///
/// This allocator works well when there are a lot of small items with similar sizes (typically, glyph atlases).
#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct BucketedAtlasAllocator {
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

/// Snapshot of the allocator state used to make the allocation of a group of
/// rectangles atomic.
///
/// While attempting to allocate a group, every state mutation is either
/// recorded here so that it can be undone, or concerns shelves or buckets
/// created after the checkpoint, which are removed by truncating the
/// corresponding vectors on rollback.
#[derive(Clone)]
struct Checkpoint {
    /// Scalar state that must be restored verbatim on rollback. This includes
    /// the remaining height in the current column and the column cursor.
    available_height: u16,
    current_column: u16,
    /// Head of the free-bucket list, which is mutated when a free bucket slot
    /// is recycled during the attempt.
    first_unallocated_bucket: BucketIndex,
    allocated_space: i32,
    /// Entries at and after these indices did not exist when the checkpoint
    /// was taken and are dropped on rollback.
    shelves_len: usize,
    buckets_len: usize,
    /// Pre-mutation state of buckets that already existed when the checkpoint
    /// was taken and were modified during the attempt, in mutation order.
    bucket_undo: Vec<BucketUndo>,
    /// Pre-mutation state of shelves that already existed when the checkpoint
    /// was taken and were modified during the attempt, in mutation order.
    shelf_undo: Vec<ShelfUndo>,
}

#[derive(Clone)]
struct BucketUndo {
    index: BucketIndex,
    /// State of the bucket before the first mutation recorded at this checkpoint.
    bucket: Bucket,
}

#[derive(Clone)]
struct ShelfUndo {
    index: usize,
    /// State of the shelf before the first mutation recorded at this checkpoint.
    shelf: Shelf,
}

impl Checkpoint {
    fn new(atlas: &BucketedAtlasAllocator) -> Self {
        Checkpoint {
            available_height: atlas.available_height,
            current_column: atlas.current_column,
            first_unallocated_bucket: atlas.first_unallocated_bucket,
            allocated_space: atlas.allocated_space,
            shelves_len: atlas.shelves.len(),
            buckets_len: atlas.buckets.len(),
            bucket_undo: Vec::new(),
            shelf_undo: Vec::new(),
        }
    }

    /// Record the pre-mutation state of a pre-existing bucket the first time
    /// the attempt modifies it.
    fn note_bucket(&mut self, buckets: &[Bucket], index: BucketIndex) {
        if index.to_usize() < self.buckets_len
            && !self.bucket_undo.iter().any(|undo| undo.index == index)
        {
            self.bucket_undo.push(BucketUndo {
                index,
                bucket: buckets[index.to_usize()].clone(),
            });
        }
    }

    /// Record the pre-mutation state of a pre-existing shelf the first time
    /// the attempt modifies it.
    fn note_shelf(&mut self, shelves: &[Shelf], index: usize) {
        if index < self.shelves_len
            && !self.shelf_undo.iter().any(|undo| undo.index == index)
        {
            self.shelf_undo.push(ShelfUndo {
                index,
                shelf: shelves[index].clone(),
            });
        }
    }

    /// Undo every mutation performed since the checkpoint, restoring the
    /// allocator (and therefore all pre-existing allocations and their UVs)
    /// to exactly the state it was in when the checkpoint was taken.
    fn rollback(self, atlas: &mut BucketedAtlasAllocator) {
        let Checkpoint {
            available_height,
            current_column,
            first_unallocated_bucket,
            allocated_space,
            shelves_len,
            buckets_len,
            bucket_undo,
            shelf_undo,
        } = self;

        // Drop shelves and buckets created during the failed attempt.
        atlas.shelves.truncate(shelves_len);
        atlas.buckets.truncate(buckets_len);

        // Restore pre-existing entries that were mutated in place, in the
        // reverse order in which they were first touched.
        for undo in bucket_undo.into_iter().rev() {
            atlas.buckets[undo.index.to_usize()] = undo.bucket;
        }
        for undo in shelf_undo.into_iter().rev() {
            atlas.shelves[undo.index] = undo.shelf;
        }

        atlas.available_height = available_height;
        atlas.current_column = current_column;
        atlas.first_unallocated_bucket = first_unallocated_bucket;
        atlas.allocated_space = allocated_space;
    }
}

impl BucketedAtlasAllocator {
    /// Create an atlas allocator with provided options.
    pub fn with_options(size: Size, options: &AllocatorOptions) -> Self {
        assert!(size.width < u16::MAX as i32);
        assert!(size.height < u16::MAX as i32);

        let (width, height, shelf_alignment) = if options.vertical_shelves {
            (size.height as u16, size.width as u16, options.alignment.height as u16)
        } else {
            (size.width as u16, size.height as u16, options.alignment.width as u16)
        };

        let mut column_width = width / (options.num_columns as u16);
        column_width = column_width - column_width % shelf_alignment;

        BucketedAtlasAllocator {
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
                    };

                    x += bucket_width;

                    let bucket_index = self.add_bucket(bucket, None);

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
        self.shelves.is_empty()
    }

    /// Allocate a rectangle in the atlas.
    pub fn allocate(&mut self, requested_size: Size) -> Option<Allocation> {
        self.allocate_inner(requested_size, None)
    }

    /// Atomically allocate a group of rectangles in the atlas.
    ///
    /// All rectangles are allocated together: either every member gets a spot
    /// or none of them does. If any member cannot be placed, every mutation
    /// performed while attempting the group is undone. In particular the bucket
    /// cursors (free space and item counts), any newly created buckets and
    /// shelves, the current column and the remaining column height are restored
    /// to what they were before the call. Allocations made earlier (including
    /// their UV coordinates) remain valid and unchanged.
    ///
    /// On success, the returned allocations are in the same order as the
    /// requested sizes.
    pub fn allocate_group(&mut self, requested_sizes: &[Size]) -> Option<Vec<Allocation>> {
        let mut checkpoint = Checkpoint::new(self);
        let mut allocations = Vec::with_capacity(requested_sizes.len());

        for &requested_size in requested_sizes {
            match self.allocate_inner(requested_size, Some(&mut checkpoint)) {
                Some(allocation) => allocations.push(allocation),
                None => {
                    checkpoint.rollback(self);
                    self.check();
                    return None;
                }
            }
        }

        Some(allocations)
    }

    fn allocate_inner(
        &mut self,
        mut requested_size: Size,
        mut checkpoint: Option<&mut Checkpoint>,
    ) -> Option<Allocation> {
        if requested_size.is_empty()
            || requested_size.width > core::u16::MAX as i32
            || requested_size.height > core::u16::MAX as i32 {
            return None;
        }

        adjust_size(self.alignment.width, &mut requested_size.width);
        adjust_size(self.alignment.height, &mut requested_size.height);

        if requested_size.width > self.column_width as i32 || requested_size.height > self.height as i32 {
            return None;
        }

        let (w, h) = convert_coordinates(self.flip_xy, requested_size.width as u16, requested_size.height as u16);

        let mut selected_shelf = core::usize::MAX;
        let mut selected_bucket = BucketIndex::INVALID;
        let mut best_waste = u16::MAX;

        let can_add_shelf = (self.available_height >= h || self.current_column + 1 < self.num_columns)
            && self.shelves.len() < MAX_SHELF_COUNT
            && self.buckets.len() < MAX_BIN_COUNT;

        'shelves: for (shelf_index, shelf) in self.shelves.iter().enumerate() {
            if shelf.height < h || shelf.bucket_width < w {
                continue;
            }

            let y_waste = shelf.height - h;
            if can_add_shelf && y_waste > h {
                continue;
            }

            // Find a fitting bucket on this shelf independently. Shelves without
            // one (all buckets full, or too small) must not interfere with a
            // selection made on an earlier shelf.
            let mut candidate = BucketIndex::INVALID;
            let mut perfect_fit = false;
            let mut bucket_index = shelf.first_bucket;
            while bucket_index != BucketIndex::INVALID {
                let bucket = &self.buckets[bucket_index.to_usize()];

                if bucket.free_space >= w && bucket.item_count < MAX_ITEMS_PER_BIN {
                    candidate = bucket_index;
                    if y_waste == 0 && bucket.free_space == w {
                        perfect_fit = true;
                    }
                    break;
                }

                bucket_index = bucket.next;
            }

            if candidate == BucketIndex::INVALID {
                continue;
            }

            // Keep the bucket with the least vertical waste. A strict comparison
            // preserves the original first-shelf tie-breaking behavior.
            if selected_bucket == BucketIndex::INVALID || y_waste < best_waste {
                selected_shelf = shelf_index;
                selected_bucket = candidate;
                best_waste = y_waste;
            }

            if perfect_fit && y_waste == 0 {
                break 'shelves;
            }
        }

        if selected_bucket == BucketIndex::INVALID {
            if can_add_shelf {
                selected_shelf = self.add_shelf(w, h, checkpoint.as_deref_mut());
                selected_bucket = self.shelves[selected_shelf].first_bucket;
            } else {
                // Attempt to merge some empty shelves to make a big enough spot.
                let selected = self.coalesce_shelves(w, h, checkpoint.as_deref_mut());
                selected_shelf = selected.0;
                selected_bucket = selected.1;
            }
        }

        if selected_bucket != BucketIndex::INVALID {
            return self.alloc_from_bucket(selected_shelf, selected_bucket, w, checkpoint);
        }

        return  None;
    }

    /// Deallocate a rectangle in the atlas.
    ///
    /// Space is only reclaimed when all items of the same bucket are deallocated.
    pub fn deallocate(&mut self, id: AllocId) {
        if self.deallocate_from_bucket(id) {
            self.cleanup_shelves();
        }

        self.check()
    }

    /// Amount of occupied space in the atlas.
    pub fn allocated_space(&self) -> i32 {
        self.allocated_space
    }

    /// How much space is available for future allocations.
    pub fn free_space(&self) -> i32 {
        (self.width as i32 * self.height as i32) - self.allocated_space
    }

    fn alloc_from_bucket(
        &mut self,
        shelf_index: usize,
        bucket_index: BucketIndex,
        width: u16,
        mut checkpoint: Option<&mut Checkpoint>,
    ) -> Option<Allocation> {
        if let Some(checkpoint) = &mut checkpoint {
            checkpoint.note_bucket(&self.buckets, bucket_index);
        }

        let shelf = &mut self.shelves[shelf_index];
        let bucket = &mut self.buckets[bucket_index.to_usize()];

        debug_assert!(bucket.free_space >= width);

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
            | (bucket.generation.0 as u32) << 24
        );

        let rectangle = Rectangle {
            min: point2(min_x as i32, min_y as i32),
            max: point2(max_x as i32, max_y as i32),
        };

        self.allocated_space += rectangle.size().area();

        self.check();

        Some(Allocation { id, rectangle })
    }

    fn add_bucket(&mut self, mut bucket: Bucket, mut checkpoint: Option<&mut Checkpoint>) -> BucketIndex {
        let mut bucket_index = self.first_unallocated_bucket;

        if bucket_index == BucketIndex::INVALID {
            bucket_index = BucketIndex(self.buckets.len() as u16);
            self.buckets.push(bucket);
        } else {
            if let Some(checkpoint) = &mut checkpoint {
                // The recycled slot is overwritten; remember its previous
                // contents so the free list can be rebuilt on rollback.
                checkpoint.note_bucket(&self.buckets, bucket_index);
            }
            let idx = bucket_index.to_usize();
            bucket.generation = self.buckets[idx].generation + Wrapping(1);
            self.first_unallocated_bucket = self.buckets[idx].next;
            self.buckets[idx] = bucket;
        }

        bucket_index
    }

    fn add_shelf(&mut self, width: u16, height: u16, mut checkpoint: Option<&mut Checkpoint>) -> usize {

        let can_add_column = self.current_column + 1 < self.num_columns;

        if self.available_height != 0 && self.available_height < height && can_add_column {
            // We have room to add a shelf in a new column but current one doesn't have
            // enough available space. First add a shelf to fill the current column's
            // remaining height.
            self.add_shelf(0, self.available_height, checkpoint.as_deref_mut());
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
            };

            x += bucket_width;

            let bucket_index = self.add_bucket(bucket, checkpoint.as_deref_mut());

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
    fn coalesce_shelves(&mut self, w: u16, h: u16, mut checkpoint: Option<&mut Checkpoint>) -> (usize, BucketIndex) {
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
                    coalesce_range = Some(shelf_index .. (shelf_index + i + 1));
                    break 'outer;
                }
            }
        }

        if let Some(range) = coalesce_range {
            if let Some(checkpoint) = &mut checkpoint {
                for i in range.start .. range.end {
                    checkpoint.note_shelf(&self.shelves, i);
                }
            }

            let y_top = self.shelves[range.start].y + coalesced_height;
            for i in range.start + 1 .. range.end {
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
            0 ..= 4 => 1,
            5 ..= 16 => 2,
            17 ..= 32 => 4,
            n => (n /16 - 1).next_power_of_two(),
        }.min((MAX_BIN_COUNT - self.buckets.len()) as u16)
    }

    /// Returns true if we should garbage-collect the shelves as a result of
    /// removing this element (we deallocated the last item from the bucket on
    /// the top-most shelf).
    fn deallocate_from_bucket(&mut self, id: AllocId) -> bool {
        let bucket_index = (id.0 & BIN_MASK) as usize;
        let generation = ((id.0 & GEN_MASK) >> 24 ) as u8;

        let bucket = &mut self.buckets[bucket_index];

        let expected_generation = bucket.generation.0;
        assert_eq!(generation, expected_generation);

        assert!(bucket.refcount > 0);
        bucket.refcount -= 1;

        let shelf = &self.shelves[bucket.shelf as usize];

        let bucket_is_empty = bucket.refcount == 0;
        if bucket_is_empty {
            self.allocated_space -= (shelf.bucket_width - bucket.free_space) as i32 * shelf.height as i32;
            bucket.free_space = shelf.bucket_width;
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

        assert_eq!(self.is_empty(), self.allocated_space() == 0)
    }

    /// Dump a visual representation of the atlas in SVG, omitting the beginning and end of the
    /// SVG document, so that it can be included in a larger document.
    ///
    /// If a rectangle is provided, translate and scale the output to fit it.
    #[cfg(feature = "std")]
    pub fn dump_into_svg(&self, rect: Option<&Rectangle>, output: &mut dyn std::io::Write) -> std::io::Result<()> {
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

                {
                    let (x, y) = if self.flip_xy { (y, x) } else { (x, y) };
                    let (w, h) = if self.flip_xy { (h, w) } else { (w, h) };

                    writeln!(
                        output,
                        r#"    {}"#,
                        rectangle(x + tx, y + ty, w, h)
                            .fill(rgb(70, 70, 180))
                            .stroke(Stroke::Color(black(), 1.0))
                    )?;
                }

                if bucket.free_space > 0 {
                    let x_free = x + w;
                    let w_free = bucket.free_space as f32 * sx;

                    let (x_free, y) = if self.flip_xy { (y, x_free) } else { (x_free, y) };
                    let (w_free, h) = if self.flip_xy { (h, w_free) } else { (w_free, h) };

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

fn convert_coordinates(flip_xy: bool, x: u16, y: u16) -> (u16, u16) {
    if flip_xy {
        (y, x)
    } else {
        (x, y)
    }
}


fn shelf_height(mut size: u16) -> u16 {
    let alignment = match size {
        0 ..= 31 => 8,
        32 ..= 127 => 16,
        128 ..= 511 => 32,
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

#[test]
fn atlas_basic() {
    let mut atlas = BucketedAtlasAllocator::new(size2(1000, 1000));

    let full = atlas.allocate(size2(1000, 1000)).unwrap().id;
    assert!(atlas.allocate(size2(1, 1)).is_none());

    atlas.deallocate(full);
    let a = atlas.allocate(size2(10, 10)).unwrap().id;
    let b = atlas.allocate(size2(50, 30)).unwrap().id;
    let c = atlas.allocate(size2(12, 45)).unwrap().id;
    let d = atlas.allocate(size2(60, 45)).unwrap().id;
    let e = atlas.allocate(size2(1, 1)).unwrap().id;
    let f = atlas.allocate(size2(128, 128)).unwrap().id;
    let g = atlas.allocate(size2(256, 256)).unwrap().id;

    atlas.deallocate(b);
    atlas.deallocate(f);
    atlas.deallocate(c);
    atlas.deallocate(e);
    let h = atlas.allocate(size2(500, 200)).unwrap().id;
    atlas.deallocate(a);
    let i = atlas.allocate(size2(500, 200)).unwrap().id;
    atlas.deallocate(g);
    atlas.deallocate(h);
    atlas.deallocate(d);
    atlas.deallocate(i);

    let full = atlas.allocate(size2(1000, 1000)).unwrap().id;
    assert!(atlas.allocate(size2(1, 1)).is_none());
    atlas.deallocate(full);
}

#[test]
fn test_coalesce_shelves() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // Allocate 7 shelves (leaving 32px of remaining space on top).
    let mut ids = Vec::new();
    for _ in 0..7 {
        for _ in 0..8 {
            ids.push(atlas.allocate(size2(32, 32)).unwrap().id)
        }
    }

    // Free the first shelf.
    for i in 0..8 {
        atlas.deallocate(ids[i]);
    }

    // Free the 3rd and 4th shelf.
    for i in 16..32 {
        atlas.deallocate(ids[i]);
    }

    // Not enough space left in existing shelves and above.
    // even coalescing is not sufficient.
    assert!(atlas.allocate(size2(70, 70)).is_none());

    // Not enough space left in existing shelves and above.
    // The 3rd and 4th row can be coalesced to fit this allocation, though.
    let id = atlas.allocate(size2(64, 64)).unwrap().id;

    // Deallocate everything
    for i in 8..16 {
        atlas.deallocate(ids[i]);
    }

    atlas.deallocate(id);

    for i in 32..56 {
        atlas.deallocate(ids[i]);
    }

    //dump_svg(&atlas, &mut core::fs::File::create("tmp.svg").expect("!!"));

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn grow_vertically() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // Allocate 7 shelves (leaving 32px of remaining space on top).
    let mut ids = Vec::new();
    for _ in 0..7 {
        for _ in 0..8 {
            ids.push(atlas.allocate(size2(32, 32)).unwrap().id)
        }
    }

    // Free the first shelf.
    for i in 0..8 {
        atlas.deallocate(ids[i]);
    }

    // Free the 3rd and 4th shelf.
    for i in 16..32 {
        atlas.deallocate(ids[i]);
    }

    // Not enough space left in existing shelves and above.
    // even coalescing is not sufficient.
    assert!(atlas.allocate(size2(70, 70)).is_none());

    // Grow just enough vertically to fit the previous region
    atlas.grow(size2(256, 256 + 70 - 32));

    // Allocation should succeed now
    assert!(atlas.allocate(size2(70, 70)).is_some());
}

#[test]
fn grow_horizontally() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // Allocate 7 shelves (leaving 32px of remaining space on top).
    let mut ids = Vec::new();
    for _ in 0..7 {
        for _ in 0..8 {
            ids.push(atlas.allocate(size2(32, 32)).unwrap().id)
        }
    }

    // Free the first shelf.
    for i in 0..8 {
        atlas.deallocate(ids[i]);
    }

    // Free the 3rd and 4th shelf.
    for i in 16..32 {
        atlas.deallocate(ids[i]);
    }

    // Not enough space left in existing shelves and above.
    // even coalescing is not sufficient.
    assert!(atlas.allocate(size2(512, 32)).is_none());

    // Grow just enough horizontally to add more buckets
    atlas.grow(size2(256 * 2, 256));

    // Allocation should succeed now
    assert!(atlas.allocate(size2(512, 32)).is_some());
}

#[test]
fn grow_to_fit_allocation() {
    let mut atlas = BucketedAtlasAllocator::new(size2(32, 32));

    // Allocate a shelve to make sure we have a non-empty atlas to test the update.
    atlas.allocate(size2(32, 32)).unwrap();

    // Try to make a big allocation that doesn't fit.
    let big_allocation = size2(256, 256);

    assert!(atlas.allocate(big_allocation).is_none());

    // Grow to make enough space for the wanted allocation plus the original shelf.
    atlas.grow(size2(256, 32 + 256));

    // Adding to the original shelf should succeed.
    assert!(atlas.allocate(size2(32, 32)).is_some());

    // Big allocation should also succeed now.
    assert!(atlas.allocate(big_allocation).is_some());
}

#[test]
fn columns() {
    let mut atlas = BucketedAtlasAllocator::with_options(size2(64, 64), &AllocatorOptions {
        num_columns: 2,
        ..DEFAULT_OPTIONS
    });

    let a = atlas.allocate(size2(24, 46)).unwrap();
    let b = atlas.allocate(size2(24, 32)).unwrap();
    let c = atlas.allocate(size2(24, 32)).unwrap();

    fn in_range(val: i32, range: core::ops::Range<i32>) -> bool {
        let ok = val >= range.start && val < range.end;

        if !ok {
            std::println!("{:?} not in {:?}", val, range);
        }

        ok
    }

    assert!(in_range(a.rectangle.min.x, 0..32));
    assert!(in_range(a.rectangle.max.x, 0..32));
    assert!(in_range(b.rectangle.min.x, 32..64));
    assert!(in_range(b.rectangle.max.x, 32..64));
    assert!(in_range(c.rectangle.min.x, 32..64));
    assert!(in_range(c.rectangle.max.x, 32..64));

    atlas.deallocate(b.id);
    atlas.deallocate(c.id);
    atlas.deallocate(a.id);

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);

    let a = atlas.allocate(size2(24, 46)).unwrap();
    let b = atlas.allocate(size2(24, 32)).unwrap();
    let c = atlas.allocate(size2(24, 32)).unwrap();
    let d = atlas.allocate(size2(24, 8)).unwrap();

    assert_eq!(a.rectangle.min.x, 0);
    assert_eq!(b.rectangle.min.x, 32);
    assert_eq!(c.rectangle.min.x, 32);
    assert_eq!(d.rectangle.min.x, 0);
}

#[test]
fn vertical() {
    let mut atlas = BucketedAtlasAllocator::with_options(size2(128, 256), &AllocatorOptions {
        num_columns: 2,
        vertical_shelves: true,
        ..DEFAULT_OPTIONS
    });

    assert_eq!(atlas.size(), size2(128, 256));

    let a = atlas.allocate(size2(32, 16)).unwrap();
    let b = atlas.allocate(size2(16, 32)).unwrap();

    assert!(a.rectangle.size().width >= 32);
    assert!(a.rectangle.size().height >= 16);

    assert!(b.rectangle.size().width >= 16);
    assert!(b.rectangle.size().height >= 32);

    let c = atlas.allocate(size2(128, 128)).unwrap();

    atlas.deallocate(a.id);
    atlas.deallocate(b.id);
    atlas.deallocate(c.id);

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn clear() {
    let mut atlas = BucketedAtlasAllocator::new(size2(2048, 2048));

    // Run a workload a few hundred times to make sure clearing properly resets everything.
    for _ in 0..500 {
        atlas.clear();
        assert_eq!(atlas.allocated_space(), 0);

        atlas.allocate(size2(8, 2)).unwrap();
        atlas.allocate(size2(2, 8)).unwrap();
        atlas.allocate(size2(16, 512)).unwrap();
        atlas.allocate(size2(34, 34)).unwrap();
        atlas.allocate(size2(34, 34)).unwrap();
        atlas.allocate(size2(34, 34)).unwrap();
        atlas.allocate(size2(34, 34)).unwrap();
        atlas.allocate(size2(2, 8)).unwrap();
        atlas.allocate(size2(2, 8)).unwrap();
        atlas.allocate(size2(8, 2)).unwrap();
        atlas.allocate(size2(2, 8)).unwrap();
        atlas.allocate(size2(8, 2)).unwrap();
        atlas.allocate(size2(8, 8)).unwrap();
        atlas.allocate(size2(8, 8)).unwrap();
        atlas.allocate(size2(8, 8)).unwrap();
        atlas.allocate(size2(8, 8)).unwrap();
        atlas.allocate(size2(82, 80)).unwrap();
        atlas.allocate(size2(56, 56)).unwrap();
        atlas.allocate(size2(64, 66)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(40, 40)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(155, 52)).unwrap();
        atlas.allocate(size2(256, 52)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(24, 24)).unwrap();
        atlas.allocate(size2(64, 64)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(84, 84)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(8, 2)).unwrap();
        atlas.allocate(size2(34, 34)).unwrap();
        atlas.allocate(size2(34, 34)).unwrap();
        atlas.allocate(size2(192, 192)).unwrap();
        atlas.allocate(size2(192, 192)).unwrap();
        atlas.allocate(size2(52, 52)).unwrap();
        atlas.allocate(size2(144, 144)).unwrap();
        atlas.allocate(size2(192, 192)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(144, 144)).unwrap();
        atlas.allocate(size2(24, 24)).unwrap();
        atlas.allocate(size2(192, 192)).unwrap();
        atlas.allocate(size2(192, 192)).unwrap();
        atlas.allocate(size2(432, 243)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
        atlas.allocate(size2(8, 2)).unwrap();
        atlas.allocate(size2(2, 8)).unwrap();
        atlas.allocate(size2(9, 9)).unwrap();
        atlas.allocate(size2(14, 14)).unwrap();
        atlas.allocate(size2(14, 14)).unwrap();
        atlas.allocate(size2(14, 14)).unwrap();
        atlas.allocate(size2(14, 14)).unwrap();
        atlas.allocate(size2(8, 8)).unwrap();
        atlas.allocate(size2(27, 27)).unwrap();
        atlas.allocate(size2(27, 27)).unwrap();
        atlas.allocate(size2(27, 27)).unwrap();
        atlas.allocate(size2(27, 27)).unwrap();
        atlas.allocate(size2(11, 12)).unwrap();
        atlas.allocate(size2(29, 28)).unwrap();
        atlas.allocate(size2(32, 32)).unwrap();
    }
}


#[test]
fn fuzz_01() {
    let mut atlas = BucketedAtlasAllocator::new(size2(1000, 1000));

    assert!(atlas.allocate(size2(65280, 1)).is_none());
    assert!(atlas.allocate(size2(1, 65280)).is_none());
}

#[test]
fn fuzz_02() {
    let mut atlas = BucketedAtlasAllocator::new(size2(1000, 1000));

    assert!(atlas.allocate(size2(255, 65599)).is_none());
}

#[test]
fn fuzz_03() {
    let mut atlas = BucketedAtlasAllocator::new(size2(1000, 1000));

    let sizes = &[
        size2(999, 128),
        size2(168492810, 10),
        size2(45, 96),
        size2(-16711926, 0),
    ];

    let mut allocations = Vec::new();
    let mut allocated_space = 0;

    for size in sizes {
        if let Some(alloc) = atlas.allocate(*size) {
            allocations.push(alloc);
            allocated_space += alloc.rectangle.area();
            assert_eq!(allocated_space, atlas.allocated_space());
        }
    }

    for alloc in &allocations {
        atlas.deallocate(alloc.id);

        allocated_space -= alloc.rectangle.area();
        assert_eq!(allocated_space, atlas.allocated_space());
    }

    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn fuzz_04() {
    let mut atlas = BucketedAtlasAllocator::new(size2(1000, 1000));

    assert!(atlas.allocate(size2(2560, 2147483647)).is_none());
}

#[test]
fn fuzz_05() {
    let mut atlas = BucketedAtlasAllocator::new(size2(2048, 2048));

    assert!(atlas.allocate(size2(0, -1978597547)).is_none());
}

#[test]
fn allocate_group_success() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    let sizes = [
        size2(32, 32),
        size2(48, 16),
        size2(16, 64),
        size2(64, 64),
    ];

    let allocations = atlas.allocate_group(&sizes).unwrap();

    assert_eq!(allocations.len(), sizes.len());

    for (alloc, requested) in allocations.iter().zip(sizes.iter()) {
        assert!(alloc.rectangle.size().width >= requested.width);
        assert!(alloc.rectangle.size().height >= requested.height);
    }

    // Rectangles of an allocated group must not overlap.
    for (i, alloc) in allocations.iter().enumerate() {
        for other in &allocations[i + 1..] {
            assert!(!alloc.rectangle.intersects(&other.rectangle));
        }
    }

    // A successful group must produce the same layout as sequential allocations.
    let mut reference = BucketedAtlasAllocator::new(size2(256, 256));
    for (alloc, requested) in allocations.iter().zip(sizes.iter()) {
        let reference_alloc = reference.allocate(*requested).unwrap();
        assert_eq!(alloc.rectangle, reference_alloc.rectangle);
    }

    for alloc in allocations {
        atlas.deallocate(alloc.id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn allocate_group_failure_is_atomic() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // A pre-existing allocation whose UV must remain usable after the failed
    // group allocation.
    let preexisting = atlas.allocate(size2(64, 64)).unwrap();

    let mut control = atlas.clone();
    let control_rect = control.allocate(size2(100, 100)).unwrap().rectangle;

    // The group cannot fit as a whole.
    let group = [
        size2(100, 100),
        size2(100, 100),
        size2(100, 100),
    ];
    assert!(atlas.allocate_group(&group).is_none());

    // The failed attempt left no trace: the same allocation lands on the exact
    // same spot as in a fresh clone that never attempted the group.
    let after = atlas.allocate(size2(100, 100)).unwrap();
    assert_eq!(after.rectangle, control_rect);

    // The pre-existing allocation's UV coordinates are still valid and the
    // atlas is still internally consistent.
    assert!(atlas.allocated_space() > 0);
    atlas.deallocate(preexisting.id);
    atlas.deallocate(after.id);
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn allocate_group_restores_bucket_cursor() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // Fill the first shelf with one item so that its bucket cursor advances.
    let first = atlas.allocate(size2(64, 64)).unwrap();

    // The first members fit into existing/new buckets but the last one does not.
    let mut group = Vec::with_capacity(17);
    group.extend(core::iter::repeat(size2(64, 64)).take(16));
    group.push(size2(200, 200));
    assert!(atlas.allocate_group(&group).is_none());

    // After rollback the next allocation continues exactly where the cursor was
    // before the attempt, matching an atlas that never made it.
    let mut control = BucketedAtlasAllocator::new(size2(256, 256));
    let control_first = control.allocate(size2(64, 64)).unwrap();
    let control_next = control.allocate(size2(64, 64)).unwrap();

    let next = atlas.allocate(size2(64, 64)).unwrap();
    assert_eq!(first.rectangle, control_first.rectangle);
    assert_eq!(next.rectangle, control_next.rectangle);

    atlas.deallocate(first.id);
    atlas.deallocate(next.id);
    assert!(atlas.is_empty());
}

#[test]
fn allocate_group_restores_column_and_remaining_height() {
    let options = AllocatorOptions {
        num_columns: 2,
        ..DEFAULT_OPTIONS
    };
    let mut atlas = BucketedAtlasAllocator::with_options(size2(64, 128), &options);

    // Occupy most of the first column so that the group has to open a new
    // column before failing.
    let preexisting = atlas.allocate(size2(24, 100)).unwrap();

    let mut group = Vec::with_capacity(13);
    group.extend(core::iter::repeat(size2(24, 24)).take(12));
    group.push(size2(60, 120));
    assert!(atlas.allocate_group(&group).is_none());

    // The column cursor and remaining height were restored: an allocation now
    // lands exactly where it would without the failed attempt.
    let mut control = BucketedAtlasAllocator::with_options(size2(64, 128), &options);
    let control_preexisting = control.allocate(size2(24, 100)).unwrap();
    let control_next = control.allocate(size2(24, 24)).unwrap();

    let next = atlas.allocate(size2(24, 24)).unwrap();
    assert_eq!(preexisting.rectangle, control_preexisting.rectangle);
    assert_eq!(next.rectangle, control_next.rectangle);

    atlas.deallocate(preexisting.id);
    atlas.deallocate(next.id);
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn allocate_group_degenerate_inputs() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // An empty group succeeds without allocating anything.
    assert!(atlas.allocate_group(&[]).unwrap().is_empty());
    assert!(atlas.is_empty());

    // Any invalid member makes the whole group fail without leaving a trace.
    assert!(atlas.allocate_group(&[size2(32, 32), size2(0, 32)]).is_none());
    assert!(atlas.allocate_group(&[size2(32, 32), size2(-4, 32)]).is_none());
    assert!(atlas.allocate_group(&[size2(32, 32), size2(1000, 32)]).is_none());
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn allocate_group_rolls_back_recycled_bucket_slots() {
    // This exercises the free-bucket list: failed group attempts recycle
    // previously freed bucket slots through add_bucket, and rollback must
    // restore both the overwritten slots and the free list head.
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // Fill enough shelves to create many bucket slots, then free two shelves.
    let mut ids = Vec::new();
    for _ in 0..7 {
        for _ in 0..8 {
            ids.push(atlas.allocate(size2(32, 32)).unwrap().id);
        }
    }
    for i in 0..16 {
        atlas.deallocate(ids[i]);
    }

    let probe = atlas.clone();

    // A group whose first allocations land in the recycled slots before it fails.
    let mut group = Vec::with_capacity(41);
    group.extend(core::iter::repeat(size2(32, 32)).take(40));
    group.push(size2(250, 250));
    assert!(atlas.allocate_group(&group).is_none());

    assert_eq!(atlas.buckets, probe.buckets);
    assert_eq!(atlas.shelves, probe.shelves);
    assert_eq!(atlas.first_unallocated_bucket, probe.first_unallocated_bucket);
    assert_eq!(atlas.available_height, probe.available_height);
    assert_eq!(atlas.current_column, probe.current_column);
    assert_eq!(atlas.allocated_space, probe.allocated_space);

    // A second failed attempt must behave identically, proving the free list
    // was restored to a usable state.
    assert!(atlas.allocate_group(&group).is_none());
    assert_eq!(atlas.buckets, probe.buckets);
    assert_eq!(atlas.allocated_space, probe.allocated_space);

    for id in ids.into_iter().skip(16) {
        atlas.deallocate(id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn allocate_group_rolls_back_coalesced_shelves() {
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));

    // Same layout as test_coalesce_shelves: free the first, third and fourth
    // shelves so that the allocator can coalesce empty shelves.
    let mut ids = Vec::new();
    for _ in 0..7 {
        for _ in 0..8 {
            ids.push(atlas.allocate(size2(32, 32)).unwrap().id);
        }
    }
    for i in 0..8 {
        atlas.deallocate(ids[i]);
    }
    for i in 16..32 {
        atlas.deallocate(ids[i]);
    }

    let probe = atlas.clone();

    // 64x64 fits by coalescing the empty shelves, 250x250 cannot fit anywhere.
    let group = [size2(64, 64), size2(64, 64), size2(250, 250)];
    assert!(atlas.allocate_group(&group).is_none());

    // The coalesced shelves must be restored to their original geometry.
    assert_eq!(atlas.shelves, probe.shelves);
    assert_eq!(atlas.buckets, probe.buckets);
    assert_eq!(atlas.allocated_space, probe.allocated_space);

    // The coalescing opportunity must still be available after rollback.
    let coalesced = atlas.allocate(size2(64, 64)).unwrap();
    atlas.deallocate(coalesced.id);

    // Release everything still alive (indices 0..8 and 16..32 were freed above).
    for &id in &ids[8..16] {
        atlas.deallocate(id);
    }
    for &id in &ids[32..] {
        atlas.deallocate(id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn allocate_group_vertical_shelves() {
    let options = AllocatorOptions {
        num_columns: 2,
        vertical_shelves: true,
        ..DEFAULT_OPTIONS
    };
    let mut atlas = BucketedAtlasAllocator::with_options(size2(128, 256), &options);

    let preexisting = atlas.allocate(size2(32, 16)).unwrap();
    let probe = atlas.clone();

    let group = [size2(64, 64), size2(64, 64), size2(120, 240)];
    assert!(atlas.allocate_group(&group).is_none());

    assert_eq!(atlas.shelves, probe.shelves);
    assert_eq!(atlas.buckets, probe.buckets);
    assert_eq!(atlas.available_height, probe.available_height);
    assert_eq!(atlas.current_column, probe.current_column);
    assert_eq!(atlas.allocated_space, probe.allocated_space);

    let next = atlas.allocate(size2(16, 32)).unwrap();
    let mut control = BucketedAtlasAllocator::with_options(size2(128, 256), &options);
    let control_preexisting = control.allocate(size2(32, 16)).unwrap();
    let control_next = control.allocate(size2(16, 32)).unwrap();
    assert_eq!(preexisting.rectangle, control_preexisting.rectangle);
    assert_eq!(next.rectangle, control_next.rectangle);

    atlas.deallocate(preexisting.id);
    atlas.deallocate(next.id);
    assert!(atlas.is_empty());
}

#[test]
fn allocate_group_matches_independent_allocation() {
    // Deterministic LCG so that the workload is reproducible.
    struct Rng(u32);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
            self.0
        }
    }

    let mut rng = Rng(0x1234_5678);

    let mut atlas = BucketedAtlasAllocator::with_options(
        size2(512, 512),
        &AllocatorOptions {
            alignment: size2(4, 4),
            num_columns: 2,
            ..DEFAULT_OPTIONS
        },
    );
    let mut control = atlas.clone();

    let mut live_in_atlas: Vec<Allocation> = Vec::new();
    let mut live_in_control: Vec<Allocation> = Vec::new();

    for _ in 0..400 {
        match rng.next() % 10 {
            0..=4 => {
                // Single allocation: both allocators must stay in sync.
                let size = size2(8 + (rng.next() % 120) as i32, 8 + (rng.next() % 120) as i32);

                match (atlas.allocate(size), control.allocate(size)) {
                    (Some(a), Some(b)) => {
                        assert_eq!(a.rectangle, b.rectangle);
                        live_in_atlas.push(a);
                        live_in_control.push(b);
                    }
                    (None, None) => {}
                    (a, b) => panic!("diverged: {:?} vs {:?}", a.is_some(), b.is_some()),
                }
            }
            5..=8 => {
                // Group allocation: success must match independent sequential
                // allocations, failure must leave the atlas byte-for-byte
                // equivalent to a clone taken before the attempt.
                let group: Vec<Size> = (0..(rng.next() % 5 + 1))
                    .map(|_| {
                        size2(
                            8 + (rng.next() % 140) as i32,
                            8 + (rng.next() % 140) as i32,
                        )
                    })
                    .collect();

                let probe = atlas.clone();
                if let Some(allocations) = atlas.allocate_group(&group) {
                    let mut expected = Vec::new();
                    for size in &group {
                        expected.push(control.allocate(*size).unwrap());
                    }
                    assert_eq!(
                        allocations.iter().map(|a| a.rectangle).collect::<Vec<_>>(),
                        expected.iter().map(|a| a.rectangle).collect::<Vec<_>>(),
                    );
                    live_in_atlas.extend(allocations);
                    live_in_control.extend(expected);
                } else {
                    // Nothing changed relative to the pre-attempt clone, and the
                    // control allocator was not touched.
                    assert_eq!(atlas.buckets, probe.buckets);
                    assert_eq!(atlas.shelves, probe.shelves);
                    assert_eq!(atlas.available_height, probe.available_height);
                    assert_eq!(atlas.current_column, probe.current_column);
                    assert_eq!(atlas.first_unallocated_bucket, probe.first_unallocated_bucket);
                    assert_eq!(atlas.allocated_space, probe.allocated_space);
                }
            }
            _ => {
                // Deallocate a random live item from both allocators.
                if !live_in_atlas.is_empty() {
                    let index = (rng.next() as usize) % live_in_atlas.len();

                    let atlas_alloc = live_in_atlas.swap_remove(index);
                    let control_alloc = live_in_control.swap_remove(index);

                    atlas.deallocate(atlas_alloc.id);
                    control.deallocate(control_alloc.id);
                }
            }
        }

        assert_eq!(atlas.allocated_space(), control.allocated_space());
    }

    for alloc in live_in_atlas {
        atlas.deallocate(alloc.id);
    }
    for alloc in live_in_control {
        control.deallocate(alloc.id);
    }

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
    assert_eq!(control.allocated_space(), 0);
}

#[test]
fn allocate_group_stress_equivalence() {
    struct Rng(u32);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
            self.0
        }
    }

    for seed in 0..200u32 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9).wrapping_add(1));

        // Horizontal shelves with an arbitrary alignment and one to three
        // columns: this is the same configuration domain as the crate's fuzz
        // target. The vertical-shelf rollback path is covered separately by
        // `allocate_group_vertical_shelves`.
        let options = AllocatorOptions {
            alignment: size2(1 + (rng.next() % 8) as i32, 1 + (rng.next() % 8) as i32),
            num_columns: 1 + (rng.next() % 3) as i32,
            vertical_shelves: false,
            ..DEFAULT_OPTIONS
        };

        let mut atlas = BucketedAtlasAllocator::with_options(size2(256, 256), &options);
        let mut control = atlas.clone();

        let mut live_a: Vec<Allocation> = Vec::new();
        let mut live_c: Vec<Allocation> = Vec::new();

        for _ in 0..300 {
            match rng.next() % 10 {
                0..=3 => {
                    let size = size2(
                        1 + (rng.next() % 180) as i32,
                        1 + (rng.next() % 180) as i32,
                    );
                    let a = atlas.allocate(size);
                    let c = control.allocate(size);
                    match (a, c) {
                        (Some(a), Some(c)) => {
                            assert_eq!(a.rectangle, c.rectangle);
                            live_a.push(a);
                            live_c.push(c);
                        }
                        (None, None) => {}
                        _ => panic!("diverged single alloc"),
                    }
                }
                4..=7 => {
                    let n = rng.next() % 6 + 1;
                    let group: Vec<Size> = (0..n)
                        .map(|_| {
                            size2(
                                1 + (rng.next() % 200) as i32,
                                1 + (rng.next() % 200) as i32,
                            )
                        })
                        .collect();

                    let probe = atlas.clone();
                    if let Some(allocs) = atlas.allocate_group(&group) {
                        let mut expected = Vec::new();
                        for s in &group {
                            expected.push(control.allocate(*s).unwrap());
                        }
                        assert_eq!(
                            allocs.iter().map(|a| a.rectangle).collect::<Vec<_>>(),
                            expected.iter().map(|a| a.rectangle).collect::<Vec<_>>(),
                        );
                        live_a.extend(allocs);
                        live_c.extend(expected);
                    } else {
                        // A failed group must leave no trace at all.
                        assert_eq!(atlas.buckets, probe.buckets);
                        assert_eq!(atlas.shelves, probe.shelves);
                        assert_eq!(atlas.available_height, probe.available_height);
                        assert_eq!(atlas.current_column, probe.current_column);
                        assert_eq!(atlas.first_unallocated_bucket, probe.first_unallocated_bucket);
                        assert_eq!(atlas.allocated_space, probe.allocated_space);
                    }
                }
                _ => {
                    if !live_a.is_empty() {
                        let idx = (rng.next() as usize) % live_a.len();
                        let a = live_a.swap_remove(idx);
                        let c = live_c.swap_remove(idx);
                        atlas.deallocate(a.id);
                        control.deallocate(c.id);
                    }
                }
            }
            assert_eq!(atlas.allocated_space(), control.allocated_space());
        }

        for a in live_a {
            atlas.deallocate(a.id);
        }
        for c in live_c {
            control.deallocate(c.id);
        }
        assert!(atlas.is_empty());
        assert!(control.is_empty());
        assert_eq!(atlas.allocated_space(), 0);
    }
}
