use crate::{AllocId, Allocation, AllocatorOptions, DEFAULT_OPTIONS, Padding, PaddedAllocation, Size, Rectangle, point2, size2};
use alloc::vec::Vec;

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
    prev: ItemIndex,
    next: ItemIndex,
    prev_unallocated: ItemIndex,
    next_unallocated: ItemIndex,
    shelf: ShelfIndex,
    allocated: bool,
    generation: u16,
    /// Guard band on the left and right of the content, in texels.
    padding_width: u16,
    /// Guard band on the top and bottom of the content, in texels.
    padding_height: u16,
    /// Exact width of the content rectangle (internal coordinates).
    content_width: u16,
    /// Exact height of the content rectangle (internal coordinates).
    content_height: u16,
    /// Extra shift of the content away from the shelf origin on the cross axis,
    /// on top of the requested padding, so that the content origin lands on the
    /// cross-axis stride. The occupied rectangle itself stays shelf-aligned, so
    /// this only enlarges the near-side guard band and never causes overlaps.
    content_y_offset: u16,
    /// Cross-axis extent actually occupied by the item (internal coordinates),
    /// equal to the occupied rectangle's height which may be shorter than the
    /// shelf when rounding slack is present.
    occupied_height: u16,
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
                prev: ItemIndex::NONE,
                next: ItemIndex::NONE,
                prev_unallocated: ItemIndex::NONE,
                next_unallocated: ItemIndex::NONE,
                shelf: current,
                allocated: false,
                generation: 1,
                padding_width: 0,
                padding_height: 0,
                content_width: 0,
                content_height: 0,
                content_y_offset: 0,
                occupied_height: 0,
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
    pub fn allocate(&mut self, size: Size) -> Option<Allocation> {
        self.allocate_with_padding(size, Padding::ZERO).map(|alloc| alloc.as_allocation())
    }

    /// Allocate a rectangle in the atlas surrounded by a guard band.
    ///
    /// The returned [`PaddedAllocation`] provides two rectangles in the caller's
    /// texel coordinate system:
    ///
    /// - [`PaddedAllocation::rectangle`] is the whole occupied rectangle,
    ///   including the requested padding on every side. This is what the
    ///   allocator tracks and reclaims on deallocation.
    /// - [`PaddedAllocation::content_rectangle`] is where the tile's own texels
    ///   must be uploaded. The edge texels are then repeated into the guard band
    ///   so that bilinear sampling at the tile's boundary never reads a
    ///   neighboring tile.
    ///
    /// The padding can be specified per allocation, so padded tiles can be
    /// mixed freely with tiles allocated through [`AtlasAllocator::allocate`]
    /// (which is equivalent to using [`Padding::ZERO`]).
    ///
    /// The origin of the content rectangle is aligned to the atlas's item
    /// alignment (see [`AllocatorOptions::alignment`]) separately on each axis,
    /// including when horizontal and vertical shelves use different strides.
    ///
    /// If the padded rectangle does not fit, the atlas is left untouched:
    /// existing handles and the remaining free space remain valid and `None`
    /// is returned.
    pub fn allocate_with_padding(&mut self, mut size: Size, padding: Padding) -> Option<PaddedAllocation> {
        if size.is_empty()
            || size.width > core::u16::MAX as i32
            || size.height > core::u16::MAX as i32
            || padding.width < 0
            || padding.height < 0
            || padding.width > core::u16::MAX as i32
            || padding.height > core::u16::MAX as i32 {
            return None;
        }

        adjust_size(self.alignment.width, &mut size.width);
        adjust_size(self.alignment.height, &mut size.height);

        // The occupied size is the content size plus the guard band on each side.
        let occupied_width = size.width.checked_add(padding.width.checked_mul(2)?)?;
        let occupied_height = size.height.checked_add(padding.height.checked_mul(2)?)?;
        if occupied_width > core::u16::MAX as i32 || occupied_height > core::u16::MAX as i32 {
            return None;
        }

        let (width, height) = convert_coordinates(self.flip_xy, occupied_width, occupied_height);

        if width > self.shelf_width as i32 || height > self.size.height {
            return None;
        }

        // Padding expressed in the allocator's internal coordinate system.
        let (padding_x, padding_y) = convert_coordinates(
            self.flip_xy,
            padding.width,
            padding.height,
        );
        let padding_x = padding_x as u16;
        let padding_y = padding_y as u16;

        // Stride of the cross axis (the internal y axis along which shelves are
        // stacked). After a coordinate flip the caller's width/height components
        // are exchanged, which is why the cross-axis stride is the caller's
        // width alignment in the flipped case.
        let y_stride = if self.flip_xy {
            self.alignment.width
        } else {
            self.alignment.height
        };
        // Shelf origins are all multiples of `y_stride`, so the content origin
        // (`shelf_origin + cross-axis padding + offset`) is stride-aligned when
        // this offset cancels the padding's remainder. The value is identical
        // for every shelf. The occupied rectangle still starts at the shelf
        // origin; this extra space merely enlarges its near-side guard band.
        let content_y_offset = if y_stride > 1 {
            let rem = padding_y % y_stride as u16;
            if rem == 0 { 0 } else { y_stride as u16 - rem }
        } else {
            0
        };

        // The shelf must be tall enough to contain the cross-axis content
        // offset in addition to the occupied rectangle.
        let required_height = height + content_y_offset as i32;
        if required_height > self.size.height {
            return None;
        }
        let height = shelf_height(required_height, self.size.height);

        let mut width = width as u16;
        let mut height = height as u16;

        // Exact content size in the allocator's internal coordinate system. The
        // content rectangle always keeps this size; any rounding applied to the
        // occupied rectangle only enlarges the far-side guard band.
        let (content_w, content_h) = convert_coordinates(
            self.flip_xy,
            size.width,
            size.height,
        );
        let content_w = content_w as u16;
        let content_h = content_h as u16;

        // Shelves that are taller than this threshold are not considered
        // unless they are empty (since they can bit vertically split) or
        // if we haven't found a good candidate.
        let bad_fit_threshold = height.saturating_add(height / 2);
        // A shelf must hold both the cross-axis content offset and the item.
        let needed_shelf_height = height + content_y_offset;
        let mut selected_shelf_height = core::u16::MAX;
        let mut selected_shelf = ShelfIndex::NONE;
        let mut selected_item = ItemIndex::NONE;
        let mut shelf_idx = self.first_shelf;
        while shelf_idx.is_some() {
            let shelf = &self.shelves[shelf_idx.index()];

            if shelf.height < needed_shelf_height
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
                prev: ItemIndex::NONE,
                next: ItemIndex::NONE,
                prev_unallocated: ItemIndex::NONE,
                next_unallocated: ItemIndex::NONE,
                shelf: new_shelf_idx,
                allocated: false,
                generation: 1,
                padding_width: 0,
                padding_height: 0,
                content_width: 0,
                content_height: 0,
                content_y_offset: 0,
                occupied_height: 0,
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

        // Stride of the shelf's packing axis in internal coordinates. In the
        // horizontal case items advance along x with the x alignment; in the
        // vertical (flipped) case they advance along the y alignment.
        let x_stride = if self.flip_xy {
            self.alignment.height
        } else {
            self.alignment.width
        };

        // Shift the occupied item to the right within the free region so that
        // the content origin (`occupied_origin + padding`) is a multiple of the
        // packing stride. Any resulting leading offset stays unallocated as a
        // gap, preserving the requested near-side guard band.
        let gap = if x_stride > 1 {
            let rem = (item.x + padding_x) % x_stride as u16;
            if rem == 0 { 0 } else { x_stride as u16 - rem }
        } else {
            0
        };

        let item_x = item.x + gap;
        if item_x + width > item.x + item.width {
            // The alignment gap does not leave enough room for the occupied
            // rectangle. Nothing has been mutated yet, so simply report failure.
            return None;
        }

        let mut gap_idx = ItemIndex::NONE;
        if gap > 0 {
            // Carve the leading gap out of the free item. The gap item remains
            // unallocated and keeps the selected item's place in both lists.
            gap_idx = self.add_item(Item {
                x: item.x,
                width: gap,
                prev: item.prev,
                next: selected_item,
                prev_unallocated: item.prev_unallocated,
                next_unallocated: ItemIndex::NONE,
                shelf: item.shelf,
                allocated: false,
                generation: 1,
                padding_width: 0,
                padding_height: 0,
                content_width: 0,
                content_height: 0,
                content_y_offset: 0,
                occupied_height: 0,
            });

            if item.prev.is_some() {
                self.items[item.prev.index()].next = gap_idx;
            }
            if item.prev_unallocated.is_some() {
                self.items[item.prev_unallocated.index()].next_unallocated = gap_idx;
            }
            let shelf = &mut self.shelves[selected_shelf.index()];
            if shelf.first_unallocated == selected_item {
                shelf.first_unallocated = gap_idx;
            }
            if shelf.first_item == selected_item {
                shelf.first_item = gap_idx;
            }
            self.items[selected_item.index()].prev = gap_idx;
            self.items[selected_item.index()].x = item_x;
            self.items[selected_item.index()].width -= gap;
            self.items[selected_item.index()].prev_unallocated = gap_idx;
        }

        if item.width - gap - width > ITEM_SPLIT_THRESHOLD {

            let new_item_idx = self.add_item(Item {
                x: item_x + width,
                width: item.width - gap - width,
                prev: selected_item,
                next: item.next,
                // In the common (no-gap) case the trailing item takes the selected
                // item's place in the unallocated list, including its back pointer.
                // When a leading gap exists it becomes the new predecessor, set below.
                prev_unallocated: if gap == 0 { item.prev_unallocated } else { ItemIndex::NONE },
                next_unallocated: item.next_unallocated,
                shelf: item.shelf,
                allocated: false,
                generation: 1,
                padding_width: 0,
                padding_height: 0,
                content_width: 0,
                content_height: 0,
                content_y_offset: 0,
                occupied_height: 0,
            });

            self.items[selected_item.index()].width = width;
            self.items[selected_item.index()].next = new_item_idx;

            if item.next.is_some() {
                self.items[item.next.index()].prev = new_item_idx;
            }

            // Splice the trailing free item into the "unallocated" list after
            // the leading gap (or in place of the selected item).
            let shelf = &mut self.shelves[selected_shelf.index()];
            if gap == 0 {
                if shelf.first_unallocated == selected_item {
                    shelf.first_unallocated = new_item_idx;
                }
                if item.prev_unallocated.is_some() {
                    self.items[item.prev_unallocated.index()].next_unallocated = new_item_idx;
                }
            } else {
                // gap -> new -> next_unallocated in the unallocated list.
                self.items[gap_idx.index()].next_unallocated = new_item_idx;
                self.items[new_item_idx.index()].prev_unallocated = gap_idx;
            }
            if item.next_unallocated.is_some() {
                self.items[item.next_unallocated.index()].prev_unallocated = new_item_idx;
            }
        } else {
            // Remove the item from the "unallocated" list.
            let shelf = &mut self.shelves[selected_shelf.index()];
            if gap == 0 {
                if shelf.first_unallocated == selected_item {
                    shelf.first_unallocated = item.next_unallocated;
                }
                if item.prev_unallocated.is_some() {
                    self.items[item.prev_unallocated.index()].next_unallocated = item.next_unallocated;
                }
                if item.next_unallocated.is_some() {
                    self.items[item.next_unallocated.index()].prev_unallocated = item.prev_unallocated;
                }
            } else {
                // The leading gap becomes the sole unallocated entry here.
                self.items[gap_idx.index()].next_unallocated = item.next_unallocated;
                if item.next_unallocated.is_some() {
                    self.items[item.next_unallocated.index()].prev_unallocated = gap_idx;
                }
            }

            width = item.width - gap;
        }

        self.items[selected_item.index()].allocated = true;
        self.items[selected_item.index()].padding_width = padding_x;
        self.items[selected_item.index()].padding_height = padding_y;
        self.items[selected_item.index()].content_width = content_w;
        self.items[selected_item.index()].content_height = content_h;
        // The shelf height already reserves room for the cross-axis offset.
        debug_assert!(content_y_offset + height <= shelf.height);
        self.items[selected_item.index()].content_y_offset = content_y_offset;
        self.items[selected_item.index()].occupied_height = height;
        let generation = self.items[selected_item.index()].generation;

        // Build both rectangles in internal coordinates first. The occupied
        // rectangle is shelf-aligned so it can never overlap the band another
        // item leaves at the top of the same shelf.
        let mut rectangle = Rectangle {
            min: point2(item_x as i32, shelf.y as i32),
            max: point2((item_x + width) as i32, (shelf.y + height) as i32),
        };

        // The content starts after the near-side guard band and the cross-axis
        // alignment offset and keeps the exact requested size. Any rounding
        // slack remains in the far-side guard band.
        let mut content_rectangle = Rectangle {
            min: point2(
                item_x as i32 + padding_x as i32,
                shelf.y as i32 + padding_y as i32 + content_y_offset as i32,
            ),
            max: point2(
                item_x as i32 + padding_x as i32 + content_w as i32,
                shelf.y as i32 + padding_y as i32 + content_y_offset as i32 + content_h as i32,
            ),
        };

        if self.flip_xy {
            core::mem::swap(&mut rectangle.min.x, &mut rectangle.min.y);
            core::mem::swap(&mut rectangle.max.x, &mut rectangle.max.y);
            core::mem::swap(&mut content_rectangle.min.x, &mut content_rectangle.min.y);
            core::mem::swap(&mut content_rectangle.max.x, &mut content_rectangle.max.y);
        }

        self.check();

        self.allocated_space += rectangle.area();

        Some(PaddedAllocation {
            id: AllocId::new(selected_item.0, generation),
            rectangle,
            content_rectangle,
        })
    }

    /// Deallocate a rectangle in the atlas.
    pub fn deallocate(&mut self, id: AllocId) {
        let item_idx = ItemIndex(id.index());

        let Item { mut prev, mut next, mut width, allocated, shelf, generation, .. } = self.items[item_idx.index()];
        assert!(allocated);
        assert_eq!(generation, id.generation(), "Invalid AllocId");

        // Reclaim the rectangle the item actually occupied.
        self.allocated_space -= self.item_occupied_area(item_idx);

        self.items[item_idx.index()].allocated = false;
        // Clear the per-tile metadata so that a recycled slot behaves like a
        // fresh free item.
        self.items[item_idx.index()].padding_width = 0;
        self.items[item_idx.index()].padding_height = 0;
        self.items[item_idx.index()].content_width = 0;
        self.items[item_idx.index()].content_height = 0;
        self.items[item_idx.index()].content_y_offset = 0;
        self.items[item_idx.index()].occupied_height = 0;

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

    /// Iterate over the allocations including their content rectangles.
    pub fn iter_padded(&self) -> PaddedIter {
        PaddedIter {
            atlas: self,
            idx: 0,
        }
    }

    fn next_padded(&self, idx: &mut usize) -> Option<PaddedAllocation> {
        if *idx >= self.items.len() {
            return None;
        }

        while !self.items[*idx].allocated {
            *idx += 1;
            if *idx >= self.items.len() {
                return None;
            }
        }

        let item = &self.items[*idx];
        let shelf = &self.shelves[item.shelf.index()];

        let mut rectangle = Rectangle {
            min: point2(
                item.x as i32,
                shelf.y as i32,
            ),
            max: point2(
                (item.x + item.width) as i32,
                (shelf.y + item.occupied_height) as i32,
            ),
        };

        let mut content_rectangle = Rectangle {
            min: point2(
                item.x as i32 + item.padding_width as i32,
                shelf.y as i32 + item.padding_height as i32 + item.content_y_offset as i32,
            ),
            max: point2(
                item.x as i32 + item.padding_width as i32 + item.content_width as i32,
                shelf.y as i32 + item.padding_height as i32 + item.content_y_offset as i32 + item.content_height as i32,
            ),
        };

        if self.flip_xy {
            core::mem::swap(&mut rectangle.min.x, &mut rectangle.min.y);
            core::mem::swap(&mut rectangle.max.x, &mut rectangle.max.y);
            core::mem::swap(&mut content_rectangle.min.x, &mut content_rectangle.min.y);
            core::mem::swap(&mut content_rectangle.max.x, &mut content_rectangle.max.y);
        }

        let alloc = PaddedAllocation {
            rectangle,
            content_rectangle,
            id: AllocId::new(*idx as u16, item.generation),
        };

        *idx += 1;

        Some(alloc)
    }

    /// Area of the rectangle actually occupied by an allocated item, in the
    /// caller's coordinate system (so independent of the internal axis flip).
    ///
    /// The occupied rectangle spans the full item width on the packing axis and
    /// the stored `occupied_height` on the cross axis, starting at the shelf
    /// origin.
    fn item_occupied_area(&self, idx: ItemIndex) -> i32 {
        let item = &self.items[idx.index()];
        let shelf = &self.shelves[item.shelf.index()];

        let mut min = point2(item.x as i32, shelf.y as i32);
        let mut max = point2(
            (item.x + item.width) as i32,
            (shelf.y + item.occupied_height) as i32,
        );

        if self.flip_xy {
            core::mem::swap(&mut min.x, &mut min.y);
            core::mem::swap(&mut max.x, &mut max.y);
        }

        Rectangle { min, max }.area()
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
        self.get_padded(id).rectangle
    }

    /// Returns the allocation info associated to the allocation ID, including its
    /// content rectangle.
    ///
    /// The id must correspond to an existing allocation in the atlas.
    ///
    /// The occupied [`PaddedAllocation::rectangle`] is identical to what
    /// [`AtlasAllocator::get`] returns. [`PaddedAllocation::content_rectangle`]
    /// is inset by the guard band requested at allocation time (it is equal to
    /// the occupied rectangle for unpadded allocations).
    pub fn get_padded(&self, id: AllocId) -> PaddedAllocation {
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
                (shelf.y + item.occupied_height) as i32,
            ),
        };

        // The content starts after the near-side guard band and the cross-axis
        // alignment offset and keeps the exact requested size. It is built in
        // internal coordinates and swapped alongside the occupied rectangle
        // below so that both end up in the caller's coordinate system.
        let mut content_rectangle = Rectangle {
            min: point2(
                item.x as i32 + item.padding_width as i32,
                shelf.y as i32 + item.padding_height as i32 + item.content_y_offset as i32,
            ),
            max: point2(
                item.x as i32 + item.padding_width as i32 + item.content_width as i32,
                shelf.y as i32 + item.padding_height as i32 + item.content_y_offset as i32 + item.content_height as i32,
            ),
        };

        if self.flip_xy {
            core::mem::swap(&mut rectangle.min.x, &mut rectangle.min.y);
            core::mem::swap(&mut rectangle.max.x, &mut rectangle.max.y);
            core::mem::swap(&mut content_rectangle.min.x, &mut content_rectangle.min.y);
            core::mem::swap(&mut content_rectangle.max.x, &mut content_rectangle.max.y);
        }

        PaddedAllocation {
            id,
            rectangle,
            content_rectangle,
        }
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
        self.atlas.next_padded(&mut self.idx).map(|alloc| alloc.as_allocation())
    }
}

