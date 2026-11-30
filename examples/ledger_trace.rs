//! Reproducible traces of the bookkeeping semantics of `BucketedAtlasAllocator`.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example ledger_trace
//! ```
//!
//! Everything printed here comes from the public API (`allocate`, `deallocate`,
//! `allocated_space`, `free_space`, the returned rectangles and the packed
//! `AllocId`).  The derived columns are:
//!
//! - `live`  : sum of `rectangle.area()` over the allocations this program still
//!             considers alive;
//! - `deferred`: `allocated_space - live`, i.e. area the allocator still charges
//!             even though the caller has released it (dead space retained by a
//!             bucket that still has at least one live item);
//! - `bucket`, `item`, `gen`: the three fields packed into `AllocId`
//!             (bits 0..12, 12..24, 24..32).
//!
//! These are the numbers quoted in `texture-bucket-reclamation.md`.

use etagere::{size2, Allocation, BucketedAtlasAllocator};

#[derive(Copy, Clone)]
struct Live {
    alloc: Allocation,
    released: bool,
}

fn bucket_of(a: &Allocation) -> u32 {
    a.id.serialize() & 0xfff
}

fn item_of(a: &Allocation) -> u32 {
    (a.id.serialize() >> 12) & 0xfff
}

fn gen_of(a: &Allocation) -> u32 {
    a.id.serialize() >> 24
}

fn live_area(live: &[Live]) -> i64 {
    live.iter()
        .filter(|l| !l.released)
        .map(|l| l.alloc.rectangle.area() as i64)
        .sum()
}

fn row(name: &str, l: &Live) -> String {
    let a = &l.alloc;
    format!(
        "  {:<4} rect=({:>3},{:>3})-({:>3},{:>3}) id={:<8} bucket={:<3} item={:<4} gen={} {}",
        name,
        a.rectangle.min.x,
        a.rectangle.min.y,
        a.rectangle.max.x,
        a.rectangle.max.y,
        format!("{:#06x}", a.id.serialize() & 0xffff),
        bucket_of(a),
        item_of(a),
        gen_of(a),
        if l.released { "released" } else { "live" },
    )
}

fn ledger(label: &str, atlas: &BucketedAtlasAllocator, live: &[Live]) {
    let live_a = live_area(live);
    let charged = atlas.allocated_space() as i64;
    println!(
        "  {:<34} allocated_space={:>6} live={:>6} deferred={:>6} free_space()={:>6} empty={}",
        label,
        charged,
        live_a,
        charged - live_a,
        atlas.free_space(),
        atlas.is_empty()
    );
    assert!(charged >= live_a, "allocated_space must cover live area");
}

fn release(live: &mut [Live], which: usize) {
    live[which].released = true;
}

fn trace_interleaved() {
    println!(
        "\n[1] interleaved releases inside two buckets of the same shelf (256x256, 32x32 tiles)"
    );
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let mut live = Vec::new();
    for _ in 0..6 {
        let alloc = atlas.allocate(size2(32, 32)).unwrap();
        live.push(Live {
            alloc,
            released: false,
        });
    }
    for (i, l) in live.iter().enumerate() {
        println!("{}", row(&["a", "b", "c", "d", "e", "f"][i], l));
    }
    ledger("after 6 allocations", &atlas, &live);

    // b, d live in bucket 1; e lives in bucket 0. None of these empties a bucket.
    for i in [1usize, 3, 4] {
        atlas.deallocate(live[i].alloc.id);
        release(&mut live, i);
    }
    ledger("after releasing b, d, e", &atlas, &live);

    // f is the last live item of bucket 0: the whole bucket is refunded.
    atlas.deallocate(live[5].alloc.id);
    release(&mut live, 5);
    ledger("after releasing f (bucket 0 empties)", &atlas, &live);

    // c is still in bucket 1, so its slot is dead but stays charged.
    atlas.deallocate(live[2].alloc.id);
    release(&mut live, 2);
    ledger("after releasing c (bucket 1 still live)", &atlas, &live);

    atlas.deallocate(live[0].alloc.id);
    release(&mut live, 0);
    ledger("after releasing a (bucket 1 empties)", &atlas, &live);
    assert!(atlas.is_empty());
}

