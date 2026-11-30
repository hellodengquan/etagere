use crate::{AllocId, Allocation, AllocatorOptions, DEFAULT_OPTIONS, Size, Rectangle, point2, size2};
use crate::{MigrationPlan, TileMove, plan_migration};
use alloc::vec::Vec;
#[cfg(test)]
use alloc::vec;

const SHELF_SPLIT_THRESHOLD: u16 = 8;
const ITEM_SPLIT_THRESHOLD: u16 = 8;

#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct ShelfIndex(u16);

impl ShelfIndex {
    const NONE: Self = ShelfIndex(core::u16::MAX);

    fn index(self) -> usize { self.0 as usize }

    fn is_some(self) -> bool { self.0 != core::u16::MAX }

    fn is_none(self) -> bool { self.0 == core::u16::MAX }
}

#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct ItemIndex(u16);

impl ItemIndex {
    const NONE: Self = ItemIndex(core::u16::MAX);

    fn index(self) -> usize { self.0 as usize }

    fn is_some(self) -> bool { self.0 != core::u16::MAX }

    fn is_none(self) -> bool { self.0 == core::u16::MAX }
}

#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct Shelf {
    x: u16,
    y: u16,
    height: u16,
    prev: ShelfIndex,
    next: ShelfIndex,
    first_item: ItemIndex,
    first_unallocated: ItemIndex,
    is_empty: bool,
}

#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct Item {
    x: u16,
    width: u16,
    /// Requested width after alignment, in the allocator's (possibly flipped)
    /// coordinate system. The allocation can be wider than the content only
    /// because of item splitting, never shelf rounding on this axis.
    content_width: u16,
    /// Requested height after alignment but before shelf-height rounding, in
    /// the allocator's (possibly flipped) coordinate system. The allocation
    /// rectangle may be taller than this because it fills its shelf; only the
    /// content region carries texels.
    content_height: u16,
    prev: ItemIndex,
    next: ItemIndex,
    prev_unallocated: ItemIndex,
    next_unallocated: ItemIndex,
    shelf: ShelfIndex,
    allocated: bool,
    generation: u16,
}

// Note: if allocating is slow we can use the guillotiere trick of storing multiple lists of free
// rects (per shelf height) instead of iterating the shelves and items.

/// A shelf-packing dynamic texture atlas allocator tracking each allocation individually and with support
/// for coalescing empty shelves.
#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct AtlasAllocator {
    shelves: Vec<Shelf>,
    items: Vec<Item>,
    alignment: Size,
    flip_xy: bool,
    size: Size,
    first_shelf: ShelfIndex,
    free_items: ItemIndex,
    free_shelves: ShelfIndex,
    shelf_width: u16,
    allocated_space: i32,
}

impl AtlasAllocator {
    /// Create an atlas allocator with provided options.
    pub fn with_options(size: Size, options: &AllocatorOptions) -> Self {
        let (shelf_alignment, width, height) = if options.vertical_shelves {
            (options.alignment.height, size.height, size.width)
        } else {
            (options.alignment.width, size.width, size.height)
        };
        let mut shelf_width = width / options.num_columns;
        shelf_width -= shelf_width % shelf_alignment;

        let mut atlas = AtlasAllocator {
            shelves: Vec::new(),
            items: Vec::new(),
            size: size2(width, height),
            alignment: options.alignment,
            flip_xy: options.vertical_shelves,
            first_shelf: ShelfIndex(0),
            free_items: ItemIndex::NONE,
            free_shelves: ShelfIndex::NONE,
            shelf_width: shelf_width as u16,
            allocated_space: 0,
        };

        atlas.init();

        atlas
    }

    /// Create an atlas allocator with default options.
    pub fn new(size: Size) -> Self {
        Self::with_options(size, &DEFAULT_OPTIONS)
    }

    pub fn clear(&mut self) {
        self.init();
    }

    fn init(&mut self) {
        assert!(self.size.width > 0);
        assert!(self.size.height > 0);
        assert!(self.size.width <= core::u16::MAX as i32);
        assert!(self.size.height <= core::u16::MAX as i32);
        assert!(
            self.size.width.checked_mul(self.size.height).is_some(),
            "The area of the atlas must fit in a i32 value"
        );

        assert!(self.alignment.width > 0);
        assert!(self.alignment.height > 0);

        self.shelves.clear();
        self.items.clear();

        let num_columns = self.size.width as u16 / self.shelf_width;

        let mut prev = ShelfIndex::NONE;
        for i in 0..num_columns {
            let first_item = ItemIndex(self.items.len() as u16);
            let x = i * self.shelf_width;
            let current = ShelfIndex(i);
            let next = if i + 1 < num_columns { ShelfIndex(i + 1) } else { ShelfIndex::NONE };

            self.shelves.push(Shelf {
                x,
                y: 0,
                height: self.size.height as u16,
                prev,
                next,
                is_empty: true,
                first_item,
                first_unallocated: first_item,
            });

            self.items.push(Item {
                x,
                width: self.shelf_width,
                content_width: 0,
                content_height: 0,
                prev: ItemIndex::NONE,
                next: ItemIndex::NONE,
                prev_unallocated: ItemIndex::NONE,
                next_unallocated: ItemIndex::NONE,
                shelf: current,
                allocated: false,
                generation: 1,
            });

            prev = current;
        }

        self.first_shelf = ShelfIndex(0);
        self.free_items = ItemIndex::NONE;
        self.free_shelves = ShelfIndex::NONE;
        self.allocated_space = 0;
    }

    pub fn size(&self) -> Size {
        if self.flip_xy {
            size2(self.size.height, self.size.width)
        } else {
            self.size
        }
    }

