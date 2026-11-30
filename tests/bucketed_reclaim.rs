//! Integration tests for space reclamation in the bucketed atlas allocator.
//!
//! The atlas is split into columns, each column is a stack of shelves (strips) and a
//! shelf can hold several still-live buckets/items. Empty shelves are only reclaimed
//! when they are the last shelves of the atlas, so the interesting path is the
//! coalescing of vertically adjacent empty shelves inside one column, which must:
//!
//!  - ignore shelves that still contain live items, even if the accumulated free
//!    area is large enough for the requested rectangle,
//!  - never merge shelves across a column boundary,
//!  - and leave the live tiles where they are.

use etagere::*;

fn rectangle(x: i32, y: i32, width: i32, height: i32) -> Rectangle {
    Rectangle::new(point2(x, y), point2(x + width, y + height))
}

fn overlaps(a: Rectangle, b: Rectangle) -> bool {
    a.min.x < b.max.x && b.min.x < a.max.x && a.min.y < b.max.y && b.min.y < a.max.y
}

fn assert_disjoint(alloc: Rectangle, others: &[Rectangle]) {
    for other in others {
        assert!(
            !overlaps(alloc, *other),
            "{:?} overlaps live rectangle {:?}",
            alloc,
            other
        );
    }
}

fn in_column(rect: Rectangle, column: i32, column_width: i32) -> bool {
    rect.min.x >= column * column_width && rect.max.x <= (column + 1) * column_width
}

fn two_columns() -> BucketedAtlasAllocator {
    BucketedAtlasAllocator::with_options(
        size2(256, 256),
        &AllocatorOptions {
            num_columns: 2,
            ..DEFAULT_OPTIONS
        },
    )
}

