//! Defragmentation support: planning safe texture moves between an old and a new
//! rectangle layout.
//!
//! When an atlas becomes fragmented, its live allocations can be re-packed more
//! tightly. The allocator only keeps track of rectangles, however: the actual
//! texels live in a texture and must be copied around without clobbering data
//! that is still needed. This module turns a list of old-to-new rectangle
//! pairs ([`TileMove`]) into an ordered list of texture operations
//! ([`MigrationStep`]) that is guaranteed to preserve every tile's content.
//!
//! ## Dependencies and cycles
//!
//! A tile `u` must be copied before a tile `t` whenever `u`'s source rectangle
//! overlaps `t`'s destination rectangle: copying `t` first would overwrite the
//! texels still needed by `u`. These constraints form a directed dependency
//! graph. Every node that is not part of a cycle is emitted as a direct
//! [`MigrationStep::Copy`] in topological (dependency) order.
//!
//! Overlapping source and destination rectangles can produce dependency cycles
//! (the simplest one being two tiles swapping places), which cannot be resolved
//! with in-place copies alone. Each cycle is broken by spilling one of its
//! tiles out to a temporary scratch buffer ([`MigrationStep::SpillToScratch`]),
//! copying the rest of the cycle in place, and finally restoring the spilled
//! tile from the scratch buffer ([`MigrationStep::RestoreFromScratch`]).
//!
//! The scratch buffer is separate from the atlas. Its required dimensions are
//! reported by [`MigrationPlan::scratch_size`]: spilled tiles are stacked
//! vertically, each slot being as tall as the tile it holds, so a scratch
//! texture of the returned size is enough to execute the whole plan.
//!
//! ## Example
//!
//! ```rust
//! use etagere::*;
//!
//! // Two tiles swapping positions in a 20x10 atlas. This is a dependency
//! // cycle, so one of them has to go through the scratch buffer.
//! let moves = [
//!     TileMove {
//!         id: AllocId::deserialize(1),
//!         old_rectangle: Rectangle { min: point2(0, 0), max: point2(10, 10) },
//!         new_rectangle: Rectangle { min: point2(10, 0), max: point2(20, 10) },
//!     },
//!     TileMove {
//!         id: AllocId::deserialize(2),
//!         old_rectangle: Rectangle { min: point2(10, 0), max: point2(20, 10) },
//!         new_rectangle: Rectangle { min: point2(0, 0), max: point2(10, 10) },
//!     },
//! ];
//!
//! let plan = plan_migration(&moves);
//! assert!(plan.scratch_size().area() > 0);
//!
//! // The caller executes the steps against its textures, in order:
//! for step in plan.steps() {
//!     match step {
//!         MigrationStep::Copy { from, to, .. } => { /* copy `from` into `to` */ }
//!         MigrationStep::SpillToScratch { temporary, .. } => { /* atlas -> scratch */ }
//!         MigrationStep::RestoreFromScratch { temporary, destination, .. } => {
//!             /* scratch -> atlas */
//!         }
//!     }
//! }
//! ```

use alloc::vec;
use alloc::vec::Vec;

use crate::{point2, size2, AllocId, Rectangle, Size};

/// A single live tile that must be moved from its current rectangle in the
/// atlas to a new rectangle.
///
/// Both rectangles are expected to have the same size. The old rectangles of a
/// batch of moves must not overlap each other, and neither must the new
/// rectangles (each set describes a valid, non-overlapping atlas layout).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct TileMove {
    /// Identifier of the tile, kept untouched across the migration.
    pub id: AllocId,
    /// Where the tile's texels currently live.
    pub old_rectangle: Rectangle,
    /// Where the tile's texels must end up.
    pub new_rectangle: Rectangle,
}

