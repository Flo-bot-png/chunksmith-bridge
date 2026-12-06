//! The far terrain's geometry: a region's surface ([`ColMap`]) as blocky quads of `cell` × `cell`
//! columns, the tops and the walls down to lower neighbours, shaded as Minecraft shades block
//! faces. Runs of equal cells are joined into one quad. At the region's edge and next to unknown
//! columns walls hang a little lower (a skirt), so neighbouring regions at another detail never
//! leave a gap.
//!
//! Vertices are 16 bytes: the position relative to the region's corner (x, z in 0..512, y as
//! is) as three f32, then the colour as R, G, B bytes and the material ([`material`]) in the
//! fourth byte, which the shader reads to pick its texture. Four vertices make a quad.

use crate::colmap::{ColMap, EMPTY, SIZE};
use std::collections::HashMap;

pub const VERTEX_BYTES: usize = 16;

const SHADE_NS: f32 = 0.8;
const SHADE_EW: f32 = 0.6;
/// Tops as on a map: brighter where higher than the neighbour to the north, darker where lower.
const TOP_HIGHER: f32 = 1.08;
const TOP_LOWER: f32 = 0.9;
/// The foot of a wall, darker than its top: a cheap ambient occlusion.
const WALL_FOOT: f32 = 0.7;

/// Cells this big and bigger would be a smooth surface (each corner at the mean height of the
/// cells around it, shaded by its slope) instead of blocky steps. Off: the player wants the far
/// land in blocks, as the world is (2026-12-06).
pub const SMOOTH_FROM: usize = usize::MAX;
/// Blocks of a wall's top that show the top block; below, what lies under it.
const TOP_BAND: f32 = 1.0;
/// How much a slope darkens or brightens a smooth cell, per block it rises over a block.
const SLOPE_SHADE: f32 = 0.6;

/// Colour steps of far cells.
const QUANT: u32 = 8;

/// How far below a water block's top its surface lies (vanilla draws it 8/9 high).
const WATER_DIP: f32 = 1.0 / 9.0;

/// A wall's foot, against its top: leaves darker, as the shade under a canopy.
fn foot(mat: u8) -> f32 {
    if mat == MAT_LEAVES { WALL_FOOT * 0.6 } else { WALL_FOOT }
}

/// Materials, as far_terrain.fsh knows them.
pub const MAT_ROUGH: u8 = 0;
pub const MAT_GRASS: u8 = 1;
pub const MAT_LEAVES: u8 = 2;
pub const MAT_WATER: u8 = 3;
pub const MAT_SMOOTH: u8 = 4;

/// The far terrain's material of a map colour id (`MapColor`).
pub fn material(map: u8) -> u8 {
    match map {
        1 => MAT_GRASS,
        7 => MAT_LEAVES,
        12 => MAT_WATER,
        // Sand, ice, snow.
        2 | 5 | 8 => MAT_SMOOTH,
        _ => MAT_ROUGH,
    }
}

fn rgba(rgb: u32, shade: f32, mat: u8) -> [u8; 4] {
    let ch = |s: u32| (((rgb >> s) & 255) as f32 * shade).round().clamp(0.0, 255.0) as u8;
    [ch(16), ch(8), ch(0), mat]
}

fn quad(out: &mut Vec<u8>, corners: [[f32; 3]; 4], color: [u8; 4]) {
    quad_colors(out, corners, [color; 4]);
}

fn quad_colors(out: &mut Vec<u8>, corners: [[f32; 3]; 4], colors: [[u8; 4]; 4]) {
    for (c, color) in corners.into_iter().zip(colors) {
        for v in c {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&color);
    }
}

