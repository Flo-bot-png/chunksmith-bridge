//! A region's surface: for each of its 512 × 512 columns the height of the top block that shows
//! on a map and its colour, read from Chunksmith's region file. This is all the far terrain draws,
//! so it is kept beside the region (`colmap/r.X.Z.bin`) and the region file is read only once.

use crate::cslod::{self, Chunk, Values};
use crate::table::{MAP_GRASS, MAP_NONE, MAP_PLANT, MAP_WATER, Table};
use std::collections::HashMap;
use std::io::Read;

pub const SIZE: usize = 512;
/// A column with nothing known (no chunk, or no block with a map colour).
pub const EMPTY: i16 = i16::MIN;
/// Bumped when what is kept changes: older files are built again.
const VERSION: u32 = 8;
const MAGIC: &[u8; 4] = b"CBCM";

/// Grass, foliage and water colours of a biome, as the game gives them (`biome_colors`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tint {
    pub grass: u32,
    pub foliage: u32,
    pub water: u32,
}

impl Default for Tint {
    /// Plains.
    fn default() -> Self {
        Self { grass: 0x91BD59, foliage: 0x77AB2F, water: 0x3F76E4 }
    }
}

/// Whether a colour map file is of this version (an older one still reads, with less in it).
pub fn is_current(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[..4] == MAGIC && bytes[4..8] == VERSION.to_le_bytes()
}

/// Bytes a column in the file.
const RAW: usize = 20;

pub struct ColMap {
    /// The top block's y, `z * SIZE + x`; [`EMPTY`] where nothing is known.
    pub top: Vec<i16>,
    /// Its colour, 0xRRGGBB.
    pub rgb: Vec<u32>,
    /// Its map colour id (`MapColor`): what it is made of, for the far terrain's texture.
    pub kind: Vec<u8>,
    /// The colour a few blocks below the top (`UNDER_DEPTH`), what a cliff shows under its
    /// surface (stone under a grassy mountain), `0x01RRGGBB`; 0 where unknown.
    pub under: Vec<u32>,
    /// Where the top is a canopy (leaves, logs, huge mushrooms): the ground under it, its
    /// colour and map colour id; [`EMPTY`] where the top is the ground.
    pub ground: Vec<i16>,
    pub ground_rgb: Vec<u32>,
    pub ground_kind: Vec<u8>,
    /// Under a canopy: the colour of its trunk (the first log or stem below the top),
    /// `0x01RRGGBB`; 0 where there is none.
    pub trunk: Vec<u32>,
}

/// How far below the top the block of [`ColMap::under`] is.
pub const UNDER_DEPTH: i32 = 3;

impl ColMap {
    pub fn empty() -> Self {
        Self {
            top: vec![EMPTY; SIZE * SIZE],
            rgb: vec![0; SIZE * SIZE],
            kind: vec![MAP_NONE; SIZE * SIZE],
            under: vec![0; SIZE * SIZE],
            ground: vec![EMPTY; SIZE * SIZE],
            ground_rgb: vec![0; SIZE * SIZE],
            ground_kind: vec![MAP_NONE; SIZE * SIZE],
            trunk: vec![0; SIZE * SIZE],
        }
    }

