#![allow(mismatched_lifetime_syntaxes)]
#![cfg_attr(not(feature = "std"), no_std)]

//! Dynamic texture atlas allocation using the shelf packing algorithm.
//!
//! ## Texture atlas allocation
//!
//! The goal of a texture atlas allocator is to pack multiple rectangles into a larger one.
//! When rendering 2D or 3D graphics on the GPU, this packing is important for draw call batching.
//!
//! This crate provides two implementations of the shelf packing algorithm for *dynamic*
//! texture atlas allocation (dynamic here means supporting both allocation and deallocation).
//!
//! [A thousand ways to pack the bin](https://github.com/juj/RectangleBinPack/blob/master/RectangleBinPack.pdf)
//! is a good resource to learn about rectangle packing algorithms, although it does not not cover
//! deallocation which complicates the problem space a fair bit.
//!
//! The shelf packing algorithm is explained in the above document. It isn't the most efficient
//! packing strategy, however its simplicity makes it possible to support reasonably fast deallocation.
//! Note that the [guillotiere](https://crates.io/crates/guillotiere) crate implements a similar API
//! using the guillotine packing algorithm and may or may not provide better results depending on the
//! type of workload.
//!
//! ## Two allocators
//!
//! - [`AtlasAllocator`] Tracks allocations for each individual item and does a reasonable
//!   job of dealing with fragmentation, at a runtime cost.
//! - [`BucketedAtlasAllocator`] groups items by buckets and only reclaim the space occupied
//!   by a bucket when all of its items are deallocated. In addition, it has limited support
//!   for merging consecutive empty shelves. These limitations allow faster allocation and
//!   deallocation, making it an appealing option when the atlas is expected to hold a very
//!   large amount of small items.
//!
//! Both allocators support:
//! - Requiring an alignment for the items.
//! - Packing into vertical shelves instead of horizontal ones (might provide a better output
//!   for some workloads).
//! - Splitting the allocator into multiple columns in order to make shelves smaller and allow
//!   more of them.
//! - Dumping the content of the atlas in SVG format for easy debugging.
//!
//! See [`AllocatorOptions`](struct.AllocatorOptions.html)
//!
//! In addition, this repository contains a command-line application to experiment with and
//! test the implementations interactively.
//!
//! ## Example
//!
//! ```rust
//! use etagere::*;
//!
//! let mut atlas = AtlasAllocator::new(size2(1000, 1000));
//!
//! let a = atlas.allocate(size2(100, 100)).unwrap();
//! let b = atlas.allocate(size2(900, 200)).unwrap();
//! println!("Allocated {:?} and {:?}", a.rectangle, b.rectangle);
//!
//! atlas.deallocate(a.id);
//!
//! let c = atlas.allocate(size2(300, 200)).unwrap();
//!
//! atlas.deallocate(c.id);
//! atlas.deallocate(b.id);
//! ```
//!
//! ## Guard bands
//!
//! Bilinear sampling can read texels just outside a tile. To keep that from
//! bleeding in a neighboring tile's colors, request a guard band with
//! [`AtlasAllocator::allocate_with_padding`]. It returns both the occupied
//! rectangle (the space that is actually reserved and reclaimed) and the
//! content rectangle where the tile's texels are uploaded:
//!
//! ```rust
//! use etagere::*;
//!
//! let mut atlas = AtlasAllocator::new(size2(1000, 1000));
//!
//! // Reserve a 2-texel guard band on every side.
//! let tile = atlas.allocate_with_padding(size2(100, 100), Padding::uniform(2)).unwrap();
//!
//! // Upload the image into this rectangle...
//! let _ = tile.content_rectangle;
//! // ...and repeat its edge texels out to the edge of this one.
//! let _ = tile.rectangle;
//!
//! atlas.deallocate(tile.id);
//! ```
//!
//! ## License
//!
//! Licensed under either of
//!
//!  * Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or https://www.apache.org/licenses/LICENSE-2.0)
//!  * MIT license ([LICENSE-MIT](LICENSE-MIT) or https://opensource.org/licenses/MIT)
//!
//! at your option.
//!
//!
//! [`AtlasAllocator`]: struct.AtlasAllocator.html
//! [`BucketedAtlasAllocator`]: struct.BucketedAtlasAllocator.html

#[cfg(feature = "serde")]
#[macro_use]
pub extern crate serde;
pub extern crate euclid;
extern crate alloc;