/// Iterator over the allocations of an atlas, including their content rectangles.
pub struct PaddedIter<'l> {
    atlas: &'l AtlasAllocator,
    idx: usize,
}

impl<'l> Iterator for PaddedIter<'l> {
    type Item = PaddedAllocation;

    fn next(&mut self) -> Option<PaddedAllocation> {
        self.atlas.next_padded(&mut self.idx)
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

#[test]
fn padding_zero_matches_allocate() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    let plain = atlas.allocate(size2(40, 60)).unwrap();
    let padded = atlas.allocate_with_padding(size2(40, 60), Padding::ZERO).unwrap();

    // With zero padding the occupied rectangle is identical to a plain one.
    assert_eq!(padded.as_allocation().rectangle, padded.rectangle);
    assert_eq!(plain.rectangle.size(), padded.rectangle.size());
    // The content keeps the requested (aligned) size and starts at the origin.
    assert!(padded.content_rectangle.min == padded.rectangle.min);
    assert!(padded.content_rectangle.size().width >= 40);
    assert!(padded.content_rectangle.size().height >= 60);
    // Any rounding slack is pushed into the far-side band, never before the
    // content, so the content stays inside the occupied rectangle.
    assert!(padded.content_rectangle.max.x <= padded.rectangle.max.x);
    assert!(padded.content_rectangle.max.y <= padded.rectangle.max.y);

    assert_eq!(atlas.get(plain.id), plain.rectangle);
    assert_eq!(atlas.get_padded(padded.id).rectangle, padded.rectangle);
    assert_eq!(atlas.get_padded(padded.id).content_rectangle, padded.content_rectangle);
}

#[test]
fn padding_content_and_occupied_rectangles() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    let padding = Padding { width: 2, height: 3 };
    let alloc = atlas.allocate_with_padding(size2(100, 50), padding).unwrap();

