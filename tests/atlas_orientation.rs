//! Integration tests for the atlas allocators that focus on *where* allocations
//! end up when the atlas is split into columns and when glyphs are transposed
//! for vertical (rotated) text.
//!
//! The tests only rely on the public API that a caller uploading glyphs cares
//! about: the rectangle returned by `allocate`, the rectangle reported by
//! `get`/`iter`, and the guarantee that those describe the same, non
//! overlapping, in-bounds region that has not been handed out twice.

mod common;

use common::*;
use etagere::{
    AllocId, AllocatorOptions, AtlasAllocator, BucketedAtlasAllocator, Rectangle, Size, point2,
    size2,
};

/// A recorder that keeps every live allocation so that tests can assert that
/// allocations never overlap and deallocations are mirrored correctly.
struct Live {
    allocs: Vec<(AllocId, Rectangle)>,
}

impl Live {
    fn new() -> Self {
        Live { allocs: Vec::new() }
    }

    fn push(&mut self, id: AllocId, rectangle: Rectangle) {
        assert!(
            is_non_empty(rectangle),
            "allocator returned an empty rectangle: {:?}",
            rectangle
        );
        for (other_id, other) in &self.allocs {
            assert!(
                !overlaps(*other, rectangle),
                "allocation {:?} overlaps live allocation {:?}",
                rectangle,
                other_id.serialize()
            );
        }
        self.allocs.push((id, rectangle));
    }

    fn rectangles(&self) -> impl Iterator<Item = Rectangle> + '_ {
        self.allocs.iter().map(|(_, r)| *r)
    }
}

fn assert_all_views_agree(atlas: &AtlasAllocator, live: &Live) {
    let mut from_iter: Vec<(u32, Rectangle)> =
        atlas.iter().map(|a| (a.id.serialize(), a.rectangle)).collect();
    from_iter.sort_by_key(|(id, _)| *id);

    let mut expected: Vec<(u32, Rectangle)> = live
        .allocs
        .iter()
        .map(|(id, r)| (id.serialize(), *r))
        .collect();
    expected.sort_by_key(|(id, _)| *id);

    assert_eq!(
        from_iter, expected,
        "iter() does not match the rectangles returned by allocate()"
    );

    for (id, rectangle) in &expected {
        let id = AllocId::deserialize(*id);
        assert_eq!(
            atlas.get(id),
            *rectangle,
            "get() does not match the rectangle returned by allocate()"
        );
    }
}

// ---------------------------------------------------------------------------
// 1. Non-square glyphs in later columns and reclaimed slots.
// ---------------------------------------------------------------------------

