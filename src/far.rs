//! Drawing the far terrain. Sunrise draws no terrain past the loaded chunks any more, so the mod
//! draws the regions it downloaded itself: each region's surface ([`colmap`]) as a mesh
//! ([`mesh`]) kept on the GPU, finer near the player and coarser far away, with its own pipeline
//! (`shaders/core/far_terrain`) right after the world's opaque blocks. Where the world has its own
//! chunks the far terrain is hidden (the footprint mask), and the world's fog is moved out to the
//! far terrain's end.
//!
//! Meshes are built on background threads; the game thread only uploads them, a few a frame.

use crate::visited;
use crate::colmap::{self, ColMap, Tint, Tints};
use crate::{mesh, worker};
use mod_api::*;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

pub const PIPELINE: &str = "chunksmith_bridge:far_terrain";
const SHADER: &str = "chunksmith_bridge:core/far_terrain";
const STAGE: RenderLevelStage = RenderLevelStage::AfterOpaqueBlocks;

/// The footprint mask: `MASK` × `MASK` chunk columns around the player (render distance up to 64).
const MASK: usize = 129;
const MASK_VECS: usize = (MASK * MASK).div_ceil(128);
const UBO_BYTES: usize = 32 + MASK_VECS * 16;

/// How far to draw unless `settings.txt` says `view=` (blocks).
pub const VIEW: i32 = 4096;
/// Columns a cell next to the player unless `settings.txt` says `detail=`.
pub const DETAIL: usize = 4;
/// Where the land starts getting coarser unless `settings.txt` says `distant=` (blocks): from
/// there a cell doubles each time the distance doubles.
pub const DISTANT: f64 = 1024.0;
/// The `distant=` range: coarser from 256 blocks out to as fine as near the player 64 km out.
pub const DISTANT_MIN: f64 = 256.0;
pub const DISTANT_MAX: f64 = 65536.0;
/// Millions of vertices unless `settings.txt` says `budget=`.
pub const BUDGET_M: u64 = 8;
/// Tiles under the world's own chunks (hidden there, seen only where a chunk is missing).
const FILL: usize = 16;
/// Every tile a region has.
type Tiles = [usize; mesh::TILES * mesh::TILES];
/// Ticks without a folder (no player: dead, between worlds) before the far terrain is dropped.
const AWAY_TICKS: u32 = 20 * 60;

/// What the last look at what to build saw; the same again, nothing to do.
#[derive(PartialEq)]
struct PlanKey {
    at: [i64; 2],
    look: (i32, usize, u64, u64, u64),
    coarsen: u32,
    edge: u64,
    zoom: u64,
    facing: [i64; 2],
    listed: usize,
    files: usize,
}

/// Ticks between two looks at what to build.
const PLAN_EVERY: u32 = 5;
const MAX_JOBS: usize = 6;
/// Colour maps kept in memory, besides their files.
const KEPT_MAPS: usize = 24;

/// The game's biome colours (`biome_colors`), by biome name.
pub static TINTS: OnceLock<RwLock<Tints>> = OnceLock::new();

pub fn tints() -> &'static RwLock<Tints> {
    TINTS.get_or_init(|| RwLock::new(HashMap::new()))
}

pub fn vertex_format() -> VertexFormat {
    VertexFormat::builder(VertexStepMode::Vertex)
        .attribute("Position", VertexAttributeFormat::Float32x3)
        .attribute("Color", VertexAttributeFormat::Unorm8x4)
        .build()
        .expect("far terrain vertex format")
}

pub fn pipeline() -> RenderPipeline {
    let id = Identifier::parse(PIPELINE).expect("pipeline id");
    let shader = Identifier::parse(SHADER).expect("shader id");
    RenderPipeline::new(id, shader, PipelineBlend::Opaque, WorldDepth::Tested)
        .vertex_binding(0, vertex_format())
        .depth_write(true)
        .cull(false)
        .uniform_buffer("FarData", UBO_BYTES as u32)
        .push_constant_size(16)
        .geometry_class(PipelineGeometryClass::Terrain)
        .optional()
}

struct MeshJob {
    generation: u64,
    rx: i32,
    rz: i32,
    tiles: Tiles,
    source: PathBuf,
    /// A kept copy to put back as it is, without a colour map or meshing (see [`Kept`]).
    copy: Option<Arc<Vec<u8>>>,
    /// That copy is of an older file: shown, then built anew.
    outdated: bool,
    /// The times of the files the copy was built from ([`source_stamps`]).
    stamps: [u64; 2],
    /// A copy kept on disk ([`mesh_file`]) to put back, read on the mesher's thread.
    cached: Option<PathBuf>,
}

struct MeshDone {
    generation: u64,
    rx: i32,
    rz: i32,
    tiles: Tiles,
    bytes: Vec<u8>,
    /// The bytes compressed, kept to put the mesh back without building it.
    copy: Arc<Vec<u8>>,
    outdated: bool,
    /// Put back from a copy, not built.
    from_copy: bool,
    stamps: [u64; 2],
}

struct Gpu {
    mesh: Option<MeshRef>,
    vertices: u32,
    tiles: Tiles,
    /// Its file changed: build it again.
    stale: bool,
}

/// A region's mesh as it was last put on the GPU, compressed. The game drops every mesh when
/// the world closes (leaving, a rejoin, a resource reload): the far terrain is put back from
/// these at once, nearest first, instead of building every region again (tens of seconds with
/// a thousand regions), and only regions whose detail must change are built.
struct Kept {
    tiles: Tiles,
    copy: Arc<Vec<u8>>,
    /// Its region's file or visited columns changed since: built anew once it is back.
    outdated: bool,
    /// The times of the files it was built from ([`source_stamps`]).
    stamps: [u64; 2],
    /// On disk as it is ([`mesh_file`]).
    written: bool,
}

/// The kept copies on disk, beside the regions: `meshes/r.X.Z.bin` (the detail of each tile,
/// the times of the files it was built from, then the compressed mesh). A new game puts the far
/// terrain back from these at once too, not only a rejoin.
const MESHES: &str = "meshes";
const MESH_MAGIC: &[u8; 4] = b"CBMS";
const MESH_VERSION: u32 = 1;
/// Copies changed since they were written go to disk this often (ticks: five minutes), and
/// when you leave the server or the dimension.
const MESH_SAVE_TICKS: u32 = 20 * 60 * 5;

fn mesh_file(dir: &Path, rx: i32, rz: i32) -> PathBuf {
    dir.join(MESHES).join(format!("r.{rx}.{rz}.bin"))
}

fn nanos(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

/// When a region's Chunksmith file and its visited columns were written (0: none): a mesh built
/// from older ones is outdated.
fn source_stamps(dir: &Path, rx: i32, rz: i32) -> [u64; 2] {
    [nanos(&dir.join(format!("r.{rx}.{rz}.cslod"))), nanos(&visited::file(dir, rx, rz))]
}

fn encode_kept(tiles: &Tiles, stamps: [u64; 2], copy: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 4 + tiles.len() + 16 + copy.len());
    out.extend_from_slice(MESH_MAGIC);
    out.extend_from_slice(&MESH_VERSION.to_le_bytes());
    out.extend(tiles.iter().map(|&t| t.min(255) as u8));
    out.extend_from_slice(&stamps[0].to_le_bytes());
    out.extend_from_slice(&stamps[1].to_le_bytes());
    out.extend_from_slice(copy);
    out
}

fn decode_kept(bytes: &[u8]) -> Option<(Tiles, [u64; 2], &[u8])> {
    let n = mesh::TILES * mesh::TILES;
    if bytes.len() < 8 + n + 16 || &bytes[..4] != MESH_MAGIC || bytes[4..8] != MESH_VERSION.to_le_bytes() {
        return None;
    }
    let tiles: Tiles = std::array::from_fn(|i| usize::from(bytes[8 + i]));
    let at = 8 + n;
    let stamp = |k: usize| u64::from_le_bytes(bytes[at + k * 8..at + k * 8 + 8].try_into().unwrap_or_default());
    Some((tiles, [stamp(0), stamp(1)], &bytes[at + 16..]))
}

/// Uploads a frame: at least one, then until this many bytes (or [`MAX_UPLOADS_PER_FRAME`]).
const UPLOAD_BYTES_PER_FRAME: usize = 12 << 20;
const MAX_UPLOADS_PER_FRAME: usize = 64;
/// Ticks without a far terrain folder (on the title screen, in single player) before the kept
/// copies are let go: half an hour.
const KEEP_AWAY_TICKS: u32 = 20 * 60 * 30;

fn zip(bytes: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::with_capacity(bytes.len() / 3), flate2::Compression::fast());
    let _ = std::io::Write::write_all(&mut enc, bytes);
    enc.finish().unwrap_or_default()
}

