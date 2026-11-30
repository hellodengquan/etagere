//! A multi-page texture atlas allocator.
//!
//! [`PagedAtlasAllocator`] spreads allocations over multiple texture pages, each
//! page being an independent [`AtlasAllocator`]. Allocations are referred to by
//! [`PagedAllocId`], a 64-bit handle that extends the per-page [`AllocId`] with
//! a page index and a page generation:
//!
//! - The page index makes handles pointing at the same local slot with the same
//!   local generation on *different* pages distinct from one another.
//! - The page generation is bumped every time a page slot is recycled, so a
//!   handle that referred to an allocation on a page that has since been
//!   recycled can never resolve to a texture that was allocated afterwards on
//!   the reused slot.

use alloc::vec::Vec;

use crate::{AllocId, Allocation, AllocatorOptions, AtlasAllocator, Rectangle, Size, DEFAULT_OPTIONS};

#[cfg(test)]
use crate::size2;

const PAGE_INDEX_SHIFT: u64 = 32;
const PAGE_GENERATION_SHIFT: u64 = 48;

/// ID referring to an allocated rectangle in a [`PagedAtlasAllocator`].
///
/// The handle packs three pieces of information into 64 bits:
///
/// ```text
/// 63            48 47            32 31                          0
///  [ page generation |  page index  |  page-local AllocId (u32)  ]
/// ```
///
/// The page-local part is exactly the [`AllocId`] returned by the underlying
/// single-page allocator, so two allocations living on different pages may
/// share the same local slot and local generation while remaining
/// distinguishable through the page index. The page generation ensures that
/// once a page has been recycled, handles emitted before the recycling do not
/// match allocations made afterwards on the same page slot.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct PagedAllocId(pub(crate) u64);

impl PagedAllocId {
    #[inline]
    pub(crate) fn new(local: AllocId, page_index: u16, page_generation: u16) -> Self {
        PagedAllocId(
            local.serialize() as u64
                | (page_index as u64) << PAGE_INDEX_SHIFT
                | (page_generation as u64) << PAGE_GENERATION_SHIFT,
        )
    }

    /// The allocator-local ID within the page this allocation belongs to.
    #[inline]
    pub fn local_id(&self) -> AllocId {
        AllocId::deserialize(self.0 as u32)
    }

    /// The index of the texture page this allocation belongs to.
    #[inline]
    pub fn page_index(&self) -> u16 {
        (self.0 >> PAGE_INDEX_SHIFT) as u16
    }

    /// The generation of the texture page this allocation belongs to.
    ///
    /// Bumped every time the page slot is recycled.
    #[inline]
    pub fn page_generation(&self) -> u16 {
        (self.0 >> PAGE_GENERATION_SHIFT) as u16
    }

    #[inline]
    pub fn serialize(&self) -> u64 {
        self.0
    }

    #[inline]
    pub fn deserialize(bits: u64) -> Self {
        PagedAllocId(bits)
    }
}

/// The `PagedAllocId` and `Rectangle` resulting from an allocation in a
/// [`PagedAtlasAllocator`].
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct PagedAllocation {
    pub id: PagedAllocId,
    pub rectangle: Rectangle,
}

impl PagedAllocation {
    /// The index of the texture page this allocation belongs to.
    #[inline]
    pub fn page_index(&self) -> u16 {
        self.id.page_index()
    }
}

#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
struct Page {
    allocator: AtlasAllocator,
    /// Incremented each time this page slot is recycled, so that handles
    /// referring to a previous use of the slot become invalid.
    generation: u16,
    /// Whether the page currently holds allocations. Inactive pages are kept
    /// in the free list and reused before new pages are created.
    active: bool,
}

/// A texture atlas allocator spread over multiple pages (textures).
///
/// Allocations are first attempted on the existing pages. When no page has
/// enough room, a recycled page slot is reused if one is available, otherwise
/// a new page is created.
///
/// A page is recycled as soon as its last allocation is deallocated. Recycling
/// bumps the page's generation, which guarantees that a [`PagedAllocId`] handed
/// out before the recycling can never be resolved to a texture allocated on
/// the page afterwards: cross-page ownership checks via
/// [`is_valid`](Self::is_valid) (and the assertions in
/// [`deallocate`](Self::deallocate) and [`get`](Self::get)) have a stable,
/// deterministic outcome.
#[derive(Clone)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct PagedAtlasAllocator {
    pages: Vec<Page>,
    /// Slots of recycled pages, available for reuse.
    free_pages: Vec<u16>,
    page_size: Size,
    options: AllocatorOptions,
}