    /// Allocate a rectangle in the atlas.
    pub fn allocate(&mut self, mut size: Size) -> Option<Allocation> {
        if size.is_empty()
            || size.width > core::u16::MAX as i32
            || size.height > core::u16::MAX as i32 {
            return None;
        }

        adjust_size(self.alignment.width, &mut size.width);
        adjust_size(self.alignment.height, &mut size.height);

        let (width, height) = convert_coordinates(self.flip_xy, size.width, size.height);

        if width > self.shelf_width as i32 || height > self.size.height {
            return None;
        }

        // The aligned requested dimensions, in the allocator's coordinate
        // system. These describe the actual content; the resulting allocation
        // rectangle may be rounded up (taller shelf, split item) beyond them.
        let content_width = width as u16;
        let content_height = height as u16;

        let height = shelf_height(height, self.size.height);

        let mut width = width as u16;
        let mut height = height as u16;

        // Shelves that are taller than this threshold are not considered
        // unless they are empty (since they can bit vertically split) or
        // if we haven't found a good candidate.
        let bad_fit_threshold = height.saturating_add(height / 2);
        let mut selected_shelf_height = core::u16::MAX;
        let mut selected_shelf = ShelfIndex::NONE;
        let mut selected_item = ItemIndex::NONE;
        let mut shelf_idx = self.first_shelf;
        while shelf_idx.is_some() {
            let shelf = &self.shelves[shelf_idx.index()];

            if shelf.height < height
                || shelf.height >= selected_shelf_height {
                shelf_idx = shelf.next;
                continue;
            }

            let bad_fit = !shelf.is_empty && shelf.height > bad_fit_threshold;
            if bad_fit && selected_shelf.is_some() {
                // Poor fit. We can't split this shelf vertically and there's a
                // lot of wasted vertical space). Only consider this one if we
                // haven't found any other candidate so far.
                // The current implementation only considers the first bad fit
                // instead of searching for the "best bad" fit. That's not ideal
                // but it is simple/fast and hopefully good enough.
                shelf_idx = shelf.next;
                continue;
            }

            let mut item_idx = shelf.first_unallocated;
            while item_idx.is_some() {
                let item = &self.items[item_idx.index()];
                if !item.allocated && item.width >= width {
                    break;
                }

                item_idx = item.next_unallocated;
            }

            if item_idx.is_some() {
                selected_shelf = shelf_idx;
                selected_item = item_idx;
                if !bad_fit {
                    // Only set the selected height for good fits to avoid
                    // situations where a tall used shelf is selected over
                    // a taller empty shelf.
                    selected_shelf_height = shelf.height;
                }

                if shelf.height == height {
                    // Perfect fit, stop searching.
                    break;
                }
            }

            shelf_idx = shelf.next;
        }

        if selected_shelf.is_none() {
            return None;
        }

        let shelf = self.shelves[selected_shelf.index()].clone();
        if shelf.is_empty {
            self.shelves[selected_shelf.index()].is_empty = false;
        }

        if shelf.is_empty && shelf.height > height + SHELF_SPLIT_THRESHOLD {
            // Split the empty shelf into one of the desired size and a new
            // empty one with a single empty item.

            let new_shelf_idx =  self.add_shelf(Shelf {
                x: shelf.x,
                y: shelf.y + height,
                height: shelf.height - height,
                prev: selected_shelf,
                next: shelf.next,
                first_item: ItemIndex::NONE,
                first_unallocated: ItemIndex::NONE,
                is_empty: true,
            });

            let new_item_idx = self.add_item(Item {
                x: shelf.x,
                width: self.shelf_width,
                content_width: 0,
                content_height: 0,
                prev: ItemIndex::NONE,
                next: ItemIndex::NONE,
                prev_unallocated: ItemIndex::NONE,
                next_unallocated: ItemIndex::NONE,
                shelf: new_shelf_idx,
                allocated: false,
                generation: 1,
            });

            self.shelves[new_shelf_idx.index()].first_item = new_item_idx;
            self.shelves[new_shelf_idx.index()].first_unallocated = new_item_idx;

            let next = self.shelves[selected_shelf.index()].next;
            self.shelves[selected_shelf.index()].height = height;
            self.shelves[selected_shelf.index()].next = new_shelf_idx;

            if next.is_some() {
                self.shelves[next.index()].prev = new_shelf_idx;
            }
        } else {
            height = shelf.height;
        }

        let item = self.items[selected_item.index()].clone();

        if item.width - width > ITEM_SPLIT_THRESHOLD {

            let new_item_idx = self.add_item(Item {
                x: item.x + width,
                width: item.width - width,
                content_width: 0,
                content_height: 0,
                prev: selected_item,
                next: item.next,
                prev_unallocated: item.prev_unallocated,
                next_unallocated: item.next_unallocated,
                shelf: item.shelf,
                allocated: false,
                generation: 1,
            });

            self.items[selected_item.index()].width = width;
            self.items[selected_item.index()].next = new_item_idx;

            if item.next.is_some() {
                self.items[item.next.index()].prev = new_item_idx;
            }

            // Replace the item in the "unallocated" list.
            let shelf = &mut self.shelves[selected_shelf.index()];
            if shelf.first_unallocated == selected_item {
                shelf.first_unallocated = new_item_idx;
            }
            if item.prev_unallocated.is_some() {
                self.items[item.prev_unallocated.index()].next_unallocated = new_item_idx;
            }
            if item.next_unallocated.is_some() {
                self.items[item.next_unallocated.index()].prev_unallocated = new_item_idx;
            }
        } else {
            // Remove the item from the "unallocated" list.
            let shelf = &mut self.shelves[selected_shelf.index()];
            if shelf.first_unallocated == selected_item {
                shelf.first_unallocated = item.next_unallocated;
            }
            if item.prev_unallocated.is_some() {
                self.items[item.prev_unallocated.index()].next_unallocated = item.next_unallocated;
            }
            if item.next_unallocated.is_some() {
                self.items[item.next_unallocated.index()].prev_unallocated = item.prev_unallocated;
            }

            width = item.width;
        }

        // Record the content dimensions on the allocated item. The slot may
        // be wider (item splitting) or taller (shelf-height rounding) than the
        // content, but only the content region carries texels.
        self.items[selected_item.index()].content_width = content_width;
        self.items[selected_item.index()].content_height = content_height;

        self.items[selected_item.index()].allocated = true;
        let generation = self.items[selected_item.index()].generation;

        let x0 = item.x;
        let y0 = shelf.y;
        let x1 = x0 + width;
        let y1 = y0 + height;

        let (x0, y0) = convert_coordinates(self.flip_xy, x0 as i32, y0 as i32);
        let (x1, y1) = convert_coordinates(self.flip_xy, x1 as i32, y1 as i32);

        self.check();

        let rectangle = Rectangle {
            min: point2(x0, y0),
            max: point2(x1, y1),
        };

        self.allocated_space += rectangle.area();

        Some(Allocation {
            id: AllocId::new(selected_item.0, generation),
            rectangle,
        })
    }