    // The occupied rectangle contains the guard band on every side.
    let occupied = alloc.rectangle;
    let content = alloc.content_rectangle;

    // The near-side band is exactly the requested padding.
    assert_eq!(content.min.x - occupied.min.x, 2);
    assert_eq!(content.min.y - occupied.min.y, 3);
    // Every side has at least the requested band; rounding only enlarges the
    // far-side band.
    assert!(occupied.max.x - content.max.x >= 2);
    assert!(occupied.max.y - content.max.y >= 3);

    // The content keeps the requested (aligned) size.
    assert_eq!(content.size().width, 100);
    assert_eq!(content.size().height, 50);
    // The occupied rectangle is at least as large as content plus both bands.
    assert!(occupied.size().width >= 100 + 2 * 2);
    assert!(occupied.size().height >= 50 + 2 * 3);

    // Round-trip through get/get_padded.
    assert_eq!(atlas.get(alloc.id), occupied);
    let fetched = atlas.get_padded(alloc.id);
    assert_eq!(fetched.rectangle, occupied);
    assert_eq!(fetched.content_rectangle, content);
}

#[test]
fn padding_guarantees_guard_band_between_tiles() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    let padding = Padding::uniform(2);
    let a = atlas.allocate_with_padding(size2(64, 64), padding).unwrap();
    let b = atlas.allocate_with_padding(size2(64, 64), padding).unwrap();

    // Both tiles land on the same shelf, next to each other.
    assert_eq!(a.rectangle.min.y, b.rectangle.min.y);

    // At least the full padding band (2 texels on each facing side) separates
    // the two contents.
    assert!(b.content_rectangle.min.x - a.content_rectangle.max.x >= 4);

    // The occupied rectangles tile without overlapping.
    assert_eq!(b.rectangle.min.x, a.rectangle.max.x);

    // No occupied rectangle ever leaves the atlas.
    for alloc in atlas.iter_padded() {
        assert!(alloc.rectangle.min.x >= 0);
        assert!(alloc.rectangle.min.y >= 0);
        assert!(alloc.rectangle.max.x <= 1000);
        assert!(alloc.rectangle.max.y <= 1000);
    }
}