fn unzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(bytes), &mut out);
    // A mesh is whole vertices: anything else would draw garbage.
    if out.len() % mesh::VERTEX_BYTES != 0 {
        out.clear();
    }
    out
}

#[derive(Default)]
pub struct Far {
    pipeline: Option<RenderPipelineRef>,
    pipeline_tries: u32,
    pipeline_said: bool,
    ubo: Option<UniformBufferRef>,
    regions: HashMap<(i32, i32), Gpu>,
    /// What is on the GPU, compressed, to put back at once (see [`Kept`]), and the folder it is
    /// of; ticks without a folder.
    kept: HashMap<(i32, i32), Kept>,
    kept_dir: Option<PathBuf>,
    gone: u32,
    /// Writes kept copies to disk ([`MESHES`]) off the game's thread.
    mesh_writer: Option<Sender<(PathBuf, Tiles, [u64; 2], Arc<Vec<u8>>)>>,
    /// Since when the far terrain fills in (joining, or the game dropped every mesh), and how
    /// many regions were put back from their copies and how many built, for the log.
    filling: Option<(std::time::Instant, usize, usize)>,
    /// Asked of the mesher: region → cell.
    asked: HashMap<(i32, i32), Tiles>,
    /// How far the world's own chunks reach (blocks), from the mask; 0 before any are drawn.
    edge: f64,
    /// A new reach the mask has shown, and in how many updates in a row.
    edge_seen: (f64, u32),
    /// Each listed chunk column and the mask update it was first listed in.
    listed: HashMap<(i32, i32), u32>,
    /// The listed columns with all eight neighbours listed: those the world draws.
    inner: std::collections::HashSet<(i32, i32)>,
    mask_updates: u32,
    /// The camera as last drawn: where it looks (horizontally), half its horizontal field of
    /// view, and how far it is zoomed in against the widest view seen (1, 2, 4 or 8).
    look: ([f64; 2], f64, f64),
    widest_fov: f32,
    /// The folder of the current server's dimension, and the regions in it.
    dir: Option<PathBuf>,
    files: Vec<(i32, i32)>,
    ticks: u32,
    generation: u64,
    player: [f64; 3],
    view: i32,
    detail: usize,
    distant: f64,
    /// The most vertices on the GPU at once (16 bytes each, all of them drawn every frame): over
    /// it everything gets coarser, whatever the settings say. A far view at fine detail is tens
    /// of millions of vertices, which hung an integrated GPU.
    budget: u64,
    full: f64,
    /// The most a zoom makes finer (1: zooming changes nothing), and whether the tiles at the
    /// crosshair go block by block.
    zoom_most: f64,
    every: bool,
    plan_key: Option<PlanKey>,
    /// Ticks the folder has been missing.
    away: u32,
    /// Regions drawn in the last frame (the rest were out of view).
    drawn_regions: usize,
    /// Something changed that the next look at what to build must see.
    replan: bool,
    /// Steps coarser than the settings, to stay in the budget.
    coarsen: u32,
    /// The world's fog is kept (moved out to the far terrain's end); without it, no fog at all.
    fog: bool,
    mask: Vec<u32>,
    mask_origin: [i32; 2],
    mask_dirty: bool,
    daylight: f32,
    prepared: Vec<PreparedWorldDraw>,
    done: Vec<MeshDone>,
    jobs: Option<Sender<MeshJob>>,
    results: Option<Receiver<MeshDone>>,
    /// Something was drawn in the last frame: the fog goes out to the far terrain's end.
    pub active: bool,
    /// What happened, for the log (taken by the tick).
    pub notes: Vec<String>,
    /// Time spent, for the log every two minutes: the tick, preparing frames, the visited reads.
    pub timing: Timing,
    built_said: bool,
}

/// The colour map of a region: from its file beside the region when that is newer, else built
/// from the region and kept.
pub(crate) fn colour_map(source: &Path, rx: i32, rz: i32) -> Option<Arc<ColMap>> {
    // Kept by region and the times the region and its visited columns were written, so a new
    // visit shows, and so does a region downloaded again (it kept showing the old one).
    type Stamp = (PathBuf, Option<std::time::SystemTime>, Option<std::time::SystemTime>);
    type Kept = VecDeque<(Stamp, Arc<ColMap>)>;
    static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();
    let kept = KEPT.get_or_init(|| Mutex::new(VecDeque::new()));
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let dir = source.parent()?;
    let key = (source.to_owned(), modified(source), modified(&visited::file(dir, rx, rz)));
    if let Some((_, map)) = kept.lock().ok()?.iter().find(|(k, _)| k == &key) {
        return Some(map.clone());
    }
    let mut map = if source.exists() {
        let cache = dir.join("colmap").join(format!("r.{rx}.{rz}.bin"));
        let fresh = matches!((modified(&cache), modified(source)), (Some(c), Some(s)) if c >= s);
        // Only a cache of this version: older ones lack the colour below the top.
        let map = fresh.then(|| std::fs::read(&cache).ok().filter(|b| colmap::is_current(b)).and_then(|b| ColMap::from_bytes(&b))).flatten();
        match map {
            Some(map) => map,
            None => {
                let table = worker::TABLE.get()?.clone();
                let bytes = std::fs::read(source).ok()?;
                let tints = tints().read().ok()?.clone();
                let tint = |b: &str| tints.get(b).copied().unwrap_or_default();
                let map = colmap::build(&bytes, rx, rz, &table, &tint);
                let _ = std::fs::create_dir_all(cache.parent()?);
                // Written beside it and moved over: the far terrain's and the map's threads
                // may build the same region at once, and must never read half a file.
                let part = cache.with_extension(format!("part{:?}", std::thread::current().id()).replace(|c: char| !c.is_ascii_alphanumeric(), ""));
                if std::fs::write(&part, map.to_bytes()).is_err() || std::fs::rename(&part, &cache).is_err() {
                    let _ = std::fs::remove_file(&part);
                }
                map
            }
        }
    } else {
        ColMap::empty()
    };
    // What you saw yourself lies over what Chunksmith sent.
    if let Some(over) = visited::load(dir, rx, rz) {
        visited::lay(&mut map, &over);
    }
    let map = Arc::new(map);
    if let Ok(mut kept) = kept.lock() {
        kept.retain(|(k, _)| k.0 != key.0);
        kept.push_back((key, map.clone()));
        while kept.len() > KEPT_MAPS {
            kept.pop_front();
        }
    }
    Some(map)
}

fn mesher(jobs: Arc<Mutex<Receiver<MeshJob>>>, out: Sender<MeshDone>) {
    loop {
        let job = match jobs.lock() {
            Ok(rx) => rx.recv(),
            Err(_) => return,
        };
        let Ok(job) = job else { return };
        let dir = job.source.parent().map(Path::to_path_buf).unwrap_or_default();
        let (mut tiles, mut stamps, mut outdated) = (job.tiles, job.stamps, job.outdated);
        let (bytes, copy, from_copy) = if let Some(copy) = job.copy {
            (unzip(&copy), copy, true)
        } else if let Some(path) = &job.cached {
            // A copy from disk: as it was built, outdated if its files changed since.
            match std::fs::read(path).ok().as_deref().and_then(decode_kept) {
                Some((t, st, copy)) => {
                    (tiles, stamps) = (t, st);
                    outdated = st != source_stamps(&dir, job.rx, job.rz);
                    (unzip(copy), Arc::new(copy.to_vec()), true)
                }
                // Unreadable: nothing shows, and the region is built as usual.
                None => {
                    tiles = [0; mesh::TILES * mesh::TILES];
                    (Vec::new(), Arc::new(Vec::new()), false)
                }
            }
        } else {
            // The block table comes with the world; wait for it (a copy needs none).
            while worker::TABLE.get().is_none() {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            stamps = source_stamps(&dir, job.rx, job.rz);
            let bytes = colour_map(&job.source, job.rx, job.rz).map(|m| mesh::build_tiles(&m, &job.tiles)).unwrap_or_default();
            let copy = Arc::new(zip(&bytes));
            (bytes, copy, false)
        };
        let done = MeshDone { generation: job.generation, rx: job.rx, rz: job.rz, tiles, bytes, copy, outdated, from_copy, stamps };
        if out.send(done).is_err() {
            return;
        }
    }
}

/// Milliseconds spent: sum, most and count, for each part measured.
#[derive(Default)]
pub struct Timing {
    pub parts: [(f64, f64, u32); 3],
}

impl Timing {
    pub const TICK: usize = 0;
    pub const PREPARE: usize = 1;
    pub const VISITED: usize = 2;

    pub fn add(&mut self, part: usize, ms: f64) {
        let p = &mut self.parts[part];
        p.0 += ms;
        p.1 = p.1.max(ms);
        p.2 += 1;
    }

    /// One line for the log, and a new start.
    pub fn take(&mut self) -> String {
        let names = ["tick", "frame", "visited"];
        let line = names
            .iter()
            .zip(&self.parts)
            .map(|(n, (sum, most, count))| format!("{n} {:.2} ms (most {:.1})", sum / f64::from((*count).max(1)), most))
            .collect::<Vec<_>>()
            .join(", ");
        self.parts = Default::default();
        line
    }
}

/// What the settings ask for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    /// How far to draw (blocks).
    pub view: i32,
    /// Columns a cell near the player.
    pub detail: usize,
    /// Where it starts getting coarser (blocks).
    pub distant: f64,
    /// Millions of vertices at most.
    pub budget: u64,
    pub fog: bool,
    /// How far past the world's chunks the far terrain stays block by block (blocks).
    pub full: f64,
    /// The most a zoom makes finer (1: off), and whether zooming in shows every block at the
    /// crosshair.
    pub zoom_most: f64,
    pub every: bool,
}