/// One texture operation in a [`MigrationPlan`].
///
/// The steps must be executed in the order they are returned. Rectangles refer
/// to the atlas texture except for the `temporary` rectangles, which refer to
/// the separate scratch texture (with its origin at `(0, 0)`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub enum MigrationStep {
    /// Copy a rectangle from one place of the atlas to another.
    Copy {
        /// The tile being moved.
        id: AllocId,
        /// Source rectangle in the atlas texture.
        from: Rectangle,
        /// Destination rectangle in the atlas texture.
        to: Rectangle,
    },
    /// Copy a tile out of the atlas into a temporary scratch texture so that a
    /// dependency cycle can be broken.
    SpillToScratch {
        /// The tile being temporarily moved out.
        id: AllocId,
        /// Source rectangle in the atlas texture.
        source: Rectangle,
        /// Rectangle in the scratch texture where the tile is stored.
        temporary: Rectangle,
    },
    /// Copy a previously spilled tile from the scratch texture back into its
    /// final destination in the atlas.
    RestoreFromScratch {
        /// The tile being moved back into the atlas.
        id: AllocId,
        /// Rectangle in the scratch texture holding the tile.
        temporary: Rectangle,
        /// Final destination rectangle in the atlas texture.
        destination: Rectangle,
    },
}

impl MigrationStep {
    /// Identifier of the tile affected by this step.
    pub fn id(&self) -> AllocId {
        match self {
            MigrationStep::Copy { id, .. }
            | MigrationStep::SpillToScratch { id, .. }
            | MigrationStep::RestoreFromScratch { id, .. } => *id,
        }
    }
}

/// An ordered sequence of texture operations that safely re-packs a set of
/// tiles, along with the scratch buffer requirements.
///
/// See the [module-level documentation](index.html) for details.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(Serialize, Deserialize))]
pub struct MigrationPlan {
    steps: Vec<MigrationStep>,
    scratch_size: Size,
}

impl MigrationPlan {
    /// The texture operations to execute, in order.
    pub fn steps(&self) -> &[MigrationStep] {
        &self.steps
    }

    /// Size of the scratch texture required to execute the plan.
    ///
    /// Returns an empty size if no dependency cycle was found, in which case
    /// no scratch texture needs to be allocated at all.
    pub fn scratch_size(&self) -> Size {
        self.scratch_size
    }

    /// Whether the plan needs a scratch texture.
    pub fn needs_scratch(&self) -> bool {
        !self.scratch_size.is_empty()
    }

    /// Reconstruct the effective source-to-destination copies carried out by
    /// the plan, one per moving tile.
    ///
    /// For tiles that went through the scratch buffer, the returned source is
    /// the temporary scratch rectangle rather than the original atlas
    /// rectangle. Stationary tiles (whose rectangle does not change) are
    /// omitted since they do not generate a texture operation. This is mainly
    /// useful for testing and for tooling that wants to verify where each
    /// moving tile ends up.
    pub fn tile_moves(&self) -> Vec<TileMove> {
        // Map each spilled tile to its temporary scratch rectangle.
        let mut spilled = Vec::new();
        for step in &self.steps {
            if let MigrationStep::SpillToScratch { id, temporary, .. } = step {
                spilled.push((*id, *temporary));
            }
        }

        let mut result = Vec::new();
        for step in &self.steps {
            match step {
                MigrationStep::Copy { id, from, to } => {
                    result.push(TileMove {
                        id: *id,
                        old_rectangle: *from,
                        new_rectangle: *to,
                    });
                }
                MigrationStep::RestoreFromScratch {
                    id,
                    temporary,
                    destination,
                } => {
                    let source = spilled
                        .iter()
                        .find(|(spilled_id, _)| spilled_id == id)
                        .map(|(_, rect)| *rect)
                        .unwrap_or(*temporary);
                    result.push(TileMove {
                        id: *id,
                        old_rectangle: source,
                        new_rectangle: *destination,
                    });
                }
                MigrationStep::SpillToScratch { .. } => {}
            }
        }

        result
    }
}