#[test]
fn padding_mixed_with_plain_allocations() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    let plain = atlas.allocate(size2(40, 40)).unwrap();
    let padded = atlas.allocate_with_padding(size2(40, 40), Padding::uniform(2)).unwrap();
    let plain2 = atlas.allocate(size2(40, 40)).unwrap();

    let all: Vec<_> = atlas.iter_padded().collect();
    assert_eq!(all.len(), 3);

    // The plain tiles report a content rectangle that starts at the occupied
    // origin (no near-side band) and stays within it.
    for id in [plain.id, plain2.id] {
        let p = atlas.get_padded(id);
        assert_eq!(p.content_rectangle.min, p.rectangle.min);
        assert!(p.content_rectangle.max.x <= p.rectangle.max.x);
        assert!(p.content_rectangle.max.y <= p.rectangle.max.y);
    }

    // The padded tile keeps an inset content rectangle.
    assert!(padded.content_rectangle.min.x > padded.rectangle.min.x);

    // Occupied rectangles never overlap.
    for i in 0..all.len() {
        for j in (i + 1)..all.len() {
            assert!(!all[i].rectangle.intersects(&all[j].rectangle));
        }
    }
}

#[test]
fn padding_reclaims_full_occupied_range() {
    let mut atlas = AtlasAllocator::new(size2(1000, 1000));

    let padded = atlas.allocate_with_padding(size2(40, 40), Padding::uniform(4)).unwrap();
    let occupied_before = atlas.allocated_space();
    assert_eq!(occupied_before, padded.rectangle.area());

    atlas.deallocate(padded.id);
    assert_eq!(atlas.allocated_space(), 0);
    assert!(atlas.is_empty());

    // A plain allocation of the same occupied width can reuse the reclaimed slot.
    let reused = atlas.allocate(padded.rectangle.size()).unwrap();
    assert_eq!(reused.rectangle, padded.rectangle);
    atlas.deallocate(reused.id);
    assert!(atlas.is_empty());
}

