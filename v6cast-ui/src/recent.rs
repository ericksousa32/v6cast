//! The Recent list of the home and watch screens: hosts this computer
//! watched whose invite the user chose to remember ("Remember in Recent" on
//! the watch form). Sessions this computer shared are never listed.
//!
//! An invite holds the address and the token that let anyone in, so an entry
//! never sits in the preferences file as it is. Each one (the host's name,
//! when it was last watched, the invite) is sealed with ChaCha20-Poly1305
//! under a key kept apart from `config.toml`:
//!
//! - on Linux, a file only its owner reads
//!   (`$XDG_DATA_HOME/v6cast/recent.key`, else `~/.local/share/v6cast/`): a
//!   copy of `config.toml` alone (a backup, a bug report) gives nothing away,
//!   though someone with access to the account reads both;
//! - on Windows, a file (`%LOCALAPPDATA%\v6cast\recent.key`) that DPAPI
//!   protects, so only this Windows account on this computer opens it.
//!
//! An entry that no longer opens (another key, a damaged file) is dropped.
//! An entry whose invite the host refused (the token of a session that is
//! over) keeps its name, marked expired, without the invite. Clearing the
//! list also deletes the key, so a copy of an older `config.toml` cannot be
//! opened any more.

use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};
use serde::{Deserialize, Serialize};

use crate::invite::Invite;
use crate::prefs::{create_private_dir, create_private_file};
use crate::token::Secret;

/// The most entries kept; the oldest goes first.
pub const MAX_ENTRIES: usize = 10;
/// Bound into every sealed entry: a sealed text from anything else does not
/// open as an entry.
const AAD: &[u8] = b"v6cast recent 1";
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const KEY_FILE: &str = "recent.key";

/// A host in the list.
#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    /// The name the host gave itself (it may be empty).
    pub host: String,
    /// When it was last watched, in seconds since 1970.
    pub watched: u64,
    /// The invite; `None` once the host refused it.
    pub invite: Option<Invite>,
}

impl Entry {
    pub fn expired(&self) -> bool {
        self.invite.is_none()
    }
}

impl fmt::Debug for Entry {
    // Neither the name, the address nor the token is for the logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("watched", &self.watched)
            .field("expired", &self.expired())
            .finish_non_exhaustive()
    }
}

/// The key the entries are sealed with.
#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; KEY_LEN]);

impl Key {
    fn generate() -> Self {
        let mut key = [0u8; KEY_LEN];
        getrandom::fill(&mut key).expect("the system's random source failed");
        Self(key)
    }

    fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let key = bytes
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not a recent-list key"))?;
        Ok(Self(key))
    }

    fn aead(&self) -> LessSafeKey {
        LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &self.0).expect("a 32-byte key"))
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

/// Where the key lives.
#[derive(Debug)]
pub enum KeyStore {
    /// A file (see the module's documentation).
    File(PathBuf),
    /// Memory only, for tests and when the system names no folder: the list
    /// lasts as long as the program.
    Memory(Option<Key>),
}

impl KeyStore {
    /// The key file of this user, or memory when the system names no folder
    /// for it.
    pub fn for_user() -> Self {
        data_dir(|k| std::env::var_os(k))
            .map(|d| Self::File(d.join("v6cast").join(KEY_FILE)))
            .unwrap_or(Self::Memory(None))
    }

