//! Chunksmith Bridge: distant terrain from a Chunksmith server.
//!
//! Chunksmith (a pre-generator mod/plugin by Kishku7) builds LOD data on the server and hands it
//! to clients over the `chunksmith:lod` channel, meant for Distant Horizons and voxy. This mod
//! speaks that protocol (version 4), downloads the regions around the player and draws them
//! beyond the loaded chunks itself ([`far`]): Sunrise no longer has far terrain of its own.
//!
//! Licensed GPL-3.0-only, like Chunksmith, whose wire and file formats this follows.

mod colmap;
mod cslod;
mod far;
mod frontier;
mod ui;
mod visited;
mod http;
mod mesh;
mod states_data;
mod table;
mod wire;
mod worker;

use mod_api::*;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use wire::{Reader, Writer};
use worker::{Event, Job, Source, Target};

const CHANNEL: &str = "chunksmith:lod";
const PROTOCOL: i32 = 4;
/// How far around the player to ask for (blocks) unless `settings.txt` says `radius=`;
/// Chunksmith serves at most 16384.
const RADIUS_BLOCKS: i32 = 8192;
const MAX_RADIUS_BLOCKS: i32 = 16384;
/// Ticks to wait for the game to list its biomes before falling back to vanilla's.
const BIOME_WAIT: u32 = 100;
/// Ask the server again for what's new this often (ticks: 5 minutes).
const REINDEX: u32 = 6000;
/// Block states asked from the game per tick while the table is built.
const STATES_PER_TICK: usize = 3000;

/// Longest dimension name taken from the server.
const MAX_DIM_LEN: usize = 128;
/// In-band transfers: the most one region may take (as much as the download port allows), and
/// all regions being received at once.
const INBAND_REGION_MAX: usize = 256 << 20;
const INBAND_TOTAL_MAX: usize = 512 << 20;

/// A dimension name from the server goes into file paths and the download URL, so only one safe
/// path component is taken: `[a-z0-9_.-]+`, not `.` or `..`, and no name Windows keeps for a
/// device (`con`, `nul.txt`, `com1`...). Chunksmith names dimensions like `minecraft_overworld`.
fn safe_dim(dim: &str) -> bool {
    let stem = dim.split('.').next().unwrap_or(dim);
    let device = matches!(stem, "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4 && (stem.starts_with("com") || stem.starts_with("lpt")) && stem.as_bytes()[3].is_ascii_digit());
    !dim.is_empty()
        && dim.len() <= MAX_DIM_LEN
        && dim != "."
        && dim != ".."
        && !device
        && dim.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
}

/// The download host and token from the server's hello go into the HTTP request: no control
/// characters (a `\r\n` would add headers or a second request) and no spaces.
fn safe_field(s: &str) -> bool {
    s.len() <= 255 && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// What became of one in-band part.
enum Part {
    /// For a region we didn't ask for (or gave up on): thrown away.
    Unasked,
    /// More parts to come.
    Waiting,
    /// The region's last part: all of it.
    Done(Vec<u8>),
    /// Over the size limit: the region is dropped and counts as failed.
    TooBig,
}

struct Hello {
    available: bool,
    port: u16,
    token: String,
    dims: Vec<String>,
    host: String,
}

struct Session {
    address: String,
    server: String,
    ticks: u32,
    hello_at: Option<u32>,
    hello: Option<Hello>,
    silent_said: bool,
    dim: Option<String>,
    level: String,
    next_index: u32,
    /// What we hold: (dimension, region) → the server's freshness token.
    known: HashMap<(String, i32, i32), i64>,
    loaded_manifest: Vec<String>,
    queued: usize,
    finished: usize,
    /// In-band transfer (servers without a backchannel port).
    inband_queue: Vec<(String, i32, i32, String)>,
    inband_parts: HashMap<(String, i32, i32), Vec<u8>>,
    inband_busy: bool,
    /// The index's hash of each region asked for in-band, so a stored one is known next time.
    inband_hash: HashMap<(String, i32, i32), i64>,
    send_said: bool,
    /// Regions asked for and not yet stored or failed: a re-index doesn't ask for them again.
    in_flight: std::collections::HashSet<(String, i32, i32)>,
}

#[derive(Default)]
struct State {
    inbox: Vec<Vec<u8>>,
    names: Option<Vec<String>>,
    maps: Vec<u8>,
    /// Each state's colour from its top texture (`table::Table::textures`), as `maps` grows.
    textures: Vec<u32>,
    /// Block states the far terrain draws as a canopy (leaves, logs...), as the table grows.
    see_through: Vec<BlockState>,
    trunks: Vec<BlockState>,
    snow: Vec<BlockState>,
    /// Texture colours already read, by sprite.
    sprite_colours: HashMap<(u32, u32), u32>,
    table_done: bool,
    jobs: Option<Sender<Job>>,
    events: Option<Receiver<Event>>,
    session: Option<Session>,
    /// Table building: states the game knew and those with a map colour; tries.
    found: usize,
    coloured: usize,
    attempts: u32,
    /// Ticks since the game was asked for its biomes (`refresh_biome_colors`).
    biomes_asked: Option<u32>,
}

#[derive(Default)]
struct Mod {
    state: Mutex<State>,
    /// The game's biomes as `biome_colors` names them. Its own lock: the hook can run inside
    /// `refresh_biome_colors`, while the tick holds `state`.
    biomes: Mutex<Vec<String>>,
    /// The far terrain; its own lock, taken by the render hooks every frame.
    far: Mutex<far::Far>,
    /// Chunks you have been to, kept for the far terrain.
    visited: Mutex<visited::Visited>,
    /// What the far terrain knows, put on Frontier's map too.
    frontier: Mutex<frontier::Export>,
}

/// `view=` (blocks to draw the far terrain to) and `detail=` (columns a cell nearby).
fn far_settings() -> far::Look {
    let view = setting("view").and_then(|v| v.parse::<i32>().ok()).unwrap_or(far::VIEW).clamp(512, MAX_RADIUS_BLOCKS);
    let detail = setting("detail").and_then(|v| v.parse::<usize>().ok()).unwrap_or(far::DETAIL).clamp(1, 32);
    // `distant=`: blocks out to which the land stays as detailed as near the player.
    let distant = setting("distant")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|d| d.is_finite())
        .unwrap_or(far::DISTANT)
        .clamp(far::DISTANT_MIN, far::DISTANT_MAX);
    // `budget=`: millions of vertices at most. Kept low: tens of millions hung an integrated GPU.
    let budget = setting("budget").and_then(|v| v.parse::<u64>().ok()).unwrap_or(far::BUDGET_M).clamp(2, 40);
    // `full=`: blocks past the world's chunks drawn block by block.
    let full = setting("full").and_then(|v| v.parse::<f64>().ok()).filter(|f| f.is_finite()).unwrap_or(32.0).clamp(32.0, 512.0);
    // `fog=false`: no fog at all, the far terrain only fades out at its end.
    let fog = !setting("fog").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "false" | "off" | "no" | "0"));
    // `zoom=`: 0 off, 1 normal (8 times), 2 high (32 times), 3 every block at the crosshair.
    let zoom = setting("zoom").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1).min(3);
    let zoom_most = [1.0, 8.0, 32.0, 64.0][zoom as usize];
    far::Look { view, detail, distant, budget, fog, full, zoom_most, every: zoom == 3 }
}