impl PagedAtlasAllocator {
    /// Create a paged atlas allocator with provided options.
    ///
    /// `page_size` is the size of each individual texture page.
    pub fn with_options(page_size: Size, options: &AllocatorOptions) -> Self {
        PagedAtlasAllocator {
            pages: Vec::new(),
            free_pages: Vec::new(),
            page_size,
            options: *options,
        }
    }

    /// Create a paged atlas allocator with default options.
    pub fn new(page_size: Size) -> Self {
        Self::with_options(page_size, &DEFAULT_OPTIONS)
    }

    /// The size of each texture page.
    pub fn page_size(&self) -> Size {
        self.page_size
    }

    /// The number of page slots (active and recycled) ever created.
    pub fn num_pages(&self) -> usize {
        self.pages.len()
    }

    /// The number of pages currently holding allocations.
    pub fn active_page_count(&self) -> usize {
        self.pages.len() - self.free_pages.len()
    }

    /// Returns true if no page holds any allocation.
    pub fn is_empty(&self) -> bool {
        self.free_pages.len() == self.pages.len()
    }

    /// Amount of occupied space, summed over all active pages.
    pub fn allocated_space(&self) -> i32 {
        let mut total = 0;
        for page in &self.pages {
            if page.active {
                total += page.allocator.allocated_space();
            }
        }

        total
    }

    /// Allocate a rectangle in one of the texture pages.
    ///
    /// Returns `None` if the requested size cannot fit in any existing page
    /// and a new page cannot accommodate it either (for example if the item
    /// is larger than a page).
    pub fn allocate(&mut self, size: Size) -> Option<PagedAllocation> {
        // Try the active pages first.
        for (index, page) in self.pages.iter_mut().enumerate() {
            if !page.active {
                continue;
            }

            if let Some(alloc) = page.allocator.allocate(size) {
                return Some(PagedAllocation {
                    id: PagedAllocId::new(alloc.id, index as u16, page.generation),
                    rectangle: alloc.rectangle,
                });
            }
        }

        // No room anywhere: reuse a recycled page slot if possible, otherwise
        // create a new page.
        let (page_index, page_generation) = if let Some(slot) = self.free_pages.pop() {
            let page = &mut self.pages[slot as usize];
            debug_assert!(page.allocator.is_empty());
            // Bump the generation so that handles referring to the previous
            // use of this slot can never match new allocations.
            page.generation = page.generation.wrapping_add(1);
            page.active = true;
            (slot, page.generation)
        } else {
            assert!(
                self.pages.len() < u16::MAX as usize,
                "Maximum texture page count reached"
            );
            let slot = self.pages.len() as u16;
            self.pages.push(Page {
                allocator: AtlasAllocator::with_options(self.page_size, &self.options),
                generation: 0,
                active: true,
            });
            (slot, 0)
        };

        let page = &mut self.pages[page_index as usize];
        match page.allocator.allocate(size) {
            Some(alloc) => Some(PagedAllocation {
                id: PagedAllocId::new(alloc.id, page_index, page_generation),
                rectangle: alloc.rectangle,
            }),
            None => {
                // The item does not even fit in an empty page. Recycle the
                // page again so we don't leak an empty active page.
                page.active = false;
                self.free_pages.push(page_index);
                None
            }
        }
    }

    /// Deallocate a rectangle.
    ///
    /// The handle must refer to a live allocation in this atlas. Handles whose
    /// page has been recycled in the meantime are rejected (the assertion
    /// fails) instead of silently hitting an unrelated texture.
    pub fn deallocate(&mut self, id: PagedAllocId) {
        let page_index = id.page_index();
        assert!(
            (page_index as usize) < self.pages.len(),
            "Invalid PagedAllocId: page index out of bounds"
        );

        let page = &mut self.pages[page_index as usize];
        assert!(page.active, "Invalid PagedAllocId: the page was recycled");
        assert_eq!(
            page.generation,
            id.page_generation(),
            "Invalid PagedAllocId: stale page reference"
        );

        page.allocator.deallocate(id.local_id());

        if page.allocator.is_empty() {
            // Recycle the page. The generation is bumped when the slot is
            // reused (see allocate), invalidating handles emitted until now.
            page.active = false;
            self.free_pages.push(page_index);
        }
    }

    /// Returns true if the provided handle refers to an allocation that is
    /// currently live in this atlas.
    ///
    /// The check is deterministic: it validates the page index, the page
    /// generation (so handles to recycled pages never match newer textures)
    /// and the page-local allocation ID.
    pub fn is_valid(&self, id: PagedAllocId) -> bool {
        let index = id.page_index() as usize;
        if index >= self.pages.len() {
            return false;
        }

        let page = &self.pages[index];

        page.active
            && page.generation == id.page_generation()
            && page.allocator.is_valid(id.local_id())
    }