#[test]
fn padding_failure_leaves_atlas_untouched() {
    let mut atlas = AtlasAllocator::new(size2(100, 100));

    let keep = atlas.allocate(size2(50, 100)).unwrap();
    let free_before = atlas.free_space();

    // The content alone fits in the remaining 50px column, but with the guard
    // band it does not. This must fail without mutating anything.
    let result = atlas.allocate_with_padding(size2(40, 40), Padding::uniform(8));
    assert!(result.is_none());

    assert_eq!(atlas.free_space(), free_before);
    assert_eq!(atlas.get(keep.id), keep.rectangle);

    // The remaining space is still usable by an unpadded allocation.
    let another = atlas.allocate(size2(40, 40));
    assert!(another.is_some());
}

#[test]
fn padding_gap_failure_leaves_atlas_untouched() {
    // A stride large enough that the alignment gap is significant.
    let options = AllocatorOptions {
        alignment: size2(16, 1),
        vertical_shelves: false,
        num_columns: 1,
    };
    let mut atlas = AtlasAllocator::with_options(size2(64, 32), &options);

    // Fill the first shelf's height and take most of its width, leaving a narrow
    // free item at x=48 with no room for another shelf.
    let keep = atlas.allocate(size2(48, 32)).unwrap();
    let free_before = atlas.free_space();

    // The occupied rectangle (content 8 + 2*2 padding = 12) fits the 16px
    // remainder on its own, but the free item starts at x=48: with a 2px
    // padding the content would land at x=50, which is not a multiple of the
    // 16px stride, requiring a 14px gap that no longer leaves room. The late
    // failure must not carve the gap or mutate any list.
    let result = atlas.allocate_with_padding(size2(8, 8), Padding { width: 2, height: 0 });
    assert!(result.is_none());

    assert_eq!(atlas.free_space(), free_before);
    assert_eq!(atlas.get(keep.id), keep.rectangle);
    assert!(!atlas.is_empty());
}