/// Build an ordered [`MigrationPlan`] that moves every tile from its old
/// rectangle to its new rectangle without corrupting any texel.
///
/// Direct copies are emitted in dependency order. Tiles whose source and
/// destination participate in a dependency cycle are routed through a scratch
/// texture instead; see the [module-level documentation](index.html).
pub fn plan_migration(moves: &[TileMove]) -> MigrationPlan {
    let num_moves = moves.len();

    for mv in moves {
        assert_eq!(
            mv.old_rectangle.size(),
            mv.new_rectangle.size(),
            "TileMove old and new rectangles must have the same size",
        );
    }

    // Debug-only validation of the two layouts being non-overlapping.
    debug_assert!(
        layout_is_disjoint(moves, true),
        "overlapping old rectangles"
    );
    debug_assert!(
        layout_is_disjoint(moves, false),
        "overlapping new rectangles"
    );

    // Build the dependency graph: an edge u -> t means u must be copied before
    // t because u's source overlaps t's destination. A tile that stays put
    // (identical source and destination) needs no operation and is ignored.
    // Other self overlaps (the tile shifts but the rectangles still intersect)
    // are kept as self loops: such a tile cannot be copied in place either and
    // has to be routed through the scratch buffer.
    let mut adjacency: Vec<Vec<u32>> = vec![Vec::new(); num_moves];
    let mut indegree = vec![0u32; num_moves];
    for u in 0..num_moves {
        for t in 0..num_moves {
            let self_noop = u == t && moves[u].old_rectangle == moves[u].new_rectangle;
            if !self_noop && moves[u].old_rectangle.intersects(&moves[t].new_rectangle) {
                adjacency[u].push(t as u32);
                indegree[t] += 1;
            }
        }
    }

    let mut remaining = vec![true; num_moves];
    let mut ready: Vec<u32> = (0..num_moves)
        .filter(|i| indegree[*i] == 0)
        .map(|i| i as u32)
        .collect();

    let mut steps = Vec::new();
    let mut scratch_width = 0;
    let mut scratch_height = 0;
    // Spilled tiles waiting for their final restore, with their scratch slot.
    let mut pending_restores: Vec<(u32, Rectangle)> = Vec::new();
    let mut remaining_count = num_moves;

    while remaining_count > 0 {
        // Kahn's algorithm: emit every node whose dependencies are resolved.
        while let Some(u) = ready.pop() {
            if !remaining[u as usize] {
                continue;
            }
            remaining[u as usize] = false;
            remaining_count -= 1;

            let mv = &moves[u as usize];
            // A tile that does not actually move needs no texture operation.
            if mv.old_rectangle != mv.new_rectangle {
                steps.push(MigrationStep::Copy {
                    id: mv.id,
                    from: mv.old_rectangle,
                    to: mv.new_rectangle,
                });
            }

            for &v in &adjacency[u as usize] {
                if remaining[v as usize] {
                    indegree[v as usize] -= 1;
                    if indegree[v as usize] == 0 {
                        ready.push(v);
                    }
                }
            }
        }

        if remaining_count == 0 {
            break;
        }

        // No ready node means the remaining graph contains at least one cycle.
        // Spill one tile of a cycle into the scratch buffer to break it.
        let cycle = find_cycle(&adjacency, &remaining);
        debug_assert!(!cycle.is_empty(), "expected a dependency cycle");
        let spilled = cycle[0];

        let mv = &moves[spilled as usize];
        let tile_size = mv.old_rectangle.size();
        let temporary = Rectangle {
            min: point2(0, scratch_height),
            max: point2(tile_size.width, scratch_height + tile_size.height),
        };
        scratch_width = core::cmp::max(scratch_width, tile_size.width);
        scratch_height += tile_size.height;

        steps.push(MigrationStep::SpillToScratch {
            id: mv.id,
            source: mv.old_rectangle,
            temporary,
        });
        pending_restores.push((spilled, temporary));

        // Remove the spilled node from the graph, unblocking its successors.
        remaining[spilled as usize] = false;
        remaining_count -= 1;
        for &v in &adjacency[spilled as usize] {
            if remaining[v as usize] {
                indegree[v as usize] -= 1;
                if indegree[v as usize] == 0 {
                    ready.push(v);
                }
            }
        }
    }

    // All in-place copies are done; restore every spilled tile last. Scratch
    // slots live in a separate texture and destinations don't overlap, so the
    // restore order does not matter.
    for (index, temporary) in pending_restores {
        let mv = &moves[index as usize];
        steps.push(MigrationStep::RestoreFromScratch {
            id: mv.id,
            temporary,
            destination: mv.new_rectangle,
        });
    }

    MigrationPlan {
        steps,
        scratch_size: size2(scratch_width, scratch_height),
    }
}