    /// The key, if there is one.
    fn load(&self) -> io::Result<Option<Key>> {
        match self {
            Self::Memory(key) => Ok(key.clone()),
            Self::File(path) => match fs::File::open(path) {
                Ok(mut file) => {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    Key::from_bytes(&unprotect(&bytes)?).map(Some)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            },
        }
    }

    /// The key, made and kept when there is none yet.
    fn load_or_create(&mut self) -> io::Result<Key> {
        if let Some(key) = self.load()? {
            return Ok(key);
        }
        let key = Key::generate();
        match self {
            Self::Memory(slot) => *slot = Some(key.clone()),
            Self::File(path) => write_key_file(path, &protect(&key.0)?)?,
        }
        Ok(key)
    }

    /// Forgets the key: what was sealed with it no longer opens.
    fn delete(&mut self) -> io::Result<()> {
        match self {
            Self::Memory(slot) => {
                *slot = None;
                Ok(())
            }
            Self::File(path) => match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }
}

/// The per-user data folder, from the environment `var` reads: the key
/// stays out of the configuration folder, which backups often copy alone.
fn data_dir(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let absolute = |k: &str| var(k).map(PathBuf::from).filter(|p| p.is_absolute());
    if cfg!(windows) {
        absolute("LOCALAPPDATA")
    } else {
        absolute("XDG_DATA_HOME")
            .or_else(|| absolute("HOME").map(|h| h.join(".local").join("share")))
    }
}

/// Writes the key file readable by its owner only, through a temporary file
/// so a crash never leaves half a key.
fn write_key_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    create_private_dir(dir)?;
    let tmp = path.with_extension("key.tmp");
    {
        let mut f = create_private_file(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

#[cfg(windows)]
use dpapi::{protect, unprotect};

/// Elsewhere the key file holds the key itself, readable by its owner only.
#[cfg(not(windows))]
fn protect(key: &[u8]) -> io::Result<Vec<u8>> {
    Ok(key.to_vec())
}

#[cfg(not(windows))]
fn unprotect(bytes: &[u8]) -> io::Result<Vec<u8>> {
    Ok(bytes.to_vec())
}

/// The list in memory, and the key it is sealed with.
#[derive(Debug)]
pub struct Recents {
    /// Newest first.
    entries: Vec<Entry>,
    store: KeyStore,
}

/// An entry as sealed.
#[derive(Serialize, Deserialize)]
struct Sealed {
    host: String,
    watched: u64,
    invite: Option<String>,
}

impl Recents {
    /// Opens the entries of the preferences file (`sealed`) with the key in
    /// `store`. Those that do not open are dropped.
    pub fn open(sealed: &[String], store: KeyStore) -> Self {
        let mut entries = Vec::new();
        if !sealed.is_empty() {
            match store.load() {
                Ok(Some(key)) => {
                    entries = sealed.iter().filter_map(|s| open_entry(&key, s)).collect();
                }
                Ok(None) => {}
                Err(e) => crate::log_error("reading the key of the recent list", &e),
            }
            if entries.len() < sealed.len() {
                let dropped = sealed.len() - entries.len();
                eprintln!("v6cast: {dropped} entries of the recent list could not be opened");
            }
        }
        entries.truncate(MAX_ENTRIES);
        Self { entries, store }
    }

    /// Newest first.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// A connection to `invite` was made, to a host named `host`, at `now`
    /// (seconds since 1970). An entry with the same token is brought up to
    /// date (the host's address may have changed); otherwise, when the user
    /// asked to `remember` it, one is added (in place of an entry with the
    /// same address, or an expired one with the same name). `true` when the
    /// list changed.
    pub fn connected(&mut self, invite: &Invite, host: &str, now: u64, remember: bool) -> bool {
        let same_token = |e: &Entry| e.invite.as_ref().is_some_and(|i| i.token == invite.token);
        let mut at = self.entries.iter().position(same_token);
        if at.is_none() && remember {
            at = self
                .entries
                .iter()
                .position(|e| e.invite.as_ref().is_some_and(|i| i.addr == invite.addr))
                .or_else(|| {
                    self.entries
                        .iter()
                        .position(|e| e.expired() && !host.is_empty() && e.host == host)
                });
        }
        let entry = Entry {
            host: host.to_owned(),
            watched: now,
            invite: Some(invite.clone()),
        };
        match at {
            Some(i) => {
                self.entries.remove(i);
            }
            None if !remember => return false,
            None => {}
        }
        self.entries.insert(0, entry);
        self.entries.truncate(MAX_ENTRIES);
        true
    }

    /// The host refused `token`: the entries with it expire. `true` when the
    /// list changed.
    pub fn refused(&mut self, token: &Secret) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.invite.as_ref().is_some_and(|i| &i.token == token) {
                entry.invite = None;
                changed = true;
            }
        }
        changed
    }

    /// Takes entry `index` out of the list.
    pub fn forget(&mut self, index: usize) {
        if index < self.entries.len() {
            self.entries.remove(index);
        }
    }

    /// Empties the list and deletes the key.
    pub fn clear(&mut self) {
        self.entries.clear();
        if let Err(e) = self.store.delete() {
            crate::log_error("deleting the key of the recent list", &e);
        }
    }

    /// The entries sealed, for the preferences file. The key is made the
    /// first time there is something to seal.
    pub fn seal(&mut self) -> io::Result<Vec<String>> {
        if self.entries.is_empty() {
            return Ok(Vec::new());
        }
        let key = self.store.load_or_create()?;
        Ok(self.entries.iter().map(|e| seal_entry(&key, e)).collect())
    }
}

fn seal_entry(key: &Key, entry: &Entry) -> String {
    let sealed = Sealed {
        host: entry.host.clone(),
        watched: entry.watched,
        invite: entry.invite.as_ref().map(Invite::to_text),
    };
    let plain = toml::to_string(&sealed).expect("an entry always serialises");
    hex(&seal_bytes(key, plain.as_bytes()))
}

fn open_entry(key: &Key, text: &str) -> Option<Entry> {
    let plain = open_bytes(key, &unhex(text)?)?;
    let sealed: Sealed = toml::from_str(std::str::from_utf8(&plain).ok()?).ok()?;
    Some(Entry {
        host: sealed.host,
        watched: sealed.watched,
        // An invite that no longer reads counts as expired.
        invite: sealed.invite.and_then(|i| Invite::parse(&i).ok()),
    })
}

/// A random nonce, then the ciphertext with its tag.
fn seal_bytes(key: &Key, plain: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).expect("the system's random source failed");
    let mut data = plain.to_vec();
    key.aead()
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(AAD),
            &mut data,
        )
        .expect("sealing a short entry");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&data);
    out
}