#[test]
fn padding_does_not_cross_column_or_atlas_bounds() {
    let options = AllocatorOptions {
        alignment: size2(1, 1),
        vertical_shelves: false,
        num_columns: 2,
    };
    let mut atlas = AtlasAllocator::with_options(size2(100, 100), &options);
    // Each column is 50px wide.
    let padding = Padding::uniform(4);

    for _ in 0..6 {
        let alloc = atlas.allocate_with_padding(size2(30, 10), padding);
        if let Some(alloc) = alloc {
            // The whole occupied rectangle must stay inside the atlas.
            assert!(alloc.rectangle.max.x <= 100);
            assert!(alloc.rectangle.max.y <= 100);
            // And the requested guard band must exist on every side.
            assert!(alloc.content_rectangle.min.x - alloc.rectangle.min.x >= 4);
            assert!(alloc.content_rectangle.min.y - alloc.rectangle.min.y >= 4);
            assert!(alloc.rectangle.max.x - alloc.content_rectangle.max.x >= 4);
            assert!(alloc.rectangle.max.y - alloc.content_rectangle.max.y >= 4);
        }
    }

    // A tile whose occupied width exceeds the 50px column cannot be allocated.
    assert!(atlas.allocate_with_padding(size2(46, 10), padding).is_none());
}