fn trace_append_cursor() {
    println!("\n[2] a bucket is append-only: a freed hole is not reused until the bucket empties");
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let a = atlas.allocate(size2(32, 32)).unwrap();
    let b = atlas.allocate(size2(32, 32)).unwrap();
    let mut live = vec![
        Live {
            alloc: a,
            released: false,
        },
        Live {
            alloc: b,
            released: false,
        },
    ];
    println!("{}", row("a", &live[0]));
    println!("{}", row("b", &live[1]));

    atlas.deallocate(a.id);
    release(&mut live, 0);
    ledger("after releasing a (first slot free)", &atlas, &live);

    let c = atlas.allocate(size2(32, 32)).unwrap();
    println!("  c goes to the tail of the same bucket, not into a's slot:");
    println!(
        "{}",
        row(
            "c",
            &Live {
                alloc: c,
                released: false
            }
        )
    );
    assert_eq!(c.rectangle.min.x, 192);
    live.push(Live {
        alloc: c,
        released: false,
    });
    ledger("after allocating c", &atlas, &live);

    atlas.deallocate(b.id);
    atlas.deallocate(c.id);
    release(&mut live, 1);
    release(&mut live, 2);
    ledger("after releasing b and c (bucket empties)", &atlas, &live);
    assert_eq!(atlas.allocated_space(), 0);

    // The bucket reopens at its base: the geometry repeats, the generation moved on.
    let d = atlas.allocate(size2(32, 32)).unwrap();
    println!(
        "  after the bucket empties, d = {:?} id = {:#010x}, gen = {} (a had gen {})",
        d.rectangle,
        d.id.serialize(),
        gen_of(&d),
        gen_of(&live[0].alloc)
    );
    assert_eq!(d.rectangle, live[0].alloc.rectangle);
    assert_eq!(gen_of(&d), gen_of(&live[0].alloc) + 1);
}

fn trace_slab_slack() {
    println!("\n[3] the charge is the slab (rounded width x shelf height), not the requested area");
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let a = atlas.allocate(size2(32, 20)).unwrap();
    println!(
        "  requested 32x20, got {:?} (shelf height rounded 20 -> 24)",
        a.rectangle
    );
    println!(
        "  requested area = 640, rectangle area = {}, allocated_space = {}",
        a.rectangle.area(),
        atlas.allocated_space()
    );
    assert_eq!(a.rectangle.area(), 768);
    assert_eq!(atlas.allocated_space(), 768);
    atlas.deallocate(a.id);
    println!(
        "  after release: allocated_space = {}",
        atlas.allocated_space()
    );
}

fn trace_coalesce_inflation() {
    println!("\n[4] coalescing two empty shelves doubles the slab height of later charges");
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let mut ids = Vec::new();
    for _ in 0..7 {
        for _ in 0..8 {
            ids.push(atlas.allocate(size2(32, 32)).unwrap());
        }
    }
    for i in 0..16 {
        atlas.deallocate(ids[i].id);
    }
    println!(
        "  after emptying shelves 0 and 1: allocated_space = {} free_space() = {}",
        atlas.allocated_space(),
        atlas.free_space()
    );

    let big = atlas.allocate(size2(64, 64)).unwrap();
    println!(
        "  64x64 -> {:?} (first shelf grew 32 -> 64), allocated_space = {}",
        big.rectangle,
        atlas.allocated_space()
    );
    assert_eq!(big.rectangle.min.y, 0);
    assert_eq!(big.rectangle.max.y, 64);
    assert_eq!(atlas.allocated_space(), 45056);

    let small = atlas.allocate(size2(32, 32)).unwrap();
    println!(
        "  then 32x32 -> {:?} charged 32x64 = 2048, allocated_space = {}",
        small.rectangle,
        atlas.allocated_space()
    );
    assert_eq!(small.rectangle.max.y - small.rectangle.min.y, 64);
    assert_eq!(atlas.allocated_space(), 47104);
    assert!(!big.rectangle.intersects(&small.rectangle));
}

fn trace_free_space_overstates() {
    println!("\n[5] free_space() counts area that cannot be served: only 3 consecutive empty shelves coalesce");
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let mut ids = Vec::new();
    for _ in 0..7 {
        for _ in 0..8 {
            ids.push(atlas.allocate(size2(32, 32)).unwrap());
        }
    }
    for i in 0..48 {
        atlas.deallocate(ids[i].id);
    }
    println!(
        "  six empty shelves under one live shelf: free_space() = {}, allocated_space = {}",
        atlas.free_space(),
        atlas.allocated_space()
    );
    assert_eq!(atlas.free_space(), 57344);

    let too_big = atlas.allocate(size2(128, 128));
    println!(
        "  128x128 -> {:?} (needs 4 shelves, coalescing stops at 3)",
        too_big.is_some()
    );
    assert!(too_big.is_none());

    let fits = atlas.allocate(size2(96, 96)).unwrap();
    println!(
        "  96x96   -> {:?}, allocated_space = {}",
        fits.rectangle,
        atlas.allocated_space()
    );
    assert_eq!(atlas.allocated_space(), 17408);
}

