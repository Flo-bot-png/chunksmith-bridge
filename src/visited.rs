//! Chunks you have been to stay in the far terrain (as Distant Horizons keeps them): once the
//! world has drawn a chunk, its surface (top block, biome tint, water depth) is read from the
//! client's level, a few chunks a tick, and kept per region in `visited/r.X.Z.bin` beside the
//! server's Chunksmith regions, in the colour map's format. The far terrain lays these over what
//! Chunksmith sent, so they work on servers without Chunksmith too, and show what you saw last.

use crate::colmap::{self, ColMap, EMPTY, SIZE, Tint};
use crate::table::{self, MAP_GRASS, MAP_NONE, MAP_PLANT, MAP_WATER};
use mod_api::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A colour map's columns, copied out for the writer thread.
type ColMapBytes = ColMap;

/// Chunks read a tick at most.
const PER_TICK: usize = 3;
/// A loaded chunk is read again after this many ticks (five minutes), for what changed.
const AGAIN: u32 = 20 * 60 * 5;
/// Changed regions are written this often (ticks).
const SAVE: u32 = 20 * 15;
/// Water deeper than this counts as this deep.
const DEPTH: i32 = 12;

/// The file of region `(rx, rz)`'s visited columns in a dimension's folder.
pub fn file(dir: &Path, rx: i32, rz: i32) -> PathBuf {
    dir.join("visited").join(format!("r.{rx}.{rz}.bin"))
}

/// Region `(rx, rz)`'s visited columns, if any were kept.
pub fn load(dir: &Path, rx: i32, rz: i32) -> Option<ColMap> {
    ColMap::from_bytes(&std::fs::read(file(dir, rx, rz)).ok()?)
}

/// Lays the known columns of `over` onto `map`.
pub fn lay(map: &mut ColMap, over: &ColMap) {
    for i in 0..SIZE * SIZE {
        // Leaves or plants on top with no ground under them: kept before trees had a canopy
        // (they drew as columns down to the ground); what Chunksmith sent shows instead.
        let old_tree = over.kind[i] == MAP_PLANT && over.ground[i] == EMPTY && map.top[i] != EMPTY;
        if over.top[i] != EMPTY && !old_tree {
            map.top[i] = over.top[i];
            map.rgb[i] = over.rgb[i];
            map.kind[i] = over.kind[i];
            map.under[i] = over.under[i];
            map.ground[i] = over.ground[i];
            map.ground_rgb[i] = over.ground_rgb[i];
            map.ground_kind[i] = over.ground_kind[i];
            map.trunk[i] = over.trunk[i];
        }
    }
}

/// The regions with visited columns in a dimension's folder.
pub fn regions(dir: &Path) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir.join("visited")).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(coords) = name.strip_prefix("r.").and_then(|n| n.strip_suffix(".bin")) else { continue };
        let Some((x, z)) = coords.split_once('.') else { continue };
        if let (Ok(x), Ok(z)) = (x.parse(), z.parse()) {
            out.push((x, z));
        }
    }
    out
}

/// What a block state shows from above: its map colour id and its top texture's colour
/// (`0x01RRGGBB`, 0 if unknown).
#[derive(Clone, Copy)]
struct Look {
    map: u8,
    texture: u32,
    /// Leaves, logs, plants...: the ground under it shows.
    see: bool,
}

/// The block states the ground shows under from afar (leaves, logs, huge mushrooms...: see
/// [`table::see_through`]), found by name when the block table is built.
pub static SEE_THROUGH: std::sync::OnceLock<HashSet<BlockState>> = std::sync::OnceLock::new();
/// Logs and stems ([`table::is_trunk`]) and snow layers ([`table::is_snow_layer`]).
pub static TRUNKS: std::sync::OnceLock<HashSet<BlockState>> = std::sync::OnceLock::new();
pub static SNOW: std::sync::OnceLock<HashSet<BlockState>> = std::sync::OnceLock::new();

#[derive(Default)]
pub struct Visited {
    dir: Option<PathBuf>,
    ticks: u32,
    /// Chunks read, and the tick they were read in.
    read: HashMap<(i32, i32), u32>,
    /// Regions being written (with the tick they were last touched in), and those changed
    /// since they were last saved.
    maps: HashMap<(i32, i32), (ColMap, u32)>,
    /// Saving runs on its own thread (compressing a region takes milliseconds): regions it
    /// has written come back here.
    writer: Option<std::sync::mpsc::Sender<(PathBuf, ColMapBytes, (i32, i32))>>,
    written: Option<std::sync::mpsc::Receiver<(i32, i32)>>,
    dirty: HashSet<(i32, i32)>,
    looks: HashMap<BlockState, Look>,
    sprite_colours: HashMap<(u32, u32), u32>,
    /// Regions saved since the far terrain last took them.
    pub saved: Vec<(i32, i32)>,
    /// What happened, for the log (taken by the tick); each kind said once.
    pub notes: Vec<String>,
    said: HashSet<&'static str>,
    kept: usize,
}