/// `visited=false` in `settings.txt`: chunks you have been to aren't kept.
fn remember_visited() -> bool {
    !setting("visited").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "false" | "off" | "no" | "0"))
}

/// `frontier=false` in `settings.txt`: Frontier's map is left alone.
pub(crate) fn frontier_on() -> bool {
    !setting("frontier").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "false" | "off" | "no" | "0"))
}

/// `radius=` from `chunksmith-bridge/settings.txt`, else the default.
fn radius_blocks() -> i32 {
    setting("radius")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(RADIUS_BLOCKS)
        .clamp(512, MAX_RADIUS_BLOCKS)
}

/// What the mod has to report goes to `chunksmith-bridge/log.txt`; to the chat as well only
/// with `chat=true` in `settings.txt`.
fn say(host: &mut dyn ClientHost, line: impl AsRef<str>) {
    let line = line.as_ref();
    let path = worker::base().join("log.txt");
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    // Keep it small: the newest half once it passes 256 KB.
    if text.len() > 256 * 1024 {
        let cut = text.len() / 2;
        let cut = text[cut..].find('\n').map_or(cut, |i| cut + i + 1);
        text.drain(..cut);
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    text.push_str(&format!("{secs} {line}\n"));
    let _ = std::fs::create_dir_all(worker::base());
    let _ = std::fs::write(&path, text);
    if setting("chat").is_some_and(|v| v == "true") {
        let _ = host.chat_line(Text::literal(format!("[Chunksmith Bridge] {line}")));
    }
}

/// Set a `key=value` line of `chunksmith-bridge/settings.txt`, keeping the others.
fn set_setting(key: &str, value: &str) {
    let path = worker::base().join("settings.txt");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| match l.split_once('=') {
            Some((k, _)) if k.trim() == key => {
                found = true;
                format!("{key}={value}")
            }
            _ => l.to_owned(),
        })
        .collect();
    if !found {
        out.push(format!("{key}={value}"));
    }
    let _ = std::fs::create_dir_all(worker::base());
    let _ = std::fs::write(&path, out.join("\n") + "\n");
}

/// A `key=value` line of `chunksmith-bridge/settings.txt`.
fn setting(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(worker::base().join("settings.txt")).ok()?;
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_owned())
    })
}