/// Budget steps for each halving: the budget brings the coarsening in by a quarter of a halving
/// a step, so the far terrain settles near the budget, not at a quarter of it.
const STEPS_PER_HALVING: u32 = 4;
/// The most budget steps: from 64 km down to 256 blocks, then every cell 64 times as big.
const MAX_STEPS: u32 = STEPS_PER_HALVING * 14;

/// The budget step after everything was built at step `coarsen` with `total` vertices: over the
/// budget coarser (far over, a bigger jump; four steps are a halving, about a quarter of the
/// vertices), well under it a step finer (at most about twice the vertices, so it stays under).
fn next_step(coarsen: u32, total: u64, budget: u64) -> u32 {
    if total > budget {
        let ratio = total as f64 / budget.max(1) as f64;
        let jump = if ratio > 2.5 { 4 } else if ratio > 1.5 { 2 } else { 1 };
        (coarsen + jump).min(MAX_STEPS)
    } else if total * 2 < budget {
        coarsen.saturating_sub(1)
    } else {
        coarsen
    }
}

/// The detail of a region `distance` blocks away: columns a cell, `coarsen` budget steps coarser
/// than asked. The steps first bring the coarsening in (`distant` shrinks, so the distance loses
/// detail before the land around the player does), then double every cell.
fn cell_at(distance: f64, detail: usize, distant: f64, coarsen: u32) -> usize {
    let ring = distant * 0.5f64.powf(f64::from(coarsen) / f64::from(STEPS_PER_HALVING));
    if ring >= DISTANT_MIN {
        return cell_ring(distance, detail, ring).clamp(1, 64);
    }
    let times = 1usize << ((DISTANT_MIN / ring).log2().ceil() as u32).min(6);
    (cell_ring(distance, detail, DISTANT_MIN) * times).clamp(1, 64)
}

fn cell_ring(distance: f64, detail: usize, distant: f64) -> usize {
    // Twice as coarse each time the distance doubles, so a cell stays about as big on screen.
    let mut step = 1;
    let mut ring = distant;
    while distance >= ring && step < 64 {
        step *= 2;
        ring *= 2.0;
    }
    (detail * step).clamp(1, 64)
}

/// The cell size of a tile whose square is `near` to `far` blocks from the player, with the
/// world's chunks reaching `edge` blocks. Right at the edge every column is drawn as it is, so
/// the real blocks run on into the far terrain without a step; from there the cells grow at
/// most twice as big each time the distance past the edge doubles, until they reach what the
/// settings ask for. The budget (`coarsen`) never touches that ramp. Under the world's chunks
/// a cheap fill only.
///
/// `zoom` (1 normally) makes the tile as detailed as if it were that many times closer: for
/// tiles in view while zoomed in.
fn tile_cell(near: f64, covered: bool, edge: f64, full: f64, zoom: f64, detail: usize, distant: f64, coarsen: u32) -> usize {
    let wanted = cell_at(near / zoom.max(1.0), detail, distant, coarsen);
    if covered {
        return wanted.max(FILL);
    }
    // Block by block out to `full` past the edge, then the ramp.
    let past = (near - edge - (full - 32.0).max(0.0)).max(0.0);
    let ramp = ((past / 32.0).floor() as usize + 1).next_power_of_two().min(64);
    wanted.min(ramp)
}

/// Mask updates (half a second each) a column must be listed before the far terrain makes way
/// for it: a listed column is only queued for meshing, and at the edge, or with many chunks
/// coming in, the world may take seconds to draw it. Until then the far terrain fills the hole.
const SETTLE: u32 = 4;

/// Whether the far terrain makes way for chunk column `(cx, cz)`, listed since mask update
/// `since`: once it has been listed a while and all eight neighbours are listed too. The world
/// draws a chunk only with all its neighbours loaded, so the outermost listed ring stays empty
/// (it showed as a staircase of sky-coloured holes where the world's chunks end).
fn hides(listed: &HashMap<(i32, i32), u32>, cx: i32, cz: i32, since: u32, now: u32) -> bool {
    now.saturating_sub(since) >= SETTLE
        && (-1..=1).all(|dz| (-1..=1).all(|dx| (dx == 0 && dz == 0) || listed.contains_key(&(cx + dx, cz + dz))))
}

/// Whether tile `i` of region `(rx, rz)` is in view from `p`, looking along `forward` (horizontal,
/// unit length) with half a horizontal field of view of `half_fov` radians.
fn in_view(p: [f64; 3], rx: i32, rz: i32, i: usize, forward: [f64; 2], half_fov: f64) -> bool {
    let t = mesh::TILE as f64;
    let cx = f64::from(rx) * 512.0 + ((i % mesh::TILES) as f64 + 0.5) * t - p[0];
    let cz = f64::from(rz) * 512.0 + ((i / mesh::TILES) as f64 + 0.5) * t - p[2];
    let d = (cx * cx + cz * cz).sqrt();
    if d < t {
        return true;
    }
    let along = (cx * forward[0] + cz * forward[1]) / d;
    // The tile's own width as an angle, and some room for turning.
    let spread = half_fov + (t / d).atan() + 0.05;
    along >= spread.min(std::f64::consts::PI).cos()
}

/// How far zoomed in a field of view of `fov` is against the widest seen: 1, 2, 4 ... up to
/// `most` (a power of two at most, so turning a zoom wheel doesn't rebuild everything at each
/// notch).
fn zoom_step(fov: f32, widest: f32, most: f64) -> f64 {
    let half = |f: f32| (f64::from(f).to_radians() / 2.0).tan();
    let ratio = half(widest) / half(fov.max(1.0));
    let top = most.max(1.0).log2().round() as i32;
    if ratio < 1.6 || top < 1 {
        1.0
    } else {
        2f64.powi((ratio.log2().round() as i32).clamp(1, top))
    }
}

/// How far tile `i` of region `(rx, rz)` lies off where the camera looks (radians, across), and
/// how far away it is.
fn off_centre(p: [f64; 3], rx: i32, rz: i32, i: usize, forward: [f64; 2]) -> (f64, f64) {
    let t = mesh::TILE as f64;
    let cx = f64::from(rx) * 512.0 + ((i % mesh::TILES) as f64 + 0.5) * t - p[0];
    let cz = f64::from(rz) * 512.0 + ((i / mesh::TILES) as f64 + 0.5) * t - p[2];
    let d = (cx * cx + cz * cz).sqrt().max(1.0);
    let along = ((cx * forward[0] + cz * forward[1]) / d).clamp(-1.0, 1.0);
    // Less the tile's own half width: a tile the crosshair crosses counts as on it.
    ((along.acos() - (t * 0.5 / d).atan()).max(0.0), d)
}

/// Tiles nearest the crosshair drawn block by block when zooming in with "every block".
const EVERY_BLOCK_TILES: usize = 400;

/// Whether a region whose centre lies `(cx, cz)` from the camera can be on screen, looking along
/// `flat` (horizontal, `len` long) with half a field of view of `half` radians across.
fn region_in_view(cx: f64, cz: f64, flat: [f64; 2], len: f64, half: f64) -> bool {
    let d = (cx * cx + cz * cz).sqrt();
    // Near, or looking straight up or down: everything may show.
    if d < 600.0 || len < 0.2 {
        return true;
    }
    let along = ((cx * flat[0] + cz * flat[1]) / (d * len)).clamp(-1.0, 1.0);
    // The region's half diagonal as an angle, and room for turning.
    let spread = half + (370.0 / d).min(1.0).asin() + 0.1;
    spread >= std::f64::consts::PI || along.acos() <= spread
}

/// Every tile's distances from `p`: nearest and farthest point of its square.
fn tile_distances(p: [f64; 3], rx: i32, rz: i32) -> [(f64, f64); mesh::TILES * mesh::TILES] {
    let t = mesh::TILE as f64;
    std::array::from_fn(|i| {
        let x0 = f64::from(rx) * 512.0 + (i % mesh::TILES) as f64 * t;
        let z0 = f64::from(rz) * 512.0 + (i / mesh::TILES) as f64 * t;
        let dx = (x0 - p[0]).max(p[0] - (x0 + t)).max(0.0);
        let dz = (z0 - p[2]).max(p[2] - (z0 + t)).max(0.0);
        let fx = (p[0] - x0).abs().max((p[0] - x0 - t).abs());
        let fz = (p[2] - z0).abs().max((p[2] - z0 - t).abs());
        ((dx * dx + dz * dz).sqrt(), (fx * fx + fz * fz).sqrt())
    })
}