/// A region's cells of `cell` columns: the ground (where a column is a canopy, the ground under
/// it) and, where most columns of a cell are canopy, the canopy over it. A height is the upper
/// quartile of the cell's known columns, not the highest: one tree doesn't raise a whole far cell
/// into a tower. The colour is the average of the columns at about that height, so far land
/// doesn't flicker between the colours of single blocks.
fn cells(map: &ColMap, cell: usize) -> (Grid, Canopy) {
    let n = SIZE / cell;
    let mut top = vec![EMPTY; n * n];
    let mut rgb = vec![0; n * n];
    let mut mat = vec![MAT_ROUGH; n * n];
    let mut under = vec![0u32; n * n];
    let mut canopy = Canopy { top: vec![EMPTY; n * n], bottom: vec![EMPTY; n * n], rgb: vec![0; n * n], mat: vec![MAT_LEAVES; n * n], trunk: vec![0; n * n] };
    // Rounded a little: invisible far away, and equal neighbours join into one quad.
    let q = |v: u32| ((v + QUANT / 2) / QUANT * QUANT).min(255);
    let pack = |sum: [u32; 3], count: u32| {
        let avg = |v: u32| q((v + count / 2) / count.max(1));
        (avg(sum[0]) << 16) | (avg(sum[1]) << 8) | avg(sum[2])
    };
    let add = |sum: &mut [u32; 3], c: u32| {
        sum[0] += (c >> 16) & 255;
        sum[1] += (c >> 8) & 255;
        sum[2] += c & 255;
    };
    let quartile = |v: &mut Vec<i16>| {
        let k = (v.len() * 3 / 4).min(v.len() - 1);
        *v.select_nth_unstable(k).1
    };
    let mut grounds: Vec<i16> = Vec::with_capacity(cell * cell);
    let mut canopies: Vec<i16> = Vec::with_capacity(cell * cell);
    for cz in 0..n {
        for cx in 0..n {
            grounds.clear();
            canopies.clear();
            let columns = || (cz * cell..(cz + 1) * cell).flat_map(move |z| (cx * cell..(cx + 1) * cell).map(move |x| z * SIZE + x));
            // A column's ground: under its canopy, if it has one.
            let surface = |i: usize| if map.ground[i] != EMPTY { map.ground[i] } else { map.top[i] };
            for i in columns() {
                if map.top[i] == EMPTY {
                    continue;
                }
                grounds.push(surface(i));
                if map.ground[i] != EMPTY {
                    canopies.push(map.top[i]);
                }
            }
            if grounds.is_empty() {
                continue;
            }
            let known = grounds.len();
            let h = quartile(&mut grounds);
            let (mut sum, mut count, mut below, mut below_count, mut kind) = ([0u32; 3], 0u32, [0u32; 3], 0u32, None);
            for i in columns() {
                if map.top[i] == EMPTY {
                    continue;
                }
                let (t, c, k) = if map.ground[i] != EMPTY { (map.ground[i], map.ground_rgb[i], map.ground_kind[i]) } else { (map.top[i], map.rgb[i], map.kind[i]) };
                if t == h && kind.is_none() {
                    kind = Some(k);
                }
                if t >= h - 2 {
                    add(&mut sum, c);
                    count += 1;
                    let u = map.under[i];
                    if u != 0 && map.ground[i] == EMPTY {
                        add(&mut below, u);
                        below_count += 1;
                    }
                }
            }
            let at = cz * n + cx;
            top[at] = h;
            rgb[at] = pack(sum, count);
            mat[at] = material(kind.unwrap_or(0));
            if below_count > 0 {
                under[at] = 0x0100_0000 | pack(below, below_count);
            }
            // Much of it canopy: a canopy layer over the ground, a few blocks thick (a cell of a
            // thinner wood shows its ground only).
            if canopies.len() * 5 >= known * 2 {
                let ct = quartile(&mut canopies);
                if ct > h {
                    let (mut sum, mut count, mut kind) = ([0u32; 3], 0u32, None);
                    let (mut bark, mut trunks) = ([0u32; 3], 0u32);
                    for i in columns() {
                        if map.ground[i] != EMPTY && map.top[i] >= ct - 2 {
                            add(&mut sum, map.rgb[i]);
                            count += 1;
                            kind.get_or_insert(map.kind[i]);
                        }
                        if map.trunk[i] != 0 {
                            add(&mut bark, map.trunk[i]);
                            trunks += 1;
                        }
                    }
                    // Trunks while they are more than a speck: up to cells of four.
                    if trunks > 0 && cell <= TRUNK_CELLS {
                        canopy.trunk[at] = 0x0100_0000 | pack(bark, trunks);
                    }
                    canopy.top[at] = ct;
                    canopy.bottom[at] = (ct - CANOPY_DEPTH + 1).max(h + 1);
                    canopy.rgb[at] = pack(sum, count);
                    canopy.mat[at] = material(kind.unwrap_or(0));
                }
            }
        }
    }
    ((n, top, rgb, mat, under), canopy)
}

/// A canopy layer: its top and bottom block ([`EMPTY`] where none), colour, material, and the
/// colour of a trunk under it (`0x01RRGGBB`, 0 none).
struct Canopy {
    top: Vec<i16>,
    bottom: Vec<i16>,
    rgb: Vec<u32>,
    mat: Vec<u8>,
    trunk: Vec<u32>,
}

/// The biggest cells that still draw trunks.
const TRUNK_CELLS: usize = 4;

/// Blocks a canopy is thick at most (the ground shows below it).
const CANOPY_DEPTH: i16 = 4;

