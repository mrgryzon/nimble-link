// SPDX-License-Identifier: GPL-3.0-or-later
//! State on disk (01 §1.6, 02 §2.4–2.5).
//!
//! Layout of the data directory (mode 0700, every file 0600, written atomically):
//!
//! | File | Content |
//! |---|---|
//! | `peers.json` | the peer store: pinned `pk`, name, kind, unconfirmed flag, grants, times |
//! | `state.json` | per-install port, sync counter block and HLC, own `disc_key` epoch, settings |
//! | `files.json` | received files that are not complete yet ([`crate::FileTransfer`]) |
//! | `addrs.json` | the address cache snapshot (nibble-discovery) |
//! | `lock` | held while a core runs |
//! | `secrets/` | [`crate::FileSecretStore`] (if used): identity, `disc_key`s, peer `disc_key`s |
//!
//! Secrets never go into the JSON files: the identity seed, our current and previous
//! `disc_key`, and each peer's `disc_key`s (01 §1.6 calls them secrets) are stored through the
//! [`SecretStore`] under the names in [`keys`]. The JSON files hold the pins: their integrity
//! rests on the same user account as the file secret store (0600 files in a 0700 directory);
//! with the Secret Service or the Android Keystore the pins stay in app-private storage, which is
//! the protection 01 §1.6 asks for (the key itself is not stronger there against the same user).
//!
//! Everything loaded is untrusted input: entries that fail validation are dropped one by one and
//! reported; a file that does not parse at all is moved aside (`<name>.corrupt`) and reported.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use nibble_crypto::{DeviceId, DiscKey, PublicKey};
use nibble_discovery::{AddressCache, CacheSnapshot, PeerDiscKeys, PreviousKey};
use nibble_proto::v1::DeviceKind;
use nibble_proto::validate::fs_name;
use nibble_sync::{PeerPolicy, RecvMode, SendMode};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::files::FileAccess;
use crate::fsutil::{self, MAX_STATE_FILE, ReadError};
use crate::platform::{SecretError, SecretStore};
use crate::share::{MAX_SHARED_FOLDERS, SharedFolder};

/// Secret names in the [`SecretStore`].
pub mod keys {
    use nibble_crypto::DeviceId;

    /// The identity seed (32 bytes).
    pub const IDENTITY: &str = "identity";
    /// Our current `disc_key` (32 bytes).
    pub const DISC_KEY: &str = "disc-key";
    /// Our previous `disc_key`, advertised until the rotation's `epoch_start` (06 §6.5).
    pub const DISC_KEY_PREV: &str = "disc-key-prev";

    /// A peer's `disc_key`s.
    pub fn peer_disc(peer: &DeviceId) -> String {
        format!("peer-{}-disc", peer.to_machine())
    }
}

const PEERS_FILE: &str = "peers.json";
const STATE_FILE: &str = "state.json";
const ADDRS_FILE: &str = "addrs.json";
const FORMAT_VERSION: u32 = 1;
const MAX_PEERS: usize = 64;

/// One paired device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerRecord {
    pub pk: PublicKey,
    pub name: String,
    pub kind: DeviceKind,
    pub unconfirmed: bool,
    pub paired_at: u64,
    pub last_seen: Option<u64>,
    pub grants: PeerPolicy,
    pub files: FileAccess,
    /// It may look through our shared folders.
    pub browse: bool,
    /// `None` if the secret is missing: the peer sends its key again at the next session.
    pub disc: Option<PeerDiscKeys>,
}

impl PeerRecord {
    pub(crate) fn id(&self) -> DeviceId {
        self.pk.device_id()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct GrantsJson {
    #[serde(serialize_with = "send_word", deserialize_with = "send_mode")]
    send: SendMode,
    #[serde(serialize_with = "recv_word", deserialize_with = "recv_mode")]
    recv: RecvMode,
    send_sensitive: bool,
    recv_sensitive: bool,
}

fn send_word<S: serde::Serializer>(m: &SendMode, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(m.as_str())
}

fn recv_word<S: serde::Serializer>(m: &RecvMode, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(m.as_str())
}

/// A word, or `true` or `false` in older files. Anything else allows nothing.
fn mode<'de, D, T>(d: D, parse: fn(&str) -> Option<T>, off: T) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: From<bool>,
{
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Bool(on) => on.into(),
        serde_json::Value::String(word) => parse(&word).unwrap_or(off),
        _ => off,
    })
}

fn send_mode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<SendMode, D::Error> {
    mode(d, SendMode::parse, SendMode::Never)
}