    /// Returns the allocation info associated to the handle.
    ///
    /// The handle must correspond to an existing allocation in the atlas.
    pub fn get(&self, id: PagedAllocId) -> Rectangle {
        let index = id.page_index() as usize;
        assert!(index < self.pages.len(), "Invalid PagedAllocId: page index out of bounds");

        let page = &self.pages[index];
        assert!(page.active, "Invalid PagedAllocId: the page was recycled");
        assert_eq!(
            page.generation,
            id.page_generation(),
            "Invalid PagedAllocId: stale page reference"
        );

        page.allocator.get(id.local_id())
    }

    /// Remove all allocations and recycle all pages.
    ///
    /// Page generations are bumped so that handles emitted before the call
    /// cannot match allocations made afterwards.
    pub fn clear(&mut self) {
        self.free_pages.clear();
        for (index, page) in self.pages.iter_mut().enumerate() {
            page.allocator.clear();
            page.generation = page.generation.wrapping_add(1);
            page.active = false;
            self.free_pages.push(index as u16);
        }
    }

    /// Iterate over the allocations of all active pages.
    pub fn iter(&self) -> PagedIter {
        PagedIter {
            atlas: self,
            next_page: 0,
            current_page: 0,
            page_iter: None,
        }
    }
}

impl<'l> core::iter::IntoIterator for &'l PagedAtlasAllocator {
    type Item = PagedAllocation;
    type IntoIter = PagedIter<'l>;
    fn into_iter(self) -> PagedIter<'l> {
        self.iter()
    }
}

/// Iterator over the allocations of a paged atlas.
pub struct PagedIter<'l> {
    atlas: &'l PagedAtlasAllocator,
    next_page: usize,
    current_page: u16,
    page_iter: Option<crate::Iter<'l>>,
}

impl<'l> Iterator for PagedIter<'l> {
    type Item = PagedAllocation;

    fn next(&mut self) -> Option<PagedAllocation> {
        loop {
            if let Some(iter) = &mut self.page_iter {
                if let Some(Allocation { id, rectangle }) = iter.next() {
                    let page = &self.atlas.pages[self.current_page as usize];
                    return Some(PagedAllocation {
                        id: PagedAllocId::new(id, self.current_page, page.generation),
                        rectangle,
                    });
                }

                self.page_iter = None;
            }

            // Advance to the next active page.
            let mut page = self.next_page;
            while page < self.atlas.pages.len() && !self.atlas.pages[page].active {
                page += 1;
            }
            if page >= self.atlas.pages.len() {
                return None;
            }

            self.current_page = page as u16;
            self.next_page = page + 1;
            self.page_iter = Some(self.atlas.pages[page].allocator.iter());
        }
    }
}

#[test]
fn distinct_pages_same_local_slot() {
    // Two pages, each holding a single full-page item: both allocations get
    // the same local slot and local generation, but must be distinguishable.
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    let a = atlas.allocate(size2(64, 64)).unwrap();
    let b = atlas.allocate(size2(64, 64)).unwrap();

    assert_eq!(a.page_index(), 0);
    assert_eq!(b.page_index(), 1);
    // Same local slot and local generation on both pages.
    assert_eq!(a.id.local_id(), b.id.local_id());
    // ... but the handles are different.
    assert_ne!(a.id, b.id);
    assert_ne!(a.id.serialize(), b.id.serialize());

    assert!(atlas.is_valid(a.id));
    assert!(atlas.is_valid(b.id));
    assert_eq!(atlas.get(a.id), a.rectangle);
    assert_eq!(atlas.get(b.id), b.rectangle);

    // A handle is tied to its page: a handle whose page index does not
    // correspond to a live page must not alias another page's texture.
    let bogus = PagedAllocId::deserialize(a.id.serialize() | (7u64 << 32));
    assert!(!atlas.is_valid(bogus));

    atlas.deallocate(a.id);
    atlas.deallocate(b.id);
    assert!(atlas.is_empty());
}

#[test]
fn recycled_page_invalidates_old_handles() {
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    let a = atlas.allocate(size2(64, 64)).unwrap();
    let b = atlas.allocate(size2(64, 64)).unwrap();
    assert_eq!(b.page_index(), 1);

    // Freeing the only item of page 1 recycles the page.
    atlas.deallocate(b.id);
    assert!(!atlas.is_valid(b.id));

    // The next allocation reuses the recycled page slot with a new generation.
    let c = atlas.allocate(size2(64, 64)).unwrap();
    assert_eq!(c.page_index(), b.page_index());
    assert_eq!(c.id.local_id(), b.id.local_id());
    assert_ne!(c.id.page_generation(), b.id.page_generation());
    assert_ne!(c.id, b.id);

    // The old handle must not hit the new texture.
    assert!(!atlas.is_valid(b.id));
    assert!(atlas.is_valid(c.id));
    assert!(atlas.is_valid(a.id));

    // Serialization round-trip preserves the handle.
    assert_eq!(PagedAllocId::deserialize(c.id.serialize()), c.id);

    atlas.deallocate(a.id);
    atlas.deallocate(c.id);
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
}