    /// Deallocate a rectangle in the atlas.
    pub fn deallocate(&mut self, id: AllocId) {
        let item_idx = ItemIndex(id.index());

        let Item { mut prev, mut next, mut width, allocated, shelf, generation, .. } = self.items[item_idx.index()];
        assert!(allocated);
        assert_eq!(generation, id.generation(), "Invalid AllocId");

        self.items[item_idx.index()].allocated = false;
        self.allocated_space -= width as i32 * self.shelves[shelf.index()].height as i32;

        if next.is_some() && !self.items[next.index()].allocated {
            // Merge the next item into this one.

            let next_next = self.items[next.index()].next;
            let next_width = self.items[next.index()].width;
            // Remove next from the "unallocated" list.
            let next_unallocated = self.items[next.index()].next_unallocated;
            let prev_unallocated = self.items[next.index()].prev_unallocated;
            if self.shelves[shelf.index()].first_unallocated == next {
                self.shelves[shelf.index()].first_unallocated = next_unallocated;
            }
            if prev_unallocated.is_some() {
                self.items[prev_unallocated.index()].next_unallocated = next_unallocated;
            }
            if next_unallocated.is_some() {
                self.items[next_unallocated.index()].prev_unallocated = prev_unallocated;
            }

            self.items[item_idx.index()].next = next_next;
            self.items[item_idx.index()].width += next_width;
            width = self.items[item_idx.index()].width;

            if next_next.is_some() {
                self.items[next_next.index()].prev = item_idx;
            }

            // Add next to the free list.
            self.remove_item(next);

            next = next_next
        }

        if prev.is_some() && !self.items[prev.index()].allocated {
            // Merge the item into the previous one.
            // No need to add the item_idx to the "unallocated" list since it
            // is getting merged into an already unallocated item.

            self.items[prev.index()].next = next;
            self.items[prev.index()].width += width;

            if next.is_some() {
                self.items[next.index()].prev = prev;
            }

            // Add item_idx to the free list.
            self.remove_item(item_idx);

            prev = self.items[prev.index()].prev;
        } else {
            // Insert item_idx in the "unallocated" list.
            let first = self.shelves[shelf.index()].first_unallocated;
            if first.is_some() {
                self.items[first.index()].prev_unallocated = item_idx;
            }
            self.items[item_idx.index()].next_unallocated = first;
            self.items[item_idx.index()].prev_unallocated = ItemIndex::NONE;
            self.shelves[shelf.index()].first_unallocated = item_idx;
        }

        if prev.is_none() && next.is_none() {
            let shelf_idx = shelf;
            // The shelf is now empty.
            self.shelves[shelf_idx.index()].is_empty = true;

            // Only attempt to merge shelves on the same column.
            let x = self.shelves[shelf_idx.index()].x;

            let next_shelf = self.shelves[shelf_idx.index()].next;
            if next_shelf.is_some()
                && self.shelves[next_shelf.index()].is_empty
                && self.shelves[next_shelf.index()].x == x {
                // Merge the next shelf into this one.

                let next_next = self.shelves[next_shelf.index()].next;
                let next_height = self.shelves[next_shelf.index()].height;

                self.shelves[shelf_idx.index()].next = next_next;
                self.shelves[shelf_idx.index()].height += next_height;

                if next_next.is_some() {
                    self.shelves[next_next.index()].prev = shelf_idx;
                }

                // Add next to the free list.
                self.remove_shelf(next_shelf);
            }

            let prev_shelf = self.shelves[shelf_idx.index()].prev;
            if prev_shelf.is_some()
                && self.shelves[prev_shelf.index()].is_empty
                && self.shelves[prev_shelf.index()].x == x {
                // Merge the shelf into the previous one.

                let next_shelf = self.shelves[shelf_idx.index()].next;
                self.shelves[prev_shelf.index()].next = next_shelf;
                self.shelves[prev_shelf.index()].height += self.shelves[shelf_idx.index()].height;

                self.shelves[prev_shelf.index()].next = self.shelves[shelf_idx.index()].next;
                if next_shelf.is_some() {
                    self.shelves[next_shelf.index()].prev = prev_shelf;
                }

                // Add the shelf to the free list.
                self.remove_shelf(shelf_idx);
            }
        }

        self.check();
    }

    pub fn is_empty(&self) -> bool {
        let mut shelf_idx = self.first_shelf;

        while shelf_idx.is_some() {
            let shelf = &self.shelves[shelf_idx.index()];
            if !shelf.is_empty {
                return false;
            }

            shelf_idx = shelf.next;
        }

        true
    }

    /// Amount of occupied space in the atlas.
    pub fn allocated_space(&self) -> i32 {
        self.allocated_space
    }

    /// How much space is available for future allocations.
    pub fn free_space(&self) -> i32 {
        self.size.area() - self.allocated_space
    }

    pub fn iter(&self) -> Iter {
        Iter {
            atlas: self,
            idx: 0,
        }
    }

    /// Re-pack the live allocations to reduce fragmentation.
    ///
    /// A fresh allocator with the same size and options is created and every
    /// live allocation is placed into it again, which generally packs the
    /// remaining tiles more tightly than the fragmented layout. The allocator
    /// is then replaced in place: its options and size are preserved but
    /// allocation IDs change, so callers must use the returned
    /// [`MigrationPlan`] to update any external mapping and to move the
    /// corresponding texels in the atlas texture.
    ///
    /// The returned plan describes, in execution order, the texture copies
    /// needed to migrate from the old layout to the new one. Only each tile's
    /// content region (the requested size, rounded up to the alignment) is
    /// copied: the shelf allocator may round an allocation up to a taller
    /// shelf height, and that extra padding carries no texels. When source and
    /// destination content regions form a dependency cycle (for example two
    /// tiles swapping positions), the plan routes the affected tiles through a
    /// temporary scratch texture; see the [`rearrange`] module documentation
    /// and [`MigrationPlan::scratch_size`].
    ///
    /// Panics if any live allocation cannot be re-packed into an atlas of the
    /// same size, which should not happen since the existing layout already
    /// fits.
    ///
    /// [`rearrange`]: index.html
    pub fn rearrange(&mut self) -> MigrationPlan {
        let size = self.size();
        let options = AllocatorOptions {
            alignment: self.alignment,
            vertical_shelves: self.flip_xy,
            // Recover a column count that produces the same shelf width, so
            // that the re-packed layout has the same per-shelf geometry.
            num_columns: self.recover_num_columns(),
        };

        let mut live: Vec<Allocation> = self.iter().collect();

        let re_pack = |tiles: &[Allocation]| -> Option<(AtlasAllocator, Vec<TileMove>)> {
            let mut fresh = AtlasAllocator::with_options(size, &options);
            let mut moves = Vec::with_capacity(tiles.len());
            for tile in tiles {
                // The region that actually carries texels, in atlas coordinates.
                let old_content = self.get_content(tile.id);
                // Allocate a slot at least as big as the old allocation; the
                // fresh shelf layout may round it up differently, but the
                // content region always fits and keeps its size.
                let new_allocation = fresh.allocate(tile.rectangle.size())?;
                let new_content = Rectangle {
                    min: new_allocation.rectangle.min,
                    max: point2(
                        new_allocation.rectangle.min.x + old_content.size().width,
                        new_allocation.rectangle.min.y + old_content.size().height,
                    ),
                };
                moves.push(TileMove {
                    id: tile.id,
                    old_rectangle: old_content,
                    new_rectangle: new_content,
                });
            }
            Some((fresh, moves))
        };

        // First try to preserve the previous allocation order. If that does
        // not re-pack (the shelf allocator is order-sensitive), retry with
        // taller tiles first, which shelf packing handles best.
        let (fresh, moves) = match re_pack(&live) {
            Some(result) => result,
            None => {
                live.sort_by_key(|allocation| -allocation.rectangle.size().height);
                re_pack(&live).expect("Failed to re-pack the live allocations")
            }
        };

        let plan = plan_migration(&moves);
        *self = fresh;

        plan
    }