/// A region's cells of one size: their count a side, top, colour, material and the colour
/// below the surface (`0x01RRGGBB`, 0 unknown).
type Grid = (usize, Vec<i16>, Vec<u32>, Vec<u8>, Vec<u32>);

/// A wall from `y1` down to `y0` between the points `a` and `b` (x, z). It shows its cell's top
/// block only along its top edge (one block, as a grass block's side is green only at the top)
/// and what lies below (`under`) further down, as a cliff does; darker towards its foot. (The
/// top block stretched down a whole cliff looked smeared.)
#[allow(clippy::too_many_arguments)]
fn wall(out: &mut Vec<u8>, a: [f32; 2], b: [f32; 2], y0: f32, y1: f32, rgb: u32, under: u32, mat: u8, shade: f32) {
    let corners = |top: f32, bottom: f32| [[a[0], top, a[1]], [a[0], bottom, a[1]], [b[0], bottom, b[1]], [b[0], top, b[1]]];
    let band = TOP_BAND;
    if under == 0 || y1 - y0 <= band + 0.5 {
        let (hi, lo) = (rgba(rgb, shade, mat), rgba(rgb, shade * foot(mat), mat));
        quad_colors(out, corners(y1, y0), [hi, lo, lo, hi]);
        return;
    }
    let split = y1 - band;
    let (hi, mid) = (rgba(rgb, shade, mat), rgba(rgb, shade * 0.9, mat));
    quad_colors(out, corners(y1, split), [hi, mid, mid, hi]);
    let rock = under & 0xFF_FFFF;
    let (top, lo) = (rgba(rock, shade * 0.92, MAT_ROUGH), rgba(rock, shade * foot(mat), MAT_ROUGH));
    quad_colors(out, corners(split, y0), [top, lo, lo, top]);
}

/// Tiles a region side: each tile ([`TILE`] blocks square) has its own detail.
pub const TILES: usize = 8;
pub const TILE: usize = SIZE / TILES;

/// The quads of a region at `cell` (1, 2, 4 ... 128) columns a cell everywhere: vertex bytes.
#[cfg(test)]
pub fn build(map: &ColMap, cell: usize) -> Vec<u8> {
    build_tiles(map, &[cell; TILES * TILES])
}

/// The quads of a region, each tile (row by row, x first) at its own cell size; 0 leaves the
/// tile out. Next to a tile of another size walls hang down as a skirt, so the step never
/// leaves a gap.
pub fn build_tiles(map: &ColMap, tiles: &[usize; TILES * TILES]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sizes: Vec<usize> = tiles.iter().copied().filter(|&c| c > 0).map(|c| c.clamp(1, TILE)).collect();
    sizes.sort_unstable();
    sizes.dedup();
    for cell in sizes {
        let (grid, canopy) = cells(map, cell);
        let per = TILE / cell;
        let mine: Vec<bool> = tiles.iter().map(|&c| c > 0 && c.clamp(1, TILE) == cell).collect();
        for t in 0..TILES * TILES {
            if mine[t] {
                let (tx, tz) = (t % TILES, t / TILES);
                let range = [tx * per, tz * per, (tx + 1) * per, (tz + 1) * per];
                emit(&mut out, &grid, cell, range, &mine);
                emit_canopy(&mut out, &canopy, &grid.1, grid.0, cell, range, &mine);
            }
        }
    }
    out
}