    /// The columns, copied (for another thread).
    pub fn raw(&self) -> Self {
        Self {
            top: self.top.clone(),
            rgb: self.rgb.clone(),
            kind: self.kind.clone(),
            under: self.under.clone(),
            ground: self.ground.clone(),
            ground_rgb: self.ground_rgb.clone(),
            ground_kind: self.ground_kind.clone(),
            trunk: self.trunk.clone(),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut raw = Vec::with_capacity(SIZE * SIZE * RAW);
        for i in 0..SIZE * SIZE {
            raw.extend_from_slice(&self.top[i].to_le_bytes());
            raw.extend_from_slice(&self.rgb[i].to_le_bytes()[..3]);
            raw.push(self.kind[i]);
            raw.extend_from_slice(&self.under[i].to_le_bytes());
            raw.extend_from_slice(&self.ground[i].to_le_bytes());
            raw.extend_from_slice(&self.ground_rgb[i].to_le_bytes()[..3]);
            raw.push(self.ground_kind[i]);
            raw.extend_from_slice(&self.trunk[i].to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        let mut enc = flate2::write::ZlibEncoder::new(out, flate2::Compression::fast());
        let _ = std::io::Write::write_all(&mut enc, &raw);
        enc.finish().unwrap_or_default()
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 8 || &bytes[..4] != MAGIC {
            return None;
        }
        // Version 5 had no colour below the top (visited files kept from then still count).
        let size = match u32::from_le_bytes(bytes[4..8].try_into().ok()?) {
            VERSION => RAW,
            7 => 16,
            6 => 10,
            5 => 6,
            _ => return None,
        };
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&bytes[8..]).take((SIZE * SIZE * size) as u64 + 1).read_to_end(&mut raw).ok()?;
        if raw.len() != SIZE * SIZE * size {
            return None;
        }
        let mut map = Self::empty();
        for (i, c) in raw.chunks_exact(size).enumerate() {
            map.top[i] = i16::from_le_bytes([c[0], c[1]]);
            map.rgb[i] = u32::from_le_bytes([c[2], c[3], c[4], 0]);
            map.kind[i] = c[5];
            if size >= 10 {
                map.under[i] = u32::from_le_bytes([c[6], c[7], c[8], c[9]]);
            }
            if size >= RAW {
                map.trunk[i] = u32::from_le_bytes([c[16], c[17], c[18], c[19]]);
            }
            if size >= 16 {
                map.ground[i] = i16::from_le_bytes([c[10], c[11]]);
                map.ground_rgb[i] = u32::from_le_bytes([c[12], c[13], c[14], 0]);
                map.ground_kind[i] = c[15];
            }
        }
        Some(map)
    }
}

/// Water as the world shows it from afar: its tint over a dark deep, the bed showing through
/// where it is shallow, a little darker the deeper it gets.
pub fn water_colour(tint: u32, depth: u32, bed: Option<u32>) -> u32 {
    let deep = scale(tint, 0.72);
    let deep = scale(deep, 1.0 - 0.2 * (depth.min(24) as f32 / 24.0));
    match bed {
        Some(bed) if depth < 4 => mix(scale(bed, 0.8), deep, 0.45 + 0.15 * depth as f32),
        _ => deep,
    }
}

pub fn scale(rgb: u32, f: f32) -> u32 {
    let ch = |s: u32| (((rgb >> s) & 255) as f32 * f).round().clamp(0.0, 255.0) as u32;
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

fn mix(a: u32, b: u32, t: f32) -> u32 {
    let ch = |s: u32| {
        let (x, y) = (((a >> s) & 255) as f32, ((b >> s) & 255) as f32);
        (x + (y - x) * t).round().clamp(0.0, 255.0) as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// What a column shows, from the top down.
struct Look {
    map: u8,
    /// Its top texture's colour, when the game gave it.
    texture: Option<u32>,
    /// Leaves, logs, plants...: the ground under it shows ([`crate::table::see_through`]).
    see: bool,
    trunk: bool,
    snow: bool,
}

/// The map colour id of the block at local `(x, y_in_section, z)` of a section.
fn block_at(blocks: &Values<u16>, looks: &[Look], x: usize, y: usize, z: usize) -> u8 {
    let i = blocks.get(y * 256 + z * 16 + x) as usize;
    looks.get(i).map_or(MAP_NONE, |l| l.map)
}

/// The surface of one chunk into `map` (`ox`, `oz`: the chunk's corner in the region).
fn chunk_surface(chunk: &Chunk, table: &Table, tints: &dyn Fn(&str) -> Tint, map: &mut ColMap, ox: usize, oz: usize) {
    let looks: Vec<Look> = chunk
        .blocks
        .iter()
        .map(|n| {
            let map = table.map(n);
            Look {
                map,
                texture: table.texture(n),
                see: map == MAP_PLANT || crate::table::see_through(n),
                trunk: crate::table::is_trunk(n),
                snow: crate::table::is_snow_layer(n),
            }
        })
        .collect();
    // A section of one block with no map colour (air) holds nothing to find.
    let hollow = |s: &cslod::Section| matches!(s.blocks, Values::Uniform(b) if looks.get(b as usize).is_none_or(|l| l.map == MAP_NONE));
    for z in 0..16 {
        for x in 0..16 {
            // From the top section down: the first block with a map colour.
            let mut found: Option<(i32, u8, usize, usize)> = None;
            'sections: for (si, section) in chunk.sections.iter().enumerate().rev() {
                if hollow(section) {
                    continue;
                }
                for y in (0..16).rev() {
                    let m = block_at(&section.blocks, &looks, x, y, z);
                    if m != MAP_NONE {
                        found = Some(((chunk.min_section + si as i32) * 16 + y as i32, m, si, y));
                        break 'sections;
                    }
                }
            }
            let Some((mut top, mut m, mut si, mut y)) = found else { continue };
            // Under a canopy (leaves, logs, plants): the ground, the first block down that is
            // neither. Just a plant on the ground (one block): the ground is the surface.
            let mut ground: Option<(i32, u8, usize, usize)> = None;
            let mut trunk = 0u32;
            let block = |s: i32, yy: i32| -> Option<usize> {
                let (s, yy) = (s + yy.div_euclid(16), yy.rem_euclid(16));
                usize::try_from(s).ok().and_then(|s| chunk.sections.get(s)).map(|sec| sec.blocks.get(yy as usize * 256 + z * 16 + x) as usize)
            };
            let top_index = chunk.sections[si].blocks.get(y * 256 + z * 16 + x) as usize;
            // Snow lying on leaves is part of the canopy; on the ground it is the ground.
            let snow_on_tree = looks.get(top_index).is_some_and(|l| l.snow) && block(si as i32, y as i32 - 1).and_then(|b| looks.get(b)).is_some_and(|l| l.see);
            if looks.get(top_index).is_some_and(|l| l.see) || snow_on_tree {
                let (mut s, mut yy) = (si as i32, y as i32);
                for _ in 0..64 {
                    yy -= 1;
                    if yy < 0 {
                        s -= 1;
                        yy = 15;
                    }
                    let Some(sec) = usize::try_from(s).ok().and_then(|s| chunk.sections.get(s)) else { break };
                    let index = sec.blocks.get(yy as usize * 256 + z * 16 + x) as usize;
                    let Some(l) = looks.get(index) else { break };
                    if l.trunk && trunk == 0 {
                        trunk = 0x0100_0000 | l.texture.unwrap_or_else(|| table.rgb(l.map));
                    }
                    if l.map != MAP_NONE && !l.see {
                        ground = Some(((chunk.min_section + s) * 16 + yy, l.map, s as usize, yy as usize));
                        break;
                    }
                }
                if let Some(g) = ground
                    && top - g.0 <= 1
                {
                    (top, m, si, y) = g;
                    ground = None;
                    trunk = 0;
                }
            }
            let section = &chunk.sections[si];
            let block_index = section.blocks.get(y * 256 + z * 16 + x) as usize;
            let biome = chunk.biomes.get(section.biomes.get((y / 4) * 16 + (z / 4) * 4 + x / 4) as usize);
            let tint = biome.map_or_else(Tint::default, |b| tints(b));
            let rgb = match m {
                // A grass block's top texture is grey, tinted: about 0.85 of the tint.
                MAP_GRASS => scale(tint.grass, 0.85),
                MAP_PLANT => scale(tint.foliage, 0.8),
                MAP_WATER => {
                    let mut bed = None;
                    // Deeper water is darker, as on a map: count the water below, up to 24.
                    let mut depth = 0;
                    let (mut s, mut yy) = (si as i32, y as i32);
                    while depth < 24 {
                        yy -= 1;
                        if yy < 0 {
                            s -= 1;
                            yy = 15;
                        }
                        let Some(sec) = usize::try_from(s).ok().and_then(|s| chunk.sections.get(s)) else { break };
                        let below = block_at(&sec.blocks, &looks, x, yy as usize, z);
                        if below != MAP_WATER {
                            let index = sec.blocks.get(yy as usize * 256 + z * 16 + x) as usize;
                            bed = looks.get(index).and_then(|l| l.texture).or_else(|| (below != MAP_NONE).then(|| table.rgb(below)));
                            break;
                        }
                        depth += 1;
                    }
                    water_colour(tint.water, depth, bed)
                }
                m => looks.get(block_index).and_then(|l| l.texture).unwrap_or_else(|| table.rgb(m)),
            };
            // What lies a few blocks down: a cliff's face below its surface.
            let under = if m == MAP_WATER {
                0
            } else {
                let (yy, s) = ((y as i32 - UNDER_DEPTH).rem_euclid(16), si as i32 + (y as i32 - UNDER_DEPTH).div_euclid(16));
                usize::try_from(s).ok().and_then(|s| chunk.sections.get(s)).map_or(0, |sec| {
                    let below = block_at(&sec.blocks, &looks, x, yy as usize, z);
                    let index = sec.blocks.get(yy as usize * 256 + z * 16 + x) as usize;
                    match below {
                        MAP_NONE | MAP_WATER => 0,
                        MAP_GRASS => 0x0100_0000 | scale(tint.grass, 0.85),
                        MAP_PLANT => 0x0100_0000 | scale(tint.foliage, 0.8),
                        b => 0x0100_0000 | looks.get(index).and_then(|l| l.texture).unwrap_or_else(|| table.rgb(b)),
                    }
                })
            };
            let i = (oz + z) * SIZE + ox + x;
            map.top[i] = top.clamp(-2048, 4095) as i16;
            map.rgb[i] = rgb;
            map.kind[i] = m;
            map.under[i] = under;
            map.trunk[i] = if ground.is_some() { trunk } else { 0 };
            if let Some((gy, gm, gs, gyy)) = ground {
                let sec = &chunk.sections[gs];
                let index = sec.blocks.get(gyy * 256 + z * 16 + x) as usize;
                let gbiome = chunk.biomes.get(sec.biomes.get((gyy / 4) * 16 + (z / 4) * 4 + x / 4) as usize);
                let gtint = gbiome.map_or_else(Tint::default, |b| tints(b));
                map.ground[i] = gy.clamp(-2048, 4095) as i16;
                map.ground_kind[i] = gm;
                map.ground_rgb[i] = match gm {
                    MAP_GRASS => scale(gtint.grass, 0.85),
                    MAP_PLANT => scale(gtint.foliage, 0.8),
                    MAP_WATER => water_colour(gtint.water, 0, None),
                    g => looks.get(index).and_then(|l| l.texture).unwrap_or_else(|| table.rgb(g)),
                };
            }
        }
    }
}

/// The surface of a whole region file (`r.rx.rz.cslod`).
pub fn build(file: &[u8], rx: i32, rz: i32, table: &Table, tints: &dyn Fn(&str) -> Tint) -> ColMap {
    let mut map = ColMap::empty();
    for record in cslod::region_records(file) {
        let Some(chunk) = cslod::decode(record) else { continue };
        if chunk.x.div_euclid(32) != rx || chunk.z.div_euclid(32) != rz {
            continue;
        }
        let ox = chunk.x.rem_euclid(32) as usize * 16;
        let oz = chunk.z.rem_euclid(32) as usize * 16;
        chunk_surface(&chunk, table, tints, &mut map, ox, oz);
    }
    map
}

/// The game's biome colours by biome name, kept as the hook reports them.
pub type Tints = HashMap<String, Tint>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cslod::{Light, Section};
    use crate::table::{VANILLA_PALETTE, guess_map, state_names};

    fn table() -> Table {
        let names = state_names();
        let maps = names.iter().map(|n| guess_map(n)).collect();
        Table::new(&names, maps, VANILLA_PALETTE.to_vec())
    }

    fn section(blocks: Values<u16>) -> Section {
        Section { blocks, biomes: Values::Uniform(0), sky: Light::Uniform(15), block: Light::Uniform(0) }
    }

    #[test]
    fn the_top_block_with_a_map_colour_is_the_surface() {
        let table = table();
        // Section 0 (y -64..-48 with min_section -4): stone below y 3 of it, then water up to y 9.
        let mut blocks = vec![0u16; 4096];
        for y in 0..16 {
            for i in 0..256 {
                blocks[y * 256 + i] = if y < 3 { 1 } else if y < 10 { 2 } else { 0 };
            }
        }
        let chunk = Chunk {
            x: 33,
            z: -1,
            min_section: -4,
            blocks: vec!["minecraft:air".into(), "minecraft:stone".into(), "minecraft:water[level=0]".into()],
            biomes: vec!["minecraft:plains".into()],
            sections: vec![section(Values::Each(blocks)), section(Values::Uniform(0))],
        };
        let mut map = ColMap::empty();
        chunk_surface(&chunk, &table, &|_| Tint::default(), &mut map, 16, 496);
        let i = 496 * SIZE + 16;
        assert_eq!(map.top[i], -64 + 9);
        // Water seven deep: darker than the plain tint, still blue.
        assert_ne!(map.rgb[i], Tint::default().water);
        assert!(map.rgb[i] & 255 > (map.rgb[i] >> 16) & 255);
        assert_eq!(map.top[0], EMPTY);
    }

    #[test]
    fn a_map_survives_its_file() {
        let mut map = ColMap::empty();
        map.top[5] = 70;
        map.rgb[5] = 0x123456;
        map.kind[5] = 7;
        map.top[SIZE * SIZE - 1] = -12;
        let back = ColMap::from_bytes(&map.to_bytes()).unwrap();
        assert_eq!(back.top, map.top);
        assert_eq!(back.rgb, map.rgb);
        assert_eq!(back.kind, map.kind);
        assert!(ColMap::from_bytes(b"CBCM\x01\0\0\0junk").is_none());
    }
}

#[cfg(test)]
mod real_data {
    use super::*;
    use crate::table::{VANILLA_PALETTE, guess_map, state_names};

    /// `CSB_REGION=path/r.X.Z.cslod CSB_OUT=dir cargo test real_region -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_region() {
        let path = std::env::var("CSB_REGION").unwrap();
        let out = std::env::var("CSB_OUT").unwrap();
        let name = std::path::Path::new(&path).file_name().unwrap().to_string_lossy().into_owned();
        let c: Vec<i32> = name.trim_start_matches("r.").trim_end_matches(".cslod").split('.').map(|v| v.parse().unwrap()).collect();
        let names = state_names();
        let table = Table::new(&names, names.iter().map(|n| guess_map(n)).collect(), VANILLA_PALETTE.to_vec());
        let bytes = std::fs::read(&path).unwrap();
        let t = std::time::Instant::now();
        let map = build(&bytes, c[0], c[1], &table, &|_| Tint::default());
        println!("colmap {:?}, known columns {}", t.elapsed(), map.top.iter().filter(|&&h| h != EMPTY).count());
        let file = map.to_bytes();
        println!("colmap file {} KB", file.len() / 1024);
        for cell in [1, 2, 4, 8, 16, 32] {
            let t = std::time::Instant::now();
            let m = crate::mesh::build(&map, cell);
            println!("cell {cell:2}: {:7} quads, {:6} KB, {:?}", m.len() / 64, m.len() / 1024, t.elapsed());
        }
        // A top-down picture: colour shaded by height.
        let mut ppm = format!("P6 {SIZE} {SIZE} 255\n").into_bytes();
        for i in 0..SIZE * SIZE {
            let h = map.top[i];
            let rgb = if h == EMPTY { 0 } else { map.rgb[i] };
            let f = if h == EMPTY { 0.0 } else { 0.75 + (f32::from(h) - 62.0) / 200.0 };
            for s in [16, 8, 0] {
                ppm.push((((rgb >> s) & 255) as f32 * f).clamp(0.0, 255.0) as u8);
            }
        }
        std::fs::write(format!("{out}/{name}.ppm"), ppm).unwrap();
    }
}