/// A plain plugin message (`minecraft:custom_payload`: the channel, then the bytes), as a
/// vanilla client with a plugin channel sends it. The channel isn't declared as a Sunrise
/// payload: Chunksmith's servers don't negotiate, they just listen.
fn custom_payload(host: &mut dyn ClientHost, channel: &str, data: &[u8]) -> Result<(), SendPacketError> {
    let mut body = Vec::with_capacity(channel.len() + data.len() + 6);
    wire::write_varint(&mut body, channel.len() as u32);
    body.extend_from_slice(channel.as_bytes());
    body.extend_from_slice(data);
    let id = Identifier::from_parts("minecraft", "custom_payload").map_err(|_| SendPacketError::NotConnected)?;
    host.send_packet(ServerboundPlayPacket::new(id, body))
}

fn send(host: &mut dyn ClientHost, session: &mut Session, body: Vec<u8>) {
    let result = custom_payload(host, CHANNEL, &wire::frame(&body));
    if let Err(e) = result
        && !session.send_said
    {
        session.send_said = true;
        say(host, format!("can't talk to the server's Chunksmith ({e:?})"));
    }
}

/// The host part of a server address (`play.example.net:25566` → `play.example.net`).
fn address_host(address: &str) -> String {
    if let Some(rest) = address.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest).to_owned();
    }
    match address.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host.to_owned(),
        _ => address.to_owned(),
    }
}

fn manifest_path(server: &str, dim: &str) -> std::path::PathBuf {
    worker::base().join(server).join(dim).join("manifest.txt")
}

/// What to do with a region the server lists.
#[derive(Debug, PartialEq)]
enum Fetch {
    /// Our copy stays.
    Keep,
    /// We have none (or one we don't know the server's hash of).
    New,
    /// Changed on the server, and `refresh=true`.
    Changed,
    /// Ours lacks chunks and the server's copy has changed and grown since (Chunksmith's region
    /// files only grow: new chunks, or chunks written anew).
    Grown,
}

/// Whether to download a region the server lists with `hash` and `size` (bytes): `known` is
/// its hash when we stored our copy, `exists` whether that copy is there, `stored` its chunks
/// and bytes (read only when needed).
///
/// A region is fetched once and then kept (Sunrise updates the parts you see yourself), with
/// `refresh=true` again whenever it changed. Kept regions that were downloaded while the server
/// had generated only part of them are fetched again once the server's copy grew: they left a
/// ring of missing land round the first pre-generated area for good. (The index's hash is made
/// from the server's file time and size, and the size is in bytes: Chunksmith 4's
/// `CsLodIndexScan`.)
fn fetch(known: Option<i64>, hash: i64, size: i64, exists: bool, refresh: bool, stored: impl FnOnce() -> Option<(usize, u64)>) -> Fetch {
    match known {
        _ if !exists => Fetch::New,
        None => Fetch::New,
        Some(k) if k == hash => Fetch::Keep,
        Some(_) if refresh => Fetch::Changed,
        Some(_) => match stored() {
            // Unreadable: fetch it whole.
            None => Fetch::Grown,
            // (A size of 0 or less: the server didn't say.)
            Some((chunks, bytes)) if chunks < cslod::FULL && u64::try_from(size).map_or(true, |s| s == 0 || s > bytes) => Fetch::Grown,
            Some(_) => Fetch::Keep,
        },
    }
}

impl State {
    fn ensure_worker(&mut self) {
        if self.jobs.is_some() {
            return;
        }
        let (jobs, job_rx) = channel();
        let (event_tx, events) = channel();
        let started = std::thread::Builder::new()
            .name("chunksmith-bridge".into())
            .spawn(move || worker::run(job_rx, event_tx));
        if started.is_ok() {
            self.jobs = Some(jobs);
            self.events = Some(events);
        }
    }