fn trace_item_cap() {
    println!("\n[6] item_count cap (4095) makes an otherwise empty bucket ineligible for that shelf's remaining lifetime");
    let mut atlas = BucketedAtlasAllocator::new(size2(4096, 2048));
    let mut ids = Vec::new();
    for _ in 0..4095 {
        ids.push(atlas.allocate(size2(1, 1024)).unwrap().id);
    }
    let top = atlas.allocate(size2(4096, 1024)).unwrap();
    println!(
        "  bucket 0 holds 4095 items; top allocation = {:?}",
        top.rectangle
    );
    println!(
        "  last id = {:#010x} (item field = {})",
        ids[4094].serialize(),
        (ids[4094].serialize() >> 12) & 0xfff
    );
    assert_eq!((ids[4094].serialize() >> 12) & 0xfff, 4095);

    for id in &ids {
        atlas.deallocate(*id);
    }
    println!(
        "  after releasing all 4095 items: allocated_space = {}, free_space() = {}",
        atlas.allocated_space(),
        atlas.free_space()
    );
    assert_eq!(atlas.allocated_space(), 4096 * 1024);

    let probe = atlas.allocate(size2(1, 1024));
    let probe2 = atlas.allocate(size2(64, 64));
    println!(
        "  allocate 1x1024 -> {:?}; allocate 64x64 -> {:?} (both rejected)",
        probe.is_some(),
        probe2.is_some()
    );
    assert!(probe.is_none());
    assert!(probe2.is_none());

    // Control: identical geometry with one tile fewer is still reusable, so the
    // rejection above comes from item_count, not from the lack of space.
    let mut control = BucketedAtlasAllocator::new(size2(4096, 2048));
    let mut control_ids = Vec::new();
    for _ in 0..4094 {
        control_ids.push(control.allocate(size2(1, 1024)).unwrap().id);
    }
    let control_top = control.allocate(size2(4096, 1024)).unwrap();
    for id in &control_ids {
        control.deallocate(*id);
    }
    println!(
        "  control (4094 tiles, same geometry): 1x1024 -> {:?} (item field at {}), top = {:?}",
        control.allocate(size2(1, 1024)).map(|a| a.rectangle),
        (control_ids[4093].serialize() >> 12) & 0xfff,
        control_top.rectangle
    );
    assert!(control.allocate(size2(1, 1024)).is_none());

    // Same cap reached by churn: one resident tile and 4094 allocate/release cycles.
    let mut churn = BucketedAtlasAllocator::new(size2(4096, 1024));
    let anchor = churn.allocate(size2(1, 1024)).unwrap();
    for _ in 0..4094 {
        let a = churn.allocate(size2(1, 1024)).unwrap();
        churn.deallocate(a.id);
    }
    println!(
        "  churn case: one resident tile, 4095 lifetime allocations, allocated_space = {}, free_space() = {}",
        churn.allocated_space(),
        churn.free_space()
    );
    println!(
        "  churn probes: 1x1024 -> {}, 4096x1024 -> {}",
        churn.allocate(size2(1, 1024)).is_some(),
        churn.allocate(size2(4096, 1024)).is_some()
    );
    assert_eq!(churn.allocated_space(), 4095 * 1024);
    assert_eq!(churn.free_space(), 1024);
    assert_eq!(anchor.rectangle.min, etagere::point2(0, 0));
    assert_eq!(anchor.rectangle.size(), size2(1, 1024));
}

fn trace_duplicate_release() {
    println!(
        "\n[7] duplicate release of one id drains refcount: the bucket refunds with a live tenant"
    );
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    // Four 64-wide buckets; the chain head is the right-most one (x=192).
    let a = atlas.allocate(size2(64, 32)).unwrap();
    let c = atlas.allocate(size2(64, 32)).unwrap();
    let anchor = atlas.allocate(size2(64, 32)).unwrap();
    println!(
        "  a={:?} c={:?} anchor={:?}",
        a.rectangle, c.rectangle, anchor.rectangle
    );
    println!(
        "  ids a={:#06x} c={:#06x} anchor={:#06x} (all share generation 0)",
        a.id.serialize() & 0xffff,
        c.id.serialize() & 0xffff,
        anchor.id.serialize() & 0xffff
    );

    atlas.deallocate(a.id);
    println!(
        "  after first release of a: allocated_space = {}",
        atlas.allocated_space()
    );
    atlas.deallocate(a.id); // contract violation; generation check cannot detect it
    println!(
        "  after second release of a: allocated_space = {}",
        atlas.allocated_space()
    );
    atlas.deallocate(c.id);
    println!(
        "  after releasing c: allocated_space = {} while anchor is still live",
        atlas.allocated_space()
    );
    assert_eq!(atlas.allocated_space(), 0);

    let l1 = atlas.allocate(size2(128, 32)).unwrap();
    let l2 = atlas.allocate(size2(128, 32)).unwrap();
    println!(
        "  new allocations: {:?} and {:?}",
        l1.rectangle, l2.rectangle
    );
    println!(
        "  second one overlaps the still-live anchor: {}",
        l2.rectangle.intersects(&anchor.rectangle)
    );
    assert!(l2.rectangle.intersects(&anchor.rectangle));
}