impl Visited {
    /// Once a tick: the dimension's folder (none: nothing is kept), its level, where the player
    /// is, and the chunk columns the world has drawn.
    pub fn tick(&mut self, host: &dyn ClientHost, dir: Option<&Path>, level: Option<LevelRef>, player: Option<[f64; 3]>, drawn: &[(i32, i32)]) {
        self.ticks += 1;
        if dir != self.dir.as_deref() {
            self.save();
            self.maps.clear();
            self.read.clear();
            self.dir = dir.map(Path::to_path_buf);
        }
        if self.ticks % SAVE == 0 {
            self.save();
        }
        self.collect_written();
        let (Some(level), Some(player), Some(_)) = (level, player, self.dir.as_ref()) else {
            if self.dir.is_some() {
                self.say("nolevel", format!("can't keep visited chunks: level {} player {}", level.is_some(), player.is_some()));
            }
            return;
        };
        if drawn.is_empty() {
            self.say("nodrawn", "can't keep visited chunks yet: no drawn chunks".into());
        }
        // Not yet read first, then what was read longest ago; nearest first among equals.
        let now = self.ticks;
        let mut todo: Vec<(u32, f64, (i32, i32))> = drawn
            .iter()
            .filter_map(|&c| {
                let age = self.read.get(&c).map_or(u32::MAX, |&t| now.saturating_sub(t));
                (age >= AGAIN).then(|| {
                    let (dx, dz) = (f64::from(c.0) * 16.0 + 8.0 - player[0], f64::from(c.1) * 16.0 + 8.0 - player[2]);
                    (u32::MAX - age.min(u32::MAX - 1), dx * dx + dz * dz, c)
                })
            })
            .collect();
        todo.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        for (_, _, chunk) in todo.into_iter().take(PER_TICK) {
            if self.read_chunk(host, level, chunk) {
                self.read.insert(chunk, now);
                self.kept += 1;
                if self.kept == 1 || self.kept == 1000 {
                    self.notes.push(format!("kept {} visited chunks", self.kept));
                }
            }
        }
    }