#[cfg(test)]
extern crate std;

mod bucketed;
mod allocator;
#[cfg(feature = "ffi")]
pub mod ffi;

pub use allocator::*;
pub use bucketed::*;
pub use euclid::{point2, size2};

pub type Point = euclid::default::Point2D<i32>;
pub type Size = euclid::default::Size2D<i32>;
pub type Rectangle = euclid::default::Box2D<i32>;

/// Options to tweak the behavior of the atlas allocator.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct AllocatorOptions {
    /// Align item sizes to a multiple of this alignment.
    ///
    /// Default value: [1, 1] (no alignment).
    pub alignment: Size,
    /// Use vertical instead of horizontal shelves.
    ///
    /// Default value: false.
    pub vertical_shelves: bool,
    /// If possible split the allocator's surface into multiple columns.
    ///
    /// Having multiple columns allows having more (smaller shelves).
    ///
    /// Default value: 1.
    pub num_columns: i32,
}

pub const DEFAULT_OPTIONS: AllocatorOptions = AllocatorOptions {
    vertical_shelves: false,
    alignment: size2(1, 1),
    num_columns: 1,
};

impl Default for AllocatorOptions {
    fn default() -> Self {
        DEFAULT_OPTIONS
    }
}

/// The `AllocId` and `Rectangle` resulting from an allocation.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct Allocation {
    pub id: AllocId,
    pub rectangle: Rectangle,
}

/// A guard band (in texels) reserved around a tile so that bilinear sampling can
/// clamp to the tile's own edge texels instead of reading the neighboring tiles.
///
/// The padding is applied symmetrically on each side of the content, so the
/// occupied rectangle of a tile is `2 * padding.width` texels wider and
/// `2 * padding.height` texels taller than its content rectangle.
///
/// The two values do not have to be equal, which makes it possible to use
/// different horizontal and vertical strides.
///
/// See [`AtlasAllocator::allocate_with_padding`].
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct Padding {
    /// Number of guard band texels on the left and right sides.
    pub width: i32,
    /// Number of guard band texels on the top and bottom sides.
    pub height: i32,
}

impl Padding {
    /// No guard band. The occupied and content rectangles are identical, which
    /// makes a padded allocation behave exactly like [`AtlasAllocator::allocate`].
    pub const ZERO: Padding = Padding { width: 0, height: 0 };

    /// Use the same number of guard band texels on every side.
    #[inline]
    pub fn uniform(padding: i32) -> Self {
        Padding { width: padding, height: padding }
    }
}

/// The result of an allocation with a guard band.
///
/// - `rectangle` is the rectangle that is actually occupied in the atlas,
///   including the guard band. It is what gets tracked and reclaimed when the
///   tile is deallocated.
/// - `content_rectangle` is the rectangle where the tile's own texels must be
///   uploaded. The texels of each edge row/column are then repeated into the
///   surrounding guard band so that bilinear filtering never bleeds into a
///   neighboring tile.
///
/// Both rectangles are expressed in the caller's texel coordinate system,
/// regardless of whether vertical shelves are used internally.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct PaddedAllocation {
    pub id: AllocId,
    /// The whole rectangle occupied by the allocation, including the padding.
    pub rectangle: Rectangle,
    /// The rectangle where the content (excluding the padding) lives.
    pub content_rectangle: Rectangle,
}

impl PaddedAllocation {
    /// Drop the content rectangle and view the allocation as a regular
    /// [`Allocation`] (whose rectangle is the occupied rectangle).
    #[inline]
    pub fn as_allocation(&self) -> Allocation {
        Allocation {
            id: self.id,
            rectangle: self.rectangle,
        }
    }
}

/// ID referring to an allocated rectangle.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct AllocId(pub(crate) u32);

impl AllocId {
    #[inline]
    pub(crate) fn new(index: u16, gen: u16) -> Self {
        AllocId(index as u32 | ((gen as u32) << 16))
    }

    #[inline]
    pub(crate) fn index(&self) -> u16 {
        self.0 as u16
    }

    #[inline]
    pub(crate) fn generation(&self) -> u16 {
        (self.0 >> 16) as u16
    }

    #[inline]
    pub fn serialize(&self) -> u32 {
        self.0
    }

    #[inline]
    pub fn deserialize(bytes: u32) -> Self {
        AllocId(bytes)
    }
}