fn trace_generation_wrap() {
    println!("\n[8] the generation field is 8 bits: ids alias after 256 reuses of one bucket");
    let mut atlas = BucketedAtlasAllocator::new(size2(32, 32));
    let first = atlas.allocate(size2(32, 32)).unwrap();
    atlas.deallocate(first.id);
    for _ in 0..255 {
        let a = atlas.allocate(size2(32, 32)).unwrap();
        atlas.deallocate(a.id);
    }
    let wrapped = atlas.allocate(size2(32, 32)).unwrap();
    println!("  id at reuse 0   = {:#010x}", first.id.serialize());
    println!("  id at reuse 256 = {:#010x}", wrapped.id.serialize());
    assert_eq!(first.id, wrapped.id);
}

fn trace_top_shelf_gc() {
    println!("\n[9] only the top shelf is garbage-collected: an interior empty shelf keeps its bucket list");
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let mut bottom = Vec::new();
    for _ in 0..8 {
        bottom.push(atlas.allocate(size2(32, 32)).unwrap());
    }
    let mut top = Vec::new();
    for _ in 0..8 {
        top.push(atlas.allocate(size2(32, 32)).unwrap());
    }
    println!("  bottom shelf = {:?}", bottom[0].rectangle);
    println!("  top shelf    = {:?}", top[0].rectangle);

    for a in &bottom {
        atlas.deallocate(a.id);
    }
    println!(
        "  after releasing the bottom shelf: allocated_space = {}, free_space() = {}, empty = {}",
        atlas.allocated_space(),
        atlas.free_space(),
        atlas.is_empty()
    );
    assert_eq!(atlas.allocated_space(), 8192);
    assert!(!atlas.is_empty());

    // The freed bucket list is reused before a new shelf is pushed.
    let retake = atlas.allocate(size2(32, 32)).unwrap();
    println!(
        "  a 32x32 goes back into the interior shelf: {:?}",
        retake.rectangle
    );
    assert_eq!(retake.rectangle.min.y, 0);

    for a in &top {
        atlas.deallocate(a.id);
    }
    atlas.deallocate(retake.id);
    println!(
        "  after releasing the top shelf too: allocated_space = {}, empty = {}",
        atlas.allocated_space(),
        atlas.is_empty()
    );
    assert_eq!(atlas.allocated_space(), 0);
}

fn trace_coalesce_bypasses_cap() {
    println!("\n[10] coalescing allocates from a capped bucket: the 12-bit item field wraps to 0");
    // Shelf 0 gets one 4096-wide bucket (column_width / max(1, 1024) = 4 -> 1 bucket).
    let mut atlas = BucketedAtlasAllocator::new(size2(4096, 3072));
    let mut first_shelf = Vec::new();
    for _ in 0..4095 {
        first_shelf.push(atlas.allocate(size2(1, 1024)).unwrap());
    }
    let mut second_shelf = Vec::new();
    for _ in 0..4096 {
        second_shelf.push(atlas.allocate(size2(1, 1024)).unwrap());
    }
    let pin = atlas.allocate(size2(64, 1024)).unwrap();
    println!(
        "  bucket 0 item field at cap = {}",
        item_of(&first_shelf[4094])
    );
    println!("  pin (keeps a shelf above) = {:?}", pin.rectangle);

    for a in &first_shelf {
        atlas.deallocate(a.id);
    }
    for a in &second_shelf {
        atlas.deallocate(a.id);
    }

    // Nothing fits in a live shelf; coalescing shelves 0 and 1 is the only path.
    let tall = atlas
        .allocate(size2(1, 2048))
        .expect("coalesced allocation");
    println!("  coalesced 1x2048 -> {:?}", tall.rectangle);
    println!(
        "  id = {:#010x}, bucket = {}, item field = {}, gen = {}",
        tall.id.serialize(),
        bucket_of(&tall),
        item_of(&tall),
        gen_of(&tall)
    );
    println!(
        "  item field wrapped: 4095 + 1 -> {} (bucket.item_count is now past the cap)",
        item_of(&tall)
    );
    assert_eq!(item_of(&tall), 0);
}