    /// Asks the game for each block state's map colour, a slice a tick, then keeps the table for
    /// the far terrain. Only in a world: the game's block facts may not be there before.
    fn build_table(&mut self, host: &mut dyn ClientHost) {
        let names = self.names.get_or_insert_with(table::state_names);
        let start = self.maps.len();
        let end = (start + STATES_PER_TICK).min(names.len());
        let mut states = Vec::with_capacity(end - start);
        for name in &names[start..end] {
            let state = host.block_state_id(name);
            if let Some(state) = state {
                if table::see_through(name) {
                    self.see_through.push(state);
                }
                if table::is_trunk(name) {
                    self.trunks.push(state);
                }
                if table::is_snow_layer(name) {
                    self.snow.push(state);
                }
            }
            let map = match state {
                Some(state) => {
                    self.found += 1;
                    host.block_states().map_color(state)
                }
                None => None,
            };
            self.coloured += usize::from(map.is_some_and(|m| m != table::MAP_NONE));
            self.maps.push(map.unwrap_or_else(|| table::guess_map(name)));
            states.push(state);
        }
        // The colour of each state's top: its texture's average, as the world shows it (the map
        // palette is far off for some, mycelium is bright purple there).
        let known: Vec<BlockState> = states.iter().flatten().copied().collect();
        let mut sprites = host.block_sprites(&known).into_iter();
        for state in &states {
            let sprite = state.and_then(|_| sprites.next().flatten()).and_then(|s| {
                // Up is the second side (down, up, north, south, west, east).
                s.sides.get(1).and_then(|faces| faces.first()).map(|f| f.sprite).or(s.particle)
            });
            let colour = sprite.map_or(0, |sprite| {
                *self.sprite_colours.entry((sprite.array, sprite.layer)).or_insert_with(|| {
                    host.render_assets().atlas_sprite_pixels(sprite).map_or(0, |p| table::average_colour(&p.rgba))
                })
            });
            self.textures.push(colour);
        }
        if self.maps.len() >= names.len() {
            // Stone and friends have colours by the thousand; far fewer means the game didn't answer.
            if self.coloured < 1000 {
                self.attempts += 1;
                if self.attempts < 3 {
                    self.maps.clear();
                    self.textures.clear();
                    self.see_through.clear();
                    self.trunks.clear();
                    self.snow.clear();
                    self.found = 0;
                    self.coloured = 0;
                    return;
                }
                say(host, format!(
                    "the game told the map colours of only {} of {} block states: guessing them by name",
                    self.coloured,
                    names.len()
                ));
                self.maps = names.iter().map(|n| table::guess_map(n)).collect();
            }
            let mut palette = table::VANILLA_PALETTE.to_vec();
            palette.resize(64, 0x707070);
            for (id, slot) in palette.iter_mut().enumerate().skip(1) {
                if let Some([r, g, b, a]) = host.block_states().map_color_rgba(id as u8 * 4 + 2)
                    && a > 0
                {
                    *slot = (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
                }
            }
            let _ = visited::SEE_THROUGH.set(std::mem::take(&mut self.see_through).into_iter().collect());
            let _ = visited::TRUNKS.set(std::mem::take(&mut self.trunks).into_iter().collect());
            let _ = visited::SNOW.set(std::mem::take(&mut self.snow).into_iter().collect());
            let mut built = table::Table::new(names, std::mem::take(&mut self.maps), palette);
            built.textures = std::mem::take(&mut self.textures);
            self.sprite_colours.clear();
            let _ = worker::TABLE.set(Arc::new(built));
            self.names = None;
            self.table_done = true;
        }
    }

}

impl Session {
    fn new(address: String) -> Self {
        Self {
            server: worker::server_folder(&address),
            address,
            ticks: 0,
            hello_at: None,
            hello: None,
            silent_said: false,
            dim: None,
            level: String::new(),
            next_index: 0,
            known: HashMap::new(),
            loaded_manifest: Vec::new(),
            queued: 0,
            finished: 0,
            inband_queue: Vec::new(),
            inband_parts: HashMap::new(),
            inband_busy: false,
            inband_hash: HashMap::new(),
            send_said: false,
            in_flight: Default::default(),
        }
    }

    fn load_manifest(&mut self, dim: &str) {
        if self.loaded_manifest.iter().any(|d| d == dim) {
            return;
        }
        self.loaded_manifest.push(dim.to_owned());
        let text = std::fs::read_to_string(manifest_path(&self.server, dim)).unwrap_or_default();
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if let [x, z, hash] = parts[..]
                && let (Ok(x), Ok(z), Ok(hash)) = (x.parse(), z.parse(), hash.parse())
            {
                self.known.insert((dim.to_owned(), x, z), hash);
            }
        }
    }

    fn target(&self, dim: &str, rx: i32, rz: i32) -> Target {
        Target { server: self.server.clone(), wire_dim: dim.to_owned(), rx, rz }
    }

    /// One part of an in-band region (message 103).
    fn inband_part(&mut self, key: (String, i32, i32), bytes: &[u8], last: bool) -> Part {
        self.inband_part_within(key, bytes, last, INBAND_REGION_MAX, INBAND_TOTAL_MAX)
    }

    /// Only regions we asked for in-band are taken (`inband_hash` holds them until their last
    /// part), each up to `region_max` bytes and all of them together up to `total_max`; a region
    /// past either limit is dropped and counts as failed, so the server can't fill our memory.
    fn inband_part_within(&mut self, key: (String, i32, i32), bytes: &[u8], last: bool, region_max: usize, total_max: usize) -> Part {
        if !self.inband_hash.contains_key(&key) {
            return Part::Unasked;
        }
        let have = self.inband_parts.get(&key).map_or(0, Vec::len);
        let held: usize = self.inband_parts.values().map(Vec::len).sum();
        if have + bytes.len() > region_max || held + bytes.len() > total_max {
            self.inband_parts.remove(&key);
            self.inband_hash.remove(&key);
            self.in_flight.remove(&key);
            self.finished += 1;
            return Part::TooBig;
        }
        self.inband_parts.entry(key.clone()).or_default().extend_from_slice(bytes);
        if last {
            Part::Done(self.inband_parts.remove(&key).unwrap_or_default())
        } else {
            Part::Waiting
        }
    }
}

fn player_info(host: &dyn ClientHost) -> Option<(String, (i32, i32))> {
    let h: &dyn Host = host;
    let player = host.local_player()?;
    let dim = player.dimension(h)?.to_string();
    let pos = player.entity().block_position(h)?;
    Some((dim, (pos[0].div_euclid(512), pos[2].div_euclid(512))))
}