fn recv_mode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<RecvMode, D::Error> {
    mode(d, RecvMode::parse, RecvMode::Never)
}

impl Default for GrantsJson {
    fn default() -> Self {
        PeerPolicy::default().into()
    }
}

impl From<PeerPolicy> for GrantsJson {
    fn from(p: PeerPolicy) -> Self {
        Self {
            send: p.send,
            recv: p.recv,
            send_sensitive: p.send_sensitive,
            recv_sensitive: p.recv_sensitive,
        }
    }
}

impl From<GrantsJson> for PeerPolicy {
    fn from(g: GrantsJson) -> Self {
        Self {
            send: g.send,
            recv: g.recv,
            send_sensitive: g.send_sensitive,
            recv_sensitive: g.recv_sensitive,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PeerJson {
    pk: String,
    name: String,
    kind: i32,
    #[serde(default)]
    unconfirmed: bool,
    #[serde(default)]
    paired_at: u64,
    #[serde(default)]
    last_seen: Option<u64>,
    #[serde(default)]
    grants: GrantsJson,
    /// `FileAccess`; missing in older files.
    #[serde(default)]
    files: Option<String>,
    /// Missing in older files: off.
    #[serde(default)]
    browse: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct PeersFile<T> {
    version: u32,
    peers: Vec<T>,
}

/// `state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct StateFile {
    pub version: u32,
    /// The per-install port (03 §3.1); `None` until chosen.
    pub port: Option<u16>,
    /// `PersistentState::counter_reserved` of the sync engine (05 §5.1).
    pub counter_reserved: u64,
    /// The HLC (05 §5.3), saved lazily.
    pub hlc: u64,
    /// The epoch from which our current `disc_key` is advertised (06 §6.5).
    pub disc_epoch_start: u64,
    /// Settings.
    pub name: Option<String>,
    pub kind: Option<i32>,
    pub extra_local_prefixes: Vec<String>,
    /// The folder for received files; `None`: the default.
    pub file_folder: Option<String>,
    /// The shared folders (11 §11.8). Which devices may look is in `peers.json`.
    pub shared: Vec<SharedJson>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SharedJson {
    id: u32,
    name: String,
    location: String,
    /// Absent: on the home folder's disk, or shared before this was stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<u64>,
}

impl std::fmt::Debug for SharedJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedJson")
    }
}

impl From<&SharedFolder> for SharedJson {
    fn from(f: &SharedFolder) -> Self {
        SharedJson {
            id: f.id,
            name: f.name.clone(),
            location: f.location.clone(),
            volume: f.volume,
        }
    }
}

/// The stored shared folders; bad entries are dropped. Whether one may be shared is checked at each use.
pub(crate) fn shared_folders(list: &[SharedJson], problems: &mut Vec<String>) -> Vec<SharedFolder> {
    let mut out: Vec<SharedFolder> = Vec::new();
    for f in list {
        let ok = f.id != 0 && fs_name(&f.name) && out.iter().all(|o| o.id != f.id);
        if ok && out.len() < MAX_SHARED_FOLDERS {
            out.push(SharedFolder {
                id: f.id,
                name: f.name.clone(),
                location: f.location.clone(),
                volume: f.volume,
            });
        } else {
            problems.push(format!(
                "{STATE_FILE}: a shared folder is not valid; dropped"
            ));
        }
    }
    out
}

/// Truncate to at most 64 bytes at a character boundary (04 §4.3).
pub(crate) fn truncate_name(s: &str) -> String {
    let max = nibble_proto::limits::MAX_NAME_BYTES;
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

pub(crate) fn device_kind(v: i32) -> DeviceKind {
    DeviceKind::try_from(v).unwrap_or(DeviceKind::Unspecified)
}

/// Encoding of a peer's discovery keys as one secret: `1 || current(32) || 0` or
/// `1 || current(32) || 1 || previous(32) || until_epoch(u64 BE)`.
fn encode_disc(k: &PeerDiscKeys) -> Zeroizing<Vec<u8>> {
    let mut v = Zeroizing::new(Vec::with_capacity(74));
    v.push(1);
    v.extend_from_slice(k.current.as_bytes());
    match &k.previous {
        None => v.push(0),
        Some(p) => {
            v.push(1);
            v.extend_from_slice(p.key.as_bytes());
            v.extend_from_slice(&p.until_epoch.to_be_bytes());
        }
    }
    v
}

fn decode_disc(peer: DeviceId, b: &[u8]) -> Option<PeerDiscKeys> {
    match b {
        [1, rest @ ..] if rest.len() == 33 && rest[32] == 0 => {
            Some(PeerDiscKeys::new(peer, DiscKey::from_bytes(&rest[..32])?))
        }
        [1, rest @ ..] if rest.len() == 73 && rest[32] == 1 => {
            let mut k = PeerDiscKeys::new(peer, DiscKey::from_bytes(&rest[..32])?);
            k.previous = Some(PreviousKey {
                key: DiscKey::from_bytes(&rest[33..65])?,
                until_epoch: u64::from_be_bytes(rest[65..73].try_into().ok()?),
            });
            Some(k)
        }
        _ => None,
    }
}

/// Paths and the secret store.
pub(crate) struct Disk {
    dir: PathBuf,
    pub secrets: Arc<dyn SecretStore>,
}

impl std::fmt::Debug for Disk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disk").field("dir", &self.dir).finish()
    }
}

impl Disk {
    pub(crate) fn new(dir: PathBuf, secrets: Arc<dyn SecretStore>) -> Self {
        Self { dir, secrets }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Read a JSON file; a file that cannot be read or parsed is moved aside and reported.
    fn read_json(&self, name: &str, problems: &mut Vec<String>) -> Option<serde_json::Value> {
        let path = self.path(name);
        let bytes = match fsutil::read_private(&path, MAX_STATE_FILE) {
            Ok(Some(b)) => b,
            Ok(None) => return None,
            Err(ReadError::Io(e)) => {
                problems.push(format!("{name}: cannot read: {e}"));
                return None;
            }
            Err(e) => {
                problems.push(format!("{name}: {e}; ignored"));
                set_aside(&path);
                return None;
            }
        };
        match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(v) => Some(v),
            Err(e) => {
                problems.push(format!(
                    "{name}: not valid JSON (line {}); moved to {name}.corrupt",
                    e.line()
                ));
                set_aside(&path);
                None
            }
        }
    }