fn trace_structural_loss() {
    println!(
        "\n[11] structural loss: column division and alignment residues stay inside free_space()"
    );
    // 1000 / 3 = 333: one pixel of every row cannot be reached by any column.
    let mut atlas = BucketedAtlasAllocator::with_options(
        size2(1000, 64),
        &etagere::AllocatorOptions {
            num_columns: 3,
            ..etagere::DEFAULT_OPTIONS
        },
    );
    for _ in 0..3 {
        let a = atlas.allocate(size2(333, 64)).unwrap();
        println!("  333x64 -> {:?}", a.rectangle);
    }
    println!("  after filling all three columns: free_space() = {} (1000-3*333 = 1 px per row is unreachable)", atlas.free_space());
    println!(
        "  allocate 1000x8 -> {:?}",
        atlas.allocate(size2(1000, 8)).is_some()
    );
    assert_eq!(atlas.free_space(), 64);
    assert!(atlas.allocate(size2(1000, 8)).is_none());

    // alignment 16 on a 100-wide atlas: column_width 100 - 100 % 16 = 96.
    let mut aligned = BucketedAtlasAllocator::with_options(
        size2(100, 100),
        &etagere::AllocatorOptions {
            alignment: size2(16, 16),
            ..etagere::DEFAULT_OPTIONS
        },
    );
    println!(
        "  align 16: 96x16 -> {:?}",
        aligned.allocate(size2(96, 16)).map(|a| a.rectangle)
    );
    println!(
        "  align 16: 100x16 -> {:?} (4 px column residue)",
        aligned.allocate(size2(100, 16)).is_some()
    );
    println!(
        "  free_space() = {} = 10000 - 96*16 (with 16x16 alignment, only 96x16 blocks exist)",
        aligned.free_space()
    );
    assert_eq!(aligned.free_space(), 10000 - 96 * 16);

    // 37x8 is the first request, so add_shelf gets max(w, shelf_height(h)) = 37 and
    // creates a single 150-wide bucket per shelf (num_buckets(150, 37) = 1).
    // 18 rows of 8 leave 6 px of height, which 150x6 can still use.
    let mut mixed = BucketedAtlasAllocator::new(size2(150, 150));
    let mut tiles = 0;
    while mixed.allocate(size2(37, 8)).is_some() {
        tiles += 1;
    }
    println!(
        "  150x150 with 37x8 tiles: {} tiles, allocated_space = {}, free_space() = {}",
        tiles,
        mixed.allocated_space(),
        mixed.free_space()
    );
    assert_eq!(mixed.free_space(), 6 * 150 + 18 * 2 * 8);
    println!(
        "  that {} is shape-specific: 37x8 -> {}, 150x6 -> {:?}",
        mixed.free_space(),
        mixed.allocate(size2(37, 8)).is_some(),
        mixed.allocate(size2(150, 6)).map(|a| a.rectangle)
    );
    let mut strips = 0;
    while mixed.allocate(size2(1, 8)).is_some() {
        strips += 1;
    }
    println!(
        "  drain the rest with 1x8 strips: {} tiles, free_space() = {} (this layout has no residue at all)",
        strips,
        mixed.free_space()
    );
    assert_eq!(mixed.free_space(), 0);

    // Bucket division: column_width / num_buckets truncates.  101 wide with a
    // 16 px shelf gives 2 buckets of 50; the last pixel column belongs to nobody.
    let mut narrow = BucketedAtlasAllocator::new(size2(101, 16));
    let mut placed = 0;
    while narrow.allocate(size2(10, 10)).is_some() {
        placed += 1;
    }
    println!(
        "  101x16 with 10x10 tiles: {} tiles, allocated_space = {}, free_space() = {}",
        placed,
        narrow.allocated_space(),
        narrow.free_space()
    );
    println!(
        "  probes in the 1 px strip: 1x16 -> {}, 1x8 -> {} (never reachable)",
        narrow.allocate(size2(1, 16)).is_some(),
        narrow.allocate(size2(1, 8)).is_some()
    );
    assert_eq!(narrow.free_space(), 16);
    assert!(narrow.allocate(size2(1, 8)).is_none());
}