/// The quads of the cells `range` ([x0, z0, x1, z1] in cells) of a region's `grid` of `cell`
/// columns a cell. Neighbours count only in tiles of the same size (`mine`).
fn emit(out: &mut Vec<u8>, grid: &Grid, cell: usize, range: [usize; 4], mine: &[bool]) {
    if cell >= SMOOTH_FROM {
        emit_smooth(out, grid, cell, range, mine);
        return;
    }
    let (n, top, rgb, mat, under) = (grid.0, &grid.1, &grid.2, &grid.3, &grid.4);
    let [x_lo, z_lo, x_hi, z_hi] = range;
    let per = TILE / cell;
    let skirt = (cell as i16 * 2).max(16);
    let s = cell as f32;
    let at = |cx: isize, cz: isize| -> Option<i16> {
        if cx < 0 || cz < 0 || cx >= n as isize || cz >= n as isize {
            return None;
        }
        let (cx, cz) = (cx as usize, cz as usize);
        if !mine[(cz / per) * TILES + cx / per] {
            return None;
        }
        let t = top[cz * n + cx];
        (t != EMPTY).then_some(t)
    };
    // The height a wall of a cell `h` high goes down to, next to the cell at (cx, cz).
    let floor = |h: i16, cx: isize, cz: isize| -> i16 { at(cx, cz).unwrap_or(h - skirt) };

    // Tops, joined along x, shaded by the step to the north.
    let relief = |cx: usize, cz: usize| -> f32 {
        let h = top[cz * n + cx];
        match at(cx as isize, cz as isize - 1) {
            Some(north) if h > north => TOP_HIGHER,
            Some(north) if h < north => TOP_LOWER,
            _ => 1.0,
        }
    };
    // Runs along x, then runs of equal runs along z joined into rectangles.
    // Open rectangles by (x0, x1, height, colour, material, shade): the row they started in.
    let mut open: HashMap<(usize, usize, i16, u32, u8, u32), usize> = HashMap::new();
    let flush = |out: &mut Vec<u8>, (x0, x1, h, c, m, shade): (usize, usize, i16, u32, u8, u32), z0: usize, z1: usize| {
        // Water's surface lies where the world draws it, a ninth below the block's top.
        let y = if m == MAT_WATER { f32::from(h) + 1.0 - WATER_DIP } else { f32::from(h) + 1.0 };
        let (x0, x1, z0, z1) = (x0 as f32 * s, x1 as f32 * s, z0 as f32 * s, z1 as f32 * s);
        quad(out, [[x0, y, z0], [x0, y, z1], [x1, y, z1], [x1, y, z0]], rgba(c, f32::from_bits(shade), m));
    };
    for cz in z_lo..z_hi {
        let mut row: Vec<(usize, usize, i16, u32, u8, u32)> = Vec::new();
        let mut cx = x_lo;
        while cx < x_hi {
            let i = cz * n + cx;
            let h = top[i];
            if h == EMPTY {
                cx += 1;
                continue;
            }
            let shade = relief(cx, cz);
            let mut end = cx + 1;
            while end < x_hi && top[cz * n + end] == h && rgb[cz * n + end] == rgb[i] && mat[cz * n + end] == mat[i] && relief(end, cz) == shade {
                end += 1;
            }
            row.push((cx, end, h, rgb[i], mat[i], shade.to_bits()));
            cx = end;
        }
        // Rectangles this row doesn't continue end above it.
        let ended: Vec<_> = open.keys().filter(|k| !row.contains(k)).copied().collect();
        for key in ended {
            let z0 = open.remove(&key).unwrap_or(cz);
            flush(out, key, z0, cz);
        }
        for key in row {
            open.entry(key).or_insert(cz);
        }
    }
    let mut rest: Vec<_> = open.into_iter().collect();
    rest.sort_unstable_by_key(|(k, z0)| (*z0, k.0));
    for (key, z0) in rest {
        flush(out, key, z0, z_hi);
    }

    // Walls facing north (-z) and south (+z), joined along x.
    for (dz, shade) in [(-1isize, SHADE_NS), (1, SHADE_NS)] {
        for cz in z_lo..z_hi {
            let mut cx = x_lo;
            while cx < x_hi {
                let i = cz * n + cx;
                let h = top[i];
                let low = if h == EMPTY { h } else { floor(h, cx as isize, cz as isize + dz) };
                if h == EMPTY || low >= h {
                    cx += 1;
                    continue;
                }
                let mut end = cx + 1;
                while end < x_hi
                    && top[cz * n + end] == h
                    && rgb[cz * n + end] == rgb[i]
                    && mat[cz * n + end] == mat[i]
                    && floor(h, end as isize, cz as isize + dz) == low
                {
                    end += 1;
                }
                let z = if dz < 0 { cz as f32 * s } else { (cz + 1) as f32 * s };
                let (x0, x1, y0, y1) = (cx as f32 * s, end as f32 * s, f32::from(low) + 1.0, f32::from(h) + 1.0);
                wall(out, [x0, z], [x1, z], y0, y1, rgb[i], under[i], mat[i], shade);
                cx = end;
            }
        }
    }

    // Walls facing west (-x) and east (+x), joined along z.
    for (dx, shade) in [(-1isize, SHADE_EW), (1, SHADE_EW)] {
        for cx in x_lo..x_hi {
            let mut cz = z_lo;
            while cz < z_hi {
                let i = cz * n + cx;
                let h = top[i];
                let low = if h == EMPTY { h } else { floor(h, cx as isize + dx, cz as isize) };
                if h == EMPTY || low >= h {
                    cz += 1;
                    continue;
                }
                let mut end = cz + 1;
                while end < z_hi
                    && top[end * n + cx] == h
                    && rgb[end * n + cx] == rgb[i]
                    && mat[end * n + cx] == mat[i]
                    && floor(h, cx as isize + dx, end as isize) == low
                {
                    end += 1;
                }
                let x = if dx < 0 { cx as f32 * s } else { (cx + 1) as f32 * s };
                let (z0, z1, y0, y1) = (cz as f32 * s, end as f32 * s, f32::from(low) + 1.0, f32::from(h) + 1.0);
                wall(out, [x, z0], [x, z1], y0, y1, rgb[i], under[i], mat[i], shade);
                cz = end;
            }
        }
    }
    }