fn handle(host: &mut dyn ClientHost, state: &mut State, data: &[u8]) {
    let Some(session) = state.session.as_mut() else { return };
    let mut r = Reader::new(wire::unframe(data));
    match r.u8() {
        Some(101) => {
            let parse = |r: &mut Reader| -> Option<Hello> {
                let version = r.i32()?;
                let available = r.bool()?;
                let port = r.i32()?;
                let token = r.utf()?;
                let count = r.i32()?;
                if !(0..=4096).contains(&count) {
                    return None;
                }
                let dims = (0..count).map(|_| r.utf()).collect::<Option<Vec<_>>>()?;
                let host = if r.left() > 0 { r.utf().unwrap_or_default() } else { String::new() };
                Some(Hello {
                    available: available && version == PROTOCOL,
                    port: u16::try_from(port).unwrap_or(0),
                    token,
                    dims,
                    host,
                })
            };
            let Some(mut hello) = parse(&mut r) else { return };
            if !safe_field(&hello.host) || !safe_field(&hello.token) {
                say(host, "refused the server's Chunksmith hello: its download host or token has characters that don't belong there");
                return;
            }
            let offered = hello.dims.len();
            hello.dims.retain(|d| safe_dim(d));
            if hello.dims.len() < offered {
                say(host, format!("ignored {} dimension name(s) from the server that aren't plain folder names", offered - hello.dims.len()));
            }
            if !hello.available {
                say(host, "the server runs Chunksmith but has no LOD data for us (or another protocol version)");
            } else {
                let how = if hello.port > 0 { format!("download port {}", hello.port) } else { "game connection".into() };
                say(host, format!("connected to Chunksmith ({how})"));
            }
            session.hello = Some(hello);
            session.next_index = session.ticks;
        }
        Some(102) => {
            let Some(dim) = r.utf() else { return };
            // Only a dimension the hello offered: those are checked to be plain folder names.
            if !session.hello.as_ref().is_some_and(|h| h.dims.contains(&dim)) {
                return;
            }
            let Some(count) = r.i32() else { return };
            if !(0..=65536).contains(&count) {
                return;
            }
            let mut regions = Vec::new();
            for _ in 0..count {
                let (Some(x), Some(z), Some(hash), Some(size)) = (r.i32(), r.i32(), r.i64(), r.i64()) else { return };
                regions.push((x, z, hash, size));
            }
            session.load_manifest(&dim);
            let player_region = player_info(host).map(|(_, p)| p);
            if let Some((px, pz)) = player_region {
                regions.sort_by_key(|(x, z, _, _)| (x - px).abs().max((z - pz).abs()));
            }
            let Some(hello) = session.hello.as_ref() else { return };
            let fetch_host = if hello.host.is_empty() { address_host(&session.address) } else { hello.host.clone() };
            let (port, token) = (hello.port, hello.token.clone());
            let mut new = 0;
            let mut again = 0;
            let refresh = setting("refresh").is_some_and(|v| v == "true");
            for (x, z, hash, size) in regions {
                if session.in_flight.contains(&(dim.clone(), x, z)) {
                    continue;
                }
                let at = session.target(&dim, x, z);
                let path = worker::store_path(&at);
                let known = session.known.get(&(dim.clone(), x, z)).copied();
                let stored = || Some((cslod::stored_chunks(&path)?, std::fs::metadata(&path).ok()?.len()));
                match fetch(known, hash, size, path.exists(), refresh, stored) {
                    Fetch::Keep => continue,
                    Fetch::Grown => again += 1,
                    Fetch::New | Fetch::Changed => {}
                }
                session.in_flight.insert((dim.clone(), x, z));
                new += 1;
                if port > 0 {
                    let source = Source { host: fetch_host.clone(), port, token: token.clone(), hash };
                    if state.jobs.as_ref().is_some_and(|j| j.send(Job::Download { source, at }).is_ok()) {
                        session.queued += 1;
                    }
                } else {
                    session.inband_queue.push((dim.clone(), x, z, hash.to_string()));
                    session.inband_hash.insert((dim.clone(), x, z), hash);
                    session.queued += 1;
                }
            }
            if again > 0 {
                say(host, format!("fetching {new} far regions ({again} again: they were missing chunks the server has now)"));
            } else if new > 0 {
                say(host, format!("fetching {new} far regions"));
            }
        }
        Some(103) => {
            let (Some(dim), Some(x), Some(z), Some(last), Some(len)) = (r.utf(), r.i32(), r.i32(), r.bool(), r.i32()) else {
                return;
            };
            let Some(bytes) = usize::try_from(len).ok().and_then(|n| r.take(n)) else { return };
            let key = (dim.clone(), x, z);
            match session.inband_part(key.clone(), bytes, last) {
                Part::Done(bytes) => {
                    let at = session.target(&dim, x, z);
                    let hash = session.inband_hash.remove(&key).unwrap_or(0);
                    let _ = state.jobs.as_ref().map(|j| j.send(Job::Region { bytes, at, hash }));
                }
                Part::TooBig => say(host, format!("dropped far region {x} {z}: the server sent more than {} MB for it", INBAND_REGION_MAX >> 20)),
                Part::Unasked | Part::Waiting => {}
            }
        }
        Some(104) => session.inband_busy = false,
        _ => {}
    }
}