/// External reconstruction of the bucket ledger using only the public API.
///
/// The allocator does not store which item owns which slot, so the caller has to
/// keep that record itself.  The identifying key is the (bucket slot, generation)
/// pair carried by `AllocId`; within one epoch the cursor only moves forward,
/// which lets us rebuild `consumed` from the returned rectangles.
#[derive(Default)]
struct Epoch {
    origin: i32,
    height: i32,
    consumed: i32,
    live: std::collections::BTreeMap<u32, i32>,
}

struct Reconciler {
    epochs: std::collections::HashMap<(u32, u32), Epoch>,
}

impl Reconciler {
    fn on_alloc(&mut self, a: &Allocation) {
        let raw = a.id.serialize();
        let epoch = self.epochs.entry((raw & 0xfff, raw >> 24)).or_default();
        let start = a.rectangle.min.x;
        let end = a.rectangle.max.x;
        let height = a.rectangle.height();
        if epoch.live.is_empty() {
            // The bucket was emptied and its cursor was reset to bucket.x.
            epoch.origin = start;
            epoch.height = height;
            epoch.consumed = 0;
        } else {
            assert_eq!(
                epoch.height, height,
                "shelf height changed under a live bucket"
            );
            assert_eq!(
                start,
                epoch.origin + epoch.consumed,
                "bucket cursor is not append-only"
            );
        }
        epoch.consumed = epoch.consumed.max(end - epoch.origin);
        assert!(epoch.live.insert(raw & 0x00ff_ffff, end - start).is_none());
    }

    fn on_free(&mut self, id: etagere::AllocId) {
        let raw = id.serialize();
        let epoch = self
            .epochs
            .get_mut(&(raw & 0xfff, raw >> 24))
            .expect("released an id with no known epoch");
        assert!(
            epoch.live.remove(&(raw & 0x00ff_ffff)).is_some(),
            "released an id the caller ledger thinks is dead"
        );
        if epoch.live.is_empty() {
            epoch.consumed = 0;
        }
    }

    /// `Σ consumed × shelf_height`, i.e. the charges the allocator still holds.
    fn charged(&self) -> i32 {
        self.epochs.values().map(|e| e.consumed * e.height).sum()
    }

    /// `Σ (consumed − Σ live widths) × shelf_height`, the deferred dead area.
    fn deferred(&self) -> i32 {
        self.epochs
            .values()
            .filter(|e| !e.live.is_empty())
            .map(|e| (e.consumed - e.live.values().sum::<i32>()) * e.height)
            .sum()
    }
}

fn trace_reconciliation() {
    println!("\n[12] external ledger reconstruction over an interleaved workload");
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let mut ledger = Reconciler {
        epochs: Default::default(),
    };
    let mut live: Vec<Allocation> = Vec::new();
    let sizes = [
        size2(32, 32),
        size2(64, 32),
        size2(16, 16),
        size2(50, 20),
        size2(128, 8),
        size2(8, 8),
        size2(200, 40),
        size2(24, 48),
        size2(120, 120),
        size2(64, 100),
        size2(250, 16),
        size2(9, 130),
    ];
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };

    for step in 0..4000 {
        let release = !live.is_empty() && next() % 100 < 45;
        if release {
            let idx = next() % live.len();
            let alloc = live.swap_remove(idx);
            ledger.on_free(alloc.id);
            atlas.deallocate(alloc.id);
        } else {
            let size = sizes[next() % sizes.len()];
            if let Some(alloc) = atlas.allocate(size) {
                ledger.on_alloc(&alloc);
                live.push(alloc);
            }
        }
        let live_area: i32 = live.iter().map(|a| a.rectangle.area()).sum();
        assert_eq!(
            ledger.charged(),
            atlas.allocated_space(),
            "charge mismatch at step {}",
            step
        );
        assert_eq!(
            ledger.deferred(),
            atlas.allocated_space() - live_area,
            "deferred mismatch at step {}",
            step
        );
        assert_eq!(atlas.allocated_space() + atlas.free_space(), 256 * 256);
    }
    println!(
        "  4000 mixed steps: charged = allocated_space = {}, deferred = {}, live = {}, free_space() = {}",
        atlas.allocated_space(),
        ledger.deferred(),
        live.iter().map(|a| a.rectangle.area()).sum::<i32>(),
        atlas.free_space()
    );

    for alloc in live.drain(..) {
        ledger.on_free(alloc.id);
        atlas.deallocate(alloc.id);
    }
    println!(
        "  after draining: charged = {}, allocated_space = {}, empty = {}",
        ledger.charged(),
        atlas.allocated_space(),
        atlas.is_empty()
    );
    assert_eq!(ledger.charged(), 0);
    assert_eq!(atlas.allocated_space(), 0);
}

