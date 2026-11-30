//! Helpers shared by the atlas allocator integration tests.

#![allow(dead_code)]

use etagere::{AllocId, AllocatorOptions, Rectangle, Size, size2};

/// A small deterministic pseudo-random generator so the fuzzing tests do not
/// depend on external crates or on `std`.
pub struct Lcg(pub u64);

impl Lcg {
    pub fn new(seed: u64) -> Self {
        Lcg(seed | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    pub fn range(&mut self, lo: i32, hi: i32) -> i32 {
        debug_assert!(hi > lo);
        lo + (self.next_u64() % (hi - lo) as u64) as i32
    }
}

/// True if `a` and `b` share at least one texel (touching edges is fine).
pub fn overlaps(a: Rectangle, b: Rectangle) -> bool {
    a.min.x < b.max.x && b.min.x < a.max.x && a.min.y < b.max.y && b.min.y < a.max.y
}

/// True if `b` is `a` with its x and y axes swapped.
pub fn is_transpose_of(a: Rectangle, b: Rectangle) -> bool {
    a.min.x == b.min.y
        && a.min.y == b.min.x
        && a.max.x == b.max.y
        && a.max.y == b.max.x
}

/// True if the rectangle lies within `[0, size)`.
pub fn is_within(r: Rectangle, size: Size) -> bool {
    r.min.x >= 0 && r.min.y >= 0 && r.max.x <= size.width && r.max.y <= size.height
}

/// True if the rectangle has a positive area.
pub fn is_non_empty(r: Rectangle) -> bool {
    r.max.x > r.min.x && r.max.y > r.min.y
}

/// True if the rectangle's origin sits on the stride grid.
pub fn is_aligned(r: Rectangle, stride: Size) -> bool {
    r.min.x % stride.width == 0 && r.min.y % stride.height == 0
}

/// The options that describe the same geometry as `options`, with the atlas and
/// every glyph transposed (x and y swapped, shelves flipped).
pub fn transposed(options: AllocatorOptions) -> AllocatorOptions {
    AllocatorOptions {
        alignment: size2(options.alignment.height, options.alignment.width),
        vertical_shelves: !options.vertical_shelves,
        num_columns: options.num_columns,
    }
}

pub fn transposed_size(size: Size) -> Size {
    size2(size.height, size.width)
}

/// The minimal surface shared by both allocators, enough to drive a workload
/// and observe the rectangles a caller would upload to.
pub trait AllocDealloc {
    fn alloc(&mut self, size: Size) -> Option<(AllocId, Rectangle)>;
    fn dealloc(&mut self, id: AllocId);
}

impl AllocDealloc for etagere::AtlasAllocator {
    fn alloc(&mut self, size: Size) -> Option<(AllocId, Rectangle)> {
        self.allocate(size).map(|a| (a.id, a.rectangle))
    }

    fn dealloc(&mut self, id: AllocId) {
        self.deallocate(id);
    }
}

impl AllocDealloc for etagere::BucketedAtlasAllocator {
    fn alloc(&mut self, size: Size) -> Option<(AllocId, Rectangle)> {
        self.allocate(size).map(|a| (a.id, a.rectangle))
    }

    fn dealloc(&mut self, id: AllocId) {
        self.deallocate(id);
    }
}
