//! Fixed layout traces for extreme aspect-ratio (slender sprite) sequences.
//!
//! These traces deterministically exercise the shelf selection code paths and
//! report, for each trace, the number of successful allocations and the number
//! of texels wasted on over-sized shelves and items.
//!
//! Run with:
//!   cargo run --release --example slender_bench
//!   cargo run --release --example slender_bench -- --flip
//!   cargo run --release --example slender_bench -- --bucketed

use etagere::*;

struct Req {
    w: i32,
    h: i32,
}

struct Report {
    name: &'static str,
    requested: usize,
    succeeded: usize,
    failed: usize,
    /// Texels charged by the allocator for successful requests.
    charged_area: i64,
    /// Texels actually covered by the successfully placed rectangles.
    used_area: i64,
}

impl Report {
    /// Wasted texels: space charged inside shelves/items but not covered by
    /// the requested rectangles (over-height shelves + over-width items).
    fn wasted(&self) -> i64 {
        self.charged_area - self.used_area
    }
}

trait Atlas {
    fn allocate(&mut self, size: Size) -> Option<Allocation>;
}

impl Atlas for AtlasAllocator {
    fn allocate(&mut self, size: Size) -> Option<Allocation> {
        AtlasAllocator::allocate(self, size)
    }
}

impl Atlas for BucketedAtlasAllocator {
    fn allocate(&mut self, size: Size) -> Option<Allocation> {
        BucketedAtlasAllocator::allocate(self, size)
    }
}

fn run_trace(name: &'static str, atlas: &mut dyn Atlas, trace: &[Req]) -> Report {
    let mut report = Report {
        name,
        requested: 0,
        succeeded: 0,
        failed: 0,
        charged_area: 0,
        used_area: 0,
    };

    for req in trace {
        report.requested += 1;
        match atlas.allocate(size2(req.w, req.h)) {
            Some(alloc) => {
                report.succeeded += 1;
                report.charged_area += alloc.rectangle.area() as i64;
                report.used_area += (req.w as i64) * (req.h as i64);
            }
            None => {
                report.failed += 1;
            }
        }
    }

    report
}

/// Wide sprite first fills most of a tall shelf, leaving only a narrow free
/// strip. A narrow (slender) request must use that strip instead of burning
/// the remaining contiguous empty height, which a later large rectangle needs.
fn preserve_height_trace() -> Vec<Req> {
    vec![
        Req { w: 950, h: 400 }, // shelf 416, 74px free width left
        Req { w: 40, h: 200 },  // slender: should join the 416 shelf's strip
        Req { w: 900, h: 400 }, // big: needs the preserved contiguous height
        Req { w: 150, h: 150 }, // fits the remaining narrow column
    ]
}

/// Two over-sized used shelves: the one wasting less vertical space must be
/// picked instead of whichever bad fit happens to come first.
fn best_bad_fit_trace() -> Vec<Req> {
    vec![
        Req { w: 900, h: 440 }, // tall shelf A (448), 124px free width
        Req { w: 900, h: 200 }, // shorter shelf B (224 after split chain), 124px free
        Req { w: 60, h: 60 },   // slender request, fits in either free strip
        Req { w: 900, h: 260 }, // needs the remaining contiguous empty height
    ]
}

/// Wide-and-short strips interleaved with narrow-and-tall strips, followed by
/// large rectangles.
fn slender_mixed() -> Vec<Req> {
    let mut v = Vec::new();
    for _ in 0..6 {
        v.push(Req { w: 900, h: 24 });
    }
    for _ in 0..6 {
        v.push(Req { w: 24, h: 120 });
    }
    for _ in 0..8 {
        v.push(Req { w: 64, h: 64 });
    }
    v.push(Req { w: 400, h: 300 });
    v.push(Req { w: 400, h: 300 });
    v.push(Req { w: 300, h: 250 });
    v
}

/// Every other request flips the extreme aspect ratio.
fn alternating_strips() -> Vec<Req> {
    let mut v = Vec::new();
    for i in 0..24 {
        if i % 2 == 0 {
            v.push(Req { w: 500, h: 16 });
        } else {
            v.push(Req { w: 16, h: 200 });
        }
    }
    v.push(Req { w: 500, h: 400 });
    v.push(Req { w: 400, h: 300 });
    v
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let flip = args.iter().any(|a| a == "--flip");
    let bucketed = args.iter().any(|a| a == "--bucketed");

    let options = AllocatorOptions {
        vertical_shelves: flip,
        ..DEFAULT_OPTIONS
    };

    let traces: &[(&str, Vec<Req>)] = &[
        ("preserve_height", preserve_height_trace()),
        ("best_bad_fit", best_bad_fit_trace()),
        ("slender_mixed", slender_mixed()),
        ("alternating_strips", alternating_strips()),
    ];

    println!(
        "atlas 1024x1024 | allocator={} | vertical_shelves={}",
        if bucketed { "bucketed" } else { "atlas" },
        flip
    );
    println!(
        "{:<20} | {:>9} {:>9} {:>6} | {:>12} {:>12} {:>12}",
        "trace", "requested", "ok", "fail", "used_texels", "charged", "wasted"
    );

    let mut total_ok = 0;
    let mut total_req = 0;
    let mut total_fail = 0;
    let mut total_waste: i64 = 0;

    for (name, trace) in traces {
        let report = if bucketed {
            let mut atlas = BucketedAtlasAllocator::with_options(size2(1024, 1024), &options);
            run_trace(name, &mut atlas, trace)
        } else {
            let mut atlas = AtlasAllocator::with_options(size2(1024, 1024), &options);
            run_trace(name, &mut atlas, trace)
        };

        println!(
            "{:<20} | {:>9} {:>9} {:>6} | {:>12} {:>12} {:>12}",
            report.name,
            report.requested,
            report.succeeded,
            report.failed,
            report.used_area,
            report.charged_area,
            report.wasted()
        );

        total_req += report.requested;
        total_ok += report.succeeded;
        total_fail += report.failed;
        total_waste += report.wasted();
    }

    println!(
        "{:<20} | {:>9} {:>9} {:>6} | {:>12} {:>12} {:>12}",
        "TOTAL", total_req, total_ok, total_fail, "-", "-", total_waste
    );

    if total_fail != 0 {
        eprintln!("{total_fail} allocation(s) failed across fixed traces");
        std::process::exit(1);
    }
}