fn trace_stale_handle() {
    println!("\n[13] a handle outliving its bucket epoch: the stale id is still accepted");
    let mut atlas = BucketedAtlasAllocator::new(size2(256, 256));
    let mut bottom = Vec::new();
    for _ in 0..8 {
        bottom.push(atlas.allocate(size2(32, 32)).unwrap());
    }
    let _top: Vec<_> = (0..8)
        .map(|_| atlas.allocate(size2(32, 32)).unwrap())
        .collect();
    let stale = bottom[0];
    println!(
        "  bottom[0] = {:?} id = {:#06x}",
        stale.rectangle,
        stale.id.serialize() & 0xffff
    );

    for a in &bottom {
        atlas.deallocate(a.id);
    }
    println!(
        "  bottom shelf emptied (top live): allocated_space = {}",
        atlas.allocated_space()
    );

    // The bucket list survives on the interior shelf, so the next allocation
    // re-enters the same bucket with the same generation.
    let fresh = atlas.allocate(size2(32, 32)).unwrap();
    println!(
        "  next 32x32 = {:?} id = {:#06x}",
        fresh.rectangle,
        fresh.id.serialize() & 0xffff
    );
    println!(
        "  same bucket = {}, same generation = {}",
        bucket_of(&stale) == bucket_of(&fresh),
        gen_of(&stale) == gen_of(&fresh)
    );

    let before = atlas.allocated_space();
    atlas.deallocate(stale.id);
    println!(
        "  stale handle released again: allocated_space {} -> {} (the {} x {} live tile was refunded)",
        before,
        atlas.allocated_space(),
        fresh.rectangle.width(),
        fresh.rectangle.height()
    );
    let probe = atlas.allocate(size2(64, 32)).unwrap();
    println!(
        "  probe 64x32 = {:?}, overlaps the live tile = {}",
        probe.rectangle,
        probe.rectangle.intersects(&fresh.rectangle)
    );
    assert!(probe.rectangle.intersects(&fresh.rectangle));
}

fn trace_wrapped_id_collision() {
    println!("\n[14] after the item field wraps, a stale handle releases a live tile");
    let mut atlas = BucketedAtlasAllocator::new(size2(4096, 3072));
    let mut first = Vec::new();
    for _ in 0..4095 {
        first.push(atlas.allocate(size2(1, 1024)).unwrap());
    }
    let mut second = Vec::new();
    for _ in 0..4096 {
        second.push(atlas.allocate(size2(1, 1024)).unwrap());
    }
    let _pin = atlas.allocate(size2(64, 1024)).unwrap();
    for a in &first {
        atlas.deallocate(a.id);
    }
    for a in &second {
        atlas.deallocate(a.id);
    }

    // First coalesced allocation: item_count 4095 -> 4096, item field wraps to 0.
    let tall1 = atlas.allocate(size2(1, 2048)).unwrap();
    println!(
        "  first coalesced 1x2048: id = {:#x}, item field = {}",
        tall1.id.serialize(),
        item_of(&tall1)
    );
    atlas.deallocate(tall1.id);

    // Second coalesced allocation: item field 4097 & 0xfff == 1, i.e. the id of
    // the very first tile of the original cohort.
    let tall2 = atlas.allocate(size2(1, 2048)).unwrap();
    println!(
        "  second coalesced 1x2048: id = {:#x}, rect = {:?}",
        tall2.id.serialize(),
        tall2.rectangle
    );
    println!(
        "  equals first[0].id = {:#x}: {}",
        first[0].id.serialize(),
        tall2.id == first[0].id
    );

    let before = atlas.allocated_space();
    atlas.deallocate(first[1].id); // stale handle from the first cohort
    println!(
        "  releasing a stale first-cohort handle: allocated_space {} -> {} (tall2 is still live)",
        before,
        atlas.allocated_space()
    );
    let probe = atlas.allocate(size2(1, 2048)).unwrap();
    println!(
        "  probe 1x2048 = {:?}, overlaps the live tall2 = {}",
        probe.rectangle,
        probe.rectangle.intersects(&tall2.rectangle)
    );
    assert!(probe.rectangle.intersects(&tall2.rectangle));
}