#[test]
fn atlas_non_square_in_later_columns_and_reclaimed_slots() {
    // 192 wide split into 3 columns of 64, 96 tall. Stride (4, 8) so that a
    // 56x16 glyph is rounded to 56x16 and every origin stays on the grid.
    let options = AllocatorOptions {
        alignment: size2(4, 8),
        vertical_shelves: false,
        num_columns: 3,
    };
    let mut atlas = AtlasAllocator::with_options(size2(192, 96), &options);
    let mut live = Live::new();

    // Fill column 0 (six 64x16 shelves), then move into column 1.
    let mut ids = Vec::new();
    for _ in 0..8 {
        let a = atlas.allocate(size2(56, 16)).unwrap();
        assert!(is_aligned(a.rectangle, options.alignment));
        assert!(is_within(a.rectangle, atlas.size()));
        assert_eq!(atlas.get(a.id), a.rectangle);
        live.push(a.id, a.rectangle);
        ids.push(a.id);
    }

    // The first six allocations fill the first column, the next ones spill
    // into the second column.
    assert_eq!(ids.len(), 8);
    let col_of = |r: Rectangle| r.min.x / 64;
    assert!(live.rectangles().take(6).all(|r| col_of(r) == 0));
    assert!(live.rectangles().skip(6).all(|r| col_of(r) == 1));

    // Free the first three shelves of column 0 and allocate a glyph spanning
    // two of them. It must be placed inside the reclaimed region of column 0,
    // not in a fresh column.
    atlas.deallocate(ids[0]);
    atlas.deallocate(ids[1]);
    atlas.deallocate(ids[2]);
    live.allocs.retain(|(id, _)| *id != ids[0] && *id != ids[1] && *id != ids[2]);

    let tall = atlas.allocate(size2(56, 40)).unwrap();
    assert_eq!(tall.rectangle, Rectangle::new(point2(0, 0), point2(64, 48)));
    assert_eq!(atlas.get(tall.id), tall.rectangle);
    assert!(is_aligned(tall.rectangle, options.alignment));

    // Every column-0 glyph that remains live sits below the reclaimed block.
    for r in live.rectangles() {
        if col_of(r) == 0 {
            assert!(r.min.y >= 48, "live {:?} collides with reclaimed block", r);
        }
    }

    live.push(tall.id, tall.rectangle);
    assert_all_views_agree(&atlas, &live);

    // Releasing everything makes the atlas empty again and the reclaimed block
    // available to a full-height allocation.
    atlas.deallocate(tall.id);
    for id in &ids[3..] {
        atlas.deallocate(*id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);

    let full = atlas.allocate(size2(64, 96)).unwrap();
    assert_eq!(full.rectangle, Rectangle::new(point2(0, 0), point2(64, 96)));
}

#[test]
fn bucketed_non_square_in_later_columns_and_reclaimed_slots() {
    let options = AllocatorOptions {
        alignment: size2(4, 8),
        vertical_shelves: false,
        num_columns: 3,
    };
    let mut atlas = BucketedAtlasAllocator::with_options(size2(192, 96), &options);
    let mut live = Live::new();

    let mut ids = Vec::new();
    for _ in 0..8 {
        let a = atlas.allocate(size2(56, 16)).unwrap();
        assert!(is_aligned(a.rectangle, options.alignment));
        assert!(is_within(a.rectangle, atlas.size()));
        live.push(a.id, a.rectangle);
        ids.push(a.id);
    }

    // Six shelves in the first column; the last two glyphs land in column 1.
    let col_of = |r: Rectangle| r.min.x / 64;
    assert_eq!(col_of(live.allocs[0].1), 0);
    assert_eq!(col_of(live.allocs[5].1), 0);
    assert_eq!(col_of(live.allocs[6].1), 1);
    assert_eq!(col_of(live.allocs[7].1), 1);

    // Reclaim two full buckets of column 0 (all their items must be freed).
    atlas.deallocate(ids[0]);
    atlas.deallocate(ids[1]);
    live.allocs.retain(|(id, _)| *id != ids[0] && *id != ids[1]);

    // The next allocation of the same shape can reuse a reclaimed column-0
    // bucket without growing the atlas.
    let reused = atlas.allocate(size2(56, 16)).unwrap();
    assert!(is_aligned(reused.rectangle, options.alignment));
    assert_eq!(reused.rectangle.min.x, 0);
    assert_eq!(reused.rectangle.size(), size2(56, 16));
    live.push(reused.id, reused.rectangle);

    // Free everything and check the allocator returns to its initial state.
    atlas.deallocate(reused.id);
    for id in &ids[2..] {
        atlas.deallocate(*id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

// ---------------------------------------------------------------------------
// 2. Transposing atlas and glyphs keeps horizontal and vertical layouts
//    interchangeable, including the rounding left at the end of a column.
// ---------------------------------------------------------------------------

/// Drive `AtlasAllocator` in the horizontal orientation and its transposed
/// vertical counterpart with the transposed glyphs, checking that both accept
/// exactly the same allocation sequence and place each glyph in the transposed
/// rectangle.
#[test]
fn atlas_transposition_matches_for_allocation_and_deallocation() {
    // Column width is 80 (160 / 2) while the atlas is 128 tall, and the
    // stacking stride (12) is not a divisor of the 8/16/32 shelf heights. Both
    // facts matter: the wrong fit axis rejects glyphs that should fit, and the
    // unrounded shelf height leaves unaligned origins.
    let size = size2(160, 128);
    let options = AllocatorOptions {
        alignment: size2(4, 12),
        vertical_shelves: false,
        num_columns: 2,
    };
    let mut horizontal = AtlasAllocator::with_options(size, &options);
    let mut vertical =
        AtlasAllocator::with_options(transposed_size(size), &transposed(options));

    let mut rng = Lcg::new(0xA5A5_1234);
    let mut live: Vec<(AllocId, AllocId)> = Vec::new();

    for step in 0..120 {
        if !live.is_empty() && rng.next_u64() % 3 == 0 {
            let i = (rng.next_u64() as usize) % live.len();
            let (h, v) = live.swap_remove(i);
            horizontal.deallocate(h);
            vertical.deallocate(v);
            continue;
        }

        // Wide glyphs fit inside a column; tall glyphs exceed the column width
        // but not the atlas height, which is where the two orientations could
        // disagree if the fit check used the wrong axis.
        let glyph: Size = if rng.next_u64() % 2 == 0 {
            size2(rng.range(8, 76), rng.range(8, 36))
        } else {
            size2(rng.range(8, 36), rng.range(84, 124))
        };
        let transposed_glyph = transposed_size(glyph);

        let h = horizontal.allocate(glyph);
        let v = vertical.allocate(transposed_glyph);

        match (h, v) {
            (None, None) => {}
            (Some(h), Some(v)) => {
                assert!(
                    is_transpose_of(h.rectangle, v.rectangle),
                    "step {}: horizontal {:?} and vertical {:?} are not transposes (glyph {:?})",
                    step,
                    h.rectangle,
                    v.rectangle,
                    glyph
                );
                assert!(
                    is_aligned(h.rectangle, options.alignment),
                    "step {}: horizontal origin not aligned: {:?}",
                    step,
                    h.rectangle
                );
                assert!(
                    is_aligned(v.rectangle, transposed(options).alignment),
                    "step {}: vertical origin not aligned: {:?}",
                    step,
                    v.rectangle
                );
                assert!(is_within(h.rectangle, size));
                assert!(is_within(v.rectangle, transposed_size(size)));
                assert_eq!(horizontal.get(h.id), h.rectangle);
                assert_eq!(vertical.get(v.id), v.rectangle);
                live.push((h.id, v.id));
            }
            (h, v) => panic!(
                "step {}: capacity differs, horizontal={:?} vertical={:?}",
                step,
                h.map(|a| a.rectangle),
                v.map(|a| a.rectangle)
            ),
        }
    }
}

/// Same as above for the bucketed allocator, which also has to keep its
/// multi-column and bucket strides consistent under transposition.
#[test]
fn bucketed_transposition_matches_for_allocation_and_deallocation() {
    // A 12-texel stacking stride (the shelf height buckets are 8/16/32) plus a
    // column width (100) that exceeds the atlas height (64): the vertical
    // allocation must still be rejected exactly when the horizontal one is.
    let size = size2(200, 64);
    let options = AllocatorOptions {
        alignment: size2(8, 12),
        vertical_shelves: false,
        num_columns: 2,
    };
    let mut horizontal = BucketedAtlasAllocator::with_options(size, &options);
    let mut vertical =
        BucketedAtlasAllocator::with_options(transposed_size(size), &transposed(options));

    let mut rng = Lcg::new(0x0BAD_F00D);
    let mut live: Vec<(AllocId, AllocId)> = Vec::new();

    for step in 0..120 {
        if !live.is_empty() && rng.next_u64() % 4 == 0 {
            let i = (rng.next_u64() as usize) % live.len();
            let (h, v) = live.swap_remove(i);
            horizontal.deallocate(h);
            vertical.deallocate(v);
            continue;
        }

        let glyph: Size = if rng.next_u64() % 2 == 0 {
            size2(rng.range(8, 96), rng.range(8, 36))
        } else {
            size2(rng.range(8, 36), rng.range(36, 60))
        };
        let transposed_glyph = transposed_size(glyph);

        let h = horizontal.allocate(glyph);
        let v = vertical.allocate(transposed_glyph);

        match (h, v) {
            (None, None) => {}
            (Some(h), Some(v)) => {
                assert!(
                    is_transpose_of(h.rectangle, v.rectangle),
                    "step {}: horizontal {:?} and vertical {:?} are not transposes (glyph {:?})",
                    step,
                    h.rectangle,
                    v.rectangle,
                    glyph
                );
                assert!(
                    is_aligned(h.rectangle, options.alignment),
                    "step {}: horizontal origin not aligned: {:?}",
                    step,
                    h.rectangle
                );
                assert!(
                    is_aligned(v.rectangle, transposed(options).alignment),
                    "step {}: vertical origin not aligned: {:?}",
                    step,
                    v.rectangle
                );
                live.push((h.id, v.id));
            }
            (h, v) => panic!(
                "step {}: capacity differs, horizontal={:?} vertical={:?}",
                step,
                h.map(|a| a.rectangle),
                v.map(|a| a.rectangle)
            ),
        }
    }
}

/// A stride that does not evenly divide the shelf buckets must not let the
/// slack at the end of a column produce overlapping or out-of-bounds tiles.
#[test]
fn bucketed_column_slack_never_overlaps() {
    // 5 columns of 50 px with a 3 px stride: 50 is not a multiple of 3, so the
    // shelf height rounding has to keep every column base aligned while the
    // last few pixels of a column are unusable.
    let options = AllocatorOptions {
        alignment: size2(3, 7),
        vertical_shelves: false,
        num_columns: 5,
    };
    let mut atlas = BucketedAtlasAllocator::with_options(size2(250, 101), &options);

    let mut rng = Lcg::new(0xFEED_5EED);
    let mut live: Vec<(AllocId, Rectangle)> = Vec::new();

    for _ in 0..200 {
        if !live.is_empty() && rng.next_u64() % 3 == 0 {
            let i = (rng.next_u64() as usize) % live.len();
            let (id, _) = live.swap_remove(i);
            atlas.deallocate(id);
            continue;
        }

        let glyph = size2(rng.range(3, 60), rng.range(7, 30));
        if let Some(a) = atlas.allocate(glyph) {
            assert!(
                is_aligned(a.rectangle, options.alignment),
                "unaligned origin: {:?} (stride {:?})",
                a.rectangle,
                options.alignment
            );
            assert!(
                is_within(a.rectangle, size2(250, 101)),
                "out of bounds: {:?}",
                a.rectangle
            );
            for (_, other) in &live {
                assert!(
                    !overlaps(*other, a.rectangle),
                    "{:?} overlaps live {:?}",
                    a.rectangle,
                    other
                );
            }
            live.push((a.id, a.rectangle));
        }
    }
}

// ---------------------------------------------------------------------------
// Orientation-specific regressions.
// ---------------------------------------------------------------------------

/// Fill several vertical columns with non-square glyphs (taller than wide, as
/// rotated text produces), spill into the later columns and then reclaim the
/// first slots of the first column. A same-sized glyph must reuse the reclaimed
/// slot, stay in the first column and keep its origin on the stride grid.
#[test]
fn atlas_vertical_non_square_in_later_columns_and_reclaimed_slots() {
    // Caller sees 96x192: 3 internal columns of 64 and an internal height of 96.
    let options = AllocatorOptions {
        alignment: size2(8, 4),
        vertical_shelves: true,
        num_columns: 3,
    };
    let mut atlas = AtlasAllocator::with_options(size2(96, 192), &options);
    let mut live = Live::new();

    let mut ids = Vec::new();
    for _ in 0..8 {
        let a = atlas.allocate(size2(16, 64)).unwrap();
        assert!(is_aligned(a.rectangle, options.alignment));
        assert!(is_within(a.rectangle, atlas.size()));
        assert_eq!(atlas.get(a.id), a.rectangle);
        live.push(a.id, a.rectangle);
        ids.push(a.id);
    }

    // Vertical shelves fill the first internal column (the left-most strip of
    // 16 px along y) before moving to the next column along x.
    let initial: Vec<Rectangle> = live.rectangles().collect();
    assert_eq!(
        initial[0..6],
        [
            Rectangle::new(point2(0, 0), point2(16, 64)),
            Rectangle::new(point2(16, 0), point2(32, 64)),
            Rectangle::new(point2(32, 0), point2(48, 64)),
            Rectangle::new(point2(48, 0), point2(64, 64)),
            Rectangle::new(point2(64, 0), point2(80, 64)),
            Rectangle::new(point2(80, 0), point2(96, 64)),
        ]
    );

    // Reclaim two adjacent slots and place a same-sized glyph: it must land in
    // the reclaimed area of the first column.
    atlas.deallocate(ids[0]);
    atlas.deallocate(ids[1]);
    live.allocs.retain(|(id, _)| *id != ids[0] && *id != ids[1]);

    let reused = atlas.allocate(size2(16, 64)).unwrap();
    assert_eq!(reused.rectangle, Rectangle::new(point2(0, 0), point2(16, 64)));
    assert!(is_aligned(reused.rectangle, options.alignment));
    live.push(reused.id, reused.rectangle);
    assert_all_views_agree(&atlas, &live);

    // A wider glyph spanning both reclaimed slots also has to keep its origin
    // on the stride grid and stay inside the atlas.
    let wide = atlas.allocate(size2(40, 64)).unwrap();
    assert!(is_aligned(wide.rectangle, options.alignment));
    assert!(is_within(wide.rectangle, atlas.size()));
    live.push(wide.id, wide.rectangle);
    assert_all_views_agree(&atlas, &live);

    atlas.deallocate(wide.id);
    atlas.deallocate(reused.id);
    for id in &ids[2..] {
        atlas.deallocate(*id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

/// Vertical shelves with a non-square stride used to place glyphs at origins
/// that were not multiples of the vertical stride.
#[test]
fn bucketed_vertical_glyphs_are_aligned() {
    let options = AllocatorOptions {
        alignment: size2(4, 8),
        vertical_shelves: true,
        num_columns: 4,
    };
    let mut atlas = BucketedAtlasAllocator::with_options(size2(64, 160), &options);

    for _ in 0..80 {
        if let Some(a) = atlas.allocate(size2(4, 4)) {
            assert!(
                is_aligned(a.rectangle, options.alignment),
                "vertical allocation is not aligned: {:?}",
                a.rectangle
            );
            assert!(is_within(a.rectangle, atlas.size()));
        }
    }
}

/// The fit check must compare the glyph against the shelf axes after the
/// `flip_xy` conversion. It used to compare the caller's width against the
/// internal column width, which rejected glyphs that are in fact tall enough to
/// fill a column and let others through that should not fit.
#[test]
fn bucketed_vertical_fit_check_uses_shelf_axes() {
    let options = AllocatorOptions {
        alignment: size2(1, 1),
        vertical_shelves: true,
        num_columns: 2,
    };
    // Caller sees 40x60: two internal columns of 30 each and an internal
    // (transposed) height of 40.
    let fits = |glyph: Size| {
        let mut atlas = BucketedAtlasAllocator::with_options(size2(40, 60), &options);
        atlas.allocate(glyph).map(|a| a.rectangle)
    };

    // Exactly as wide as the atlas and as tall as a column: it must fit.
    let a = fits(size2(40, 30)).expect("glyph spanning a full column must fit");
    assert!(is_within(a, size2(40, 60)));
    assert_eq!(a.max.x, 40);

    // One texel too wide or too tall in either direction: it must not.
    assert!(fits(size2(41, 30)).is_none());
    assert!(fits(size2(40, 31)).is_none());
}