    /// Hands the changed regions to the writer, and forgets regions not touched for a minute.
    pub fn save(&mut self) {
        let Some(dir) = self.dir.clone() else {
            self.dirty.clear();
            return;
        };
        if self.writer.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, ColMapBytes, (i32, i32))>();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let started = std::thread::Builder::new().name("chunksmith-visited".into()).spawn(move || {
                while let Ok((path, raw, key)) = rx.recv() {
                    let bytes = raw.to_bytes();
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let tmp = path.with_extension("tmp");
                    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &path).is_ok() && done_tx.send(key).is_err() {
                        return;
                    }
                }
            });
            if started.is_ok() {
                self.writer = Some(tx);
                self.written = Some(done_rx);
            }
        }
        for key in std::mem::take(&mut self.dirty) {
            if let (Some((map, _)), Some(writer)) = (self.maps.get(&key), &self.writer) {
                let _ = writer.send((file(&dir, key.0, key.1), map.raw(), key));
            }
        }
        let now = self.ticks;
        self.maps.retain(|key, (_, touched)| self.dirty.contains(key) || now.saturating_sub(*touched) < 20 * 60);
    }

    /// Regions the writer has finished since the last call.
    fn collect_written(&mut self) {
        if let Some(rx) = &self.written {
            while let Ok(key) = rx.try_recv() {
                self.saved.push(key);
            }
        }
    }

    fn say(&mut self, kind: &'static str, line: String) {
        if self.said.insert(kind) {
            self.notes.push(line);
        }
    }

    fn look(&mut self, host: &dyn ClientHost, state: BlockState) -> Look {
        if let Some(&look) = self.looks.get(&state) {
            return look;
        }
        let map = host.block_states().map_color(state).unwrap_or(MAP_NONE);
        let sprite = host
            .block_sprites(&[state])
            .into_iter()
            .next()
            .flatten()
            .and_then(|s| s.sides.get(1).and_then(|faces| faces.first()).map(|f| f.sprite).or(s.particle));
        let texture = sprite.map_or(0, |sprite| {
            *self.sprite_colours.entry((sprite.array, sprite.layer)).or_insert_with(|| {
                host.render_assets().atlas_sprite_pixels(sprite).map_or(0, |p| table::average_colour(&p.rgba))
            })
        });
        let see = map == MAP_PLANT || SEE_THROUGH.get().is_some_and(|s| s.contains(&state));
        let look = Look { map, texture, see };
        self.looks.insert(state, look);
        look
    }

    /// Reads one chunk's surface into its region's map; false if the level couldn't tell.
    fn read_chunk(&mut self, host: &dyn ClientHost, level: LevelRef, (cx, cz): (i32, i32)) -> bool {
        let h: &dyn Host = host;
        let Some((a, b)) = level.height(h) else {
            self.say("noheight", "can't keep visited chunks: the level tells no height".into());
            return false;
        };
        // (bottom, height): -64 and 384 in the overworld, the top block at 319.
        let (bottom, top) = (a, a + b - 1);
        let Some(dir) = self.dir.clone() else { return false };
        let (rx, rz) = (cx.div_euclid(32), cz.div_euclid(32));
        let tints = crate::far::tints().read().map(|t| t.clone()).unwrap_or_default();
        let palette = crate::worker::TABLE.get().map(|t| t.palette.clone()).unwrap_or_else(|| table::VANILLA_PALETTE.to_vec());
        let mut columns = Vec::with_capacity(256);
        let mut guess = None;
        let mut biomes: HashMap<(i32, i32), Tint> = HashMap::new();
        for z in 0..16 {
            for x in 0..16 {
                let (wx, wz) = (cx * 16 + x, cz * 16 + z);
                let state_at = |y: i32| level.block_state(h, [wx, y, wz]);
                // From the last column's height: up while there is something, else down to it.
                let start = guess.unwrap_or(top).clamp(bottom, top);
                let Some(first) = state_at(start) else {
                    self.say("noblock", format!("can't keep visited chunks: no block at {wx} {start} {wz} (height {a} {b})"));
                    return false;
                };
                let mut y = start;
                let mut found = None;
                if self.look(host, first).map != MAP_NONE {
                    found = Some((y, first));
                    while y < top {
                        let Some(s) = state_at(y + 1) else { break };
                        if self.look(host, s).map == MAP_NONE {
                            break;
                        }
                        y += 1;
                        found = Some((y, s));
                    }
                } else {
                    while y > bottom {
                        y -= 1;
                        let Some(s) = state_at(y) else { break };
                        if self.look(host, s).map != MAP_NONE {
                            found = Some((y, s));
                            break;
                        }
                    }
                }
                let Some((mut y, mut state)) = found else {
                    columns.push(None);
                    continue;
                };
                guess = Some(y);
                // Under a canopy (leaves, logs, plants): the ground, the first block down that is
                // neither. A plant on the ground (one block): the ground is the surface.
                let mut ground: Option<(i32, BlockState)> = None;
                let mut trunk = 0u32;
                let in_set = |set: &std::sync::OnceLock<HashSet<BlockState>>, s: BlockState| set.get().is_some_and(|set| set.contains(&s));
                // Snow lying on leaves is part of the canopy; on the ground it is the ground.
                let snow_on_tree = in_set(&SNOW, state) && state_at(y - 1).is_some_and(|s| self.look(host, s).see);
                if self.look(host, state).see || snow_on_tree {
                    for gy in (y - 64..y).rev() {
                        let Some(s) = state_at(gy) else { break };
                        let l = self.look(host, s);
                        if trunk == 0 && in_set(&TRUNKS, s) {
                            trunk = 0x0100_0000 | if l.texture != 0 { l.texture & 0xFF_FFFF } else { palette.get(usize::from(l.map)).copied().unwrap_or(0x6B5133) };
                        }
                        if l.map != MAP_NONE && !l.see {
                            ground = Some((gy, s));
                            break;
                        }
                    }
                    if let Some((gy, s)) = ground
                        && y - gy <= 1
                    {
                        (y, state) = (gy, s);
                        ground = None;
                        trunk = 0;
                    }
                }
                let look = self.look(host, state);
                let tint = *biomes.entry((x >> 2, z >> 2)).or_insert_with(|| {
                    level.client_biome(h, [wx, y, wz]).and_then(|b| tints.get(&b).copied()).unwrap_or_default()
                });
                let rgb = match look.map {
                    MAP_GRASS => colmap::scale(tint.grass, 0.85),
                    MAP_PLANT => colmap::scale(tint.foliage, 0.8),
                    MAP_WATER => {
                        let mut depth = 0;
                        let mut bed = None;
                        while depth < DEPTH {
                            let Some(s) = state_at(y - 1 - depth) else { break };
                            let below = self.look(host, s);
                            if below.map != MAP_WATER {
                                bed = (below.texture != 0).then_some(below.texture & 0xFF_FFFF).or_else(|| {
                                    (below.map != MAP_NONE).then(|| palette.get(usize::from(below.map)).copied().unwrap_or(0x707070))
                                });
                                break;
                            }
                            depth += 1;
                        }
                        colmap::water_colour(tint.water, depth as u32, bed)
                    }
                    m if look.texture != 0 => {
                        let _ = m;
                        look.texture & 0xFF_FFFF
                    }
                    m => palette.get(usize::from(m)).copied().unwrap_or(0x707070),
                };
                // What a cliff shows below its surface.
                let under = if look.map == MAP_WATER {
                    0
                } else {
                    state_at(y - colmap::UNDER_DEPTH).map_or(0, |s| {
                        let below = self.look(host, s);
                        match below.map {
                            MAP_NONE | MAP_WATER => 0,
                            MAP_GRASS => 0x0100_0000 | colmap::scale(tint.grass, 0.85),
                            MAP_PLANT => 0x0100_0000 | colmap::scale(tint.foliage, 0.8),
                            m if below.texture != 0 => {
                                let _ = m;
                                below.texture
                            }
                            m => 0x0100_0000 | palette.get(usize::from(m)).copied().unwrap_or(0x707070),
                        }
                    })
                };
                let ground = ground.map(|(gy, s)| {
                    let l = self.look(host, s);
                    let rgb = match l.map {
                        MAP_GRASS => colmap::scale(tint.grass, 0.85),
                        MAP_PLANT => colmap::scale(tint.foliage, 0.8),
                        MAP_WATER => colmap::water_colour(tint.water, 0, None),
                        _ if l.texture != 0 => l.texture & 0xFF_FFFF,
                        m => palette.get(usize::from(m)).copied().unwrap_or(0x707070),
                    };
                    (gy, rgb, l.map)
                });
                let trunk = if ground.is_some() { trunk } else { 0 };
                columns.push(Some((y, rgb, look.map, under, ground, trunk)));
            }
        }
        let now = self.ticks;
        let (map, touched) = self.maps.entry((rx, rz)).or_insert_with(|| (load(&dir, rx, rz).unwrap_or_else(ColMap::empty), now));
        *touched = now;
        let (ox, oz) = (cx.rem_euclid(32) as usize * 16, cz.rem_euclid(32) as usize * 16);
        for (k, column) in columns.into_iter().enumerate() {
            let i = (oz + k / 16) * SIZE + ox + k % 16;
            match column {
                Some((y, rgb, kind, under, ground, trunk)) => {
                    map.under[i] = under;
                    map.trunk[i] = trunk;
                    match ground {
                        Some((gy, grgb, gkind)) => {
                            map.ground[i] = gy.clamp(-2048, 4095) as i16;
                            map.ground_rgb[i] = grgb;
                            map.ground_kind[i] = gkind;
                        }
                        None => map.ground[i] = EMPTY,
                    }
                    map.top[i] = y.clamp(-2048, 4095) as i16;
                    map.rgb[i] = rgb;
                    map.kind[i] = kind;
                }
                None => map.top[i] = EMPTY,
            }
        }
        self.dirty.insert((rx, rz));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visited_columns_lay_over_the_others() {
        let mut map = ColMap::empty();
        map.top[0] = 60;
        map.top[1] = 61;
        let mut over = ColMap::empty();
        over.top[1] = 70;
        over.rgb[1] = 0x123456;
        over.top[2] = 72;
        lay(&mut map, &over);
        assert_eq!(&map.top[..3], &[60, 70, 72]);
        assert_eq!(map.rgb[1], 0x123456);
    }

    #[test]
    fn regions_are_found_by_their_files() {
        let dir = std::env::temp_dir().join(format!("chunksmith-visited-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("visited"));
        std::fs::write(file(&dir, -3, 7), ColMap::empty().to_bytes()).unwrap();
        assert_eq!(regions(&dir), vec![(-3, 7)]);
        assert!(load(&dir, -3, 7).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