impl State {
    fn play(&mut self, host: &mut dyn ClientHost, address: String) {
        if self.session.as_ref().is_none_or(|s| s.address != address) {
            self.session = Some(Session::new(address));
        }
        if !self.table_done {
            return;
        }
        for data in std::mem::take(&mut self.inbox) {
            handle(host, self, &data);
        }
        let Some(session) = self.session.as_mut() else { return };
        session.ticks += 1;
        let info = player_info(host);
        if let Some((level, _)) = &info {
            session.level = level.clone();
        }
        // Say hello once the world has settled.
        if session.hello_at.is_none() && session.ticks >= 40 {
            session.hello_at = Some(session.ticks);
            // Tell the server we listen on the channel (Bukkit only sends on announced ones).
            let _ = custom_payload(host, "minecraft:register", CHANNEL.as_bytes());
            let mut w = Writer::default();
            w.u8(1).i32(PROTOCOL).bool(true).bool(false).i32(radius_blocks()).bool(false);
            send(host, session, w.0);
        }
        if let Some(at) = session.hello_at
            && session.hello.is_none()
            && session.ticks == at + 400
            && !session.silent_said
        {
            session.silent_said = true;
            say(host, "no answer from Chunksmith: the server doesn't run it (4.x or newer), or doesn't offer LOD");
        }
        let Some(hello) = session.hello.as_ref() else { return };
        if !hello.available {
            return;
        }
        // The current dimension, as Chunksmith names it.
        let dim = info.as_ref().map(|(level, _)| level.replace([':', '/'], "_"));
        let dim = dim.filter(|d| hello.dims.iter().any(|h| h == d));
        let port = hello.port;
        if dim != session.dim {
            session.dim = dim.clone();
            session.next_index = session.ticks;
        }
        if let Some(dim) = dim
            && session.ticks >= session.next_index
        {
            session.next_index = session.ticks + REINDEX;
            let mut w = Writer::default();
            w.u8(2).utf(&dim);
            send(host, session, w.0);
        }
        // In-band: a few regions at a time.
        if port == 0 && !session.inband_busy && !session.inband_queue.is_empty() {
            // Up to four of the first one's dimension; the others wait their turn.
            let dim = session.inband_queue[0].0.clone();
            let mut batch = Vec::new();
            session.inband_queue.retain(|b| {
                if batch.len() < 4 && b.0 == dim {
                    batch.push(b.clone());
                    false
                } else {
                    true
                }
            });
            let mut w = Writer::default();
            w.u8(3).utf(&dim).i32(batch.len() as i32);
            for (_, x, z, _) in &batch {
                w.i32(*x).i32(*z);
            }
            session.inband_busy = true;
            send(host, session, w.0);
        }
    }

    /// What the worker did. Returns the regions stored anew (dimension, x, z).
    fn drain_events(&mut self, host: &mut dyn ClientHost) -> Vec<(String, i32, i32)> {
        let mut stored = Vec::new();
        let Some(events) = self.events.as_ref() else { return stored };
        let mut lines = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                Event::Chat(line) => lines.push(line),
                Event::Stored { wire_dim, rx, rz, hash } => {
                    stored.push((wire_dim.clone(), rx, rz));
                    if let Some(s) = self.session.as_mut() {
                        s.finished += 1;
                        s.in_flight.remove(&(wire_dim.clone(), rx, rz));
                        if hash != 0 {
                            s.known.insert((wire_dim.clone(), rx, rz), hash);
                            // Appended: rewriting the whole list for every region gets slow on long fetches.
                            let path = manifest_path(&s.server, &wire_dim);
                            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                                use std::io::Write as _;
                                let _ = writeln!(file, "{rx} {rz} {hash}");
                            }
                        }
                        if s.finished == s.queued {
                            lines.push(format!("{} far regions stored", s.finished));
                        }
                    }
                }
                Event::Failed { wire_dim, rx, rz } => {
                    if let Some(s) = self.session.as_mut() {
                        s.finished += 1;
                        s.in_flight.remove(&(wire_dim, rx, rz));
                    }
                }
            }
        }
        for line in lines {
            say(host, line);
        }
        stored
    }
}

#[mod_api::sunrise_mod]
impl Hooks for Mod {
    fn biome_colors(&self, _host: &dyn ClientHost, event: &mut BiomeColorsEvent<'_>) {
        let mut biomes = self.biomes.lock().unwrap_or_else(|e| e.into_inner());
        if !biomes.iter().any(|b| b == event.biome) {
            biomes.push(event.biome.to_owned());
        }
        far::record_tint(event.biome, event.colors.grass, event.colors.foliage, event.colors.water);
    }

    fn register_render_pipelines(&self, _context: &RegistrationContext, event: &mut RegisterRenderPipelinesEvent<'_>) {
        event.register(far::pipeline());
    }

