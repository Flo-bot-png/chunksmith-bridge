//! Block states and their map colours, as the game gives them.
//!
//! Chunksmith's palettes name block states (`minecraft:grass_block[snowy=false]`). The far terrain
//! is drawn in each state's map colour (`BlockState.getMapColor`, what a map shows), so the mod
//! asks the game once for every state of vanilla's list (`states_data.rs`, made from the game's
//! own list) and keeps the answers.

use std::collections::HashMap;
use std::io::Read;

use crate::states_data::STATES;

/// `MapColor` ids the far terrain tints by biome or treats on its own.
pub const MAP_NONE: u8 = 0;
pub const MAP_GRASS: u8 = 1;
pub const MAP_PLANT: u8 = 7;
pub const MAP_WATER: u8 = 12;

pub fn state_names() -> Vec<String> {
    let mut text = String::new();
    let _ = flate2::read::ZlibDecoder::new(STATES).read_to_string(&mut text);
    text.lines().map(str::to_owned).collect()
}

/// Map colour ids for when the game didn't answer: enough to tell land, plants and water apart.
pub fn guess_map(full: &str) -> u8 {
    let name = full.split('[').next().unwrap_or(full);
    let name = name.strip_prefix("minecraft:").unwrap_or(name);
    if matches!(name, "air" | "cave_air" | "void_air") || name.contains("glass") || name.contains("torch") {
        MAP_NONE
    } else if name == "water" || name == "bubble_column" || name.contains("kelp") || name.contains("seagrass") {
        MAP_WATER
    } else if name == "grass_block" {
        MAP_GRASS
    } else if name.ends_with("_leaves") || name.contains("grass") || name.contains("fern") || name.contains("flower") {
        MAP_PLANT
    } else if name.contains("sand") {
        2
    } else if name.contains("snow") || name.contains("ice") {
        8
    } else if name.contains("dirt") || name.contains("mud") || name.contains("farmland") {
        10
    } else if name.contains("log") || name.contains("planks") || name.contains("wood") {
        13
    } else {
        11
    }
}

/// Blocks you can see the ground under from afar: leaves, logs and wood, huge mushrooms, vines,
/// bamboo and the like (plants with a plant map colour count as well, by their colour). The far
/// terrain draws them as a canopy over the ground, not as a column down to it.
pub fn see_through(full: &str) -> bool {
    let name = full.split('[').next().unwrap_or(full);
    let name = name.rsplit(':').next().unwrap_or(name);
    name.ends_with("_leaves")
        || name.ends_with("_log")
        || name.ends_with("_wood")
        || name.ends_with("_hyphae")
        || name.ends_with("mushroom_block")
        || matches!(name, "mushroom_stem" | "crimson_stem" | "warped_stem" | "bamboo" | "mangrove_roots" | "muddy_mangrove_roots")
        || name.contains("vine")
        || name.contains("azalea")
        || matches!(name, "bee_nest" | "cocoa" | "glow_lichen" | "spore_blossom" | "pale_hanging_moss" | "hanging_roots")
}

/// The trunk part of a tree: logs, wood, stems (drawn as a trunk under the canopy).
pub fn is_trunk(full: &str) -> bool {
    let name = full.split('[').next().unwrap_or(full);
    let name = name.rsplit(':').next().unwrap_or(name);
    name.ends_with("_log") || name.ends_with("_wood") || name.ends_with("_hyphae") || matches!(name, "mushroom_stem" | "crimson_stem" | "warped_stem" | "bamboo")
}

/// A snow layer (not the snow block): on leaves it is part of the canopy.
pub fn is_snow_layer(full: &str) -> bool {
    let name = full.split('[').next().unwrap_or(full);
    name.rsplit(':').next().unwrap_or(name) == "snow"
}

/// Vanilla's map colours (`MapColor.MATERIAL_COLORS`), for when the game didn't give them.
pub const VANILLA_PALETTE: [u32; 62] = [
    0x000000, 0x7FB238, 0xF7E9A3, 0xC7C7C7, 0xFF0000, 0xA0A0FF, 0xA7A7A7, 0x007C00, 0xFFFFFF,
    0xA4A8B8, 0x976D4D, 0x707070, 0x4040FF, 0x8F7748, 0xFFFCF5, 0xD87F33, 0xB24CD8, 0x6699D8,
    0xE5E533, 0x7FCC19, 0xF27FA5, 0x4C4C4C, 0x999999, 0x4C7F99, 0x7F3FB2, 0x334CB2, 0x664C33,
    0x667F33, 0x993333, 0x191919, 0xFAEE4D, 0x5CDBD5, 0x4A80FF, 0x00D93A, 0x815631, 0x700200,
    0xD1B1A1, 0x9F5224, 0x95576C, 0x706C8A, 0xBA8524, 0x677535, 0xA04D4E, 0x392923, 0x876B62,
    0x575C5C, 0x7A4958, 0x4C3E5C, 0x4C3223, 0x4C522A, 0x8E3C2E, 0x251610, 0xBD3031, 0x943F61,
    0x5C191D, 0x167E86, 0x3A8E8C, 0x562C3E, 0x14B485, 0x646464, 0xD8AF93, 0x7FA796,
];

