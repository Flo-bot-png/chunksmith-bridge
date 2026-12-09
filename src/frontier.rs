//! Frontier (Zekrenlight's minimap and world map): the land Chunksmith sent and the chunks you
//! visited also show on its map, before you ever go there.
//!
//! Frontier keeps what it has seen in `sunrise-mod-data/frontier/maps/<world>/<dimension>/
//! r.X.Z.bin`, 256 × 256 columns a file (colour and height). This fills only the columns Frontier
//! has never seen, so what you explored yourself always wins, and writes each file whole (a new
//! file renamed over the old one). Frontier reads a region from disk when it first needs it, so
//! filled regions show when the map gets there; a region it already holds shows after it lets
//! go of it (two minutes unused) or the next time you join.
//!
//! Each region is looked at again only when something changed: its Chunksmith region or its
//! visited columns, or one of Frontier's files over it (Frontier saving a region it held in
//! memory writes over what was filled: it is filled again then). What was looked at is kept in
//! `frontier-stamps.txt`, so a new game doesn't go over every region again.
//!
//! Off with `frontier=false` in `chunksmith-bridge/settings.txt`. Does nothing without Frontier.

use crate::colmap::{self, ColMap};
use crate::table::MAP_WATER;
use mod_api::ClientHost;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;

const REGION: usize = 256;
const AREA: usize = REGION * REGION;
const MAGIC: &[u8; 4] = b"FRM1";
/// Look for new or changed regions this often (ticks).
const CHECK_TICKS: u32 = 100;
/// Say how much was filled at most this often (ticks).
const REPORT_TICKS: u32 = 2400;

/// Frontier's region file: runs of `[count u16][packed u32][height i16]` after `FRM1`.
pub fn decode(bytes: &[u8]) -> Option<(Vec<u32>, Vec<i16>)> {
    if bytes.len() < 4 || &bytes[..4] != MAGIC {
        return None;
    }
    let mut cols = vec![0u32; AREA];
    let mut heights = vec![0i16; AREA];
    let mut i = 0usize;
    for run in bytes[4..].chunks_exact(8) {
        let n = usize::from(u16::from_le_bytes([run[0], run[1]]));
        let c = u32::from_le_bytes([run[2], run[3], run[4], run[5]]);
        let h = i16::from_le_bytes([run[6], run[7]]);
        if n == 0 || i + n > AREA {
            return None;
        }
        cols[i..i + n].fill(c);
        heights[i..i + n].fill(h);
        i += n;
    }
    (i == AREA).then_some((cols, heights))
}

pub fn encode(cols: &[u32], heights: &[i16]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let mut i = 0;
    while i < AREA {
        let (c, h) = (cols[i], heights[i]);
        let mut n = 1;
        while i + n < AREA && n < 0xFFFF && cols[i + n] == c && heights[i + n] == h {
            n += 1;
        }
        out.extend_from_slice(&(n as u16).to_le_bytes());
        out.extend_from_slice(&c.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        i += n;
    }
    out
}

/// Frontier's `Column::new`: `(1 + water depth) << 24 | rgb`.
fn packed(rgb: u32, water_depth: u32) -> u32 {
    ((1 + water_depth.min(200)) << 24) | (rgb & 0xFF_FFFF)
}

/// Frontier's folder names: letters, digits, `-`, `_` (and `.` after the first) stay, the rest
/// becomes `~` and its hex code.
pub fn path_part(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') || (c == '.' && !out.is_empty()) {
            out.push(c);
        } else {
            out.push_str(&format!("~{:x}", c as u32));
        }
    }
    if out.is_empty() {
        out.push('~');
    }
    if out.ends_with('.') {
        out.pop();
        out.push_str("~2e");
    }
    out
}

/// Frontier's name for a server: the address in lower case, without the default port.
pub fn server_key(address: &str) -> String {
    let addr = address.trim().to_ascii_lowercase();
    let addr = addr.strip_suffix(":25565").unwrap_or(&addr).to_owned();
    format!("server~{}", path_part(&addr))
}