/// Iterative depth-first search returning one of the cycles remaining in the
/// graph. The returned vector is the sequence of nodes making up the cycle
/// (a single node for a self-loop).
fn find_cycle(adjacency: &[Vec<u32>], remaining: &[bool]) -> Vec<u32> {
    let num_nodes = adjacency.len();
    // 0 = unvisited, 1 = on the current DFS path, 2 = fully explored.
    let mut color = vec![0u8; num_nodes];

    for start in 0..num_nodes {
        if !remaining[start] || color[start] != 0 {
            continue;
        }

        color[start] = 1;
        let mut stack: Vec<(u32, usize)> = vec![(start as u32, 0)];

        while let Some(&(node, next_edge)) = stack.last() {
            let edges = &adjacency[node as usize];
            if next_edge < edges.len() {
                let neighbor = edges[next_edge];
                stack.last_mut().unwrap().1 += 1;

                if !remaining[neighbor as usize] {
                    continue;
                }

                match color[neighbor as usize] {
                    0 => {
                        color[neighbor as usize] = 1;
                        stack.push((neighbor, 0));
                    }
                    1 => {
                        // Back edge: everything on the stack from the neighbor
                        // to the top forms a cycle.
                        let cycle_start = stack
                            .iter()
                            .position(|(candidate, _)| *candidate == neighbor)
                            .unwrap();
                        return stack[cycle_start..]
                            .iter()
                            .map(|(candidate, _)| *candidate)
                            .collect();
                    }
                    _ => {}
                }
            } else {
                color[node as usize] = 2;
                stack.pop();
            }
        }
    }

    Vec::new()
}