/// Horizontal distance from `p` to region `(rx, rz)`'s square.
fn region_distance(p: [f64; 3], rx: i32, rz: i32) -> f64 {
    let (x0, z0) = (f64::from(rx) * 512.0, f64::from(rz) * 512.0);
    let dx = (x0 - p[0]).max(p[0] - (x0 + 512.0)).max(0.0);
    let dz = (z0 - p[2]).max(p[2] - (z0 + 512.0)).max(0.0);
    (dx * dx + dz * dz).sqrt()
}

/// The regions with a file in `dir` (`r.X.Z.cslod`).
fn scan(dir: &Path) -> Vec<(i32, i32)> {
    let mut out = visited::regions(dir);
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(coords) = name.strip_prefix("r.").and_then(|n| n.strip_suffix(".cslod")) else { continue };
        let Some((x, z)) = coords.split_once('.') else { continue };
        if let (Ok(x), Ok(z)) = (x.parse(), z.parse())
            && !out.contains(&(x, z))
        {
            out.push((x, z));
        }
    }
    out
}

impl Far {
    /// The regions in the current folder (downloaded or visited).
    pub fn regions(&self) -> Vec<(i32, i32)> {
        self.files.clone()
    }

    fn ensure_threads(&mut self) {
        if self.jobs.is_some() {
            return;
        }
        let (jobs, job_rx) = channel();
        let (done_tx, results) = channel();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 4).clamp(1, 3));
        for i in 0..threads {
            let (rx, tx) = (job_rx.clone(), done_tx.clone());
            let _ = std::thread::Builder::new().name(format!("chunksmith-far-{i}")).spawn(move || mesher(rx, tx));
        }
        self.jobs = Some(jobs);
        self.results = Some(results);
    }

    fn release_all(&mut self, host: &dyn ClientHost) {
        self.replan = true;
        for (_, gpu) in self.regions.drain() {
            if let Some(mesh) = gpu.mesh {
                let _ = mesh.release(host);
            }
        }
        self.asked.clear();
        self.done.clear();
        self.generation += 1;
    }

    /// Whether every chunk column of tile `i` of region `(rx, rz)` is drawn by the world (listed with its neighbours):
    /// it, so a cheap fill does there. (A tile only inside the estimated reach may lie where no
    /// chunk is drawn, and showed coarse next to the player.)
    fn tile_covered(&self, rx: i32, rz: i32, i: usize) -> bool {
        let per = (mesh::TILE / 16) as i32;
        let cx0 = rx * 32 + (i % mesh::TILES) as i32 * per;
        let cz0 = rz * 32 + (i / mesh::TILES) as i32 * per;
        (0..per).all(|dz| (0..per).all(|dx| self.inner.contains(&(cx0 + dx, cz0 + dz))))
    }

    /// The chunk columns the world has drawn (listed a while): what can be kept as visited.
    pub fn drawn_columns(&self) -> Vec<(i32, i32)> {
        let now = self.mask_updates;
        self.listed.iter().filter(|(c, since)| hides(&self.listed, c.0, c.1, **since, now)).map(|(c, _)| *c).collect()
    }

    /// A region's visited columns were written: build it anew (its colour map stays).
    pub fn visited_changed(&mut self, rx: i32, rz: i32) {
        self.replan = true;
        if let Some(gpu) = self.regions.get_mut(&(rx, rz)) {
            gpu.stale = true;
        }
        if let Some(kept) = self.kept.get_mut(&(rx, rz)) {
            kept.outdated = true;
        }
        if !self.files.contains(&(rx, rz)) {
            self.files.push((rx, rz));
        }
    }

    /// A region's file changed (downloaded again): build it anew.
    pub fn changed(&mut self, rx: i32, rz: i32) {
        self.replan = true;
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join("colmap").join(format!("r.{rx}.{rz}.bin")));
        }
        if let Some(gpu) = self.regions.get_mut(&(rx, rz)) {
            gpu.stale = true;
        }
        if let Some(kept) = self.kept.get_mut(&(rx, rz)) {
            kept.outdated = true;
        }
        if !self.files.contains(&(rx, rz)) {
            self.files.push((rx, rz));
        }
    }

    /// Writes the kept copies that changed since to disk, on their own thread.
    fn save_kept(&mut self) {
        let Some(dir) = self.kept_dir.clone() else { return };
        if self.mesh_writer.is_none() {
            let (tx, rx) = channel::<(PathBuf, Tiles, [u64; 2], Arc<Vec<u8>>)>();
            let started = std::thread::Builder::new().name("chunksmith-meshes".into()).spawn(move || {
                while let Ok((path, tiles, stamps, copy)) = rx.recv() {
                    // Never the last room on the disk: the far terrain does without.
                    if worker::free_bytes(&path.parent().map(Path::to_path_buf).unwrap_or_default()).is_some_and(|f| f < 2 << 30) {
                        continue;
                    }
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let part = path.with_extension("bin.part");
                    if std::fs::write(&part, encode_kept(&tiles, stamps, &copy)).is_err() || std::fs::rename(&part, &path).is_err() {
                        let _ = std::fs::remove_file(&part);
                    }
                }
            });
            if started.is_ok() {
                self.mesh_writer = Some(tx);
            }
        }
        let Some(writer) = &self.mesh_writer else { return };
        for (&(x, z), kept) in self.kept.iter_mut() {
            if kept.written || kept.outdated {
                continue;
            }
            if writer.send((mesh_file(&dir, x, z), kept.tiles, kept.stamps, kept.copy.clone())).is_ok() {
                kept.written = true;
            }
        }
    }

    /// Puts the copies kept on disk back, for the regions within `reach` blocks that have
    /// neither a mesh nor a copy in memory (a new game, or after another dimension).
    fn load_cached(&mut self, reach: f64) {
        let Some(dir) = self.dir.clone() else { return };
        let p = self.player;
        let mut todo: Vec<(f64, (i32, i32))> = Vec::new();
        for entry in std::fs::read_dir(dir.join(MESHES)).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((x, z)) = name.strip_prefix("r.").and_then(|n| n.strip_suffix(".bin")).and_then(|n| n.split_once('.')) else { continue };
            let (Ok(x), Ok(z)) = (x.parse::<i32>(), z.parse::<i32>()) else { continue };
            let d = region_distance(p, x, z);
            if d <= reach && !self.kept.contains_key(&(x, z)) && !self.regions.contains_key(&(x, z)) && !self.asked.contains_key(&(x, z)) {
                todo.push((d, (x, z)));
            }
        }
        todo.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, (x, z)) in todo {
            let job = MeshJob {
                generation: self.generation,
                rx: x,
                rz: z,
                tiles: [0; mesh::TILES * mesh::TILES],
                source: dir.join(format!("r.{x}.{z}.cslod")),
                copy: None,
                outdated: false,
                stamps: [0; 2],
                cached: Some(mesh_file(&dir, x, z)),
            };
            if self.jobs.as_ref().is_some_and(|j| j.send(job).is_ok()) {
                self.asked.insert((x, z), [0; mesh::TILES * mesh::TILES]);
            }
        }
    }

    /// Puts every kept region without a mesh back on the GPU from its copy, nearest first.
    fn restore_kept(&mut self) {
        let Some(dir) = self.dir.clone() else { return };
        if self.kept_dir.as_ref() != Some(&dir) {
            return;
        }
        let p = self.player;
        let mut todo: Vec<(f64, (i32, i32))> = self
            .kept
            .keys()
            .filter(|k| !self.regions.contains_key(k) && !self.asked.contains_key(k))
            .map(|&(x, z)| (region_distance(p, x, z), (x, z)))
            .collect();
        todo.sort_by(|a, b| a.0.total_cmp(&b.0));
        if todo.is_empty() {
            return;
        }
        for (_, (x, z)) in todo {
            let Some(kept) = self.kept.get(&(x, z)) else { continue };
            let job = MeshJob {
                generation: self.generation,
                rx: x,
                rz: z,
                tiles: kept.tiles,
                source: dir.join(format!("r.{x}.{z}.cslod")),
                copy: Some(kept.copy.clone()),
                outdated: kept.outdated,
                stamps: kept.stamps,
                cached: None,
            };
            let tiles = kept.tiles;
            if self.jobs.as_ref().is_some_and(|j| j.send(job).is_ok()) {
                self.asked.insert((x, z), tiles);
            }
        }
        self.replan = true;
    }

    /// Once a tick: which server and dimension (`dir`, or none outside a server), where the
    /// player is, and what to build.
    pub fn tick(&mut self, host: &dyn ClientHost, dir: Option<PathBuf>, player: Option<[f64; 3]>, daylight: f32, look: Look) {
        let started = std::time::Instant::now();
        self.tick_inner(host, dir, player, daylight, look);
        self.timing.add(Timing::TICK, started.elapsed().as_secs_f64() * 1000.0);
        if self.ticks % (20 * 120) == 0 && !self.regions.is_empty() {
            let line = format!("timing: {}; {}", self.timing.take(), self.summary());
            self.notes.push(line);
        }
    }

    fn tick_inner(&mut self, host: &dyn ClientHost, dir: Option<PathBuf>, player: Option<[f64; 3]>, daylight: f32, look: Look) {
        let Look { view, detail, distant, budget, fog, full, zoom_most, every } = look;
        self.zoom_most = zoom_most;
        self.every = every;
        if full != self.full {
            self.coarsen = 0;
        }
        self.full = full;
        self.ensure_threads();
        self.ticks += 1;
        // No folder for a moment (dead, respawning, a loading screen): keep what is built, for
        // a minute. Dropping it at once made a respawn rebuild the whole far terrain.
        if dir.is_none() && self.dir.is_some() {
            self.away += 1;
            // Left (or dead): what changed goes to disk now, in case the game ends here.
            if self.away == 1 {
                self.save_kept();
            }
            if self.away < AWAY_TICKS {
                return;
            }
        } else {
            self.away = 0;
        }
        if self.dir.is_some() && self.ticks % MESH_SAVE_TICKS == 0 {
            self.save_kept();
        }
        // Long without a folder (the title screen, single player): the copies are let go.
        if dir.is_none() {
            self.gone = self.gone.saturating_add(1);
            if self.gone == KEEP_AWAY_TICKS {
                self.kept.clear();
                self.kept_dir = None;
            }
        } else {
            self.gone = 0;
        }
        if dir != self.dir {
            self.release_all(host);
            self.files = dir.as_deref().map(scan).unwrap_or_default();
            if dir.is_some() && dir != self.kept_dir {
                // Another server or dimension: the copies go to disk and make room.
                self.save_kept();
                self.kept.clear();
                self.kept_dir = dir.clone();
            }
            self.dir = dir;
            // Back where the copies are of (a rejoin): the far terrain is there at once.
            if let Some(player) = player {
                self.player = player;
            }
            self.filling = self.dir.is_some().then(|| (std::time::Instant::now(), 0, 0));
            self.restore_kept();
            self.load_cached(f64::from(view) + 768.0);
        }
        self.view = view;
        if detail != self.detail || distant != self.distant || budget * 1_000_000 != self.budget {
            self.coarsen = 0;
        }
        self.detail = detail;
        self.distant = distant;
        self.budget = budget * 1_000_000;
        self.fog = fog;
        let (Some(dir), Some(player)) = (self.dir.clone(), player) else { return };
        self.player = player;
        if self.ticks % 200 == 0 {
            self.files = scan(&dir);
        }
        if self.ticks % 10 == 0 {
            self.update_mask(host);
        }
        self.daylight = daylight;

        // Drop what is out of reach.
        let reach = f64::from(view) + 768.0;
        let gone: Vec<(i32, i32)> =
            self.regions.keys().copied().filter(|&(x, z)| region_distance(player, x, z) > reach).collect();
        for key in gone {
            self.kept.remove(&key);
            if let Some(gpu) = self.regions.remove(&key)
                && let Some(mesh) = gpu.mesh
            {
                let _ = mesh.release(host);
            }
        }
        // Ask for what is missing or at the wrong detail, nearest first: every few ticks (it
        // goes over every tile of every region, milliseconds on the game's thread).
        if self.asked.len() >= MAX_JOBS || self.ticks % PLAN_EVERY != 0 {
            return;
        }
        let coarsen = self.coarsen;
        let edge = self.edge;
        let (forward, half_fov, zoom) = self.look;
        // Nothing changed since the last look (where the player is, to 32 blocks, the
        // settings, the budget step, the world's chunks, finished meshes): nothing to do.
        let key = PlanKey {
            at: [(player[0] / 32.0).floor() as i64, (player[2] / 32.0).floor() as i64],
            look: (view, detail, distant.to_bits(), full.to_bits(), budget),
            coarsen,
            edge: edge.to_bits(),
            zoom: zoom.to_bits(),
            // Zoomed in, the crosshair's tiles change with a small turn.
            // A turn by a quarter of the zoomed view is a new look (a spyglass sees about 6°
            // across: a fixed 7° step missed whatever the player turned to).
            facing: if zoom > 1.0 {
                let q = 4.0 / half_fov.max(0.01);
                [(forward[0] * q).round() as i64, (forward[1] * q).round() as i64]
            } else {
                [0, 0]
            },
            listed: self.inner.len(),
            files: self.files.len(),
        };
        if !self.replan && self.plan_key.as_ref() == Some(&key) {
            return;
        }
        self.plan_key = Some(key);
        self.replan = false;
        // Zoomed in with "every block": the tiles nearest the crosshair, block by block.
        let mut sharp: std::collections::HashSet<((i32, i32), usize)> = std::collections::HashSet::new();
        if every && zoom > 1.0 {
            let mut near_centre: Vec<(f64, f64, (i32, i32), usize)> = Vec::new();
            for &(x, z) in &self.files {
                if region_distance(player, x, z) > f64::from(view) {
                    continue;
                }
                for i in 0..mesh::TILES * mesh::TILES {
                    let (angle, d) = off_centre(player, x, z, i, forward);
                    if angle < half_fov && d > edge {
                        near_centre.push((angle, d, (x, z), i));
                    }
                }
            }
            near_centre.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
            sharp = near_centre.into_iter().take(EVERY_BLOCK_TILES).map(|(_, _, key, i)| (key, i)).collect();
        }
        let mut wanted: Vec<(f64, (i32, i32), Tiles)> = Vec::new();
        for &(x, z) in &self.files {
            let d = region_distance(player, x, z);
            if d > f64::from(view) || self.asked.contains_key(&(x, z)) {
                continue;
            }
            let old = self.regions.get(&(x, z)).filter(|g| !g.stale).map(|g| g.tiles);
            let mut tiles: Tiles = [0; mesh::TILES * mesh::TILES];
            let mut same = old.is_some();
            for (i, (near, far)) in tile_distances(player, x, z).into_iter().enumerate() {
                let zoom = if zoom > 1.0 && in_view(player, x, z, i, forward, half_fov) { zoom } else { 1.0 };
                // Only a tile within the world's reach can lie under its chunks.
                let covered = far < edge + 256.0 && self.tile_covered(x, z, i);
                let cell = if sharp.contains(&((x, z), i)) { 1 } else { tile_cell(near, covered, edge, full, zoom, detail, distant, coarsen) };
                // Some leeway at the edges of a detail ring, so walking along one doesn't rebuild.
                let a = tile_cell((near - 64.0).max(0.0), covered, edge, full, zoom, detail, distant, coarsen);
                let b = tile_cell(near + 64.0, covered, edge, full, zoom, detail, distant, coarsen);
                let keep = old.map(|o| o[i]).filter(|o| if cell == 1 && sharp.contains(&((x, z), i)) { *o == 1 } else { (a.min(b).min(cell)..=a.max(b).max(cell)).contains(o) });
                tiles[i] = keep.unwrap_or(cell);
                same &= keep.is_some();
            }
            if !same {
                // What the crosshair is on first.
                let d = if (0..tiles.len()).any(|i| sharp.contains(&((x, z), i))) { -1.0 } else { d };
                wanted.push((d, (x, z), tiles));
            }
        }
        // Over the budget only what makes a region coarser is built; once nothing more is coming,
        // everything gets coarser. Far under it (a step is about four times fewer vertices),
        // finer again.
        let total: u64 = self.regions.values().map(|g| u64::from(g.vertices)).sum();
        let over = total > self.budget;
        if over {
            // Only what makes a region coarser and nothing finer. Regions not drawn at all are
            // built too but four times coarser: a hole is worse than coarse land, and full
            // detail would run far past the budget. Changed ones (downloaded again, visited) are
            // built anew at their own detail, no finer. Once twice over the budget, neither.
            let far_over = total > self.budget * 2;
            wanted.retain_mut(|(_, key, tiles)| match self.regions.get(key) {
                None => {
                    for t in tiles.iter_mut() {
                        *t = (*t * 4).min(64);
                    }
                    !far_over
                }
                Some(g) if g.stale => {
                    for (t, old) in tiles.iter_mut().zip(&g.tiles) {
                        *t = (*t).max(*old);
                    }
                    !far_over
                }
                // Zoomed in on it: finer is fine, unless twice over.
                Some(_) if !far_over && (0..tiles.len()).any(|i| sharp.contains(&(*key, i))) => true,
                Some(g) => tiles.iter().zip(&g.tiles).all(|(n, o)| n >= o) && tiles != &g.tiles,
            });
        }
        if self.asked.is_empty() && self.done.is_empty() && wanted.is_empty() {
            if let Some((since, restored, built)) = self.filling.take() {
                self.notes.push(format!(
                    "far terrain complete: {} regions in {:.1} s ({restored} put back from kept copies, {built} built)",
                    self.regions.len(),
                    since.elapsed().as_secs_f64()
                ));
            }
            let next = next_step(coarsen, total, self.budget);
            if next > coarsen {
                self.notes.push(format!(
                    "{} M vertices is more than budget={}: the far terrain gets coarser (step {next})",
                    total / 1_000_000,
                    self.budget / 1_000_000,
                ));
            }
            self.coarsen = next;
            return;
        }
        wanted.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, (x, z), tiles) in wanted.into_iter().take(MAX_JOBS - self.asked.len()) {
            let job = MeshJob {
                generation: self.generation,
                rx: x,
                rz: z,
                tiles,
                source: dir.join(format!("r.{x}.{z}.cslod")),
                copy: None,
                outdated: false,
                stamps: [0; 2],
                cached: None,
            };
            if self.jobs.as_ref().is_some_and(|j| j.send(job).is_ok()) {
                self.asked.insert((x, z), tiles);
            }
        }
    }

    fn update_mask(&mut self, host: &dyn ClientHost) {
        let origin = [
            (self.player[0] / 16.0).floor() as i32 - (MASK as i32 / 2),
            (self.player[2] / 16.0).floor() as i32 - (MASK as i32 / 2),
        ];
        self.mask_updates += 1;
        let now = self.mask_updates;
        let mut seen: HashMap<(i32, i32), u32> = HashMap::with_capacity(self.listed.len());
        let _ = host.visit_rendered_chunk_columns(&mut |[cx, cz]| {
            seen.insert((cx, cz), self.listed.get(&(cx, cz)).copied().unwrap_or(now));
            std::ops::ControlFlow::Continue(())
        });
        self.listed = seen;
        self.inner = self
            .listed
            .keys()
            .filter(|&&(cx, cz)| (-1..=1).all(|dz| (-1..=1).all(|dx| self.listed.contains_key(&(cx + dx, cz + dz)))))
            .copied()
            .collect();
        let mut mask = vec![0u32; MASK_VECS * 4];
        for (&(cx, cz), &since) in &self.listed {
            if !hides(&self.listed, cx, cz, since, now) {
                continue;
            }
            let (x, z) = (cx - origin[0], cz - origin[1]);
            if (0..MASK as i32).contains(&x) && (0..MASK as i32).contains(&z) {
                let bit = z as usize * MASK + x as usize;
                mask[bit >> 5] |= 1 << (bit & 31);
            }
        }
        // The reach of the world's chunks: the radius of a circle as big as all of them. A new
        // reach counts once the mask has shown it three times in a row, a step of 64 blocks.
        let count: u32 = mask.iter().map(|w| w.count_ones()).sum();
        let reach = ((f64::from(count) / std::f64::consts::PI).sqrt() * 16.0 / 64.0).floor() * 64.0;
        if (reach - self.edge).abs() >= 64.0 {
            self.edge_seen = if self.edge_seen.0 == reach { (reach, self.edge_seen.1 + 1) } else { (reach, 1) };
            if self.edge_seen.1 >= 3 {
                self.edge = reach;
            }
        } else {
            self.edge_seen = (self.edge, 0);
        }
        if mask != self.mask || origin != self.mask_origin {
            self.mask = mask;
            self.mask_origin = origin;
            self.mask_dirty = true;
        }
    }

    fn upload(&mut self, host: &dyn ClientHost) {
        if let Some(results) = &self.results {
            while let Ok(done) = results.try_recv() {
                self.done.push(done);
            }
        }
        // Nearest first.
        let p = self.player;
        self.done.sort_by(|a, b| region_distance(p, b.rx, b.rz).total_cmp(&region_distance(p, a.rx, a.rz)));
        // Up to a share of bytes a frame: a few large meshes near the player, or many small far
        // ones (putting a thousand kept regions back takes a second, not a minute).
        let mut room = UPLOAD_BYTES_PER_FRAME;
        let mut count = 0;
        while count < MAX_UPLOADS_PER_FRAME && (count == 0 || room > 0) {
            let Some(done) = self.done.pop() else { break };
            if done.generation != self.generation {
                continue;
            }
            count += 1;
            room = room.saturating_sub(done.bytes.len());
            self.asked.remove(&(done.rx, done.rz));
            self.replan = true;
            let mesh = if done.bytes.is_empty() {
                None
            } else {
                let buffers = [MeshBufferInit::from_bytes(mesh::VERTEX_BYTES as u32, &done.bytes)];
                match host.create_mesh(&MeshDescriptor::new(&buffers)) {
                    Ok(mesh) => Some(mesh),
                    Err(e) => {
                        self.notes.push(format!("couldn't put region {} {} on the GPU: {e:?}", done.rx, done.rz));
                        None
                    }
                }
            };
            let vertices = (done.bytes.len() / mesh::VERTEX_BYTES) as u32;
            // An outdated copy put back is built anew once it shows.
            let stale = done.outdated;
            let old = self.regions.insert((done.rx, done.rz), Gpu { mesh, vertices, tiles: done.tiles, stale });
            if mesh.is_some() || done.bytes.is_empty() {
                // Put back from memory: as written as it was; from disk: written; built: not yet.
                let key = (done.rx, done.rz);
                let written = done.from_copy && self.kept.get(&key).is_none_or(|k| k.written && Arc::ptr_eq(&k.copy, &done.copy));
                if !done.copy.is_empty() {
                    self.kept.insert(key, Kept { tiles: done.tiles, copy: done.copy, outdated: done.outdated, stamps: done.stamps, written });
                }
            }
            if let Some(filling) = &mut self.filling {
                if done.from_copy {
                    filling.1 += 1;
                } else {
                    filling.2 += 1;
                }
            }
            if let Some(old) = old
                && let Some(mesh) = old.mesh
            {
                let _ = mesh.release(host);
            }
            if !self.built_said && !self.regions.is_empty() {
                self.built_said = true;
                self.notes.push("drawing the far terrain".into());
            }
        }
    }

    /// Once a frame for each world view: upload what the meshers finished, then prepare a draw of
    /// every region in reach.
    /// The state for the log: regions drawn, vertices, budget step.
    pub fn summary(&self) -> String {
        let total: u64 = self.regions.values().map(|g| u64::from(g.vertices)).sum();
        // Chunks the world lists far outside its reach (they hide the far terrain there).
        let (px, pz) = ((self.player[0] / 16.0).floor() as i32, (self.player[2] / 16.0).floor() as i32);
        let reach = (self.edge / 16.0) as i32 + 4;
        let mut stray: Vec<(i32, i32)> = self.listed.keys().filter(|(x, z)| (x - px).abs().max((z - pz).abs()) > reach).copied().collect();
        stray.sort();
        let stray_inner = stray.iter().filter(|c| self.inner.contains(c)).count();
        let kept: usize = self.kept.values().map(|k| k.copy.len()).sum();
        format!(
            "{} regions ({} drawn last frame), {:.1} M vertices ({} kept in memory, {:.0} MB), budget step {}, reach {}, {} chunks listed, {} far out ({} inner) {:?}",
            self.regions.len(),
            self.drawn_regions,
            total as f64 / 1e6,
            self.kept.len(),
            kept as f64 / f64::from(1u32 << 20),
            self.coarsen,
            self.edge,
            self.listed.len(),
            stray.len(),
            stray_inner,
            &stray[..stray.len().min(8)]
        )
    }

    pub fn prepare(&mut self, host: &dyn ClientHost, view: &WorldRenderView<'_>, context: &mut dyn PrepareRenderBuffersContext) {
        let started = std::time::Instant::now();
        self.prepare_inner(host, view, context);
        self.timing.add(Timing::PREPARE, started.elapsed().as_secs_f64() * 1000.0);
    }

    fn prepare_inner(&mut self, host: &dyn ClientHost, view: &WorldRenderView<'_>, context: &mut dyn PrepareRenderBuffersContext) {
        self.prepared.clear();
        self.active = false;
        if self.dir.is_none() {
            return;
        }
        if self.pipeline.is_none() {
            if self.pipeline_tries % 600 == 0 {
                match Identifier::parse(PIPELINE).map(|id| host.render_assets().render_pipeline(&id)) {
                    Ok(Ok(p)) => self.pipeline = Some(p),
                    Ok(Err(e)) if !self.pipeline_said => {
                        self.pipeline_said = true;
                        self.notes.push(format!("the far terrain shader isn't there ({e:?}): nothing is drawn"));
                    }
                    _ => {}
                }
            }
            self.pipeline_tries += 1;
        }
        let Some(pipeline) = self.pipeline else { return };
        if self.ubo.is_none() {
            self.ubo = host.create_uniform_buffer(&[0u8; UBO_BYTES]).ok();
            self.mask_dirty = true;
        }
        let Some(ubo) = self.ubo else { return };
        self.upload(host);

        let camera = view.camera.position;
        {
            let c = view.camera;
            self.widest_fov = self.widest_fov.max(c.fov_degrees.min(120.0));
            let f = view.camera_forward();
            let len = (f64::from(f[0]).powi(2) + f64::from(f[2]).powi(2)).sqrt().max(1e-6);
            let aspect = if c.projection[0] != 0.0 { f64::from(c.projection[5] / c.projection[0]) } else { 16.0 / 9.0 };
            let half_v = f64::from(c.fov_degrees).to_radians() / 2.0;
            let half_h = (half_v.tan() * aspect.abs()).atan();
            self.look = ([f64::from(f[0]) / len, f64::from(f[2]) / len], half_h, zoom_step(c.fov_degrees, self.widest_fov, self.zoom_most));
        }
        // The uniform: the camera against the mask's corner and the daylight, then the mask.
        let mut head = Vec::with_capacity(32);
        for v in [
            (camera[0] - f64::from(self.mask_origin[0]) * 16.0) as f32,
            (camera[1]) as f32,
            (camera[2] - f64::from(self.mask_origin[1]) * 16.0) as f32,
            self.daylight,
        ] {
            head.extend_from_slice(&v.to_le_bytes());
        }
        let in_use = i32::from(!self.mask.is_empty());
        for v in [MASK as i32, in_use, self.view, i32::from(self.fog)] {
            head.extend_from_slice(&v.to_le_bytes());
        }
        if self.mask_dirty {
            self.mask_dirty = false;
            let mut all = head;
            for w in &self.mask {
                all.extend_from_slice(&w.to_le_bytes());
            }
            all.resize(UBO_BYTES, 0);
            let written = ubo.write(host, 0, &all);
            if written.is_err() {
                self.mask_dirty = true;
            }
            self.renew_if_stale(written.is_err());
        } else {
            let written = ubo.write(host, 0, &head);
            self.renew_if_stale(written.is_err());
        }
        if self.ubo.is_none() {
            return;
        }

        let reach = f64::from(self.view) + 512.0;
        let forward = view.camera_forward();
        // Outside the view to the sides: not drawn. Looking up or down, the screen's corners
        // reach further round, so the view counts as wider.
        let half_v = f64::from(view.camera.fov_degrees).to_radians() / 2.0;
        let pitch = f64::from(forward[1]).clamp(-1.0, 1.0).asin().abs();
        let tilt = (pitch + half_v).min(1.4);
        let half_wide = (self.look.1.tan() / tilt.cos()).atan();
        let flat = [f64::from(forward[0]), f64::from(forward[2])];
        let flat_len = (flat[0] * flat[0] + flat[1] * flat[1]).sqrt();
        self.drawn_regions = 0;
        let mut stale: Vec<(i32, i32)> = Vec::new();
        let mut pipeline_stale = false;
        for (&(rx, rz), gpu) in &self.regions {
            let Some(mesh) = gpu.mesh else { continue };
            if gpu.vertices == 0 || region_distance(camera, rx, rz) > reach {
                continue;
            }
            let (cx, cz) = (f64::from(rx) * 512.0 + 256.0 - camera[0], f64::from(rz) * 512.0 + 256.0 - camera[2]);
            if !region_in_view(cx, cz, flat, flat_len, half_wide) {
                continue;
            }
            self.drawn_regions += 1;
            let mut push = Vec::with_capacity(16);
            for v in [
                (f64::from(rx) * 512.0 - camera[0]) as f32,
                (-camera[1]) as f32,
                (f64::from(rz) * 512.0 - camera[2]) as f32,
                0.0,
            ] {
                push.extend_from_slice(&v.to_le_bytes());
            }
            let mut bindings = DrawBindings::new().uniform_buffer("FarData", ubo);
            bindings.push_constants = Some(&push);
            match context.draw_mesh(STAGE, pipeline, mesh, MeshDraw::vertices(0..gpu.vertices), &bindings) {
                Ok(prepared) => self.prepared.push(prepared),
                Err(e) => {
                    // The game rebuilt its renderer (a world reload): this mesh, or the pipeline
                    // and buffers, are gone. Built anew, not drawn forever as nothing.
                    let what = format!("{e:?}");
                    if what.contains("Mesh") {
                        stale.push((rx, rz));
                    } else {
                        pipeline_stale = true;
                    }
                    if !self.pipeline_said {
                        self.pipeline_said = true;
                        self.notes.push(format!("the far terrain couldn't be drawn ({what}): putting it back (from kept copies where there are any)"));
                    }
                }
            }
        }
        self.active = !self.prepared.is_empty();
        if !stale.is_empty() {
            // Their handles are dead (the world closed: a rejoin, a resource reload), and so are
            // all the others, drawn this frame or not: forget them all (no release) and put them
            // back from their kept copies, or build them again.
            self.regions.clear();
            self.filling = Some((std::time::Instant::now(), 0, 0));
            self.restore_kept();
            self.replan = true;
            self.pipeline_said = false;
        }
        if pipeline_stale {
            self.renew_if_stale(true);
        }
    }

    /// The uniform buffer or the pipeline went stale (the game rebuilt its renderer): fetch and
    /// make them again on the next frame.
    fn renew_if_stale(&mut self, stale: bool) {
        if stale {
            self.ubo = None;
            self.pipeline = None;
            self.pipeline_tries = 0;
            self.mask_dirty = true;
        }
    }

    /// At the world's opaque stage: draw what `prepare` made ready.
    pub fn draw(&mut self, stage: RenderLevelStage, context: &mut dyn RenderLevelStageContext) {
        if stage != STAGE {
            return;
        }
        let Some(pass) = context.world_pass() else { return };
        for prepared in self.prepared.drain(..) {
            let _ = pass.draw(prepared);
        }
    }

    /// The world's fog, moved out to the far terrain's end while it is drawn.
    pub fn fog(&self, event: &mut RenderFogEvent<'_>) {
        if !self.active || event.fog_type != mod_api::client::fog::FogType::Atmospheric {
            return;
        }
        if !self.fog {
            // No fog: the far terrain fades out only in its last tenth (far_terrain.fsh).
            event.fog.environmental_start = 1e9;
            event.fog.environmental_end = 2e9;
            event.fog.render_distance_start = 1e9;
            event.fog.render_distance_end = 2e9;
            return;
        }
        let end = self.view as f32;
        if event.fog.render_distance_end < end {
            event.fog.render_distance_start = end * 0.7;
            event.fog.render_distance_end = end;
        }
    }

}

