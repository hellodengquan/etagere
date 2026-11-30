#![no_main]

#[macro_use]
extern crate arbitrary;

use libfuzzer_sys::fuzz_target;
use libfuzzer_sys::arbitrary::Arbitrary;


use etagere::*;

#[derive(Copy, Clone, Arbitrary, Debug)]
enum Evt {
    // (width, height, frame id)
    Alloc(i32, i32, u16),
    // Index in the vector of live allocations.
    Dealloc(usize),
    // Release every bucket of a frame (frame id).
    Release(u16),
}

fuzz_target!(|events: Vec<Evt>| {
    let mut atlas = FrameBucketedAllocator::with_options(
        size2(2048, 2048),
        &AllocatorOptions {
            alignment: size2(4, 8),
            vertical_shelves: false,
            num_columns: 2,
        },
    );

    struct Live {
        alloc: Allocation,
        frame: FrameId,
    }

    let mut allocations: Vec<Live> = Vec::new();

    for evt in &events {
        match *evt {
            Evt::Alloc(w, h, raw_frame) => {
                // FrameId::NONE (u16::MAX) is reserved.
                let frame = FrameId::new(raw_frame.wrapping_rem(u16::MAX));
                if let Some(alloc) = atlas.allocate(frame, size2(w, h)) {
                    assert!(alloc.rectangle.size().width >= w);
                    assert!(alloc.rectangle.size().height >= h);

                    for previous in &allocations {
                        assert!(!alloc.rectangle.intersects(&previous.alloc.rectangle));
                    }

                    allocations.push(Live { alloc, frame });
                }
            }
            Evt::Dealloc(idx) => {
                if !allocations.is_empty() {
                    let idx = idx % allocations.len();
                    let live = allocations.swap_remove(idx);
                    atlas.deallocate(live.alloc.id);
                }
            }
            Evt::Release(raw_frame) => {
                let frame = FrameId::new(raw_frame.wrapping_rem(u16::MAX));

                // Record the space owned by the frames that are not released.
                let surviving_before: i32 = allocations
                    .iter()
                    .filter(|live| live.frame != frame)
                    .map(|live| live.alloc.rectangle.area())
                    .sum();

                let reclaim = atlas.release_frame(frame);
                assert!(reclaim.area_reclaimed >= 0);
                assert_eq!(atlas.reusable_space(), reclaim.reusable_space);

                // All ids of the released frame are now stale; drop them.
                allocations.retain(|live| live.frame != frame);

                // The surviving frames keep all of their tiles.
                let mut surviving_after = 0;
                for live in &allocations {
                    assert_ne!(live.frame, frame);
                    surviving_after += live.alloc.rectangle.area();
                    // The rectangle is still fully inside the atlas.
                    let size = atlas.size();
                    assert!(live.alloc.rectangle.max.x <= size.width);
                    assert!(live.alloc.rectangle.max.y <= size.height);
                }
                assert_eq!(surviving_before, surviving_after);

                // New allocations never overlap the surviving textures.
                if let Some(fresh) = atlas.allocate(frame, size2(12, 12)) {
                    for live in &allocations {
                        assert!(!fresh.rectangle.intersects(&live.alloc.rectangle));
                    }
                    allocations.push(Live { alloc: fresh, frame });
                }
            }
        }
    }

    for live in allocations {
        atlas.deallocate(live.alloc.id);
    }

    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
});