fn layout_is_disjoint(moves: &[TileMove], old: bool) -> bool {
    let rectangle_of = |tile_move: &TileMove| {
        if old {
            tile_move.old_rectangle
        } else {
            tile_move.new_rectangle
        }
    };

    for (i, tile_move) in moves.iter().enumerate() {
        let rect_i = rectangle_of(tile_move);
        for other in moves.iter().skip(i + 1) {
            if rect_i.intersects(&rectangle_of(other)) {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{size2, AllocId};
    use std::vec::Vec;

    fn rect(x0: i32, y0: i32, x1: i32, y1: i32) -> Rectangle {
        Rectangle {
            min: point2(x0, y0),
            max: point2(x1, y1),
        }
    }

    fn mv(id: u32, old: Rectangle, new: Rectangle) -> TileMove {
        TileMove {
            id: AllocId::deserialize(id),
            old_rectangle: old,
            new_rectangle: new,
        }
    }

    /// Minimal pixel-accurate texture simulator used to verify that executing
    /// a plan preserves each tile's content and final correspondence.
    struct Simulator {
        width: i32,
        atlas: Vec<u32>,
        scratch: Vec<u32>,
        scratch_width: i32,
    }

    impl Simulator {
        fn new(width: i32, height: i32) -> Self {
            Simulator {
                width,
                atlas: vec![0; (width * height) as usize],
                scratch: Vec::new(),
                scratch_width: 0,
            }
        }

        fn paint(&mut self, rectangle: Rectangle, color: u32) {
            for y in rectangle.min.y..rectangle.max.y {
                for x in rectangle.min.x..rectangle.max.x {
                    self.atlas[(y * self.width + x) as usize] = color;
                }
            }
        }

        fn atlas_pixel(&self, x: i32, y: i32) -> u32 {
            self.atlas[(y * self.width + x) as usize]
        }

        fn atlas_blit(&mut self, from: Rectangle, to: Rectangle) {
            assert_eq!(from.size(), to.size());
            let width = from.size().width;
            let height = from.size().height;
            let mut buffer = vec![0u32; (width * height) as usize];
            for y in 0..height {
                for x in 0..width {
                    buffer[(y * width + x) as usize] =
                        self.atlas_pixel(from.min.x + x, from.min.y + y);
                }
            }
            for y in 0..height {
                for x in 0..width {
                    self.atlas[((to.min.y + y) * self.width + to.min.x + x) as usize] =
                        buffer[(y * width + x) as usize];
                }
            }
        }

        fn scratch_height(&self) -> i32 {
            if self.scratch.is_empty() {
                0
            } else {
                self.scratch.len() as i32 / self.scratch_width
            }
        }

        fn spill(&mut self, source: Rectangle, temporary: Rectangle) {
            let required_width = temporary.max.x;
            let required_height = temporary.max.y;
            let old_width = self.scratch_width;
            let new_width = core::cmp::max(old_width, required_width);
            let mut resized = vec![0u32; (new_width * required_height) as usize];
            if !self.scratch.is_empty() {
                let old_height = self.scratch_height();
                for y in 0..old_height {
                    for x in 0..old_width {
                        resized[(y * new_width + x) as usize] =
                            self.scratch[(y * old_width + x) as usize];
                    }
                }
            }
            self.scratch = resized;
            self.scratch_width = new_width;

            for y in 0..source.size().height {
                for x in 0..source.size().width {
                    let value = self.atlas_pixel(source.min.x + x, source.min.y + y);
                    self.scratch
                        [((temporary.min.y + y) * new_width + temporary.min.x + x) as usize] =
                        value;
                }
            }
        }

        fn restore(&mut self, temporary: Rectangle, destination: Rectangle) {
            assert_eq!(temporary.size(), destination.size());
            let scratch_width = self.scratch_width;
            for y in 0..destination.size().height {
                for x in 0..destination.size().width {
                    let value = self.scratch
                        [((temporary.min.y + y) * scratch_width + temporary.min.x + x) as usize];
                    self.atlas
                        [((destination.min.y + y) * self.width + destination.min.x + x) as usize] =
                        value;
                }
            }
        }

        fn execute(&mut self, plan: &MigrationPlan) {
            for step in plan.steps() {
                match *step {
                    MigrationStep::Copy { from, to, .. } => self.atlas_blit(from, to),
                    MigrationStep::SpillToScratch {
                        source, temporary, ..
                    } => self.spill(source, temporary),
                    MigrationStep::RestoreFromScratch {
                        temporary,
                        destination,
                        ..
                    } => self.restore(temporary, destination),
                }
            }
        }

        /// Every pixel of the rectangle must contain the expected color.
        fn assert_rectangle_is(&self, rectangle: Rectangle, color: u32) {
            for y in rectangle.min.y..rectangle.max.y {
                for x in rectangle.min.x..rectangle.max.x {
                    assert_eq!(
                        self.atlas_pixel(x, y),
                        color,
                        "pixel ({}, {}) has the wrong content",
                        x,
                        y,
                    );
                }
            }
        }
    }

    fn color_of(index: usize) -> u32 {
        // 0 is reserved for "empty".
        index as u32 + 1
    }

    fn run_and_verify(width: i32, height: i32, moves: &[TileMove]) -> MigrationPlan {
        let plan = plan_migration(moves);
        let mut simulator = Simulator::new(width, height);
        for (index, tile_move) in moves.iter().enumerate() {
            simulator.paint(tile_move.old_rectangle, color_of(index));
        }
        simulator.execute(&plan);

        // Each tile must now occupy its destination with its own content.
        for (index, tile_move) in moves.iter().enumerate() {
            simulator.assert_rectangle_is(tile_move.new_rectangle, color_of(index));
        }

        plan
    }

    #[test]
    fn no_overlap_direct_copies() {
        let moves = [
            mv(1, rect(0, 0, 10, 10), rect(40, 0, 50, 10)),
            mv(2, rect(10, 0, 20, 10), rect(50, 0, 60, 10)),
            mv(3, rect(20, 0, 30, 10), rect(60, 0, 70, 10)),
            mv(4, rect(30, 0, 40, 10), rect(70, 0, 80, 10)),
        ];

        let plan = run_and_verify(100, 10, &moves);
        assert!(!plan.needs_scratch());
        assert_eq!(plan.scratch_size(), size2(0, 0));
        assert_eq!(plan.steps().len(), 4);
        assert!(plan
            .steps()
            .iter()
            .all(|step| matches!(step, MigrationStep::Copy { .. })));
    }

    #[test]
    fn two_tile_swap_uses_scratch() {
        let moves = [
            mv(1, rect(0, 0, 10, 10), rect(10, 0, 20, 10)),
            mv(2, rect(10, 0, 20, 10), rect(0, 0, 10, 10)),
        ];

        let plan = run_and_verify(20, 10, &moves);
        assert!(plan.needs_scratch());
        assert_eq!(plan.scratch_size(), size2(10, 10));

        let spills = plan
            .steps()
            .iter()
            .filter(|step| matches!(step, MigrationStep::SpillToScratch { .. }))
            .count();
        let restores = plan
            .steps()
            .iter()
            .filter(|step| matches!(step, MigrationStep::RestoreFromScratch { .. }))
            .count();
        assert_eq!(spills, 1);
        assert_eq!(restores, 1);

        // tile_moves reports one effective move per input tile.
        assert_eq!(plan.tile_moves().len(), 2);
    }

    #[test]
    fn three_tile_cycle() {
        // A -> B's spot, B -> C's spot, C -> A's spot (10x10 tiles in a row).
        let moves = [
            mv(1, rect(0, 0, 10, 10), rect(10, 0, 20, 10)),
            mv(2, rect(10, 0, 20, 10), rect(20, 0, 30, 10)),
            mv(3, rect(20, 0, 30, 10), rect(0, 0, 10, 10)),
        ];

        let plan = run_and_verify(30, 10, &moves);
        assert!(plan.needs_scratch());
        assert_eq!(plan.scratch_size(), size2(10, 10));
    }

    #[test]
    fn shifted_self_overlapping_tile() {
        // The tile overlaps its own destination: a self-loop, which also has
        // to go through scratch.
        let moves = [mv(1, rect(0, 0, 10, 10), rect(5, 0, 15, 10))];

        let plan = run_and_verify(20, 10, &moves);
        assert!(plan.needs_scratch());
        assert_eq!(plan.scratch_size(), size2(10, 10));
        assert_eq!(plan.steps().len(), 2);
    }

    #[test]
    fn noop_tile_emits_nothing() {
        let moves = [
            mv(1, rect(0, 0, 10, 10), rect(0, 0, 10, 10)),
            mv(2, rect(10, 0, 20, 10), rect(20, 0, 30, 10)),
        ];

        let plan = run_and_verify(30, 10, &moves);
        // The stationary tile produces no step at all.
        assert_eq!(plan.steps().len(), 1);
        match plan.steps()[0] {
            MigrationStep::Copy { id, .. } => assert_eq!(id, AllocId::deserialize(2)),
            _ => panic!(),
        }
    }

    #[test]
    fn empty_plan() {
        let plan = plan_migration(&[]);
        assert!(!plan.needs_scratch());
        assert!(plan.steps().is_empty());
        assert!(plan.tile_moves().is_empty());
    }

    #[test]
    #[should_panic]
    fn mismatched_sizes_rejected() {
        let moves = [mv(1, rect(0, 0, 10, 10), rect(0, 0, 11, 10))];
        plan_migration(&moves);
    }

    /// Deterministic linear congruential generator for randomized tests.
    struct Lcg(u64);

    impl Lcg {
        fn next_i32(&mut self, modulus: i32) -> i32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as i32).rem_euclid(modulus)
        }
    }

    /// Place rectangles of the given cell-space sizes into a grid without
    /// overlap, returning pixel-space rectangles.
    fn place_on_grid(sizes: &[(i32, i32)], grid: i32, cell: i32, rng: &mut Lcg) -> Vec<Rectangle> {
        let mut placed: Vec<Rectangle> = Vec::new();
        for &(width_cells, height_cells) in sizes {
            loop {
                let x = rng.next_i32(grid - width_cells + 1);
                let y = rng.next_i32(grid - height_cells + 1);
                let candidate = rect(
                    x * cell,
                    y * cell,
                    (x + width_cells) * cell,
                    (y + height_cells) * cell,
                );
                if placed.iter().all(|other| !other.intersects(&candidate)) {
                    placed.push(candidate);
                    break;
                }
            }
        }
        placed
    }

    #[test]
    fn randomized_plans_preserve_content() {
        let grid = 8;
        let cell = 8;
        let atlas_size = grid * cell;

        for seed in 0..200u64 {
            let mut rng = Lcg(seed.wrapping_add(0x9e3779b97f4a7c15));
            let num_tiles = 1 + rng.next_i32(10) as usize;

            let sizes: Vec<(i32, i32)> = (0..num_tiles)
                .map(|_| (1 + rng.next_i32(2), 1 + rng.next_i32(2)))
                .collect();

            let old_layout = place_on_grid(&sizes, grid, cell, &mut rng);
            // A different seed produces a distinct, still valid layout.
            let mut rng2 = Lcg(seed.wrapping_add(0x517cc1b727220a95));
            let new_layout = place_on_grid(&sizes, grid, cell, &mut rng2);

            let moves: Vec<TileMove> = old_layout
                .iter()
                .zip(new_layout.iter())
                .enumerate()
                .map(|(index, (old, new))| mv((index + 1) as u32, *old, *new))
                .collect();

            let plan = run_and_verify(atlas_size, atlas_size, &moves);

            // Scratch slots must fit inside the advertised scratch size.
            for step in plan.steps() {
                if let MigrationStep::SpillToScratch { temporary, .. } = step {
                    assert!(temporary.max.x <= plan.scratch_size().width);
                    assert!(temporary.max.y <= plan.scratch_size().height);
                    assert_eq!(temporary.min.x, 0);
                }
            }

            // Every moving tile appears exactly once in the effective moves;
            // stationary tiles produce no operation.
            let effective = plan.tile_moves();
            let moving: Vec<&TileMove> = moves
                .iter()
                .filter(|tile_move| tile_move.old_rectangle != tile_move.new_rectangle)
                .collect();
            assert_eq!(effective.len(), moving.len());
            for tile_move in &moving {
                assert!(effective
                    .iter()
                    .any(|candidate| candidate.id == tile_move.id));
            }
        }
    }

    #[test]
    fn scratch_slots_are_stacked_and_non_overlapping() {
        // Two independent 2-tile swaps force two spills of different sizes.
        let moves = [
            mv(1, rect(0, 0, 10, 10), rect(10, 0, 20, 10)),
            mv(2, rect(10, 0, 20, 10), rect(0, 0, 10, 10)),
            mv(3, rect(0, 10, 20, 20), rect(20, 10, 40, 20)),
            mv(4, rect(20, 10, 40, 20), rect(0, 10, 20, 20)),
        ];

        let plan = run_and_verify(40, 20, &moves);
        let temporaries: Vec<Rectangle> = plan
            .steps()
            .iter()
            .filter_map(|step| match step {
                MigrationStep::SpillToScratch { temporary, .. } => Some(*temporary),
                _ => None,
            })
            .collect();

        assert_eq!(temporaries.len(), 2);
        for (i, slot) in temporaries.iter().enumerate() {
            for other in &temporaries[..i] {
                assert!(!slot.intersects(other));
            }
        }
        // The widest (20px) and stacked heights (10 + 10) define scratch size.
        assert_eq!(plan.scratch_size(), size2(20, 20));
    }
}