    /// Find a column count that yields the same internal shelf width as the
    /// current allocator, so that re-packing keeps the same geometry.
    fn recover_num_columns(&self) -> i32 {
        let width = self.size.width;
        let shelf_alignment = if self.flip_xy {
            self.alignment.height
        } else {
            self.alignment.width
        };
        for count in 1..=width {
            let mut candidate = width / count;
            candidate -= candidate % shelf_alignment;
            if candidate == self.shelf_width as i32 {
                return count;
            }
        }
        1
    }

    fn remove_item(&mut self, idx: ItemIndex) {
        self.items[idx.index()].next = self.free_items;
        self.free_items = idx;
    }

    fn remove_shelf(&mut self, idx: ShelfIndex) {
        // Remove the shelf's item.
        self.remove_item(self.shelves[idx.index()].first_item);

        self.shelves[idx.index()].next = self.free_shelves;
        self.free_shelves = idx;
    }

    fn add_item(&mut self, mut item: Item) -> ItemIndex {
        if self.free_items.is_some() {
            let idx = self.free_items;
            item.generation = self.items[idx.index()].generation.wrapping_add(1);
            self.free_items = self.items[idx.index()].next;
            self.items[idx.index()] = item;

            return idx;
        }

        let idx = ItemIndex(self.items.len() as u16);
        self.items.push(item);

        idx
    }

    fn add_shelf(&mut self, shelf: Shelf) -> ShelfIndex {
        if self.free_shelves.is_some() {
            let idx = self.free_shelves;
            self.free_shelves = self.shelves[idx.index()].next;
            self.shelves[idx.index()] = shelf;

            return idx;
        }

        let idx = ShelfIndex(self.shelves.len() as u16);
        self.shelves.push(shelf);

        idx
    }

    #[cfg(not(feature = "checks"))]
    fn check(&self) {}

    #[cfg(feature = "checks")]
    fn check(&self) {
        let mut prev_empty = false;
        let mut accum_h = 0;
        let mut shelf_idx = self.first_shelf;
        let mut shelf_x = 0;
        while shelf_idx.is_some() {
            let shelf = &self.shelves[shelf_idx.index()];
            let new_column = shelf_x != shelf.x;
            if new_column {
                assert_eq!(accum_h as i32, self.size.height);
                accum_h = 0;
            }
            shelf_x = shelf.x;
            accum_h += shelf.height;
            if prev_empty && !new_column {
                assert!(!shelf.is_empty);
            }
            if shelf.is_empty {
                assert!(!self.items[shelf.first_item.index()].allocated);
                assert!(self.items[shelf.first_item.index()].next.is_none());
            }
            prev_empty = shelf.is_empty;

            let mut accum_w = 0;
            let mut accum_unallocated_w = 0;
            let mut prev_allocated = true;
            let mut item_idx = shelf.first_item;
            let mut prev_item_idx = ItemIndex::NONE;
            while item_idx.is_some() {
                let item = &self.items[item_idx.index()];
                accum_w += item.width;
                if !item.allocated {
                    accum_unallocated_w += item.width;
                }

                assert_eq!(item.prev, prev_item_idx);

                if !prev_allocated {
                    assert!(item.allocated, "item {:?} should be allocated", item_idx.0);
                }
                prev_allocated = item.allocated;

                prev_item_idx = item_idx;
                item_idx = item.next;
            }

            assert_eq!(accum_w, self.shelf_width);

            // Traverse the shelf's unallocated list, validate it and check that it matches
            // the amount of unallocated space we found from traversing the whole shelf.
            accum_w = 0;
            let mut item_idx = shelf.first_unallocated;
            let mut prev_unallocated_idx = ItemIndex::NONE;
            while item_idx.is_some() {
                let item = &self.items[item_idx.index()];
                assert!(!item.allocated);

                assert_eq!(item.prev_unallocated, prev_unallocated_idx);
                accum_w += item.width;

                prev_unallocated_idx = item_idx;
                item_idx = item.next_unallocated;
            }

            assert_eq!(accum_w, accum_unallocated_w, "items missing from the unallocated list?");

            shelf_idx = shelf.next;
        }
    }

    /// Turn a valid AllocId into an index that can be used as a key for external storage.
    ///
    /// The allocator internally stores all items in a single vector. In addition allocations
    /// stay at the same index in the vector until they are deallocated. As a result the index
    /// of an item can be used as a key for external storage using vectors. Note that:
    ///  - The provided ID must correspond to an item that is currently allocated in the atlas.
    ///  - After an item is deallocated, its index may be reused by a future allocation, so
    ///    the returned index should only be considered valid during the lifetime of the its
    ///    associated item.
    ///  - indices are expected to be "reasonable" with respect to the number of allocated items,
    ///    in other words it is never larger than the maximum number of allocated items in the
    ///    atlas (making it a good fit for indexing within a sparsely populated vector).
    pub fn get_index(&self, id: AllocId) -> u32 {
        let index = id.index();
        debug_assert_eq!(self.items[index as usize].generation, id.generation());

        index as u32
    }

    /// Returns the allocation info associated to the allocation ID.
    ///
    /// The id must correspond to an existing allocation in the atlas.
    pub fn get(&self, id: AllocId) -> Rectangle {
        let index = id.index()as usize;
        let item = &self.items[index];

        assert!(item.allocated);
        assert_eq!(item.generation, id.generation(), "Invalid AllocId");

        let shelf = &self.shelves[item.shelf.index()];

        let mut rectangle = Rectangle {
            min: point2(
                item.x as i32,
                shelf.y as i32,
            ),
            max: point2(
                (item.x + item.width) as i32,
                (shelf.y + shelf.height) as i32,
            ),
        };

        if self.flip_xy {
            core::mem::swap(&mut rectangle.min.x, &mut rectangle.min.y);
            core::mem::swap(&mut rectangle.max.x, &mut rectangle.max.y);
        }

        rectangle
    }