/// Fills the unknown columns of Frontier's four regions over Chunksmith region `rx`, `rz`.
/// Returns how many columns it filled.
pub fn fill(folder: &Path, map: &ColMap, rx: i32, rz: i32) -> usize {
    let mut filled = 0;
    for i in 0..2 {
        for j in 0..2 {
            let (fx, fz) = (rx * 2 + i, rz * 2 + j);
            let path = folder.join(format!("r.{fx}.{fz}.bin"));
            let (mut cols, mut heights) =
                std::fs::read(&path).ok().and_then(|b| decode(&b)).unwrap_or_else(|| (vec![0; AREA], vec![0; AREA]));
            let mut here = 0;
            for lz in 0..REGION {
                for lx in 0..REGION {
                    let fi = lz * REGION + lx;
                    if cols[fi] != 0 {
                        continue;
                    }
                    let ci = (j as usize * REGION + lz) * colmap::SIZE + i as usize * REGION + lx;
                    let top = map.top[ci];
                    if top == colmap::EMPTY {
                        continue;
                    }
                    let depth = if map.kind[ci] == MAP_WATER { 3 } else { 0 };
                    cols[fi] = packed(map.rgb[ci], depth);
                    heights[fi] = top;
                    here += 1;
                }
            }
            if here == 0 {
                continue;
            }
            let _ = std::fs::create_dir_all(folder);
            let tmp = path.with_extension("bin.chunksmith");
            if std::fs::write(&tmp, encode(&cols, &heights)).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
                filled += here;
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
    filled
}

/// What the map's thread is asked to look over: the far terrain's folder for this server and
/// dimension, the regions in it, Frontier's folder for them and where the player is.
struct Look {
    dir: PathBuf,
    folder: PathBuf,
    player: [f64; 3],
    regions: Vec<(i32, i32)>,
}

/// When a region was last looked at: the times its Chunksmith region and its visited columns
/// were written, and those of Frontier's four files over it (0: none).
type Stamp = [u128; 6];

/// The file beside the far terrain's regions that keeps the stamps, so a new game (or a rejoin)
/// only looks at what changed since, not at every region again.
const STAMPS: &str = "frontier-stamps.txt";

fn nanos(p: &Path) -> u128 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn frontier_files(folder: &Path, rx: i32, rz: i32) -> [PathBuf; 4] {
    std::array::from_fn(|k| folder.join(format!("r.{}.{}.bin", rx * 2 + (k % 2) as i32, rz * 2 + (k / 2) as i32)))
}

fn stamp(dir: &Path, folder: &Path, rx: i32, rz: i32) -> Stamp {
    let f = frontier_files(folder, rx, rz);
    [
        nanos(&dir.join(format!("r.{rx}.{rz}.cslod"))),
        nanos(&crate::visited::file(dir, rx, rz)),
        nanos(&f[0]),
        nanos(&f[1]),
        nanos(&f[2]),
        nanos(&f[3]),
    ]
}

/// The stamps file: Frontier's folder on the first line, then `rx rz` and the six times.
fn read_stamps(dir: &Path, folder: &Path) -> HashMap<(i32, i32), Stamp> {
    let text = std::fs::read_to_string(dir.join(STAMPS)).unwrap_or_default();
    let mut lines = text.lines();
    if lines.next() != Some(&*folder.to_string_lossy()) {
        return HashMap::new();
    }
    lines
        .filter_map(|l| {
            let v: Vec<&str> = l.split_whitespace().collect();
            let (x, z) = (v.first()?.parse().ok()?, v.get(1)?.parse().ok()?);
            let mut stamp = [0u128; 6];
            for (k, t) in stamp.iter_mut().enumerate() {
                *t = v.get(k + 2)?.parse().ok()?;
            }
            Some(((x, z), stamp))
        })
        .collect()
}

fn write_stamps(dir: &Path, folder: &Path, stamps: &HashMap<(i32, i32), Stamp>) {
    let mut text = format!("{}\n", folder.to_string_lossy());
    for ((x, z), s) in stamps {
        text.push_str(&format!("{x} {z} {} {} {} {} {} {}\n", s[0], s[1], s[2], s[3], s[4], s[5]));
    }
    let path = dir.join(STAMPS);
    let part = path.with_extension("txt.part");
    if std::fs::write(&part, text).is_err() || std::fs::rename(&part, &path).is_err() {
        let _ = std::fs::remove_file(&part);
    }
}

/// The map's thread: takes the newest look, fills what changed since its stamp (nearest first),
/// and keeps the stamps. A newer look (the player moved, a region came in) cuts the round short.
fn run(wanted: Arc<(Mutex<Option<Look>>, Condvar)>, done: Sender<usize>) {
    let mut stamps: HashMap<(i32, i32), Stamp> = HashMap::new();
    let mut kept_for: Option<(PathBuf, PathBuf)> = None;
    // Stamps changed and not written yet, and when they were last written.
    let mut unsaved = false;
    let mut saved_at = std::time::Instant::now();
    loop {
        let look = {
            let (slot, ready) = &*wanted;
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(look) = slot.take() {
                    break look;
                }
                slot = ready.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
        };
        // The block table comes with the world; wait for it.
        while crate::worker::TABLE.get().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let place = (look.dir.clone(), look.folder.clone());
        if kept_for.as_ref() != Some(&place) {
            if let Some((dir, folder)) = &kept_for
                && unsaved
            {
                write_stamps(dir, folder, &stamps);
            }
            unsaved = false;
            stamps = read_stamps(&look.dir, &look.folder);
            kept_for = Some(place);
        }
        let mut order = look.regions;
        let p = look.player;
        let d = |r: &(i32, i32)| (f64::from(r.0) * 512.0 + 256.0 - p[0]).hypot(f64::from(r.1) * 512.0 + 256.0 - p[2]);
        order.sort_by(|a, b| d(a).total_cmp(&d(b)));
        for (rx, rz) in order {
            let now = stamp(&look.dir, &look.folder, rx, rz);
            if stamps.get(&(rx, rz)) == Some(&now) {
                continue;
            }
            let source = look.dir.join(format!("r.{rx}.{rz}.cslod"));
            let n = crate::far::colour_map(&source, rx, rz).map_or(0, |m| fill(&look.folder, &m, rx, rz));
            // As it is now, with what was just written: our own writes are no change.
            stamps.insert((rx, rz), stamp(&look.dir, &look.folder, rx, rz));
            unsaved = true;
            if done.send(n).is_err() {
                return;
            }
            if wanted.0.lock().map_or(false, |s| s.is_some()) {
                break;
            }
        }
        // Written now and then: it is only there to spare the next game the work.
        if unsaved && saved_at.elapsed() >= std::time::Duration::from_secs(60) {
            write_stamps(&look.dir, &look.folder, &stamps);
            unsaved = false;
            saved_at = std::time::Instant::now();
        }
    }
}

#[derive(Default)]
pub struct Export {
    wanted: Arc<(Mutex<Option<Look>>, Condvar)>,
    done: Option<Receiver<usize>>,
    ticks: u32,
    filled: usize,
    said: bool,
    /// What happened, for the log (taken by the tick).
    pub notes: Vec<String>,
}

impl Export {
    fn ensure_thread(&mut self) {
        if self.done.is_some() {
            return;
        }
        let (done_tx, done_rx) = channel();
        let wanted = self.wanted.clone();
        if std::thread::Builder::new().name("chunksmith-frontier".into()).spawn(move || run(wanted, done_tx)).is_ok() {
            self.done = Some(done_rx);
        }
    }

    /// Once a tick. `dir`: the far terrain's folder for this server and dimension; `regions`:
    /// the regions in it. Everything that touches the disk happens on the map's thread.
    pub fn tick(&mut self, host: &dyn ClientHost, dir: Option<&Path>, address: Option<&str>, player: Option<[f64; 3]>, regions: &[(i32, i32)]) {
        self.ticks = self.ticks.wrapping_add(1);
        if let Some(done) = &self.done {
            while let Ok(n) = done.try_recv() {
                self.filled += n;
            }
        }
        if self.filled > 0 && (self.ticks % REPORT_TICKS == 0 || !self.said) {
            self.notes.push(format!("filled {} columns of Frontier's map", self.filled));
            self.filled = 0;
            self.said = true;
        }
        if self.ticks % CHECK_TICKS != 0 || !crate::frontier_on() {
            return;
        }
        let (Some(dir), Some(address), Some(player)) = (dir, address, player) else {
            return;
        };
        let root = host.instance_dir().join("sunrise-mod-data").join("frontier");
        if !root.is_dir() {
            return;
        }
        let folder = root.join("maps").join(server_key(address)).join(path_part(host.dimension()));
        self.ensure_thread();
        let (slot, ready) = &*self.wanted;
        if let Ok(mut slot) = slot.lock() {
            *slot = Some(Look { dir: dir.to_path_buf(), folder, player, regions: regions.to_vec() });
            ready.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_files_round_trip_like_frontiers() {
        let mut cols = vec![0u32; AREA];
        let mut heights = vec![0i16; AREA];
        cols[5] = packed(0x123456, 0);
        heights[5] = 70;
        cols[AREA - 1] = packed(0x3F76E4, 3);
        let bytes = encode(&cols, &heights);
        assert_eq!(&bytes[..4], b"FRM1");
        let (c, h) = decode(&bytes).unwrap();
        assert_eq!(c, cols);
        assert_eq!(h, heights);
        assert_eq!(c[5] >> 24, 1);
        assert_eq!(c[AREA - 1] >> 24, 4);
    }

    #[test]
    fn names_match_frontiers_folders() {
        assert_eq!(server_key("Play.Example.net:25565"), "server~play.example.net");
        assert_eq!(server_key("host:25566"), "server~host~3a25566");
        assert_eq!(path_part("minecraft:overworld"), "minecraft~3aoverworld");
    }

    #[test]
    fn stamps_survive_their_file_and_see_frontier_writing() {
        let dir = std::env::temp_dir().join(format!("cs-frontier-stamps-{}", std::process::id()));
        let folder = dir.join("frontier");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&folder).unwrap();
        let before = stamp(&dir, &folder, 0, 0);
        assert_eq!(before, [0; 6]);
        // Frontier saves one of its four files over the region: the stamp changes.
        std::fs::write(folder.join("r.1.1.bin"), b"FRM1").unwrap();
        let after = stamp(&dir, &folder, 0, 0);
        assert_ne!(after, before);
        assert_ne!(after[5], 0);
        let mut stamps = HashMap::new();
        stamps.insert((0, 0), after);
        stamps.insert((-3, 7), [1, 2, 3, 4, 5, u128::from(u64::MAX) * 3]);
        write_stamps(&dir, &folder, &stamps);
        assert_eq!(read_stamps(&dir, &folder), stamps);
        // Kept for another of Frontier's folders: not these.
        assert!(read_stamps(&dir, &dir.join("other")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_unknown_columns_are_filled() {
        let dir = std::env::temp_dir().join(format!("cs-frontier-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Frontier already knows column 0 of region 0, 0.
        let mut cols = vec![0u32; AREA];
        let heights = vec![0i16; AREA];
        cols[0] = packed(0xABCDEF, 0);
        std::fs::write(dir.join("r.0.0.bin"), encode(&cols, &heights)).unwrap();
        let mut map = ColMap::empty();
        map.top[0] = 64;
        map.rgb[0] = 0x111111;
        map.top[1] = 65;
        map.rgb[1] = 0x222222;
        assert_eq!(fill(&dir, &map, 0, 0), 1);
        let (c, h) = decode(&std::fs::read(dir.join("r.0.0.bin")).unwrap()).unwrap();
        assert_eq!(c[0] & 0xFF_FFFF, 0xABCDEF);
        assert_eq!(c[1] & 0xFF_FFFF, 0x222222);
        assert_eq!(h[1], 65);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