/// The canopies of the cells `range`: a layer a few blocks thick at the canopy's height, its
/// top, its underside and its sides, so the ground shows under trees instead of a column of
/// leaves down to it. Sides only where a neighbour's canopy doesn't cover them.
fn emit_canopy(out: &mut Vec<u8>, canopy: &Canopy, ground: &[i16], n: usize, cell: usize, range: [usize; 4], mine: &[bool]) {
    let [x_lo, z_lo, x_hi, z_hi] = range;
    let per = TILE / cell;
    let s = cell as f32;
    let at = |cx: isize, cz: isize| -> Option<(i16, i16)> {
        if cx < 0 || cz < 0 || cx >= n as isize || cz >= n as isize {
            return None;
        }
        let (cx, cz) = (cx as usize, cz as usize);
        if !mine[(cz / per) * TILES + cx / per] {
            return None;
        }
        let i = cz * n + cx;
        (canopy.top[i] != EMPTY).then(|| (canopy.top[i], canopy.bottom[i]))
    };
    for cz in z_lo..z_hi {
        let mut cx = x_lo;
        while cx < x_hi {
            let i = cz * n + cx;
            let Some((top, bottom)) = at(cx as isize, cz as isize) else {
                cx += 1;
                continue;
            };
            // Runs of equal canopy along x share their top and underside.
            let mut end = cx + 1;
            while end < x_hi {
                let j = cz * n + end;
                if canopy.top[j] != top || canopy.bottom[j] != bottom || canopy.rgb[j] != canopy.rgb[i] || canopy.mat[j] != canopy.mat[i] {
                    break;
                }
                end += 1;
            }
            let (x0, x1, z0, z1) = (cx as f32 * s, end as f32 * s, cz as f32 * s, (cz + 1) as f32 * s);
            let (y_top, y_bottom) = (f32::from(top) + 1.0, f32::from(bottom));
            quad(out, [[x0, y_top, z0], [x0, y_top, z1], [x1, y_top, z1], [x1, y_top, z0]], rgba(canopy.rgb[i], 1.0, canopy.mat[i]));
            quad(out, [[x0, y_bottom, z0], [x1, y_bottom, z0], [x1, y_bottom, z1], [x0, y_bottom, z1]], rgba(canopy.rgb[i], 0.5, canopy.mat[i]));
            cx = end;
        }
    }
    // Sides, cell by cell: what a neighbour's canopy doesn't cover.
    for cz in z_lo..z_hi {
        for cx in x_lo..x_hi {
            let Some((top, bottom)) = at(cx as isize, cz as isize) else { continue };
            let i = cz * n + cx;
            let (x0, x1, z0, z1) = (cx as f32 * s, (cx + 1) as f32 * s, cz as f32 * s, (cz + 1) as f32 * s);
            // A trunk from the ground up into the canopy: one block wide, in the cell's middle.
            if canopy.trunk[i] != 0 && ground[i] != EMPTY {
                let (y0, y1) = (f32::from(ground[i]) + 1.0, f32::from(bottom));
                if y1 > y0 {
                    let bark = canopy.trunk[i] & 0xFF_FFFF;
                    let (tx0, tz0) = (x0 + (s - 1.0) / 2.0, z0 + (s - 1.0) / 2.0);
                    let (tx1, tz1) = (tx0 + 1.0, tz0 + 1.0);
                    for (a, b, shade) in [([tx0, tz0], [tx1, tz0], SHADE_NS), ([tx0, tz1], [tx1, tz1], SHADE_NS), ([tx0, tz0], [tx0, tz1], SHADE_EW), ([tx1, tz0], [tx1, tz1], SHADE_EW)] {
                        wall(out, a, b, y0, y1, bark, 0, MAT_ROUGH, shade);
                    }
                }
            }
            let sides = [
                ((0isize, -1isize), [x0, z0], [x1, z0], SHADE_NS),
                ((0, 1), [x0, z1], [x1, z1], SHADE_NS),
                ((-1, 0), [x0, z0], [x0, z1], SHADE_EW),
                ((1, 0), [x1, z0], [x1, z1], SHADE_EW),
            ];
            for ((dx, dz), a, b, shade) in sides {
                let (y_top, y_bottom) = (f32::from(top) + 1.0, f32::from(bottom));
                match at(cx as isize + dx, cz as isize + dz) {
                    None => wall(out, a, b, y_bottom, y_top, canopy.rgb[i], 0, canopy.mat[i], shade),
                    Some((nt, nb)) => {
                        if top > nt {
                            wall(out, a, b, (f32::from(nt) + 1.0).max(y_bottom), y_top, canopy.rgb[i], 0, canopy.mat[i], shade);
                        }
                        if bottom < nb {
                            wall(out, a, b, y_bottom, f32::from(nb).min(y_top), canopy.rgb[i], 0, canopy.mat[i], shade);
                        }
                    }
                }
            }
        }
    }
}