#[test]
#[should_panic]
fn deallocate_stale_handle_panics() {
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    let a = atlas.allocate(size2(64, 64)).unwrap();
    atlas.deallocate(a.id);
    // Page slot 0 is recycled and reused with a bumped generation.
    let _b = atlas.allocate(size2(64, 64)).unwrap();

    // The stale handle must be rejected rather than free the new texture.
    atlas.deallocate(a.id);
}

#[test]
#[should_panic]
fn get_stale_handle_panics() {
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    let a = atlas.allocate(size2(64, 64)).unwrap();
    atlas.deallocate(a.id);
    let _b = atlas.allocate(size2(64, 64)).unwrap();

    atlas.get(a.id);
}

#[test]
fn allocation_too_large_for_a_page() {
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    assert!(atlas.allocate(size2(128, 128)).is_none());
    // The failed attempt must not leak an active page.
    assert!(atlas.is_empty());
    assert_eq!(atlas.active_page_count(), 0);

    // The atlas is still usable afterwards.
    let a = atlas.allocate(size2(32, 32)).unwrap();
    assert!(atlas.is_valid(a.id));
    atlas.deallocate(a.id);
}

#[test]
fn multiple_items_per_page() {
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    // Four 32x32 items fit on a single 64x64 page.
    let a = atlas.allocate(size2(32, 32)).unwrap();
    let b = atlas.allocate(size2(32, 32)).unwrap();
    let c = atlas.allocate(size2(32, 32)).unwrap();
    let d = atlas.allocate(size2(32, 32)).unwrap();
    let e = atlas.allocate(size2(32, 32)).unwrap();

    assert_eq!(a.page_index(), 0);
    assert_eq!(b.page_index(), 0);
    assert_eq!(c.page_index(), 0);
    assert_eq!(d.page_index(), 0);
    assert_eq!(e.page_index(), 1);
    assert_eq!(atlas.active_page_count(), 2);

    let ids = [a.id, b.id, c.id, d.id, e.id];
    for (i, id) in ids.iter().enumerate() {
        for other in &ids[i + 1..] {
            assert_ne!(id, other);
        }
    }

    // Deallocating the last item of page 1 recycles it; page 0 stays active.
    atlas.deallocate(e.id);
    assert_eq!(atlas.active_page_count(), 1);
    assert!(atlas.is_valid(a.id));

    for alloc in &[a, b, c, d] {
        atlas.deallocate(alloc.id);
    }
    assert!(atlas.is_empty());
    assert_eq!(atlas.active_page_count(), 0);
}

#[test]
fn clear_recycles_all_pages() {
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    let a = atlas.allocate(size2(64, 64)).unwrap();
    let b = atlas.allocate(size2(64, 64)).unwrap();

    atlas.clear();
    assert!(atlas.is_empty());
    assert_eq!(atlas.allocated_space(), 0);
    assert!(!atlas.is_valid(a.id));
    assert!(!atlas.is_valid(b.id));

    // Pages are reused after a clear, with bumped generations.
    let c = atlas.allocate(size2(64, 64)).unwrap();
    assert_eq!(c.page_index(), 1);
    assert!(atlas.is_valid(c.id));
    assert_ne!(c.id, b.id);
}

#[test]
fn iter_over_pages() {
    let mut atlas = PagedAtlasAllocator::new(size2(64, 64));

    let a = atlas.allocate(size2(64, 64)).unwrap();
    let b = atlas.allocate(size2(32, 32)).unwrap();
    let c = atlas.allocate(size2(64, 64)).unwrap();

    let mut found = [false; 3];
    let mut count = 0;
    for alloc in &atlas {
        assert!(atlas.is_valid(alloc.id));
        count += 1;
        if alloc.id == a.id {
            found[0] = true;
        } else if alloc.id == b.id {
            found[1] = true;
        } else if alloc.id == c.id {
            found[2] = true;
        }
    }

    assert_eq!(count, 3);
    assert!(found[0] && found[1] && found[2]);

    atlas.deallocate(a.id);
    atlas.deallocate(b.id);
    atlas.deallocate(c.id);

    assert_eq!(atlas.iter().count(), 0);
}
