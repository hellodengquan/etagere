# Étagère

<p align="center">
  <a href="https://crates.io/crates/etagere">
      <img src="https://img.shields.io/crates/v/etagere.svg" alt="crates.io">
  </a>
  <a href="https://docs.rs/etagere">
      <img src="https://docs.rs/etagere/badge.svg" alt="documentation">
  </a>

</p>

A dynamic texture atlas allocator using the shelf packing algorithm.

## Motivation

The ability to dynamically batch textures together is important for some graphics rendering scenarios (for example [WebRender](https://github.com/servo/webrender)).

The shelf packing algorithm works very well when there is a high number of items with similar sizes, for example for dynamic glyph atlases.

See also [guillotière](https://github.com/nical/guillotiere), another dynamic atlas allocator based on a different algorithm, with different packing and performance characteristics.

## Example

```rust
use etagere::*;

let mut atlas = AtlasAllocator::new(size2(1000, 1000));

let a = atlas.allocate(size2(100, 100)).unwrap();
let b = atlas.allocate(size2(900, 200)).unwrap();

atlas.deallocate(a.id);

let c = atlas.allocate(size2(300, 200)).unwrap();

assert_eq!(c.rectangle, atlas.get(c.id));

atlas.deallocate(c.id);
atlas.deallocate(b.id);
```

### Buckets isolated by release frame

`FrameBucketedAllocator` groups the tiles into buckets owned by a frame
(a batch) and reclaims a whole frame at once. Other frames interleaved with the
released frame keep their textures while the freed buckets become immediately
reusable:

```rust
use etagere::*;

let mut atlas = FrameBucketedAllocator::new(size2(1000, 1000));

let frame_a = FrameId::new(1);
let frame_b = FrameId::new(2);

// Tiles of the two frames are interleaved in the atlas.
let a = atlas.allocate(frame_a, size2(100, 100)).unwrap();
let b = atlas.allocate(frame_b, size2(100, 100)).unwrap();
let _a2 = atlas.allocate(frame_a, size2(50, 50)).unwrap();

assert_eq!(atlas.active_frames(), vec![frame_a, frame_b]);

// Release frame A: its buckets are reclaimed, frame B's texture survives and
// the freed space is immediately reusable by another frame.
let reclaim = atlas.release_frame(frame_a);
assert!(!atlas.is_frame_active(frame_a));
assert!(atlas.is_frame_active(frame_b));
assert!(reclaim.reusable_space > 0);

let frame_c = FrameId::new(3);
let _c = atlas.allocate(frame_c, size2(80, 80)).unwrap();

atlas.release_frame(frame_b);
atlas.release_frame(frame_c);
let _ = a;
```

## License

Licensed under either of

 * Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or https://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or https://opensource.org/licenses/MIT)

at your option.