    fn write_json<T: Serialize>(&self, name: &str, value: &T) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(value).map_err(|e| format!("{name}: {e}"))?;
        fsutil::atomic_write(&self.path(name), &data).map_err(|e| format!("{name}: {e}"))
    }

    /// Load the peer store. `own` is our key (an entry with it is dropped).
    pub(crate) fn load_peers(
        &self,
        own: &PublicKey,
        problems: &mut Vec<String>,
    ) -> BTreeMap<DeviceId, PeerRecord> {
        let mut out = BTreeMap::new();
        let Some(v) = self.read_json(PEERS_FILE, problems) else {
            return out;
        };
        let file: PeersFile<serde_json::Value> = match serde_json::from_value(v) {
            Ok(f) => f,
            Err(_) => {
                problems.push(format!("{PEERS_FILE}: unexpected structure; ignored"));
                set_aside(&self.path(PEERS_FILE));
                return out;
            }
        };
        if file.version != FORMAT_VERSION {
            problems.push(format!(
                "{PEERS_FILE}: unknown version {}; ignored",
                file.version
            ));
            set_aside(&self.path(PEERS_FILE));
            return out;
        }
        for (i, entry) in file.peers.into_iter().enumerate() {
            let p: PeerJson = match serde_json::from_value(entry) {
                Ok(p) => p,
                Err(_) => {
                    problems.push(format!("{PEERS_FILE}: entry {i} malformed; dropped"));
                    continue;
                }
            };
            let Ok(pk) = PublicKey::from_b64url(&p.pk) else {
                problems.push(format!(
                    "{PEERS_FILE}: entry {i} has an invalid key; dropped"
                ));
                continue;
            };
            let id = pk.device_id();
            if pk == *own || out.contains_key(&id) || out.len() >= MAX_PEERS {
                problems.push(format!(
                    "{PEERS_FILE}: entry {i} (peer {id}) is our own key, a duplicate or over the limit; dropped"
                ));
                continue;
            }
            let disc = match self.secrets.load(&keys::peer_disc(&id)) {
                Ok(Some(b)) => {
                    let d = decode_disc(id, &b);
                    if d.is_none() {
                        problems.push(format!("discovery key of peer {id} is malformed"));
                    }
                    d
                }
                Ok(None) => None,
                Err(e) => {
                    problems.push(format!("discovery key of peer {id}: {e}"));
                    None
                }
            };
            out.insert(
                id,
                PeerRecord {
                    pk,
                    name: truncate_name(&p.name),
                    kind: device_kind(p.kind),
                    unconfirmed: p.unconfirmed,
                    paired_at: p.paired_at,
                    last_seen: p.last_seen,
                    grants: p.grants.into(),
                    // A word we do not know: a newer version wrote it. Ask rather than save.
                    files: p.files.map_or(FileAccess::default(), |f| {
                        FileAccess::parse(&f).unwrap_or(FileAccess::Ask)
                    }),
                    browse: p.browse,
                    disc,
                },
            );
        }
        out
    }