fn trace_cross_atlas_handle() {
    println!(
        "\n[15] an AllocId carries no atlas identity; it can be released into another allocator"
    );
    let mut owner = BucketedAtlasAllocator::new(size2(64, 64));
    let mut other = BucketedAtlasAllocator::new(size2(64, 64));
    let a = owner.allocate(size2(32, 32)).unwrap();
    let b = other.allocate(size2(32, 32)).unwrap();
    println!(
        "  owner allocation {:?} id {:#06x}; other allocation {:?} id {:#06x}",
        a.rectangle,
        a.id.serialize() & 0xffff,
        b.rectangle,
        b.id.serialize() & 0xffff
    );
    assert_eq!(a.id, b.id);

    other.deallocate(a.id); // a belongs to `owner`
    println!(
        "  released the owner's id in `other`: other.allocated_space = {} while {:?} is live",
        other.allocated_space(),
        b.rectangle
    );
    let probe = other.allocate(size2(48, 32)).unwrap();
    println!(
        "  probe 48x32 = {:?}, overlaps the live tile = {}",
        probe.rectangle,
        probe.rectangle.intersects(&b.rectangle)
    );
    assert!(probe.rectangle.intersects(&b.rectangle));
}

/// Smallest tile the allocator can place is 1x1, so saturating an atlas with 1x1
/// tiles exposes the residue that no request of any shape can reach.
fn trace_true_residue() {
    println!("\n[16] residue left after saturating with the smallest legal request (1x1; 16x16 under alignment)");
    let cases: [(&str, BucketedAtlasAllocator, i32); 6] = [
        ("150x150", BucketedAtlasAllocator::new(size2(150, 150)), 1),
        (
            "1000x64, 3 columns",
            BucketedAtlasAllocator::with_options(
                size2(1000, 64),
                &etagere::AllocatorOptions {
                    num_columns: 3,
                    ..etagere::DEFAULT_OPTIONS
                },
            ),
            1,
        ),
        (
            "100x100, align 16",
            BucketedAtlasAllocator::with_options(
                size2(100, 100),
                &etagere::AllocatorOptions {
                    alignment: size2(16, 16),
                    ..etagere::DEFAULT_OPTIONS
                },
            ),
            16,
        ),
        ("101x16", BucketedAtlasAllocator::new(size2(101, 16)), 1),
        ("256x256", BucketedAtlasAllocator::new(size2(256, 256)), 1),
        (
            "1000x1000",
            BucketedAtlasAllocator::new(size2(1000, 1000)),
            1,
        ),
    ];

    for (name, mut atlas, min) in cases {
        let mut tiles = 0u64;
        while atlas.allocate(size2(min, min)).is_some() {
            tiles += 1;
        }
        println!(
            "  {:<18} {min}x{min} tiles = {tiles:>6}, allocated_space = {:>8}, unreachable = {:>6}",
            name,
            atlas.allocated_space(),
            atlas.free_space()
        );
        assert_eq!(
            atlas.allocated_space() + atlas.free_space(),
            atlas.size().area(),
            "{}: reported areas must still cover the atlas",
            name
        );
    }
    println!("  the leftover stays unserved at that granularity, so it is not part of allocatable capacity");
}

fn trace_layout_dependence() {
    println!("\n[17] residue depends on the shape of the request that created each shelf");
    for seed in [(1, 1), (8, 8), (10, 10), (37, 8), (32, 32), (64, 64)] {
        let mut atlas = BucketedAtlasAllocator::new(size2(150, 150));
        atlas.allocate(size2(seed.0, seed.1)).unwrap();
        let seed_charge = atlas.allocated_space();
        while atlas.allocate(size2(1, 1)).is_some() {}
        println!(
            "  150x150 seeded with {:>3}x{:<3} (charged {:>5}) then 1x1: allocated_space = {:>6}, free_space() = {:>4}",
            seed.0,
            seed.1,
            seed_charge,
            atlas.allocated_space(),
            atlas.free_space()
        );
    }
    println!("  num_buckets() keys off column_width / max(w, h), so every shelf locks in its own bucket width");
}

fn main() {
    trace_interleaved();
    trace_append_cursor();
    trace_slab_slack();
    trace_coalesce_inflation();
    trace_free_space_overstates();
    trace_item_cap();
    trace_duplicate_release();
    trace_generation_wrap();
    trace_top_shelf_gc();
    trace_coalesce_bypasses_cap();
    trace_structural_loss();
    trace_reconciliation();
    trace_stale_handle();
    trace_wrapped_id_collision();
    trace_cross_atlas_handle();
    trace_true_residue();
    trace_layout_dependence();
    println!("\nall scenarios reproduced");
}
