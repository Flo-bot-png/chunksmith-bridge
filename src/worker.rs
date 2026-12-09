//! The background thread that downloads regions and keeps them in the mod's folder
//! (`chunksmith-bridge/<server>/<dimension>/r.X.Z.cslod`), off the game's frame. The far
//! terrain ([`crate::far`]) is drawn from these files.

use crate::{http, table::Table};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, OnceLock};

pub static TABLE: OnceLock<Arc<Table>> = OnceLock::new();

pub enum Job {
    /// Fetch a region over the backchannel.
    Download { source: Source, at: Target },
    /// A region that came in-band, whole.
    Region { bytes: Vec<u8>, at: Target, hash: i64 },
}

pub struct Source {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub hash: i64,
}

#[derive(Clone)]
pub struct Target {
    /// The server's folder name ([`server_folder`]).
    pub server: String,
    /// Chunksmith's name of the dimension (`minecraft_overworld`).
    pub wire_dim: String,
    pub rx: i32,
    pub rz: i32,
}

pub enum Event {
    Chat(String),
    Stored { wire_dim: String, rx: i32, rz: i32, hash: i64 },
    /// Nothing stored for this region (the download failed).
    Failed { wire_dim: String, rx: i32, rz: i32 },
}

/// A server address as a folder name (as Sunrise named its far-terrain folders, so the regions
/// downloaded before stay where they are).
pub fn server_folder(address: &str) -> String {
    let address = address.trim().to_ascii_lowercase();
    let address = address.strip_suffix(":25565").unwrap_or(&address);
    let name: String = address
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect();
    let name = name.trim_matches('.');
    if name.is_empty() { "_".into() } else { name.into() }
}

/// The game's folder (the working directory).
pub fn home() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

pub fn base() -> PathBuf {
    home().join("chunksmith-bridge")
}

/// The folder of a server's dimension.
pub fn dim_dir(server: &str, wire_dim: &str) -> PathBuf {
    base().join(server).join(wire_dim)
}

pub fn store_path(t: &Target) -> PathBuf {
    dim_dir(&t.server, &t.wire_dim).join(format!("r.{}.{}.cslod", t.rx, t.rz))
}

fn store(bytes: &[u8], t: &Target) -> bool {
    let path = store_path(t);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    // Written beside it and moved over, so the far terrain never reads half a file.
    let part = path.with_extension("cslod.part");
    fs::write(&part, bytes).is_ok() && fs::rename(&part, &path).is_ok()
}

/// Room left on the disk below which no more regions are downloaded: the game, its saves and
/// the other mods need it more than the far terrain does.
const KEEP_FREE: u64 = 2 << 30;

/// Bytes free (for this user) on the disk that holds `path`; None where that can't be told.
#[cfg(unix)]
pub fn free_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a valid C string, and `statvfs` only fills in the plain struct given.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // u32 on some systems
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(not(unix))]
pub fn free_bytes(_: &std::path::Path) -> Option<u64> {
    None
}

pub fn run(jobs: Receiver<Job>, out: Sender<Event>) {
    let mut failures: HashMap<String, u32> = HashMap::new();
    let mut full_said = false;
    for job in jobs {
        // A nearly full disk: nothing is downloaded or stored (asked for again at the next
        // look at the server's list, every few minutes).
        if let Some(free) = free_bytes(&home())
            && free < KEEP_FREE
        {
            if !full_said {
                full_said = true;
                let _ = out.send(Event::Chat(format!(
                    "the disk is almost full ({:.1} GB free): no more far regions are downloaded until {} GB are free",
                    free as f64 / f64::from(1u32 << 30),
                    KEEP_FREE >> 30
                )));
            }
            let at = match &job {
                Job::Region { at, .. } | Job::Download { at, .. } => at,
            };
            let _ = out.send(Event::Failed { wire_dim: at.wire_dim.clone(), rx: at.rx, rz: at.rz });
            continue;
        }
        full_said = false;
        let (bytes, at, hash) = match job {
            Job::Region { bytes, at, hash } => (Ok(bytes), at, hash),
            Job::Download { source, at } => {
                let path = format!("/lod/{}/r.{}.{}.cslod", at.wire_dim, at.rx, at.rz);
                let got = http::get(&source.host, source.port, &path, &source.token);
                if let Err(e) = &got {
                    let n = failures.entry(source.host.clone()).or_default();
                    *n += 1;
                    if *n == 1 {
                        let _ = out.send(Event::Chat(format!(
                            "can't download from {}:{} ({e}) - the server's LOD port may not be reachable",
                            source.host, source.port
                        )));
                    }
                }
                (got, at, source.hash)
            }
        };
        let event = match bytes {
            Ok(bytes) if store(&bytes, &at) => Event::Stored { wire_dim: at.wire_dim.clone(), rx: at.rx, rz: at.rz, hash },
            _ => Event::Failed { wire_dim: at.wire_dim.clone(), rx: at.rx, rz: at.rz },
        };
        let _ = out.send(event);
    }
}