/// The cells `range` of a region's `grid` as a smooth surface: one quad a cell, its corners at
/// the mean height of the known cells around them, lit from the north-west by its slope. Where
/// a neighbour is unknown or in a tile of another size, a skirt hangs down from the edge.
fn emit_smooth(out: &mut Vec<u8>, grid: &Grid, cell: usize, range: [usize; 4], mine: &[bool]) {
    let (n, top, rgb, mat, under) = (grid.0, &grid.1, &grid.2, &grid.3, &grid.4);
    let [x_lo, z_lo, x_hi, z_hi] = range;
    let per = TILE / cell;
    let s = cell as f32;
    let skirt = (cell as f32 * 2.0).max(16.0);
    // The surface height of a cell, if known and in a tile of this size.
    let height = |cx: isize, cz: isize| -> Option<f32> {
        if cx < 0 || cz < 0 || cx >= n as isize || cz >= n as isize {
            return None;
        }
        let (cx, cz) = (cx as usize, cz as usize);
        if !mine[(cz / per) * TILES + cx / per] {
            return None;
        }
        let i = cz * n + cx;
        (top[i] != EMPTY).then(|| f32::from(top[i]) + if mat[i] == MAT_WATER { 1.0 - WATER_DIP } else { 1.0 })
    };
    // A corner's height: the mean of the known cells touching it.
    let corner = |x: usize, z: usize, own: f32| -> f32 {
        let (x, z) = (x as isize, z as isize);
        let (mut sum, mut count) = (0.0, 0.0);
        for (dx, dz) in [(-1, -1), (0, -1), (-1, 0), (0, 0)] {
            if let Some(h) = height(x + dx, z + dz) {
                sum += h;
                count += 1.0;
            }
        }
        if count > 0.0 { sum / count } else { own }
    };
    for cz in z_lo..z_hi {
        for cx in x_lo..x_hi {
            let Some(own) = height(cx as isize, cz as isize) else { continue };
            let i = cz * n + cx;
            let [c00, c10, c11, c01] = [corner(cx, cz, own), corner(cx + 1, cz, own), corner(cx + 1, cz + 1, own), corner(cx, cz + 1, own)];
            // Slopes per block; lit from the north-west, as the blocky faces are.
            let east = ((c10 + c11) - (c00 + c01)) / (2.0 * s);
            let south = ((c01 + c11) - (c00 + c10)) / (2.0 * s);
            let shade = (1.0 - (east + south) * SLOPE_SHADE * 0.5).clamp(0.6, 1.15);
            let (x0, x1, z0, z1) = (cx as f32 * s, (cx + 1) as f32 * s, cz as f32 * s, (cz + 1) as f32 * s);
            quad(out, [[x0, c00, z0], [x0, c01, z1], [x1, c11, z1], [x1, c10, z0]], rgba(rgb[i], shade, mat[i]));
            // Skirts where the neighbour is unknown or drawn at another size.
            let skirt_colour = if under[i] != 0 { under[i] & 0xFF_FFFF } else { rgb[i] };
            let wall = |out: &mut Vec<u8>, a: [f32; 3], b: [f32; 3], face: f32| {
                let (hi, lo) = (rgba(skirt_colour, face, mat[i]), rgba(skirt_colour, face * WALL_FOOT, mat[i]));
                quad_colors(out, [a, [a[0], a[1] - skirt, a[2]], [b[0], b[1] - skirt, b[2]], b], [hi, lo, lo, hi]);
            };
            if height(cx as isize, cz as isize - 1).is_none() {
                wall(out, [x0, c00, z0], [x1, c10, z0], SHADE_NS);
            }
            if height(cx as isize, cz as isize + 1).is_none() {
                wall(out, [x0, c01, z1], [x1, c11, z1], SHADE_NS);
            }
            if height(cx as isize - 1, cz as isize).is_none() {
                wall(out, [x0, c00, z0], [x0, c01, z1], SHADE_EW);
            }
            if height(cx as isize + 1, cz as isize).is_none() {
                wall(out, [x1, c10, z0], [x1, c11, z1], SHADE_EW);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quads(bytes: &[u8]) -> Vec<[[f32; 3]; 4]> {
        bytes
            .chunks_exact(VERTEX_BYTES * 4)
            .map(|q| {
                let v = |k: usize| {
                    let f = |o: usize| f32::from_le_bytes(q[k * 16 + o..k * 16 + o + 4].try_into().unwrap());
                    [f(0), f(4), f(8)]
                };
                [v(0), v(1), v(2), v(3)]
            })
            .collect()
    }

    #[test]
    fn a_flat_region_is_one_top_a_tile_and_a_skirt() {
        let mut map = ColMap::empty();
        map.top.fill(62);
        map.rgb.fill(0x3F76E4);
        let bytes = build(&map, 4);
        assert_eq!(bytes.len() % (VERTEX_BYTES * 4), 0);
        let q = quads(&bytes);
        // One top for each of the 64 tiles, and the skirt: one wall a tile edge on the region's
        // edge.
        assert_eq!(q.len(), 64 + 32);
        assert_eq!(q[0][0], [0.0, 63.0, 0.0]);
        assert_eq!(q[0][2], [64.0, 63.0, 64.0]);
        // Tile by tile: its top, then its skirt down 16.
        assert_eq!(q[1][1][1], 63.0 - 16.0);
    }

    #[test]
    fn a_step_gets_a_wall_down_to_its_lower_neighbour() {
        let mut map = ColMap::empty();
        for z in 0..SIZE {
            for x in 0..SIZE {
                map.top[z * SIZE + x] = if x < 256 { 80 } else { 70 };
                map.rgb[z * SIZE + x] = 0x7FB238;
            }
        }
        let q = quads(&build(&map, 4));
        // A wall facing east at x = 256 from y 71 to 81, the whole region long (one a tile).
        let step: Vec<_> = q.iter().filter(|c| c.iter().all(|v| v[0] == 256.0)).collect();
        assert_eq!(step.len(), TILES);
        let ys: Vec<f32> = step[0].iter().map(|v| v[1]).collect();
        assert!(ys.contains(&71.0) && ys.contains(&81.0));
        let mut zs: Vec<f32> = step.iter().flat_map(|q| q.iter().map(|v| v[2])).collect();
        zs.sort_by(f32::total_cmp);
        assert_eq!((zs[0], zs[zs.len() - 1]), (0.0, 512.0));
    }

    #[test]
    fn tiles_of_another_size_meet_with_a_skirt_and_0_leaves_one_out() {
        let mut map = ColMap::empty();
        map.top.fill(62);
        map.rgb.fill(0x3F76E4);
        let mut tiles = [4; TILES * TILES];
        tiles[0] = 2;
        tiles[1] = 0;
        let q = quads(&build_tiles(&map, &tiles));
        let t = TILE as f32;
        // Nothing in tile 1 (x t..2t, z 0..t).
        assert!(!q.iter().any(|c| c.iter().all(|v| (t..=2.0 * t).contains(&v[0]) && v[2] <= t && v[1] == 63.0)));
        // Tile 0 at 2: a skirt facing south at z = t (its neighbour is coarser), and the
        // coarser tile below it hangs one facing north there too.
        let south: Vec<_> = q.iter().filter(|c| c.iter().all(|v| v[2] == t && v[0] <= t)).collect();
        assert_eq!(south.len(), 2);
        // The same size on both sides: no wall between tiles 2 and 3 (x = 3t).
        assert!(!q.iter().any(|c| c.iter().all(|v| v[0] == 3.0 * t && v[2] < t)));
    }

    #[test]
    fn unknown_columns_draw_nothing() {
        assert!(build(&ColMap::empty(), 4).is_empty());
    }

    #[test]
    fn a_cell_takes_its_highest_column() {
        let mut map = ColMap::empty();
        map.top[3 * SIZE + 5] = 100;
        map.rgb[3 * SIZE + 5] = 0xFFFFFF;
        let q = quads(&build(&map, 4));
        let top = q.iter().find(|c| c.iter().all(|v| v[1] == 101.0)).unwrap();
        assert_eq!(top[0], [4.0, 101.0, 0.0]);
        assert_eq!(top[2], [8.0, 101.0, 4.0]);
    }

    #[test]
    fn a_tall_cliff_shows_its_surface_on_top_and_rock_below() {
        let mut map = ColMap::empty();
        for z in 0..SIZE {
            for x in 0..SIZE {
                let i = z * SIZE + x;
                map.top[i] = if x < 256 { 100 } else { 70 };
                map.rgb[i] = 0x7FB238;
                map.under[i] = 0x0180_8080;
            }
        }
        let bytes = build(&map, 4);
        let q = quads(&bytes);
        // At x = 256: the top block's edge from 101 down to 100 and the rock from 100 down to
        // 71, in each tile.
        let at: Vec<_> = q.iter().filter(|c| c.iter().all(|v| v[0] == 256.0)).collect();
        assert_eq!(at.len(), 2 * TILES);
        assert!(at.iter().any(|c| c.iter().any(|v| v[1] == 101.0) && c.iter().any(|v| v[1] == 100.0)));
        assert!(at.iter().any(|c| c.iter().any(|v| v[1] == 100.0) && c.iter().any(|v| v[1] == 71.0)));
    }

    /// A region as a smooth surface everywhere at `cell` (the smooth mode is off in the game).
    fn build_smooth(map: &ColMap, cell: usize) -> Vec<u8> {
        let (grid, _) = cells(map, cell);
        let mine = [true; TILES * TILES];
        let mut out = Vec::new();
        let per = TILE / cell;
        for t in 0..TILES * TILES {
            let (tx, tz) = (t % TILES, t / TILES);
            emit_smooth(&mut out, &grid, cell, [tx * per, tz * per, (tx + 1) * per, (tz + 1) * per], &mine);
        }
        out
    }

    #[test]
    fn trees_are_a_canopy_over_the_ground() {
        // Grass at 64 everywhere, under a canopy of leaves at 70 on the west half.
        let mut map = ColMap::empty();
        for z in 0..SIZE {
            for x in 0..SIZE {
                let i = z * SIZE + x;
                if x < 256 {
                    map.top[i] = 70;
                    map.rgb[i] = 0x306020;
                    map.kind[i] = 7;
                    map.ground[i] = 64;
                    map.ground_rgb[i] = 0x7FB238;
                    map.ground_kind[i] = 1;
                } else {
                    map.top[i] = 64;
                    map.rgb[i] = 0x7FB238;
                    map.kind[i] = 1;
                }
            }
        }
        let q = quads(&build(&map, 4));
        // The ground is one flat level everywhere (no wall at x = 256 down from the canopy).
        assert!(q.iter().any(|c| c.iter().all(|v| v[1] == 65.0) && c[0][0] < 256.0));
        assert!(!q.iter().any(|c| c.iter().all(|v| v[0] == 256.0) && c.iter().any(|v| v[1] == 65.0)));
        // The canopy: a top at 71, an underside at 67 (four blocks thick), a side at x = 256.
        assert!(q.iter().any(|c| c.iter().all(|v| v[1] == 71.0)));
        assert!(q.iter().any(|c| c.iter().all(|v| v[1] == 67.0)));
        let side: Vec<_> = q.iter().filter(|c| c.iter().all(|v| v[0] == 256.0)).collect();
        assert!(side.iter().all(|c| c.iter().all(|v| v[1] >= 67.0)));
        assert!(!side.is_empty());
        // No trunks recorded: none drawn. With one at x = 2, z = 2: its sides from 65 to 67.
        assert!(!q.iter().any(|c| c.iter().all(|v| v[1] >= 65.0 && v[1] <= 67.0) && c.iter().any(|v| v[1] == 65.0) && c.iter().any(|v| v[1] == 67.0)));
        map.trunk[2 * SIZE + 2] = 0x016B5133;
        let q = quads(&build(&map, 1));
        let trunk: Vec<_> = q.iter().filter(|c| c.iter().all(|v| (2.0..=3.0).contains(&v[0]) && (2.0..=3.0).contains(&v[2])) && c.iter().any(|v| v[1] == 65.0) && c.iter().any(|v| v[1] == 67.0)).collect();
        assert_eq!(trunk.len(), 4);
    }

    #[test]
    fn far_cells_can_be_a_smooth_surface() {
        // A ramp along x: 60 at x = 0 rising one a block.
        let mut map = ColMap::empty();
        for z in 0..SIZE {
            for x in 0..SIZE {
                map.top[z * SIZE + x] = 60 + x as i16;
            }
        }
        let q = quads(&build_smooth(&map, 16));
        // No flat steps: a top inside the region slopes along x, its corners where its
        // neighbours meet.
        let top = q.iter().find(|c| c[0][0] == 64.0 && c[0][2] == 64.0 && c[2][0] == 80.0).unwrap();
        assert!(top[3][1] > top[0][1]);
        assert_eq!(top[0][1], top[1][1]);
        // One quad a cell and skirts on the region's edge only.
        let n = SIZE / 16;
        assert_eq!(q.len(), n * n + 4 * n);
    }
}