    /// Returns the rectangle occupied by the tile's actual content.
    ///
    /// Allocations may be larger than the requested content because shelf
    /// heights are rounded up (and, on the other axis, because of item
    /// splitting). The content rectangle shares the allocation's top-left
    /// origin and has the aligned requested dimensions; it is the region that
    /// holds the tile's texels and that needs to be copied during a
    /// [`rearrange`](Self::rearrange).
    ///
    /// The id must correspond to an existing allocation in the atlas.
    pub fn get_content(&self, id: AllocId) -> Rectangle {
        let index = id.index()as usize;
        let item = &self.items[index];

        assert!(item.allocated);
        assert_eq!(item.generation, id.generation(), "Invalid AllocId");

        let shelf = &self.shelves[item.shelf.index()];

        let mut rectangle = Rectangle {
            min: point2(
                item.x as i32,
                shelf.y as i32,
            ),
            max: point2(
                (item.x + item.content_width) as i32,
                (shelf.y + item.content_height) as i32,
            ),
        };

        if self.flip_xy {
            core::mem::swap(&mut rectangle.min.x, &mut rectangle.min.y);
            core::mem::swap(&mut rectangle.max.x, &mut rectangle.max.y);
        }

        rectangle
    }

    #[cfg(feature = "std")]
    /// Dump a visual representation of the atlas in SVG format.
    pub fn dump_svg(&self, output: &mut dyn std::io::Write) -> std::io::Result<()> {
        use svg_fmt::*;

        writeln!(
            output,
            "{}",
            BeginSvg {
                w: self.size.width as f32,
                h: self.size.height as f32
            }
        )?;

        self.dump_into_svg(None, output)?;

        writeln!(output, "{}", EndSvg)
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
                rect.size().width as f32 / self.size.width as f32,
                rect.size().height as f32 / self.size.height as f32,
                rect.min.x as f32,
                rect.min.y as f32,
            )
        } else {
            (1.0, 1.0, 0.0, 0.0)
        };

        writeln!(
            output,
            r#"    {}"#,
            rectangle(tx, ty, self.size.width as f32 * sx, self.size.height as f32 * sy)
                .fill(rgb(40, 40, 40))
                .stroke(Stroke::Color(black(), 1.0))
        )?;

        let mut shelf_idx = self.first_shelf;
        while shelf_idx.is_some() {
            let shelf = &self.shelves[shelf_idx.index()];

            let y = shelf.y as f32 * sy;
            let h = shelf.height as f32 * sy;

            let mut item_idx = shelf.first_item;
            while item_idx.is_some() {
                let item = &self.items[item_idx.index()];

                let x = item.x as f32 * sx;
                let w = item.width as f32 * sx;

                let color = if item.allocated {
                    rgb(70, 70, 180)
                } else {
                    rgb(50, 50, 50)
                };

                let (x, y) = if self.flip_xy { (y, x) } else { (x, y) };
                let (w, h) = if self.flip_xy { (h, w) } else { (w, h) };

                writeln!(
                    output,
                    r#"    {}"#,
                    rectangle(x + tx, y + ty, w, h).fill(color).stroke(Stroke::Color(black(), 1.0))
                )?;

                item_idx = item.next;
            }

            shelf_idx = shelf.next;
        }

        Ok(())
    }

}


fn adjust_size(alignment: i32, size: &mut i32) {
    let rem = *size % alignment;
    if rem > 0 {
        *size += alignment - rem;
    }
}

fn convert_coordinates(flip_xy: bool, x: i32, y: i32) -> (i32, i32) {
    if flip_xy {
        (y, x)
    } else {
        (x, y)
    }
}

fn shelf_height(size: i32, atlas_height: i32) -> i32 {
    let alignment = match size {
        0 ..= 31 => 8,
        32 ..= 127 => 16,
        128 ..= 511 => 32,
        _ => 64,
    };

    let mut adjusted_size = size;
    let rem = size % alignment;
    if rem > 0 {
        adjusted_size = size + alignment - rem;
        if adjusted_size > atlas_height {
            adjusted_size = size;
        }
    }

    adjusted_size
}

/// Iterator over the allocations of an atlas.
pub struct Iter<'l> {
    atlas: &'l AtlasAllocator,
    idx: usize,
}

impl<'l> Iterator for Iter<'l> {
    type Item = Allocation;

    fn next(&mut self) -> Option<Allocation> {
        if self.idx >= self.atlas.items.len() {
            return None;
        }

        while !self.atlas.items[self.idx].allocated {
            self.idx += 1;
            if self.idx >= self.atlas.items.len() {
                return None;
            }
        }

        let item = &self.atlas.items[self.idx];
        let shelf = &self.atlas.shelves[item.shelf.index()];

        let mut alloc = Allocation {
            rectangle: Rectangle {
                min: point2(
                    item.x as i32,
                    shelf.y as i32,
                ),
                max: point2(
                    (item.x + item.width) as i32,
                    (shelf.y + shelf.height) as i32,
                ),
            },
            id: AllocId::new(self.idx as u16, item.generation),
        };

        if self.atlas.flip_xy {
            core::mem::swap(&mut alloc.rectangle.min.x, &mut alloc.rectangle.min.y);
            core::mem::swap(&mut alloc.rectangle.max.x, &mut alloc.rectangle.max.y);
        }

        self.idx += 1;

        Some(alloc)
    }
}

impl<'l> core::iter::IntoIterator for &'l AtlasAllocator {
    type Item = Allocation;
    type IntoIter = Iter<'l>;
    fn into_iter(self) -> Iter<'l> {
        self.iter()
    }
}