/// The plain text, or `None` when `sealed` was not sealed with `key` or was
/// changed since.
fn open_bytes(key: &Key, sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < NONCE_LEN + TAG_LEN {
        return None;
    }
    let (nonce, data) = sealed.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let mut data = data.to_vec();
    let plain = key
        .aead()
        .open_in_place(nonce, Aad::from(AAD), &mut data)
        .ok()?;
    Some(plain.to_vec())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// The key file's protection on Windows: DPAPI, bound to this Windows
/// account on this computer.
#[cfg(windows)]
mod dpapi {
    use std::io;

    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    pub fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(data);
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: `input` points at `data`, alive for the call, and is only
        // read; `output` is filled by the call with memory taken out below.
        unsafe {
            CryptProtectData(
                &input,
                windows::core::PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
        .map_err(io::Error::other)?;
        Ok(take(output))
    }

    pub fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(data);
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in `protect`.
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
        .map_err(io::Error::other)?;
        Ok(take(output))
    }

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(data.len()).expect("a short key"),
            pbData: data.as_ptr().cast_mut(),
        }
    }

    /// Copies what a DPAPI call gave and frees it.
    fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if output.pbData.is_null() {
            return Vec::new();
        }
        // SAFETY: the call succeeded, so `pbData` holds `cbData` bytes that
        // it allocated with LocalAlloc; they are copied, then freed once.
        unsafe {
            let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(Some(HLOCAL(output.pbData.cast())));
            bytes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv6Addr, SocketAddrV6};

    fn invite(last: u16, token: &str) -> Invite {
        Invite::new(
            SocketAddrV6::new(
                Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last),
                47600,
                0,
                0,
            ),
            Secret::new(token).unwrap(),
        )
    }

    const TOKEN_A: &str = "Abcd-2345-Efgh-6789-Jkmn";
    const TOKEN_B: &str = "Pqrs-2345-Tuvw-6789-Xyza";

    fn memory() -> KeyStore {
        KeyStore::Memory(None)
    }

    /// The list `recents` seals, opened again with the same key.
    fn reopen(recents: &mut Recents) -> Recents {
        let sealed = recents.seal().unwrap();
        let key = recents.store.load().unwrap();
        Recents::open(&sealed, KeyStore::Memory(key))
    }

    #[test]
    fn entries_survive_sealing_and_opening() {
        let mut recents = Recents::open(&[], memory());
        assert!(recents.connected(&invite(1, TOKEN_A), "Ana", 100, true));
        assert!(recents.connected(&invite(2, TOKEN_B), "Bruno", 200, true));
        recents.refused(&Secret::new(TOKEN_A).unwrap());
        let opened = reopen(&mut recents);
        assert_eq!(opened.entries(), recents.entries());
        assert_eq!(opened.entries()[0].host, "Bruno", "newest first");
        assert!(opened.entries()[1].expired());
    }

    #[test]
    fn a_sealed_entry_shows_neither_the_name_nor_the_invite() {
        let mut recents = Recents::open(&[], memory());
        recents.connected(&invite(1, TOKEN_A), "Ana", 100, true);
        let sealed = recents.seal().unwrap();
        let text = sealed.join("\n");
        for secret in ["Ana", TOKEN_A, "2001:db8", "47600"] {
            assert!(!text.contains(secret), "{secret} shows");
        }
        assert!(sealed[0].chars().all(|c| c.is_ascii_hexdigit()));
        let debug = format!("{:?}", recents.entries());
        assert!(!debug.contains("Ana") && !debug.contains("db8"), "{debug}");
    }

    #[test]
    fn another_key_or_a_changed_text_does_not_open() {
        let mut recents = Recents::open(&[], memory());
        recents.connected(&invite(1, TOKEN_A), "Ana", 100, true);
        let sealed = recents.seal().unwrap();
        let other = Recents::open(&sealed, KeyStore::Memory(Some(Key::generate())));
        assert!(other.entries().is_empty());
        let no_key = Recents::open(&sealed, memory());
        assert!(no_key.entries().is_empty());

        let key = recents.store.load().unwrap();
        let mut changed = sealed[0].clone().into_bytes();
        let last = changed.len() - 1;
        changed[last] = if changed[last] == b'0' { b'1' } else { b'0' };
        let changed = String::from_utf8(changed).unwrap();
        let opened = Recents::open(
            &[changed, "zz".into(), String::new()],
            KeyStore::Memory(key),
        );
        assert!(opened.entries().is_empty());
    }

    #[test]
    fn only_what_the_user_asks_for_is_added() {
        let mut recents = Recents::open(&[], memory());
        assert!(!recents.connected(&invite(1, TOKEN_A), "Ana", 100, false));
        assert!(recents.entries().is_empty());
        assert!(recents.connected(&invite(1, TOKEN_A), "Ana", 100, true));
        // The same token again, without asking: brought up to date, at a new
        // address (the host's provider changed it).
        assert!(recents.connected(&invite(9, TOKEN_A), "Ana", 300, false));
        assert_eq!(recents.entries().len(), 1);
        let entry = &recents.entries()[0];
        assert_eq!(entry.watched, 300);
        assert_eq!(entry.invite, Some(invite(9, TOKEN_A)));
    }

    #[test]
    fn a_new_token_at_the_same_address_or_name_replaces_the_entry() {
        let mut recents = Recents::open(&[], memory());
        recents.connected(&invite(1, TOKEN_A), "Ana", 100, true);
        recents.connected(&invite(1, TOKEN_B), "Ana", 200, true);
        assert_eq!(recents.entries().len(), 1, "same address");
        assert_eq!(recents.entries()[0].invite, Some(invite(1, TOKEN_B)));

        recents.refused(&Secret::new(TOKEN_B).unwrap());
        recents.connected(&invite(5, TOKEN_A), "Ana", 300, true);
        assert_eq!(recents.entries().len(), 1, "an expired entry, same name");
        assert!(!recents.entries()[0].expired());
    }

    #[test]
    fn the_list_keeps_the_newest_ten() {
        let mut recents = Recents::open(&[], memory());
        for i in 0..12u16 {
            let token = format!("token-number-{i:04}-long");
            recents.connected(
                &invite(i + 1, &token),
                &format!("Host {i}"),
                u64::from(i),
                true,
            );
        }
        assert_eq!(recents.entries().len(), MAX_ENTRIES);
        assert_eq!(recents.entries()[0].host, "Host 11");
        assert_eq!(recents.entries()[MAX_ENTRIES - 1].host, "Host 2");
    }

    #[test]
    fn a_refused_token_expires_its_entry() {
        let mut recents = Recents::open(&[], memory());
        recents.connected(&invite(1, TOKEN_A), "Ana", 100, true);
        assert!(!recents.refused(&Secret::new(TOKEN_B).unwrap()));
        assert!(recents.refused(&Secret::new(TOKEN_A).unwrap()));
        assert!(recents.entries()[0].expired());
        assert_eq!(recents.entries()[0].host, "Ana", "the name stays");
    }

    #[test]
    fn forgetting_and_clearing() {
        let mut recents = Recents::open(&[], memory());
        recents.connected(&invite(1, TOKEN_A), "Ana", 100, true);
        recents.connected(&invite(2, TOKEN_B), "Bruno", 200, true);
        recents.forget(5);
        recents.forget(0);
        assert_eq!(recents.entries().len(), 1);
        assert_eq!(recents.entries()[0].host, "Ana");
        let sealed = recents.seal().unwrap();
        recents.clear();
        assert!(recents.entries().is_empty());
        assert!(recents.seal().unwrap().is_empty());
        assert_eq!(recents.store.load().unwrap(), None, "the key is gone");
        let old = Recents::open(&sealed, recents.store);
        assert!(old.entries().is_empty(), "an older copy no longer opens");
    }

    #[test]
    fn an_empty_list_makes_no_key() {
        let dir = temp_dir("no-key");
        let path = dir.join(KEY_FILE);
        let mut recents = Recents::open(&[], KeyStore::File(path.clone()));
        assert!(recents.seal().unwrap().is_empty());
        assert!(!path.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_key_file_is_made_once_and_read_back() {
        let dir = temp_dir("key-file");
        let path = dir.join("v6cast").join(KEY_FILE);
        let mut recents = Recents::open(&[], KeyStore::File(path.clone()));
        recents.connected(&invite(1, TOKEN_A), "Ana", 100, true);
        let sealed = recents.seal().unwrap();
        assert!(path.exists());
        let first = fs::read(&path).unwrap();
        recents.seal().unwrap();
        assert_eq!(fs::read(&path).unwrap(), first, "the key is kept");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the owner's alone");
        }
        let opened = Recents::open(&sealed, KeyStore::File(path.clone()));
        assert_eq!(opened.entries(), recents.entries());

        recents.clear();
        assert!(!path.exists(), "clearing deletes the key");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_key_folder_follows_the_platform() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        if cfg!(windows) {
            let dir = data_dir(env(&[("LOCALAPPDATA", r"C:\Users\alex\AppData\Local")]));
            assert_eq!(dir, Some(PathBuf::from(r"C:\Users\alex\AppData\Local")));
        } else {
            let dir = data_dir(env(&[("XDG_DATA_HOME", "/data/alex")]));
            assert_eq!(dir, Some(PathBuf::from("/data/alex")));
            let dir = data_dir(env(&[("HOME", "/home/alex")]));
            assert_eq!(dir, Some(PathBuf::from("/home/alex/.local/share")));
            assert_eq!(data_dir(env(&[("HOME", "relative")])), None);
        }
    }

    #[test]
    fn hex_round_trips_and_refuses_odd_text() {
        assert_eq!(
            unhex(&hex(&[0, 1, 0xab, 0xff])),
            Some(vec![0, 1, 0xab, 0xff])
        );
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
        assert_eq!(unhex("é1"), None);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("v6cast-recent-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }
}