    fn save_peers(&self, peers: &[PeerRecord]) -> Result<(), String> {
        let file = PeersFile {
            version: FORMAT_VERSION,
            peers: peers
                .iter()
                .map(|p| PeerJson {
                    pk: p.pk.to_b64url(),
                    name: p.name.clone(),
                    kind: p.kind as i32,
                    unconfirmed: p.unconfirmed,
                    paired_at: p.paired_at,
                    last_seen: p.last_seen,
                    grants: p.grants.into(),
                    files: Some(p.files.as_str().to_owned()),
                    browse: p.browse,
                })
                .collect(),
        };
        self.write_json(PEERS_FILE, &file)
    }

    pub(crate) fn store_peer_disc(&self, k: &PeerDiscKeys) -> Result<(), SecretError> {
        self.secrets
            .store(&keys::peer_disc(&k.peer), &encode_disc(k))
    }

    pub(crate) fn delete_peer_disc(&self, peer: &DeviceId) -> Result<(), SecretError> {
        self.secrets.delete(&keys::peer_disc(peer))
    }

    /// Load `state.json` (defaults if missing or invalid). If it existed but could not be
    /// used, the item counter block restarts from the wall clock instead of 0 (SR2-10).
    pub(crate) fn load_state(&self, problems: &mut Vec<String>) -> StateFile {
        let before = problems.len();
        let Some(v) = self.read_json(STATE_FILE, problems) else {
            let reset = problems.len() > before;
            return StateFile {
                version: FORMAT_VERSION,
                counter_reserved: if reset {
                    counter_floor_after_reset()
                } else {
                    0
                },
                ..StateFile::default()
            };
        };
        match serde_json::from_value::<StateFile>(v) {
            Ok(mut s) if s.version == FORMAT_VERSION => {
                if s.name.as_deref().is_some_and(str::is_empty) {
                    s.name = None;
                }
                s.name = s.name.map(|n| truncate_name(&n));
                if s.port == Some(0) {
                    s.port = None;
                }
                // Unparseable or too broad entries (03 §3.1, SR2-08) are dropped and reported.
                s.extra_local_prefixes
                    .retain(|p| match p.parse::<nibble_crypto::IpPrefix>() {
                        Ok(pfx) if pfx.is_valid_extra_local() => true,
                        Ok(pfx) => {
                            problems.push(format!(
                                "{STATE_FILE}: extra local prefix {pfx} is too broad; dropped"
                            ));
                            false
                        }
                        Err(_) => {
                            problems.push(format!(
                                "{STATE_FILE}: an extra local prefix is not valid; dropped"
                            ));
                            false
                        }
                    });
                s.extra_local_prefixes.truncate(32);
                s
            }
            _ => {
                problems.push(format!(
                    "{STATE_FILE}: invalid; using defaults (item counters restart from the clock)"
                ));
                set_aside(&self.path(STATE_FILE));
                StateFile {
                    version: FORMAT_VERSION,
                    counter_reserved: counter_floor_after_reset(),
                    ..StateFile::default()
                }
            }
        }
    }

    pub(crate) fn save_state(&self, s: &StateFile) -> Result<(), String> {
        self.write_json(STATE_FILE, s)
    }

    /// Load the address cache, keeping only entries of `peers` (and unbound manual ones).
    pub(crate) fn load_cache(
        &self,
        peers: &BTreeMap<DeviceId, PeerRecord>,
        extra: Vec<nibble_crypto::IpPrefix>,
        problems: &mut Vec<String>,
    ) -> AddressCache {
        let snap = match self.read_json(ADDRS_FILE, problems) {
            None => CacheSnapshot::default(),
            Some(v) => match serde_json::from_value::<CacheSnapshot>(v) {
                Ok(s) => s,
                Err(_) => {
                    problems.push(format!("{ADDRS_FILE}: invalid; address cache cleared"));
                    set_aside(&self.path(ADDRS_FILE));
                    CacheSnapshot::default()
                }
            },
        };
        let mut snap = snap;
        snap.peers.retain(|(p, _)| {
            p.parse::<DeviceId>()
                .is_ok_and(|id| peers.contains_key(&id))
        });
        AddressCache::from_snapshot(snap, Vec::new(), extra)
    }