    fn prepare_render_buffers(&self, host: &dyn ClientHost, event: &mut PrepareRenderBuffersEvent<'_>) {
        let mut far = self.far.lock().unwrap_or_else(|e| e.into_inner());
        far.prepare(host, event.view, &mut *event.context);
    }

    fn render_level_stage(&self, _host: &dyn ClientHost, event: &mut RenderLevelStageEvent<'_>) {
        let mut far = self.far.lock().unwrap_or_else(|e| e.into_inner());
        far.draw(event.stage, &mut *event.context);
    }

    fn register(&self, r: &mut dyn Registrar, _: &RegistrationContext) {
        ui::register(r, far_settings(), remember_visited(), frontier_on());
    }

    fn setting_changed(&self, _: &dyn Host, event: &mut SettingChangedEvent<'_>) {
        if let Some((key, value)) = ui::line(event.key, event.value) {
            set_setting(key, &value);
        }
    }

    fn render_fog(&self, _host: &dyn ClientHost, event: &mut RenderFogEvent<'_>) {
        let far = self.far.lock().unwrap_or_else(|e| e.into_inner());
        far.fog(event);
    }

    fn client_packet(&self, _host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
        let Some(payload) = event.packet.custom_payload.as_ref() else { return };
        if payload.channel != CHANNEL {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.inbox.len() < 4096 {
            state.inbox.push(payload.data.to_vec());
        }
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _: &mut ClientTickPostEvent) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ensure_worker();
        let in_world = host.local_player().is_some();
        if !state.table_done && in_world {
            // First the game's biomes and their colours, for tinting grass, leaves and water.
            match state.biomes_asked {
                None => {
                    state.biomes_asked = Some(0);
                    host.refresh_biome_colors();
                }
                Some(t) => state.biomes_asked = Some(t + 1),
            }
            let listed = self.biomes.lock().unwrap_or_else(|e| e.into_inner()).len();
            if listed >= 10 || state.biomes_asked.unwrap_or(0) >= BIOME_WAIT {
                state.build_table(host);
            }
        }
        let stored = state.drain_events(host);
        let address = host
            .client_session()
            .client_server()
            .and_then(|s| s.address)
            .filter(|a| !a.is_empty())
            .map(str::to_owned);
        // The far terrain's folder: this server's, for the dimension the player is in.
        let info = player_info(host);
        let dir = match (&address, &info) {
            (Some(address), Some((level, _))) if in_world => {
                Some(worker::dim_dir(&worker::server_folder(address), &level.replace([':', '/'], "_")))
            }
            _ => None,
        };
        let address_for_map = address.clone().filter(|_| in_world);
        match address {
            Some(address) if in_world => state.play(host, address),
            _ => {
                state.inbox.clear();
                state.session = None;
            }
        }
        drop(state);
        let (player, daylight) = {
            let h: &dyn Host = host;
            let player = host.local_player().and_then(|p| p.entity().position(h));
            // `Level.getSkyDarken` (0 by day, 11 at night in a storm): the far terrain dims with it.
            let darken = info.as_ref().and_then(|(level, _)| host.level(level)?.get_sky_darken(h));
            (player, darken.map_or(1.0, |d| 1.0 - (d.clamp(0, 11) as f32 / 11.0) * 0.7))
        };
        let look = far_settings();
        let mut far = self.far.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = &dir {
            for (dim, rx, rz) in &stored {
                if dir.ends_with(dim) {
                    far.changed(*rx, *rz);
                }
            }
        }
        far.tick(host, dir.clone(), player, daylight, look);
        let regions = far.regions();
        let mut notes = std::mem::take(&mut far.notes);
        {
            let mut export = self.frontier.lock().unwrap_or_else(|e| e.into_inner());
            export.tick(host, dir.as_deref(), address_for_map.as_deref(), player, &regions);
            notes.append(&mut export.notes);
        }
        // Chunks the world has drawn are kept, to stay in the far terrain after you leave.
        let drawn = far.drawn_columns();
        drop(far);
        let remember = remember_visited();
        let level = info.as_ref().and_then(|(level, _)| host.level(level));
        let mut visited = self.visited.lock().unwrap_or_else(|e| e.into_inner());
        // Not under a roof (the nether's bedrock would be all it keeps).
        let roofed = info.as_ref().is_some_and(|(level, _)| level.contains("nether"));
        let started = std::time::Instant::now();
        visited.tick(host, dir.as_deref().filter(|_| remember && !roofed), level, player, &drawn);
        let visited_ms = started.elapsed().as_secs_f64() * 1000.0;
        let saved = std::mem::take(&mut visited.saved);
        let visited_notes = std::mem::take(&mut visited.notes);
        drop(visited);
        for note in visited_notes {
            say(host, note);
        }
        let mut far = self.far.lock().unwrap_or_else(|e| e.into_inner());
        far.timing.add(far::Timing::VISITED, visited_ms);
        for (rx, rz) in saved {
            far.visited_changed(rx, rz);
        }
        drop(far);
        for note in notes {
            say(host, note);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_are_fetched_once_and_again_only_when_they_grew() {
        let none = || -> Option<(usize, u64)> { panic!("the copy needn't be read") };
        // No copy, or one we never knew the hash of.
        assert_eq!(fetch(None, 1, 100, false, false, none), Fetch::New);
        assert_eq!(fetch(Some(1), 1, 100, false, false, none), Fetch::New);
        assert_eq!(fetch(None, 1, 100, true, false, none), Fetch::New);
        // Unchanged: kept, refresh or not.
        assert_eq!(fetch(Some(1), 1, 100, true, false, none), Fetch::Keep);
        assert_eq!(fetch(Some(1), 1, 100, true, true, none), Fetch::Keep);
        // Changed with refresh=true: always.
        assert_eq!(fetch(Some(1), 2, 100, true, true, none), Fetch::Changed);
        // Changed without it: a whole region stays.
        assert_eq!(fetch(Some(1), 2, 9_000_000, true, false, || Some((cslod::FULL, 5_000_000))), Fetch::Keep);
        // Part of a region: fetched again once the server's copy is bigger than ours.
        assert_eq!(fetch(Some(1), 2, 9_000_000, true, false, || Some((300, 2_000_000))), Fetch::Grown);
        assert_eq!(fetch(Some(1), 2, 2_000_000, true, false, || Some((300, 2_000_000))), Fetch::Keep);
        // No size from the server, or a copy that can't be read: fetched again.
        assert_eq!(fetch(Some(1), 2, 0, true, false, || Some((300, 2_000_000))), Fetch::Grown);
        assert_eq!(fetch(Some(1), 2, 100, true, false, || None), Fetch::Grown);
    }

    #[test]
    fn server_dimension_names_must_be_one_plain_folder() {
        for good in ["minecraft_overworld", "minecraft_the_nether", "minecraft_the_end", "my-mod.sky_1", "console"] {
            assert!(safe_dim(good), "{good}");
        }
        let long = "a".repeat(MAX_DIM_LEN + 1);
        for bad in ["../x", "/x", "C:\\x", "a/b", "a\\b", "..", ".", "", "c:x", "x\r\nHost: evil", "Minecraft_Overworld", "con", "nul.txt", "com1", "lpt9", long.as_str()] {
            assert!(!safe_dim(bad), "{bad:?}");
        }
    }

    #[test]
    fn download_host_and_token_cant_break_the_request() {
        for good in ["", "browncow.playit.plus", "192.168.1.20", "[::1]", "abc123-TOKEN_=="] {
            assert!(safe_field(good), "{good}");
        }
        for bad in ["evil\r\nX-Other: 1", "host name", "tok\0en", "a\tb"] {
            assert!(!safe_field(bad), "{bad:?}");
        }
    }

    #[test]
    fn in_band_parts_are_taken_only_for_asked_regions_and_within_limits() {
        let mut s = Session::new("test.example:25565".to_owned());
        let key = ("minecraft_overworld".to_owned(), 1, 2);
        // Not asked for: thrown away, nothing held.
        assert!(matches!(s.inband_part_within(key.clone(), &[1, 2, 3], false, 10, 15), Part::Unasked));
        assert!(s.inband_parts.is_empty());
        // Asked for: the parts add up until the last one.
        s.inband_hash.insert(key.clone(), 7);
        s.in_flight.insert(key.clone());
        assert!(matches!(s.inband_part_within(key.clone(), &[1, 2], false, 10, 15), Part::Waiting));
        match s.inband_part_within(key.clone(), &[3], true, 10, 15) {
            Part::Done(bytes) => assert_eq!(bytes, vec![1, 2, 3]),
            _ => panic!("the last part should finish the region"),
        }
        // Over the limit for one region: dropped, counted as failed, and no longer taken.
        let big = ("minecraft_overworld".to_owned(), 5, 5);
        s.inband_hash.insert(big.clone(), 9);
        s.in_flight.insert(big.clone());
        assert!(matches!(s.inband_part_within(big.clone(), &[0; 8], false, 10, 15), Part::Waiting));
        assert!(matches!(s.inband_part_within(big.clone(), &[0; 8], false, 10, 15), Part::TooBig));
        assert!(!s.inband_parts.contains_key(&big) && !s.inband_hash.contains_key(&big) && !s.in_flight.contains(&big));
        assert_eq!(s.finished, 1);
        assert!(matches!(s.inband_part_within(big, &[1], true, 10, 15), Part::Unasked));
        // Over the limit for all regions together.
        let (a, b) = (("minecraft_overworld".to_owned(), 7, 0), ("minecraft_overworld".to_owned(), 8, 0));
        for k in [&a, &b] {
            s.inband_hash.insert(k.clone(), 1);
        }
        assert!(matches!(s.inband_part_within(a.clone(), &[0; 9], false, 10, 15), Part::Waiting));
        assert!(matches!(s.inband_part_within(b.clone(), &[0; 9], false, 10, 15), Part::TooBig));
        assert!(s.inband_parts.contains_key(&a));
    }
}