/// Several items are released in an interleaved order. Even though the accumulated
/// free area would be enough for a tall rectangle, the shelves that still contain
/// live tiles cannot take part in the merge. Once the last tile of the blocking
/// shelf is released, the two adjacent empty shelves of that column are coalesced
/// and the tall rectangle fits without moving any of the surviving tiles.
#[test]
fn occupied_shelf_blocks_coalescing_until_last_item_is_freed() {
    let mut atlas = two_columns();

    // Column 0: [A | B1 B2 | C | D], column 1: [E | F1 F2 | G | H].
    // Each shelf is 64px tall, so a shelf is a strip that can hold one 128px wide
    // item or two 64px wide items.
    let a = atlas.allocate(size2(128, 64)).unwrap();
    let b1 = atlas.allocate(size2(64, 64)).unwrap();
    let b2 = atlas.allocate(size2(64, 64)).unwrap();
    let c = atlas.allocate(size2(128, 64)).unwrap();
    let d = atlas.allocate(size2(128, 64)).unwrap();
    let e = atlas.allocate(size2(128, 64)).unwrap();
    let f1 = atlas.allocate(size2(64, 64)).unwrap();
    let f2 = atlas.allocate(size2(64, 64)).unwrap();
    let g = atlas.allocate(size2(128, 64)).unwrap();
    let h = atlas.allocate(size2(128, 64)).unwrap();

    // B1 and B2 share the same shelf (the second strip of column 0): a single shelf
    // can hold more than one live item.
    assert_eq!(b1.rectangle.min.y, 64);
    assert_eq!(b2.rectangle.min.y, 64);
    let (left, right) = if b1.rectangle.min.x < b2.rectangle.min.x {
        (b1.rectangle, b2.rectangle)
    } else {
        (b2.rectangle, b1.rectangle)
    };
    assert_eq!(left, rectangle(0, 64, 64, 64));
    assert_eq!(right, rectangle(64, 64, 64, 64));

    // Snapshot the tiles that must survive untouched.
    let live = [d.rectangle, f2.rectangle, g.rectangle, h.rectangle];
    assert_eq!(d.rectangle, rectangle(0, 192, 128, 64));
    assert_eq!(g.rectangle, rectangle(128, 128, 128, 64));
    assert_eq!(h.rectangle, rectangle(128, 192, 128, 64));
    assert!(in_column(d.rectangle, 0, 128));
    assert!(in_column(g.rectangle, 1, 128));
    assert!(in_column(h.rectangle, 1, 128));

    // Release items in an interleaved order. Whole shelves 0, 2 (column 0) and 4
    // (column 1) become empty, while shelves 1 and 5 keep one live item each.
    atlas.deallocate(a.id);
    atlas.deallocate(f1.id);
    atlas.deallocate(c.id);
    atlas.deallocate(e.id);
    atlas.deallocate(b2.id);

    // 3 * 128 * 64 = 24576 free pixels, more than the 128 * 128 rectangle below,
    // but the free strips are separated by occupied ones and cannot be merged.
    let tall = size2(128, 128);
    assert!(atlas.free_space() >= tall.area());

    let allocated_before_failure = atlas.allocated_space();
    assert!(
        atlas.allocate(tall).is_none(),
        "a shelf containing a live tile must not be coalesced"
    );
    assert_eq!(atlas.allocated_space(), allocated_before_failure);

    // Releasing the last item of the blocking shelf leaves shelves 0 and 1
    // adjacent and empty: they can be coalesced into a single 128px tall shelf.
    atlas.deallocate(b1.id);

    let allocated_before = atlas.allocated_space();
    let tall_alloc = atlas
        .allocate(tall)
        .expect("adjacent empty shelves of the same column should coalesce");
    assert_eq!(tall_alloc.rectangle, rectangle(0, 0, 128, 128));
    assert!(in_column(tall_alloc.rectangle, 0, 128));
    assert_disjoint(tall_alloc.rectangle, &live);
    assert_eq!(
        atlas.allocated_space(),
        allocated_before + tall_alloc.rectangle.area()
    );

    // The coalescing did not move the surviving tiles: the shelf that C used
    // (the third strip of column 0) is still at the same y offset.
    let probe = atlas.allocate(size2(128, 64)).unwrap();
    assert_eq!(probe.rectangle, rectangle(0, 128, 128, 64));
    assert_disjoint(probe.rectangle, &live);
    assert_eq!(
        atlas.allocated_space(),
        allocated_before + tall_alloc.rectangle.area() + probe.rectangle.area()
    );

    // Column 1 is unaffected by the merge in column 0: the slot left by E is still
    // at the top of that column and the live tiles below it did not shift.
    let probe_column_1 = atlas.allocate(size2(128, 64)).unwrap();
    assert_eq!(probe_column_1.rectangle, rectangle(128, 0, 128, 64));
    assert!(in_column(probe_column_1.rectangle, 1, 128));
    assert_disjoint(probe_column_1.rectangle, &live);

    for alloc in [d, f2, g, h, tall_alloc, probe, probe_column_1] {
        atlas.deallocate(alloc.id);
    }

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

/// The free height is split on both sides of a column boundary. Coalescing must not
/// cross columns, so the tall rectangle fails. That failure must not consume the
/// space: smaller rectangles can still be placed in each column afterwards.
#[test]
fn coalescing_never_crosses_column_boundary_and_failure_is_not_destructive() {
    let mut atlas = two_columns();

    // Fill both columns with 4 shelves of 64px each.
    let mut allocs = Vec::new();
    for _ in 0..8 {
        allocs.push(atlas.allocate(size2(128, 64)).unwrap());
    }
    assert_eq!(atlas.allocated_space(), 8 * 128 * 64);
    assert_eq!(atlas.free_space(), 0);

    // Free the bottom two shelves of column 0 (y = 128..256) and the top two
    // shelves of column 1 (y = 0..128), interleaving the two columns.
    for index in [2, 4, 3, 5] {
        atlas.deallocate(allocs[index].id);
    }

    // 4 empty shelves, i.e. 4 * 128 * 64 = 32768 free pixels, can hold the
    // 128 * 192 = 24576 rectangle, but each column only has 128px of free height.
    let tall = size2(128, 192);
    assert!(atlas.free_space() >= tall.area());

    let allocated_before_failure = atlas.allocated_space();
    assert!(
        atlas.allocate(tall).is_none(),
        "empty shelves from different columns must not be coalesced"
    );
    assert_eq!(
        atlas.allocated_space(),
        allocated_before_failure,
        "a failed allocation must not consume free space"
    );

    // The free height of each column is still usable on its own.
    let bottom = atlas.allocate(size2(128, 128)).unwrap();
    assert_eq!(bottom.rectangle, rectangle(0, 128, 128, 128));
    assert!(in_column(bottom.rectangle, 0, 128));

    let top = atlas.allocate(size2(128, 128)).unwrap();
    assert_eq!(top.rectangle, rectangle(128, 0, 128, 128));
    assert!(in_column(top.rectangle, 1, 128));

    assert!(!overlaps(bottom.rectangle, top.rectangle));

    // The tiles that were never released kept their original coordinates.
    let live = [
        allocs[0].rectangle,
        allocs[1].rectangle,
        allocs[6].rectangle,
        allocs[7].rectangle,
    ];
    assert_eq!(live[0], rectangle(0, 0, 128, 64));
    assert_eq!(live[1], rectangle(0, 64, 128, 64));
    assert_eq!(live[2], rectangle(128, 128, 128, 64));
    assert_eq!(live[3], rectangle(128, 192, 128, 64));

    assert_disjoint(bottom.rectangle, &live);
    assert_disjoint(top.rectangle, &live);

    let expected_area =
        live.iter().map(|r| r.area()).sum::<i32>() + bottom.rectangle.area() + top.rectangle.area();
    assert_eq!(atlas.allocated_space(), expected_area);

    atlas.deallocate(bottom.id);
    atlas.deallocate(top.id);
    for index in [0, 1, 6, 7] {
        atlas.deallocate(allocs[index].id);
    }

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}