/// The tint of a biome for the colour maps.
pub fn record_tint(biome: &str, grass: u32, foliage: u32, water: u32) {
    if let Ok(mut t) = tints().write() {
        t.insert(biome.to_owned(), Tint { grass: grass & 0xFF_FFFF, foliage: foliage & 0xFF_FFFF, water: water & 0xFF_FFFF });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_copies_give_the_mesh_back_whole() {
        let map = {
            let mut m = crate::colmap::ColMap::empty();
            for (i, t) in m.top.iter_mut().enumerate() {
                *t = 60 + (i % 7) as i16;
            }
            m
        };
        let bytes = mesh::build(&map, 4);
        assert!(!bytes.is_empty());
        let copy = zip(&bytes);
        assert!(copy.len() < bytes.len());
        assert_eq!(unzip(&copy), bytes);
        // Not whole vertices (or not a copy at all): nothing, never garbage.
        assert!(unzip(&zip(&bytes[..bytes.len() - 3])).is_empty());
        assert!(unzip(b"junk").is_empty());
    }

    #[test]
    fn kept_copies_on_disk_keep_their_tiles_and_times() {
        let mut tiles: Tiles = [4; mesh::TILES * mesh::TILES];
        tiles[0] = 1;
        tiles[63] = 64;
        tiles[5] = 0;
        let copy = zip(&[7u8; 64]);
        let bytes = encode_kept(&tiles, [123, u64::MAX], &copy);
        let (t, stamps, back) = decode_kept(&bytes).unwrap();
        assert_eq!(t, tiles);
        assert_eq!(stamps, [123, u64::MAX]);
        assert_eq!(back, &copy[..]);
        assert_eq!(unzip(back), vec![7u8; 64]);
        assert!(decode_kept(&bytes[..20]).is_none());
        let mut other = bytes.clone();
        other[4] = 9;
        assert!(decode_kept(&other).is_none());
        // A region's times: none before its files exist.
        let dir = std::env::temp_dir().join(format!("cs-stamps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(source_stamps(&dir, 1, -2), [0, 0]);
        std::fs::write(dir.join("r.1.-2.cslod"), b"x").unwrap();
        assert_ne!(source_stamps(&dir, 1, -2)[0], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detail_coarsens_with_distance() {
        assert_eq!(cell_at(0.0, 4, DISTANT, 0), 4);
        assert_eq!(cell_at(1500.0, 4, DISTANT, 0), 8);
        assert_eq!(cell_at(3000.0, 4, DISTANT, 0), 16);
        assert_eq!(cell_at(9000.0, 4, DISTANT, 0), 64);
        assert_eq!(cell_at(9000.0, 2, DISTANT, 0), 32);
        assert_eq!(cell_at(17000.0, 2, DISTANT, 0), 64);
        // Finer far out with a later start.
        assert_eq!(cell_at(9000.0, 2, 8192.0, 0), 4);
        assert_eq!(cell_at(9000.0, 1, DISTANT_MAX, 0), 1);
        assert_eq!(cell_at(600.0, 2, DISTANT_MIN, 0), 8);
    }

    #[test]
    fn the_budget_takes_the_distance_first() {
        // Two halvings: the coarsening starts at 2048 instead of 8192; near stays as it was.
        let h = STEPS_PER_HALVING;
        assert_eq!(cell_at(9000.0, 2, 8192.0, 2 * h), 16);
        assert_eq!(cell_at(500.0, 2, 8192.0, 2 * h), 2);
        // A quarter step: in between (8192 -> about 6889).
        assert_eq!(cell_at(7000.0, 2, 8192.0, 1), 4);
        assert_eq!(cell_at(7000.0, 2, 8192.0, 0), 2);
        // Once it starts at 256, every cell doubles each halving.
        assert_eq!(cell_at(0.0, 2, DISTANT_MIN, 2 * h), 8);
        assert_eq!(cell_at(9000.0, 2, DISTANT_MIN, MAX_STEPS), 64);
    }

    #[test]
    fn the_budget_settles_near_it_without_swinging() {
        // Vertices at each step: about 1.6 times fewer a step, as measured on browncow.
        let cost = |step: u32| (20_000_000.0 / 1.6f64.powi(step as i32)) as u64;
        let budget = 16_000_000;
        let mut step = 0;
        let mut seen = Vec::new();
        for _ in 0..20 {
            seen.push(step);
            step = next_step(step, cost(step), budget);
        }
        assert!(cost(step) <= budget && cost(step) * 2 >= budget, "settled at {step}: {}", cost(step));
        // It stays put once settled.
        assert!(seen[10..].iter().all(|&s| s == step), "{seen:?}");
        // Far over: big jumps first.
        assert_eq!(next_step(0, 50_000_000, budget), 4);
    }

    #[test]
    fn the_edge_of_the_world_chunks_is_block_by_block_whatever_the_budget() {
        let edge = 512.0;
        // A tile reaching over the edge, or just past it: columns as they are, even at Low and
        // far over budget.
        assert_eq!(tile_cell(450.0, false, edge, 32.0, 1.0, 8, DISTANT, MAX_STEPS), 1);
        assert_eq!(tile_cell(530.0, false, edge, 32.0, 1.0, 8, DISTANT, MAX_STEPS), 1);
        // Then at most twice as coarse each time the distance past the edge doubles.
        assert_eq!(tile_cell(512.0 + 40.0, false, edge, 32.0, 1.0, 8, DISTANT, 0), 2);
        assert_eq!(tile_cell(512.0 + 100.0, false, edge, 32.0, 1.0, 8, DISTANT, 0), 4);
        assert_eq!(tile_cell(512.0 + 200.0, false, edge, 32.0, 1.0, 8, DISTANT, 0), 8);
        // Never finer than asked further out.
        assert_eq!(tile_cell(512.0 + 200.0, false, edge, 32.0, 1.0, 2, DISTANT, 0), 2);
        // Under the world's chunks: a cheap fill.
        assert_eq!(tile_cell(100.0, true, edge, 32.0, 1.0, 2, DISTANT, 0), FILL);
        // No chunks drawn yet: the ramp starts at the player.
        assert_eq!(tile_cell(10.0, false, 0.0, 32.0, 1.0, 4, DISTANT, 0), 1);
    }

    #[test]
    fn a_new_or_edge_column_keeps_the_far_terrain() {
        let mut listed = HashMap::new();
        for x in -2..=2 {
            for z in -2..=2 {
                listed.insert((x, z), 1);
            }
        }
        assert!(hides(&listed, 1, 1, 1, 1 + SETTLE));
        // Just listed.
        assert!(!hides(&listed, 0, 0, 5, 1 + SETTLE));
        // At the edge of what is listed, also only diagonally.
        assert!(!hides(&listed, 2, 0, 1, 1 + SETTLE));
        listed.remove(&(2, 2));
        assert!(!hides(&listed, 1, 1, 1, 1 + SETTLE));
    }

    #[test]
    fn zooming_in_makes_what_is_in_view_finer() {
        assert_eq!(zoom_step(70.0, 70.0, 8.0), 1.0);
        // Sprinting widens the view a little: no zoom.
        assert_eq!(zoom_step(70.0, 80.0, 8.0), 1.0);
        // A spyglass (a tenth of the view): eight times, as far as allowed.
        assert_eq!(zoom_step(7.0, 70.0, 8.0), 8.0);
        assert_eq!(zoom_step(7.0, 70.0, 1.0), 1.0);
        assert_eq!(zoom_step(2.0, 70.0, 32.0), 32.0);
        assert_eq!(zoom_step(35.0, 70.0, 8.0), 2.0);
        // Off centre: straight ahead nothing, to the side about a right angle.
        let p = [0.0, 64.0, 0.0];
        assert!(off_centre(p, 4, 0, 0, [1.0, 0.0]).0 < 0.1);
        assert!((off_centre(p, 0, 4, 0, [1.0, 0.0]).0 - std::f64::consts::FRAC_PI_2).abs() < 0.1);
        // A tile far away counts as zoom times closer, at the edge nothing changes.
        assert_eq!(tile_cell(4000.0, false, 512.0, 32.0, 1.0, 4, DISTANT, 0), 16);
        assert_eq!(tile_cell(4000.0, false, 512.0, 32.0, 8.0, 4, DISTANT, 0), 4);
        // A wider block-by-block range.
        assert_eq!(tile_cell(512.0 + 200.0, false, 512.0, 256.0, 1.0, 8, DISTANT, 0), 1);
        assert_eq!(tile_cell(512.0 + 300.0, false, 512.0, 256.0, 1.0, 8, DISTANT, 0), 4);
        // In view straight ahead, not behind.
        let p = [0.0, 64.0, 0.0];
        assert!(in_view(p, 4, 0, 0, [1.0, 0.0], 0.1));
        assert!(!in_view(p, -5, 0, 0, [1.0, 0.0], 0.1));
        assert!(!in_view(p, 0, 4, 0, [1.0, 0.0], 0.1));
    }

    #[test]
    fn regions_out_of_view_are_not_drawn() {
        let half = 0.6;
        // Ahead, behind, to the side, near.
        assert!(region_in_view(5000.0, 0.0, [1.0, 0.0], 1.0, half));
        assert!(!region_in_view(-5000.0, 0.0, [1.0, 0.0], 1.0, half));
        assert!(!region_in_view(0.0, 5000.0, [1.0, 0.0], 1.0, half));
        assert!(region_in_view(-300.0, 0.0, [1.0, 0.0], 1.0, half));
        // Just beside the view's edge, a big region still shows.
        assert!(region_in_view(2000.0 * 0.6f64.cos(), 2000.0 * (0.6f64 + 0.15).sin(), [1.0, 0.0], 1.0, half));
        // Looking straight down: everything.
        assert!(region_in_view(0.0, 5000.0, [0.05, 0.0], 0.05, half));
    }

    #[test]
    fn tiles_know_their_near_and_far_side() {
        let d = tile_distances([32.0, 0.0, 32.0], 0, 0);
        assert_eq!(d[0].0, 0.0);
        assert_eq!(d[0].1, (32.0f64 * 32.0 * 2.0).sqrt());
        assert_eq!(d[1].0, 32.0);
    }

    #[test]
    fn distance_is_to_the_regions_square() {
        assert_eq!(region_distance([100.0, 64.0, 100.0], 0, 0), 0.0);
        assert_eq!(region_distance([-10.0, 64.0, 100.0], 0, 0), 10.0);
        assert_eq!(region_distance([600.0, 64.0, 600.0], 2, 0), 424.0f64.hypot(88.0));
    }

    #[test]
    fn the_uniform_fits_the_shader() {
        assert_eq!(MASK_VECS, 131);
        assert_eq!(UBO_BYTES, 2128);
    }
}