    pub(crate) fn save_cache(&self, snap: &CacheSnapshot) -> Result<(), String> {
        self.write_json(ADDRS_FILE, snap)
    }
}

/// The item counter block after `state.json` was lost (SR2-10): milliseconds since the Unix
/// epoch. Counters grow by one per own item, so earlier counters of this install are below it
/// unless the install produced more than one item per millisecond on average, or the clock went
/// back; peers would then drop the reused IDs as seen until the counter passes them (05 §5.5),
/// which only delays sync.
fn counter_floor_after_reset() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn set_aside(path: &Path) {
    let mut aside = path.as_os_str().to_owned();
    aside.push(".corrupt");
    let _ = std::fs::rename(path, aside);
}

/// The peer table, shared by the actor and the pairing [`crate::pairing::PeerSink`]. Every
/// change is made under the table lock; persisting takes the persist lock, snapshots the table
/// and writes outside the table lock, so readers (`Core::peers`) never wait for disk I/O.
pub(crate) struct PeerTable {
    peers: Mutex<BTreeMap<DeviceId, PeerRecord>>,
    persist: Mutex<()>,
    /// Peers removed from memory whose removal is not yet in `peers.json` (SR2-06): the next
    /// successful save stores it.
    unsaved_removals: Mutex<BTreeSet<DeviceId>>,
    pub disk: Arc<Disk>,
}

impl std::fmt::Debug for PeerTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerTable")
            .field("peers", &self.lock().len())
            .finish()
    }
}