pub struct Table {
    ids: HashMap<String, u32>,
    /// A block's first state, for a name the list doesn't have exactly.
    first: HashMap<String, u32>,
    /// Each state's map colour id.
    pub maps: Vec<u8>,
    /// Map colour id → 0xRRGGBB.
    pub palette: Vec<u32>,
    /// Each state's top texture colour, `0x01RRGGBB` (0: none known).
    pub textures: Vec<u32>,
}

/// The average colour of RGBA8 pixels, clear ones left out: `0x01RRGGBB`, 0 if all are clear.
pub fn average_colour(rgba: &[u8]) -> u32 {
    let (mut sum, mut weight) = ([0u64; 3], 0u64);
    for p in rgba.chunks_exact(4) {
        let a = u64::from(p[3]);
        for c in 0..3 {
            sum[c] += u64::from(p[c]) * a;
        }
        weight += a;
    }
    if weight == 0 {
        return 0;
    }
    let ch = |c: usize| ((sum[c] + weight / 2) / weight) as u32;
    0x0100_0000 | (ch(0) << 16) | (ch(1) << 8) | ch(2)
}

impl Table {
    pub fn new(names: &[String], maps: Vec<u8>, palette: Vec<u32>) -> Self {
        let mut ids = HashMap::with_capacity(names.len());
        let mut first = HashMap::new();
        for (i, name) in names.iter().enumerate() {
            ids.insert(name.clone(), i as u32);
            let block = name.split('[').next().unwrap_or(name).to_owned();
            first.entry(block).or_insert(i as u32);
        }
        Self { ids, first, maps, palette, textures: Vec::new() }
    }

    /// The numeric id of a palette entry (`minecraft:water[level=0]`). Properties in another
    /// order are sorted; an unknown state falls back to its block's first state, then to air.
    pub fn state(&self, name: &str) -> u32 {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        if let Some((block, props)) = name.strip_suffix(']').and_then(|n| n.split_once('[')) {
            let mut parts: Vec<&str> = props.split(',').collect();
            parts.sort_by_key(|p| p.split('=').next().unwrap_or(p));
            if let Some(&id) = self.ids.get(&format!("{block}[{}]", parts.join(","))) {
                return id;
            }
        }
        let block = name.split('[').next().unwrap_or(name);
        let block = if block.contains(':') { block.to_owned() } else { format!("minecraft:{block}") };
        self.first.get(&block).copied().unwrap_or(0)
    }

    /// The map colour id of a palette entry.
    pub fn map(&self, name: &str) -> u8 {
        self.maps.get(self.state(name) as usize).copied().unwrap_or(MAP_NONE)
    }

    /// The top texture colour of a palette entry, if the game gave it.
    pub fn texture(&self, name: &str) -> Option<u32> {
        let t = self.textures.get(self.state(name) as usize).copied().unwrap_or(0);
        (t != 0).then_some(t & 0xFF_FFFF)
    }

    /// The colour of a map colour id.
    pub fn rgb(&self, map: u8) -> u32 {
        self.palette.get(usize::from(map)).copied().unwrap_or(0x707070)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_list_is_vanillas() {
        let names = state_names();
        assert_eq!(names.len(), 35723);
        assert_eq!(names[0], "minecraft:air");
        assert_eq!(names[1], "minecraft:stone");
    }

    #[test]
    fn states_are_found_whatever_the_property_order() {
        let names = state_names();
        let maps = names.iter().map(|n| guess_map(n)).collect();
        let table = Table::new(&names, maps, VANILLA_PALETTE.to_vec());
        let water = table.state("minecraft:water[level=0]");
        assert_eq!(names[water as usize], "minecraft:water[level=0]");
        assert_eq!(table.map("minecraft:water[level=0]"), MAP_WATER);
        let leaves = table.state("minecraft:oak_leaves[waterlogged=false,persistent=true,distance=1]");
        assert_eq!(names[leaves as usize], "minecraft:oak_leaves[distance=1,persistent=true,waterlogged=false]");
        assert_eq!(table.state("minecraft:stone"), 1);
        assert_eq!(table.map("minecraft:air"), MAP_NONE);
        assert_eq!(table.map("twilightforest:giant_leaves"), MAP_NONE);
        assert_eq!(table.texture("minecraft:stone"), None);
        assert!(see_through("minecraft:oak_leaves[distance=1,persistent=false,waterlogged=false]"));
        assert!(see_through("minecraft:spruce_log[axis=y]"));
        assert!(see_through("minecraft:red_mushroom_block[down=true]"));
        assert!(see_through("minecraft:mushroom_stem"));
        assert!(!see_through("minecraft:stone"));
        assert!(!see_through("minecraft:grass_block[snowy=false]"));
        assert!(is_trunk("minecraft:birch_log[axis=y]"));
        assert!(!is_trunk("minecraft:birch_leaves[distance=2,persistent=false,waterlogged=false]"));
        assert!(is_snow_layer("minecraft:snow[layers=1]"));
        assert!(!is_snow_layer("minecraft:snow_block"));
    }

    #[test]
    fn average_colour_leaves_clear_pixels_out() {
        assert_eq!(average_colour(&[255, 0, 0, 255, 0, 0, 255, 255]), 0x0180_0080);
        assert_eq!(average_colour(&[255, 255, 255, 0, 10, 20, 30, 255]), 0x010A_141E);
        assert_eq!(average_colour(&[1, 2, 3, 0]), 0);
    }
}