#[test]
fn test_simple() {
    let mut atlas = AtlasAllocator::with_options(
        size2(2048, 2048),
        &AllocatorOptions {
            alignment: size2(4, 8),
            vertical_shelves: false,
            num_columns: 2,
        },
    );

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);

    let a1 = atlas.allocate(size2(20, 30)).unwrap();
    let a2 = atlas.allocate(size2(30, 40)).unwrap();
    let a3 = atlas.allocate(size2(20, 30)).unwrap();

    assert!(a1.id != a2.id);
    assert!(a1.id != a3.id);
    assert!(!atlas.is_empty());

    //atlas.dump_svg(&mut core::fs::File::create("tmp.svg").expect("!!")).unwrap();

    atlas.deallocate(a1.id);
    atlas.deallocate(a2.id);
    atlas.deallocate(a3.id);

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn test_options() {
    let alignment = size2(8, 16);

    let mut atlas = AtlasAllocator::with_options(
        size2(2000, 1000),
        &AllocatorOptions {
            alignment,
            vertical_shelves: true,
            num_columns: 1,
        },
    );
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);

    let a1 = atlas.allocate(size2(20, 30)).unwrap();
    let a2 = atlas.allocate(size2(30, 40)).unwrap();
    let a3 = atlas.allocate(size2(20, 30)).unwrap();

    assert!(a1.id != a2.id);
    assert!(a1.id != a3.id);
    assert!(!atlas.is_empty());

    for id in &atlas {
        assert!(id == a1 || id == a2 || id == a3);
    }

    assert_eq!(a1.rectangle.min.x % alignment.width, 0);
    assert_eq!(a1.rectangle.min.y % alignment.height, 0);
    assert_eq!(a2.rectangle.min.x % alignment.width, 0);
    assert_eq!(a2.rectangle.min.y % alignment.height, 0);
    assert_eq!(a3.rectangle.min.x % alignment.width, 0);
    assert_eq!(a3.rectangle.min.y % alignment.height, 0);

    assert!(a1.rectangle.size().width >= 20);
    assert!(a1.rectangle.size().height >= 30);
    assert!(a2.rectangle.size().width >= 30);
    assert!(a2.rectangle.size().height >= 40);
    assert!(a3.rectangle.size().width >= 20);
    assert!(a3.rectangle.size().height >= 30);


    //atlas.dump_svg(&mut core::fs::File::create("tmp.svg").expect("!!")).unwrap();

    atlas.deallocate(a1.id);
    atlas.deallocate(a2.id);
    atlas.deallocate(a3.id);

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn vertical() {
    let mut atlas = AtlasAllocator::with_options(size2(128, 256), &AllocatorOptions {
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

    for _ in &atlas {}

    atlas.deallocate(a.id);
    atlas.deallocate(b.id);
    atlas.deallocate(c.id);

    for _ in &atlas {}

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}


#[test]
fn clear() {
    let mut atlas = AtlasAllocator::new(size2(2048, 2048));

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

        for _ in &atlas {}
    }
}

#[test]
fn fuzz_01() {
    let s = 65472;

    let mut atlas = AtlasAllocator::new(size2(s, 64));
    let alloc = atlas.allocate(size2(s, 64)).unwrap();
    assert_eq!(alloc.rectangle.size().width, s);
    assert_eq!(alloc.rectangle.size().height, 64);

    let mut atlas = AtlasAllocator::new(size2(64, s));
    let alloc = atlas.allocate(size2(64, s)).unwrap();
    assert_eq!(alloc.rectangle.size().width, 64);
    assert_eq!(alloc.rectangle.size().height, s);

    let mut atlas = AtlasAllocator::new(size2(s, 64));
    let alloc = atlas.allocate(size2(s - 1, 64)).unwrap();
    assert_eq!(alloc.rectangle.size().width, s);
    assert_eq!(alloc.rectangle.size().height, 64);

    let mut atlas = AtlasAllocator::new(size2(64, s));
    let alloc = atlas.allocate(size2(64, s - 1)).unwrap();
    assert_eq!(alloc.rectangle.size().width, 64);
    assert_eq!(alloc.rectangle.size().height, s);

    // Because of potential alignment we won't necessarily
    // succeed at allocation something this big
    let s = core::u16::MAX as i32;

    let mut atlas = AtlasAllocator::new(size2(s, 64));
    if let Some(alloc) = atlas.allocate(size2(s, 64)) {
        assert_eq!(alloc.rectangle.size().width, s);
        assert_eq!(alloc.rectangle.size().height, 64);
    }

    let mut atlas = AtlasAllocator::new(size2(64, s));
    if let Some(alloc) = atlas.allocate(size2(64, s)) {
        assert_eq!(alloc.rectangle.size().width, 64);
        assert_eq!(alloc.rectangle.size().height, s);
    }
}


#[test]
fn fuzz_02() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    assert!(atlas.allocate(size2(255, 65599)).is_none());
}

#[test]
fn fuzz_03() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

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
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    assert!(atlas.allocate(size2(2560, 2147483647)).is_none());
}

#[test]
fn issue_17_1() {
    let mut atlas = AtlasAllocator::new(size2(1024, 1024));

    let a = atlas.allocate(size2(100, 300)).unwrap();
    let b = atlas.allocate(size2(500, 200)).unwrap();

    assert_eq!(a.rectangle, atlas.get(a.id));
    assert_eq!(b.rectangle, atlas.get(b.id));

    atlas.deallocate(a.id);

    let c = atlas.allocate(size2(300, 200)).unwrap();

    assert_eq!(b.rectangle, atlas.get(b.id));
    assert_eq!(c.rectangle, atlas.get(c.id));

    atlas.deallocate(c.id);
    atlas.deallocate(b.id);
}

#[test]
fn issue_17_2() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    assert!(atlas.allocate(size2(100, 1001)).is_none());
    assert!(atlas.allocate(size2(1001, 1000)).is_none());
    let a = atlas.allocate(size2(1000, 1000)).unwrap();

    assert_eq!(a.rectangle, atlas.get(a.id));

    atlas.deallocate(a.id);
}

#[test]
fn issue_35() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));
    // This creates a shelf that takes the entire height of the
    // atlas.
    let a = atlas.allocate(size2(100, 1000)).unwrap();
    // The atlas's ony shelf would be a poor fit because the height
    // is 5 times larger than the allocation, but it is the only
    // one so the allocator should take it and manage to allocate.
    let b = atlas.allocate(size2(900, 200)).unwrap();

    atlas.deallocate(a.id);
    atlas.deallocate(b.id);
}

#[test]
fn bad_fit() {
    // Allocate items with heights that are far appart and enough vertical
    // space in the atlas. All three allocations should end up in their own
    // shelf.
    let a = size2(100, 300);
    let b = size2(100, 100);
    let c = size2(100, 30);
    // Try multiple permutations of the allocation order.
    for (s1, s2, s3) in [(a, b, c), (c, b, a), (a, c, b), (c, a, b), (b, a, c), (b, c, a)] {
        let mut atlas = AtlasAllocator::new(size2(1000, 1000));

        let a1 = atlas.allocate(s1).unwrap();
        let a2 = atlas.allocate(s2).unwrap();
        let a3 = atlas.allocate(s3).unwrap();

        assert!(a1.rectangle.min.y != a2.rectangle.min.y);
        assert!(a2.rectangle.min.y != a3.rectangle.min.y);
        assert!(a1.rectangle.min.y != a3.rectangle.min.y);
        assert!(a1.rectangle.max.y != a2.rectangle.max.y);
        assert!(a2.rectangle.max.y != a3.rectangle.max.y);
        assert!(a1.rectangle.max.y != a3.rectangle.max.y);

        atlas.deallocate(a1.id);
        atlas.deallocate(a2.id);
        atlas.deallocate(a3.id);
    }
}

// Pixel-accurate texture simulator for the rearrange tests.
#[cfg(test)]
struct Texture {
    width: i32,
    pixels: Vec<u32>,
    scratch: Vec<u32>,
    scratch_width: i32,
}

