//! Deterministic randomized stress test mirroring the fuzz target workload,
//! including extreme aspect-ratio requests, run without a fuzzer.
use etagere::*;

// Simple xorshift PRNG for reproducibility.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn main() {
    let mut rng = Rng(0x1234_5678_9abc_def0);
    let extreme = [
        (980, 16), (16, 480), (900, 24), (24, 300), (40, 200),
        (1000, 32), (32, 400), (64, 64), (512, 48), (48, 256),
        (950, 400), (150, 150), (900, 400), (300, 250),
    ];

    for &flip in &[false, true] {
        for &columns in &[1, 2] {
            let options = AllocatorOptions {
                alignment: size2(4, 8),
                vertical_shelves: flip,
                num_columns: columns,
            };

            for seed in 0..50u64 {
                rng.0 = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
                let mut atlas = AtlasAllocator::with_options(size2(2048, 2048), &options);
                let mut live: Vec<Allocation> = Vec::new();

                for _ in 0..400 {
                    let action = rng.range(10);
                    if action < 7 || live.is_empty() {
                        let (w, h) = extreme[rng.range(extreme.len() as u64) as usize];
                        let w = (w as i32).max(1) + rng.range(8) as i32;
                        let h = (h as i32).max(1) + rng.range(8) as i32;
                        if let Some(alloc) = atlas.allocate(size2(w, h)) {
                            assert!(alloc.rectangle.size().width >= w);
                            assert!(alloc.rectangle.size().height >= h);
                            for prev in &live {
                                assert!(
                                    !alloc.rectangle.intersects(&prev.rectangle),
                                    "overlapping allocations (flip={flip}, cols={columns})"
                                );
                            }
                            live.push(alloc);
                        }
                    } else {
                        let idx = rng.range(live.len() as u64) as usize;
                        let alloc = live.swap_remove(idx);
                        atlas.deallocate(alloc.id);
                    }
                }

                for alloc in live.drain(..) {
                    atlas.deallocate(alloc.id);
                }
                assert!(atlas.is_empty(), "atlas not empty after draining");
                assert_eq!(atlas.allocated_space(), 0);
            }
        }
    }

    println!("stress test passed: 200 randomized traces, no panics/overlaps/leaks");
}