impl PeerTable {
    pub(crate) fn new(peers: BTreeMap<DeviceId, PeerRecord>, disk: Arc<Disk>) -> Self {
        Self {
            peers: Mutex::new(peers),
            persist: Mutex::new(()),
            unsaved_removals: Mutex::new(BTreeSet::new()),
            disk,
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<DeviceId, PeerRecord>> {
        self.peers.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn get(&self, id: &DeviceId) -> Option<PeerRecord> {
        self.lock().get(id).cloned()
    }

    pub(crate) fn contains(&self, id: &DeviceId) -> bool {
        self.lock().contains_key(id)
    }

    pub(crate) fn list(&self) -> Vec<PeerRecord> {
        self.lock().values().cloned().collect()
    }

    pub(crate) fn any_send_sensitive(&self) -> bool {
        self.lock().values().any(|p| p.grants.send_sensitive)
    }

    /// Change one record in memory (call [`PeerTable::save`] after).
    pub(crate) fn update<R>(
        &self,
        id: &DeviceId,
        f: impl FnOnce(&mut PeerRecord) -> R,
    ) -> Option<R> {
        self.lock().get_mut(id).map(f)
    }

    fn unsaved(&self) -> MutexGuard<'_, BTreeSet<DeviceId>> {
        self.unsaved_removals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Write `peers.json` with the current table. Success also stores every pending removal.
    pub(crate) fn save(&self) -> Result<(), String> {
        let _w = self.persist.lock().unwrap_or_else(|p| p.into_inner());
        let pending = self.unsaved().clone();
        let snapshot = self.list();
        self.disk.save_peers(&snapshot)?;
        // The snapshot was taken after these removals: they are on disk now (a peer paired
        // again since is in the snapshot, as it should be).
        let mut u = self.unsaved();
        for id in &pending {
            u.remove(id);
        }
        Ok(())
    }

    /// Peers removed in memory whose removal could not be written yet (SR2-06).
    pub(crate) fn unsaved_removals(&self) -> Vec<DeviceId> {
        self.unsaved().iter().copied().collect()
    }

    /// Store a completed pairing (02 §2.4): a new peer, or for a known key replace name, kind,
    /// `disc_key` and the unconfirmed flag and keep grants and history. Persisted before
    /// returning; on error nothing changes in memory.
    pub(crate) fn store_paired(
        &self,
        p: &crate::pairing::PeerPaired,
        now: u64,
    ) -> Result<(), String> {
        let id = p.pk.device_id();
        let disc = PeerDiscKeys::new(id, p.disc_key.clone());
        self.disk
            .store_peer_disc(&disc)
            .map_err(|e| format!("discovery key: {e}"))?;
        let previous = {
            let mut t = self.lock();
            if !t.contains_key(&id) && t.len() >= MAX_PEERS {
                return Err("too many peers".into());
            }
            let prev = t.get(&id).cloned();
            let rec = t.entry(id).or_insert_with(|| PeerRecord {
                pk: p.pk,
                name: String::new(),
                kind: DeviceKind::Unspecified,
                unconfirmed: false,
                paired_at: now,
                last_seen: None,
                files: FileAccess::default(),
                browse: false,
                grants: PeerPolicy::default(),
                disc: None,
            });
            rec.name = truncate_name(&p.name);
            rec.kind = p.kind;
            rec.unconfirmed = p.unconfirmed;
            rec.disc = Some(disc);
            prev
        };
        if let Err(e) = self.save() {
            let mut t = self.lock();
            match previous {
                Some(prev) => {
                    t.insert(id, prev);
                }
                None => {
                    t.remove(&id);
                }
            }
            return Err(e);
        }
        Ok(())
    }

    /// Remove a peer from memory and disk (JSON and its discovery-key secret).
    pub(crate) fn remove(&self, id: &DeviceId) -> (Option<PeerRecord>, Vec<String>) {
        let rec = self.lock().remove(id);
        let mut problems = Vec::new();
        if rec.is_some() {
            if let Err(e) = self.save() {
                // Stays removed in memory (the pin is gone); the next save retries.
                self.unsaved().insert(*id);
                problems.push(e);
            }
            if let Err(e) = self.disk.delete_peer_disc(id) {
                problems.push(format!("discovery key of peer {id}: {e}"));
            }
        }
        (rec, problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileSecretStore;
    use nibble_crypto::Identity;

    fn disk(dir: &Path) -> Disk {
        Disk::new(
            dir.to_path_buf(),
            Arc::new(FileSecretStore::in_data_dir(dir).unwrap()),
        )
    }

    #[test]
    fn disc_encoding_round_trip() {
        let id = Identity::generate().device_id();
        let mut k = PeerDiscKeys::new(id, DiscKey::generate());
        assert_eq!(decode_disc(id, &encode_disc(&k)), Some(k.clone()));
        k.apply_update(DiscKey::generate(), 77);
        assert_eq!(decode_disc(id, &encode_disc(&k)), Some(k));
        assert_eq!(decode_disc(id, &[1; 10]), None);
        assert_eq!(decode_disc(id, &[]), None);
        assert_eq!(decode_disc(id, &[2; 34]), None);
    }

    #[test]
    fn corrupt_peer_entries_are_dropped() {
        let d = tempfile::tempdir().unwrap();
        let disk = disk(d.path());
        let own = Identity::generate().public_key();
        let good = Identity::generate().public_key();
        let json = serde_json::json!({
            "version": 1,
            "peers": [
                {"pk": good.to_b64url(), "name": "x".repeat(100), "kind": 1, "unconfirmed": true},
                {"pk": good.to_b64url(), "name": "dup", "kind": 1},
                {"pk": own.to_b64url(), "name": "own", "kind": 3},
                {"pk": "not a key", "name": "bad", "kind": 3},
                {"pk": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "name": "zero", "kind": 3},
                {"name": "missing pk"},
                42,
            ]
        });
        fsutil::atomic_write(&d.path().join(PEERS_FILE), json.to_string().as_bytes()).unwrap();
        let mut problems = Vec::new();
        let peers = disk.load_peers(&own, &mut problems);
        assert_eq!(peers.len(), 1);
        let p = &peers[&good.device_id()];
        assert_eq!(p.name.len(), 64);
        assert!(p.unconfirmed);
        assert_eq!(p.kind, DeviceKind::Phone);
        assert_eq!(p.grants, PeerPolicy::default());
        assert_eq!(problems.len(), 6, "{problems:?}");
    }

    #[test]
    fn older_files_load_with_sharing_off() {
        let d = tempfile::tempdir().unwrap();
        let disk = disk(d.path());
        let own = Identity::generate().public_key();
        let pk = Identity::generate().public_key();
        let peers = format!(
            r#"{{"version":1,"peers":[{{"pk":"{}","name":"P","kind":1}}]}}"#,
            pk.to_b64url()
        );
        fsutil::atomic_write(&d.path().join(PEERS_FILE), peers.as_bytes()).unwrap();
        fsutil::atomic_write(&d.path().join(STATE_FILE), br#"{"version":1}"#).unwrap();
        let mut problems = Vec::new();
        let mut peers = disk.load_peers(&own, &mut problems);
        assert!(!peers[&pk.device_id()].browse);
        assert!(disk.load_state(&mut problems).shared.is_empty());
        assert!(problems.is_empty(), "{problems:?}");

        let mut p = peers.pop_first().unwrap().1;
        p.browse = true;
        disk.save_peers(&[p]).unwrap();
        assert!(disk.load_peers(&own, &mut problems)[&pk.device_id()].browse);
    }

    #[test]
    fn clipboard_modes_are_stored_as_words_and_older_switches_still_read() {
        let d = tempfile::tempdir().unwrap();
        let disk = disk(d.path());
        let own = Identity::generate().public_key();
        let pk = Identity::generate().public_key();
        let load = |grants: &str| {
            let json = format!(
                r#"{{"version":1,"peers":[{{"pk":"{}","name":"P","kind":1,"grants":{grants}}}]}}"#,
                pk.to_b64url()
            );
            fsutil::atomic_write(&d.path().join(PEERS_FILE), json.as_bytes()).unwrap();
            let mut problems = Vec::new();
            let peers = disk.load_peers(&own, &mut problems);
            assert!(problems.is_empty(), "{problems:?}");
            peers[&pk.device_id()].clone()
        };
        let modes = |grants| {
            let g = load(grants).grants;
            (g.send, g.recv)
        };
        // As written before there were modes.
        let old =
            load(r#"{"send":true,"recv":false,"send_sensitive":true,"recv_sensitive":false}"#);
        assert_eq!(
            old.grants,
            PeerPolicy {
                send: SendMode::Auto,
                recv: RecvMode::Never,
                send_sensitive: true,
                recv_sensitive: false,
            }
        );
        assert_eq!(
            modes(r#"{"send":"manual","recv":"ask"}"#),
            (SendMode::Manual, RecvMode::Ask)
        );
        // Not there: the default. Not understood: nothing is allowed.
        assert_eq!(modes("{}"), (SendMode::Auto, RecvMode::Auto));
        for odd in [
            r#"{"send":"ask","recv":"manual"}"#,
            r#"{"send":1,"recv":null}"#,
        ] {
            assert_eq!(modes(odd), (SendMode::Never, RecvMode::Never), "{odd}");
        }

        for (send, recv) in [
            (SendMode::Auto, RecvMode::Ask),
            (SendMode::Manual, RecvMode::Never),
            (SendMode::Never, RecvMode::Auto),
        ] {
            let mut p = old.clone();
            (p.grants.send, p.grants.recv) = (send, recv);
            disk.save_peers(&[p]).unwrap();
            let text = std::fs::read_to_string(d.path().join(PEERS_FILE)).unwrap();
            assert!(text.contains(&format!(r#""send": "{}""#, send.as_str())));
            let back = disk.load_peers(&own, &mut Vec::new())[&pk.device_id()].grants;
            assert_eq!((back.send, back.recv), (send, recv));
        }
    }

    #[test]
    fn stored_shared_folders_are_checked() {
        let f = |id, name: &str| SharedJson {
            id,
            name: name.into(),
            location: "/x".into(),
            volume: Some(7),
        };
        let mut problems = Vec::new();
        let list = [f(1, "a"), f(0, "b"), f(1, "c"), f(2, ".d"), f(3, "e")];
        let got = shared_folders(&list, &mut problems);
        assert_eq!(got.iter().map(|f| f.id).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(problems.len(), 3);
        assert_eq!(got[0].volume, Some(7));
        // From before the field.
        let old: SharedJson =
            serde_json::from_str(r#"{"id":1,"name":"a","location":"/x"}"#).unwrap();
        assert_eq!(shared_folders(&[old], &mut problems)[0].volume, None);
        assert!(!format!("{list:?}{got:?}{problems:?}").contains("/x"));
    }

    #[test]
    fn unparseable_files_are_set_aside() {
        let d = tempfile::tempdir().unwrap();
        let disk = disk(d.path());
        let own = Identity::generate().public_key();
        for name in [PEERS_FILE, STATE_FILE, ADDRS_FILE] {
            fsutil::atomic_write(&d.path().join(name), b"{ not json").unwrap();
        }
        let mut problems = Vec::new();
        let peers = disk.load_peers(&own, &mut problems);
        assert!(peers.is_empty());
        let st = disk.load_state(&mut problems);
        assert_eq!(st.version, FORMAT_VERSION);
        let _ = disk.load_cache(&peers, Vec::new(), &mut problems);
        assert_eq!(problems.len(), 3, "{problems:?}");
        for name in [PEERS_FILE, STATE_FILE, ADDRS_FILE] {
            assert!(d.path().join(format!("{name}.corrupt")).exists());
            assert!(!d.path().join(name).exists());
        }
        // A wrong structure is handled too.
        fsutil::atomic_write(&d.path().join(PEERS_FILE), b"[1,2,3]").unwrap();
        fsutil::atomic_write(&d.path().join(STATE_FILE), b"{\"port\": \"x\"}").unwrap();
        let mut problems = Vec::new();
        assert!(disk.load_peers(&own, &mut problems).is_empty());
        assert_eq!(disk.load_state(&mut problems).port, None);
        assert_eq!(problems.len(), 2, "{problems:?}");
    }

    /// SR2-08: too broad extra local prefixes in `state.json` are dropped and reported.
    #[test]
    fn too_broad_extra_prefixes_are_dropped_on_load() {
        let d = tempfile::tempdir().unwrap();
        let disk = disk(d.path());
        let st = StateFile {
            version: FORMAT_VERSION,
            extra_local_prefixes: [
                "100.64.0.0/10",
                "0.0.0.0/0",
                "::/0",
                "10.0.0.0/7",
                "2000::/3",
                "fd00:1::/32",
                "nonsense",
            ]
            .map(String::from)
            .to_vec(),
            ..StateFile::default()
        };
        disk.save_state(&st).unwrap();
        let mut problems = Vec::new();
        let loaded = disk.load_state(&mut problems);
        assert_eq!(
            loaded.extra_local_prefixes,
            ["100.64.0.0/10", "fd00:1::/32"]
        );
        assert_eq!(problems.len(), 5, "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("0.0.0.0/0")));
    }

    /// SR2-10: a corrupt `state.json` restarts the counter block above earlier counters.
    #[test]
    fn corrupt_state_restarts_counters_from_the_clock() {
        let d = tempfile::tempdir().unwrap();
        let disk = disk(d.path());
        let floor = counter_floor_after_reset();
        // A fresh install starts at 0.
        assert_eq!(disk.load_state(&mut Vec::new()).counter_reserved, 0);
        let earlier = StateFile {
            version: FORMAT_VERSION,
            counter_reserved: 5_000,
            ..StateFile::default()
        };
        disk.save_state(&earlier).unwrap();
        assert_eq!(disk.load_state(&mut Vec::new()).counter_reserved, 5_000);
        for bad in [
            &b"{ not json"[..],
            b"{\"version\": 99}",
            b"{\"port\": \"x\"}",
        ] {
            fsutil::atomic_write(&d.path().join(STATE_FILE), bad).unwrap();
            let mut problems = Vec::new();
            let st = disk.load_state(&mut problems);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(st.counter_reserved >= floor, "{}", st.counter_reserved);
            assert!(st.counter_reserved > earlier.counter_reserved);
        }
    }

    #[test]
    fn peer_table_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let disk = Arc::new(disk(d.path()));
        let own = Identity::generate().public_key();
        let table = PeerTable::new(BTreeMap::new(), disk.clone());
        let pk = Identity::generate().public_key();
        let paired = crate::pairing::PeerPaired {
            pk,
            name: "phone".into(),
            kind: DeviceKind::Phone,
            disc_key: DiscKey::generate(),
            addrs: vec![],
            unconfirmed: true,
        };
        table.store_paired(&paired, 100).unwrap();
        table.update(&pk.device_id(), |p| {
            p.grants.send_sensitive = true;
            p.unconfirmed = false;
        });
        table.save().unwrap();
        // Re-pairing keeps grants, replaces name and the unconfirmed flag.
        let again = crate::pairing::PeerPaired {
            name: "renamed".into(),
            ..paired.clone()
        };
        table.store_paired(&again, 200).unwrap();
        let mut problems = Vec::new();
        let loaded = disk.load_peers(&own, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        let p = &loaded[&pk.device_id()];
        assert_eq!(p.name, "renamed");
        assert!(p.unconfirmed);
        assert!(p.grants.send_sensitive);
        assert_eq!(p.paired_at, 100);
        assert_eq!(p.disc.as_ref().unwrap().current, again.disc_key);
        // Removal deletes the secret too.
        let (rec, problems) = table.remove(&pk.device_id());
        assert!(rec.is_some() && problems.is_empty());
        assert!(disk.load_peers(&own, &mut Vec::new()).is_empty());
        assert!(
            disk.secrets
                .load(&keys::peer_disc(&pk.device_id()))
                .unwrap()
                .is_none()
        );
    }
}