// Deterministic pseudo-random generator shared by the randomized tests.
#[cfg(test)]
struct Lcg(u64);

#[cfg(test)]
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn range(&mut self, max: i32) -> i32 {
        (self.next() as i32).rem_euclid(max)
    }
}

#[cfg(test)]
impl Texture {
    fn new(width: i32, height: i32) -> Self {
        Texture {
            width,
            pixels: vec![0; (width * height) as usize],
            scratch: Vec::new(),
            scratch_width: 0,
        }
    }

    fn paint(&mut self, rectangle: Rectangle, color: u32) {
        for y in rectangle.min.y..rectangle.max.y {
            for x in rectangle.min.x..rectangle.max.x {
                self.pixels[(y * self.width + x) as usize] = color;
            }
        }
    }

    fn pixel(&self, x: i32, y: i32) -> u32 {
        self.pixels[(y * self.width + x) as usize]
    }

    fn copy_rect(&mut self, from: Rectangle, to: Rectangle) {
        assert_eq!(from.size(), to.size());
        let (width, height) = (from.size().width, from.size().height);
        let mut buffer = vec![0u32; (width * height) as usize];
        for y in 0..height {
            for x in 0..width {
                buffer[(y * width + x) as usize] = self.pixel(from.min.x + x, from.min.y + y);
            }
        }
        for y in 0..height {
            for x in 0..width {
                self.pixels[((to.min.y + y) * self.width + to.min.x + x) as usize] =
                    buffer[(y * width + x) as usize];
            }
        }
    }

    fn scratch_height(&self) -> i32 {
        if self.scratch.is_empty() {
            0
        } else {
            self.scratch.len() as i32 / self.scratch_width
        }
    }

    fn spill(&mut self, source: Rectangle, temporary: Rectangle) {
        let new_width = core::cmp::max(self.scratch_width, temporary.max.x);
        let old_height = self.scratch_height();
        let old_width = self.scratch_width;
        let mut resized = vec![0u32; (new_width * temporary.max.y) as usize];
        if !self.scratch.is_empty() {
            for y in 0..old_height {
                for x in 0..old_width {
                    resized[(y * new_width + x) as usize] =
                        self.scratch[(y * old_width + x) as usize];
                }
            }
        }
        self.scratch = resized;
        self.scratch_width = new_width;
        for y in 0..source.size().height {
            for x in 0..source.size().width {
                let value = self.pixel(source.min.x + x, source.min.y + y);
                self.scratch[((temporary.min.y + y) * new_width + temporary.min.x + x) as usize] =
                    value;
            }
        }
    }

    fn restore(&mut self, temporary: Rectangle, destination: Rectangle) {
        for y in 0..destination.size().height {
            for x in 0..destination.size().width {
                let value = self.scratch[((temporary.min.y + y) * self.scratch_width
                    + temporary.min.x
                    + x) as usize];
                self.pixels
                    [((destination.min.y + y) * self.width + destination.min.x + x) as usize] =
                    value;
            }
        }
    }

    fn execute(&mut self, plan: &crate::MigrationPlan) {
        for step in plan.steps() {
            match *step {
                crate::MigrationStep::Copy { from, to, .. } => self.copy_rect(from, to),
                crate::MigrationStep::SpillToScratch { source, temporary, .. } => {
                    self.spill(source, temporary)
                }
                crate::MigrationStep::RestoreFromScratch { temporary, destination, .. } => {
                    self.restore(temporary, destination)
                }
            }
        }
    }

    fn assert_rectangle_is(&self, rectangle: Rectangle, color: u32) {
        for y in rectangle.min.y..rectangle.max.y {
            for x in rectangle.min.x..rectangle.max.x {
                assert_eq!(self.pixel(x, y), color);
            }
        }
    }
}

#[test]
fn rearrange_basic() {
    let mut atlas = AtlasAllocator::new(size2(256, 256));

    let mut tiles = Vec::new();
    for i in 0..12 {
        let allocation = atlas.allocate(size2(32, 32)).unwrap();
        tiles.push((allocation, 1000 + i));
    }

    // Punch some holes to create fragmentation.
    let removed_indices = [1, 4, 7, 10];
    for index in removed_indices.iter() {
        atlas.deallocate(tiles[*index].0.id);
    }

    let live_before: Vec<Allocation> = atlas.iter().collect();
    let colors: Vec<(AllocId, u32)> = tiles
        .iter()
        .enumerate()
        .filter(|(index, _)| !removed_indices.contains(index))
        .map(|(_, (allocation, color))| (allocation.id, *color as u32))
        .collect();

    let mut texture = Texture::new(256, 256);
    for (allocation, color) in &colors {
        // Only the content region carries texels; shelf padding is empty.
        texture.paint(atlas.get_content(*allocation), *color);
    }

    let plan = atlas.rearrange();
    texture.execute(&plan);

    // Same number of live tiles, same options and size.
    assert_eq!(atlas.iter().count(), live_before.len());
    assert_eq!(atlas.size(), size2(256, 256));

    // Each old id maps to a new id, and the content traveled with the tile.
    for (old_id, color) in &colors {
        // A tile that stayed put has no migration step, otherwise the plan
        // records where its content ended up.
        let destination = plan
            .tile_moves()
            .into_iter()
            .find(|tile_move| tile_move.id == *old_id)
            .map(|tile_move| tile_move.new_rectangle);
        if let Some(rectangle) = destination {
            texture.assert_rectangle_is(rectangle, *color);
        }
    }

    // New layout must be a valid non-overlapping set of allocation rectangles.
    let new_rectangles: Vec<Rectangle> = atlas.iter().map(|allocation| allocation.rectangle).collect();
    for i in 0..new_rectangles.len() {
        for j in (i + 1)..new_rectangles.len() {
            assert!(!new_rectangles[i].intersects(&new_rectangles[j]));
        }
    }

    // Every migrated content region must sit inside a live allocation.
    for tile_move in plan.tile_moves() {
        assert!(new_rectangles
            .iter()
            .any(|allocation| allocation.contains_box(&tile_move.new_rectangle)));
    }
}