#[test]
fn padding_content_origin_aligned_per_axis() {
    // Different horizontal and vertical strides.
    let options = AllocatorOptions {
        alignment: size2(4, 8),
        vertical_shelves: false,
        num_columns: 1,
    };
    let mut atlas = AtlasAllocator::with_options(size2(1000, 1000), &options);

    let padding = Padding { width: 3, height: 5 };
    let alloc = atlas.allocate_with_padding(size2(30, 30), padding).unwrap();

    let c = alloc.content_rectangle;
    assert_eq!(c.min.x % 4, 0, "content x origin must be a multiple of the x stride");
    assert_eq!(c.min.y % 8, 0, "content y origin must be a multiple of the y stride");
}

#[test]
fn padding_vertical_shelves() {
    let options = AllocatorOptions {
        alignment: size2(4, 8),
        vertical_shelves: true,
        num_columns: 2,
    };
    let mut atlas = AtlasAllocator::with_options(size2(128, 256), &options);

    let padding = Padding { width: 2, height: 3 };
    let a = atlas.allocate_with_padding(size2(32, 16), padding).unwrap();
    let b = atlas.allocate_with_padding(size2(16, 32), padding).unwrap();

    for alloc in [a, b] {
        let c = alloc.content_rectangle;
        // Caller coordinates: x aligned to width stride, y to height stride.
        assert_eq!(c.min.x % 4, 0);
        assert_eq!(c.min.y % 8, 0);

        // Every side keeps at least the requested guard band in caller
        // coordinates; aligning the content origin to the stride may enlarge
        // the near-side band.
        assert!(c.min.x - alloc.rectangle.min.x >= 2);
        assert!(c.min.y - alloc.rectangle.min.y >= 3);
        assert!(alloc.rectangle.max.x - c.max.x >= 2);
        assert!(alloc.rectangle.max.y - c.max.y >= 3);

        // Stays inside the atlas (whose public size is 128x256).
        assert!(alloc.rectangle.max.x <= 128);
        assert!(alloc.rectangle.max.y <= 256);
    }

    assert!(!a.rectangle.intersects(&b.rectangle));

    // get_padded agrees with the returned value under coordinate flipping.
    assert_eq!(atlas.get_padded(a.id).content_rectangle, a.content_rectangle);
    assert_eq!(atlas.get_padded(b.id).rectangle, b.rectangle);

    atlas.deallocate(a.id);
    atlas.deallocate(b.id);
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
fn padding_stress_mix_and_reuse() {
    let mut atlas = AtlasAllocator::with_options(
        size2(512, 512),
        &AllocatorOptions {
            alignment: size2(4, 4),
            vertical_shelves: false,
            num_columns: 2,
        },
    );

    let mut live = Vec::new();
    let sizes = [
        (size2(8, 8), Padding::uniform(1)),
        (size2(16, 24), Padding { width: 2, height: 1 }),
        (size2(40, 12), Padding::ZERO),
        (size2(33, 17), Padding::uniform(3)),
        (size2(64, 64), Padding { width: 1, height: 4 }),
    ];

    for round in 0..40 {
        for (i, (size, padding)) in sizes.iter().enumerate() {
            if let Some(alloc) = atlas.allocate_with_padding(*size, *padding) {
                // Structural invariants on every successful allocation.
                assert_eq!(
                    alloc.content_rectangle.min.x % 4, 0,
                    "round {round} item {i}: x origin not aligned"
                );
                assert_eq!(alloc.content_rectangle.min.y % 4, 0);
                assert!(alloc.rectangle.max.x <= 512);
                assert!(alloc.rectangle.max.y <= 512);
                live.push(alloc);
            }
        }

        // Deallocate roughly half of the live tiles.
        let mut k = 0;
        live.retain(|alloc| {
            k += 1;
            if k % 2 == 0 {
                atlas.deallocate(alloc.id);
                false
            } else {
                true
            }
        });
    }

    // No two occupied rectangles may overlap.
    for i in 0..live.len() {
        for j in (i + 1)..live.len() {
            assert!(!live[i].rectangle.intersects(&live[j].rectangle));
        }
    }

    // Tear everything down and confirm full reclamation.
    for alloc in live.drain(..) {
        assert_eq!(atlas.get_padded(alloc.id).id, alloc.id);
        atlas.deallocate(alloc.id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}