#[test]
fn rearrange_random_workload() {
    for seed in 0..100u64 {
        let mut rng = Lcg(seed.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(1));
        let mut atlas = AtlasAllocator::new(size2(512, 512));
        let mut live: Vec<(Allocation, u32)> = Vec::new();
        let mut next_color = 1u32;

        for _ in 0..60 {
            let width = 8 + rng.range(8) * 8;
            let height = 8 + rng.range(8) * 8;
            if let Some(allocation) = atlas.allocate(size2(width, height)) {
                next_color += 1;
                live.push((allocation, next_color));
            }

            // Randomly deallocate a tile to create fragmentation.
            if live.len() > 4 && rng.range(3) == 0 {
                let index = rng.range(live.len() as i32) as usize;
                let (allocation, _) = live.swap_remove(index);
                atlas.deallocate(allocation.id);
            }
        }

        if live.is_empty() {
            continue;
        }

        let mut texture = Texture::new(512, 512);
        for (allocation, color) in &live {
            // Only the content region carries texels; shelf padding is empty.
            texture.paint(atlas.get_content(allocation.id), *color);
        }

        let before: Vec<(AllocId, u32)> =
            live.iter().map(|(allocation, color)| (allocation.id, *color)).collect();
        let before_count = live.len();

        let plan = atlas.rearrange();
        texture.execute(&plan);

        assert_eq!(atlas.iter().count(), before_count);
        assert_eq!(atlas.allocated_space(), atlas.iter().map(|a| a.rectangle.area()).sum());

        for (old_id, color) in &before {
            // Tiles that stayed put have no migration step; verify the moving
            // ones landed in a live allocation with their content intact.
            if let Some(effective) = plan
                .tile_moves()
                .into_iter()
                .find(|tile_move| tile_move.id == *old_id)
            {
                texture.assert_rectangle_is(effective.new_rectangle, *color);
                assert!(atlas
                    .iter()
                    .any(|allocation| allocation.rectangle.contains_box(&effective.new_rectangle)));
            }
        }
    }
}

#[test]
fn rearrange_preserves_options() {
    let options = AllocatorOptions {
        alignment: size2(4, 8),
        vertical_shelves: true,
        num_columns: 2,
    };
    let mut atlas = AtlasAllocator::with_options(size2(256, 512), &options);

    for _ in 0..8 {
        atlas.allocate(size2(24, 32)).unwrap();
    }
    atlas.deallocate(atlas.iter().next().unwrap().id);

    let plan = atlas.rearrange();
    let _ = plan;

    assert_eq!(atlas.size(), size2(256, 512));
    let allocation = atlas.allocate(size2(24, 32)).unwrap();
    assert_eq!(allocation.rectangle.min.x % 4, 0);
    assert_eq!(allocation.rectangle.min.y % 8, 0);
}

#[test]
fn rearrange_handles_overlapping_layouts() {
    // Dense, same-height tiles share shelves and deletions create holes. Over
    // many seeds the re-pack shifts content regions across former locations,
    // forcing the scratch path. Whatever happens, the plan must stay
    // executable and preserve every tile's content.
    let mut observed_scratch = false;

    for seed in 0..50u64 {
        let mut rng = Lcg(seed.wrapping_mul(0x2545f4914f6cdd1d).wrapping_add(7));
        let mut atlas = AtlasAllocator::new(size2(128, 128));
        let mut live: Vec<(Allocation, u32)> = Vec::new();
        let mut next_color = 100u32;

        for _ in 0..24 {
            let width = 16 + rng.range(3) * 16;
            if let Some(allocation) = atlas.allocate(size2(width, 16)) {
                next_color += 1;
                live.push((allocation, next_color));
            }
            if live.len() > 6 && rng.range(2) == 0 {
                let index = rng.range(live.len() as i32) as usize;
                let (allocation, _) = live.swap_remove(index);
                atlas.deallocate(allocation.id);
            }
        }

        if live.len() < 2 {
            continue;
        }

        let mut texture = Texture::new(128, 128);
        for (allocation, color) in &live {
            texture.paint(atlas.get_content(allocation.id), *color);
        }
        let before: Vec<(AllocId, u32)> =
            live.iter().map(|(allocation, color)| (allocation.id, *color)).collect();

        let plan = atlas.rearrange();
        observed_scratch |= plan.needs_scratch();
        texture.execute(&plan);

        for (old_id, color) in &before {
            if let Some(effective) = plan
                .tile_moves()
                .into_iter()
                .find(|tile_move| tile_move.id == *old_id)
            {
                texture.assert_rectangle_is(effective.new_rectangle, *color);
            }
        }
    }

    // Dense re-packing must have forced at least one cycle across the sweep.
    assert!(observed_scratch, "the rearrange sweep never exercised the scratch path");
}

#[test]
fn rearrange_empty_atlas() {
    let mut atlas = AtlasAllocator::new(size2(64, 64));
    let plan = atlas.rearrange();
    assert!(!plan.needs_scratch());
    assert!(plan.steps().is_empty());
    assert_eq!(atlas.size(), size2(64, 64));
    assert!(atlas.is_empty());
}

#[test]
fn rearrange_across_options() {
    let option_sets = [
        AllocatorOptions { num_columns: 1, vertical_shelves: false, alignment: size2(1, 1) },
        AllocatorOptions { num_columns: 2, vertical_shelves: false, alignment: size2(4, 4) },
        AllocatorOptions { num_columns: 1, vertical_shelves: true, alignment: size2(8, 8) },
        AllocatorOptions { num_columns: 3, vertical_shelves: true, alignment: size2(2, 2) },
    ];

    for options in &option_sets {
        let mut atlas = AtlasAllocator::with_options(size2(192, 192), options);
        let mut live: Vec<(Allocation, u32)> = Vec::new();
        for i in 0..20i32 {
            let width = 16 + (i % 3) * 16;
            let height = 16 + (i % 2) * 16;
            if let Some(allocation) = atlas.allocate(size2(width, height)) {
                live.push((allocation, 10 + i as u32));
            }
        }

        // Remove a few tiles to create fragmentation.
        for index in [1, 5, 9] {
            if index < live.len() {
                let (allocation, _) = live.swap_remove(index);
                atlas.deallocate(allocation.id);
            }
        }

        let before: Vec<(AllocId, u32)> =
            live.iter().map(|(allocation, color)| (allocation.id, *color)).collect();
        let count = before.len();

        let mut texture = Texture::new(192, 192);
        for (allocation, color) in &live {
            let content = atlas.get_content(allocation.id);
            // Content stays aligned and within the atlas bounds.
            assert!(content.min.x >= 0 && content.min.y >= 0);
            assert!(content.max.x <= 192 && content.max.y <= 192);
            texture.paint(content, *color);
        }

        let plan = atlas.rearrange();
        texture.execute(&plan);

        assert_eq!(atlas.iter().count(), count);
        assert_eq!(atlas.size(), size2(192, 192));

        for (old_id, color) in &before {
            if let Some(effective) = plan
                .tile_moves()
                .into_iter()
                .find(|tile_move| tile_move.id == *old_id)
            {
                texture.assert_rectangle_is(effective.new_rectangle, *color);
                assert!(effective.new_rectangle.max.x <= 192);
                assert!(effective.new_rectangle.max.y <= 192);
            }
        }
    }
}
