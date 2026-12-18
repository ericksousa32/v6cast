//! The user's choices, kept between runs in one small TOML file:
//! `$XDG_CONFIG_HOME/v6cast/config.toml` (else `~/.config/v6cast/config.toml`)
//! on Linux, `%APPDATA%\v6cast\config.toml` on Windows.
//!
//! What the user picks in the interface, or in the settings panel, is saved
//! as they pick it. A missing file gives the defaults. A file that
//! cannot be read also gives the defaults; it is kept beside the new one as
//! `config.toml.bad` the first time the new one is written. A value that
//! makes no sense (an unknown preset, a volume of 300) falls back to its
//! default alone. A fixed token is stored in plain text, so on Linux the
//! file is readable by its owner only.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use v6cast_media::codec::BackendPreference;
use v6cast_protocol::{FrameRate, Preset};

use crate::i18n::Lang;
use crate::token::Secret;

const FILE_NAME: &str = "config.toml";

/// Whether the shared source sends audio. What it sends is chosen by
/// itself: the system's for a monitor; for a window, its application's own
/// where the system allows it, else the system's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioChoice {
    On,
    Off,
}

/// Which token the host uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenMode {
    /// A new random token for each session.
    Auto,
    /// The fixed token, when one is set.
    Fixed,
}

/// Everything remembered between runs.
#[derive(Clone, PartialEq)]
pub struct Prefs {
    /// `None` follows the system's language.
    pub lang: Option<Lang>,
    /// `None` uses the login name.
    pub name: Option<String>,
    /// 720p, 1080p or 1440p (Native is the same as 1440p and not offered).
    pub preset: Preset,
    pub frame_rate: FrameRate,
    pub audio: AudioChoice,
    pub token_mode: TokenMode,
    pub fixed_token: Option<Secret>,
    /// The address the invite carries, picked among this computer's (a
    /// VPN's, the local network's; IPv4 mapped). `None`: the public IPv6
    /// address, found by itself.
    pub invite_address: Option<Ipv6Addr>,
    /// Viewer's volume, 0 to 100.
    pub volume: u8,
    pub muted: bool,
    pub show_stats: bool,
    /// Encode and decode video on the GPU when it can; off, on the CPU
    /// (openh264). Read when a share or a connection starts.
    pub hardware_acceleration: bool,
    /// The Recent list, each entry sealed (see [`crate::recent`]): the
    /// file never holds a remembered invite as it is.
    pub recent: Vec<String>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            lang: None,
            name: None,
            preset: Preset::P1080,
            frame_rate: FrameRate::Fps60,
            audio: AudioChoice::On,
            token_mode: TokenMode::Auto,
            fixed_token: None,
            invite_address: None,
            volume: 80,
            muted: false,
            show_stats: false,
            hardware_acceleration: true,
            recent: Vec::new(),
        }
    }
}

impl fmt::Debug for Prefs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prefs")
            .field("lang", &self.lang)
            .field("name", &self.name)
            .field("preset", &self.preset)
            .field("frame_rate", &self.frame_rate)
            .field("audio", &self.audio)
            .field("token_mode", &self.token_mode)
            .field("fixed_token", &self.fixed_token)
            // An address is not for the logs.
            .field("invite_address", &self.invite_address.map(|_| ".."))
            .field("volume", &self.volume)
            .field("muted", &self.muted)
            .field("show_stats", &self.show_stats)
            .field("hardware_acceleration", &self.hardware_acceleration)
            // Sealed, and still not for the logs.
            .field("recent", &self.recent.len())
            .finish()
    }
}

/// The file's fields as written: plain strings and numbers, every one
/// optional, so an old or hand-edited file still loads.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct File {
    language: Option<String>,
    name: Option<String>,
    share: ShareFile,
    watch: WatchFile,
    system: SystemFile,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct ShareFile {
    quality: Option<String>,
    fps: Option<u32>,
    audio: Option<String>,
    token: Option<String>,
    fixed_token: Option<String>,
    invite_address: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct WatchFile {
    volume: Option<u32>,
    muted: Option<bool>,
    stats: Option<bool>,
    recent: Option<Vec<String>>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SystemFile {
    hardware_acceleration: Option<bool>,
}

impl Prefs {
    /// Where video is encoded and decoded: the GPU when it works (else the
    /// CPU), or the CPU alone.
    pub fn video_backend(&self) -> BackendPreference {
        if self.hardware_acceleration {
            BackendPreference::Auto
        } else {
            BackendPreference::SoftwareOnly
        }
    }

    /// Reads the file's text. `None` when it is not valid TOML.
    pub fn from_toml(text: &str) -> Option<Self> {
        let file: File = toml::from_str(text).ok()?;
        let d = Prefs::default();
        let name = file
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        let fixed_token = file.share.fixed_token.and_then(|t| Secret::new(t).ok());
        let token_mode = match file.share.token.as_deref() {
            Some("fixed") if fixed_token.is_some() => TokenMode::Fixed,
            _ => TokenMode::Auto,
        };
        Some(Self {
            lang: match file.language.as_deref() {
                Some("en") => Some(Lang::En),
                Some("pt") => Some(Lang::Pt),
                _ => None,
            },
            name,
            preset: match file.share.quality.as_deref() {
                Some("720p") => Preset::P720,
                Some("1080p") => Preset::P1080,
                Some("1440p") | Some("native") => Preset::P1440,
                _ => d.preset,
            },
            frame_rate: match file.share.fps {
                Some(30) => FrameRate::Fps30,
                Some(60) => FrameRate::Fps60,
                _ => d.frame_rate,
            },
            audio: match file.share.audio.as_deref() {
                // "system" and "app" were saved before the choice was only
                // on or off.
                Some("on" | "system" | "app") => AudioChoice::On,
                Some("off") => AudioChoice::Off,
                _ => d.audio,
            },
            token_mode,
            fixed_token,
            invite_address: file
                .share
                .invite_address
                .and_then(|a| a.trim().parse::<IpAddr>().ok())
                .map(|ip| match ip {
                    IpAddr::V6(v6) => v6,
                    IpAddr::V4(v4) => v4.to_ipv6_mapped(),
                }),
            volume: file
                .watch
                .volume
                .filter(|&v| v <= 100)
                .map_or(d.volume, |v| v as u8),
            muted: file.watch.muted.unwrap_or(d.muted),
            show_stats: file.watch.stats.unwrap_or(d.show_stats),
            hardware_acceleration: file
                .system
                .hardware_acceleration
                .unwrap_or(d.hardware_acceleration),
            recent: file.watch.recent.unwrap_or_default(),
        })
    }

    /// The file's text.
    pub fn to_toml(&self) -> String {
        let file = File {
            language: self.lang.map(|l| {
                match l {
                    Lang::En => "en",
                    Lang::Pt => "pt",
                }
                .into()
            }),
            name: self.name.clone(),
            share: ShareFile {
                quality: Some(
                    match self.preset {
                        Preset::P720 => "720p",
                        Preset::P1080 => "1080p",
                        Preset::P1440 | Preset::Native => "1440p",
                    }
                    .into(),
                ),
                fps: Some(u32::from(self.frame_rate.fps())),
                audio: Some(
                    match self.audio {
                        AudioChoice::On => "on",
                        AudioChoice::Off => "off",
                    }
                    .into(),
                ),
                token: Some(
                    match self.token_mode {
                        TokenMode::Auto => "auto",
                        TokenMode::Fixed => "fixed",
                    }
                    .into(),
                ),
                fixed_token: self.fixed_token.as_ref().map(|t| t.expose().into()),
                invite_address: self
                    .invite_address
                    .map(|ip| v6cast_net::addr::unmapped_ip(ip).to_string()),
            },
            watch: WatchFile {
                volume: Some(u32::from(self.volume.min(100))),
                muted: Some(self.muted),
                stats: Some(self.show_stats),
                recent: (!self.recent.is_empty()).then(|| self.recent.clone()),
            },
            system: SystemFile {
                hardware_acceleration: Some(self.hardware_acceleration),
            },
        };
        let body = toml::to_string(&file).expect("the preferences always serialise");
        format!("# v6cast preferences, written by the application.\n{body}")
    }
}

/// The preferences file of this user, or `None` when the system names no
/// place for it.
pub fn default_path() -> Option<PathBuf> {
    config_dir(|k| std::env::var_os(k)).map(|d| d.join("v6cast").join(FILE_NAME))
}

/// The per-user configuration folder, from the environment `var` reads.
fn config_dir(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let absolute = |k: &str| var(k).map(PathBuf::from).filter(|p| p.is_absolute());
    if cfg!(windows) {
        absolute("APPDATA")
    } else {
        absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|h| h.join(".config")))
    }
}

/// The preferences in memory and the file they are saved to.
pub struct Store {
    path: Option<PathBuf>,
    prefs: Prefs,
    /// What the file holds, to write only when something changed.
    saved: Prefs,
    /// The file on disk could not be read: keep it aside before writing.
    unreadable: bool,
    /// The last error when writing, shown to the user later.
    error: Option<String>,
}

impl Store {
    /// Loads the file at `path`, or the defaults.
    pub fn open(path: Option<PathBuf>) -> Self {
        let (prefs, unreadable) = match path.as_deref().map(fs::read_to_string) {
            Some(Ok(text)) => match Prefs::from_toml(&text) {
                Some(p) => (p, false),
                None => (Prefs::default(), true),
            },
            Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => (Prefs::default(), true),
            _ => (Prefs::default(), false),
        };
        Self {
            path,
            saved: prefs.clone(),
            prefs,
            unreadable,
            error: None,
        }
    }

    /// Preferences kept in memory only, for tests.
    pub fn in_memory(prefs: Prefs) -> Self {
        Self {
            path: None,
            saved: prefs.clone(),
            prefs,
            unreadable: false,
            error: None,
        }
    }

    pub fn get(&self) -> &Prefs {
        &self.prefs
    }

    /// The file the preferences are saved to; `None` in memory.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn get_mut(&mut self) -> &mut Prefs {
        &mut self.prefs
    }

    /// Writes the file if anything changed since the last write.
    pub fn save(&mut self) {
        if self.prefs == self.saved {
            return;
        }
        let Some(path) = self.path.clone() else {
            self.saved = self.prefs.clone();
            return;
        };
        match self.write(&path) {
            Ok(()) => {
                self.saved = self.prefs.clone();
                self.error = None;
            }
            Err(e) => {
                // Tried again on the next change. The path holds the user's
                // folder: it stays out of the message.
                self.saved = self.prefs.clone();
                let message = format!("cannot save the preferences: {e}");
                eprintln!("v6cast: {message}");
                self.error = Some(message);
            }
        }
    }

    /// The last write error, if the last write failed.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn write(&mut self, path: &Path) -> io::Result<()> {
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        create_private_dir(dir)?;
        if self.unreadable {
            fs::rename(path, path.with_extension("toml.bad"))?;
            self.unreadable = false;
        }
        let tmp = path.with_extension("toml.tmp");
        {
            let mut f = create_private_file(&tmp)?;
            f.write_all(self.prefs.to_toml().as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)
    }
}

#[cfg(unix)]
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(unix)]
pub(crate) fn create_private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
pub(crate) fn create_private_file(path: &Path) -> io::Result<fs::File> {
    fs::File::create(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("v6cast-prefs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn sample() -> Prefs {
        Prefs {
            lang: Some(Lang::Pt),
            name: Some("Ana".into()),
            preset: Preset::P720,
            frame_rate: FrameRate::Fps30,
            audio: AudioChoice::Off,
            token_mode: TokenMode::Fixed,
            fixed_token: Some(Secret::new("correct horse \"battery\" staple").unwrap()),
            invite_address: Some(
                "26.1.2.3"
                    .parse::<std::net::Ipv4Addr>()
                    .unwrap()
                    .to_ipv6_mapped(),
            ),
            volume: 35,
            muted: true,
            show_stats: true,
            hardware_acceleration: false,
            recent: vec!["00ff".into(), "a1b2".into()],
        }
    }

    #[test]
    fn preferences_round_trip_through_the_file_text() {
        let p = sample();
        assert!(
            p.to_toml().contains("invite_address = \"26.1.2.3\""),
            "IPv4 written plain"
        );
        assert_eq!(Prefs::from_toml(&p.to_toml()), Some(p));
        let d = Prefs::default();
        assert_eq!(Prefs::from_toml(&d.to_toml()), Some(d));
    }

    #[test]
    fn an_empty_or_partial_file_gives_the_defaults_for_the_rest() {
        assert_eq!(Prefs::from_toml(""), Some(Prefs::default()));
        let p = Prefs::from_toml("language = \"pt\"\n[watch]\nvolume = 10\n").unwrap();
        assert_eq!(p.lang, Some(Lang::Pt));
        assert_eq!(p.volume, 10);
        assert_eq!(p.preset, Prefs::default().preset);
        assert!(p.hardware_acceleration, "on unless turned off");
    }

    #[test]
    fn nonsense_values_fall_back_one_by_one() {
        let text = "language = \"klingon\"\nname = \"   \"\n[share]\nquality = \"4k\"\nfps = 144\n\
                    audio = \"loud\"\ntoken = \"fixed\"\nfixed_token = \"short\"\n[watch]\nvolume = 300\n";
        let p = Prefs::from_toml(text).unwrap();
        let d = Prefs::default();
        assert_eq!(p.lang, None);
        assert_eq!(p.name, None);
        assert_eq!(p.preset, d.preset);
        assert_eq!(p.frame_rate, d.frame_rate);
        assert_eq!(p.audio, d.audio);
        assert_eq!(p.fixed_token, None);
        // Fixed without a usable token is a new token each session.
        assert_eq!(p.token_mode, TokenMode::Auto);
        assert_eq!(p.volume, d.volume);
    }

    #[test]
    fn hardware_acceleration_picks_the_video_backend() {
        let mut p = Prefs::default();
        assert_eq!(p.video_backend(), BackendPreference::Auto);
        p.hardware_acceleration = false;
        assert_eq!(p.video_backend(), BackendPreference::SoftwareOnly);
    }

    #[test]
    fn a_value_of_the_wrong_type_makes_the_file_unreadable() {
        // serde refuses the whole file, as for any other field: it is kept
        // aside and the defaults are used (see the store).
        assert_eq!(
            Prefs::from_toml("[system]\nhardware_acceleration = \"off\"\n"),
            None
        );
    }

    #[test]
    fn native_from_an_older_file_becomes_1440p() {
        let p = Prefs::from_toml("[share]\nquality = \"native\"\n").unwrap();
        assert_eq!(p.preset, Preset::P1440);
    }

    #[test]
    fn an_older_audio_choice_means_on() {
        for (saved, choice) in [
            ("system", AudioChoice::On),
            ("app", AudioChoice::On),
            ("on", AudioChoice::On),
            ("off", AudioChoice::Off),
        ] {
            let p = Prefs::from_toml(&format!("[share]\naudio = \"{saved}\"\n")).unwrap();
            assert_eq!(p.audio, choice, "{saved}");
        }
    }

    #[test]
    fn invalid_toml_is_not_read() {
        assert_eq!(Prefs::from_toml("this is = = not toml"), None);
    }

    #[test]
    fn the_fixed_token_never_shows_in_debug() {
        assert!(!format!("{:?}", sample()).contains("horse"));
    }

    #[test]
    fn the_recent_list_is_written_only_when_it_has_entries() {
        assert!(!Prefs::default().to_toml().contains("recent"));
        let text = sample().to_toml();
        assert!(text.contains("recent = ["), "{text}");
        let debug = format!("{:?}", sample());
        assert!(!debug.contains("00ff"), "{debug}");
    }

    #[test]
    fn the_folder_follows_the_platform() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        if cfg!(windows) {
            assert_eq!(
                config_dir(env(&[("APPDATA", r"C:\Users\a\AppData\Roaming")])),
                Some(PathBuf::from(r"C:\Users\a\AppData\Roaming"))
            );
            assert_eq!(config_dir(env(&[])), None);
        } else {
            assert_eq!(
                config_dir(env(&[("XDG_CONFIG_HOME", "/x/cfg"), ("HOME", "/home/a")])),
                Some(PathBuf::from("/x/cfg"))
            );
            assert_eq!(
                config_dir(env(&[("XDG_CONFIG_HOME", "relative"), ("HOME", "/home/a")])),
                Some(PathBuf::from("/home/a/.config"))
            );
            assert_eq!(config_dir(env(&[])), None);
        }
    }

    #[test]
    fn the_store_writes_only_on_change_and_reads_back() {
        let dir = temp_dir("store");
        let path = dir.join("v6cast").join(FILE_NAME);
        let mut store = Store::open(Some(path.clone()));
        assert_eq!(store.get(), &Prefs::default());
        store.save();
        assert!(!path.exists(), "nothing changed, nothing written");
        *store.get_mut() = sample();
        store.save();
        assert!(store.error().is_none());
        assert_eq!(Store::open(Some(path.clone())).get(), &sample());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_file_is_kept_aside_when_the_new_one_is_written() {
        let dir = temp_dir("bad");
        let path = dir.join(FILE_NAME);
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "not = = toml").unwrap();
        let mut store = Store::open(Some(path.clone()));
        assert_eq!(store.get(), &Prefs::default());
        store.get_mut().volume = 50;
        store.save();
        assert_eq!(
            fs::read_to_string(path.with_extension("toml.bad")).unwrap(),
            "not = = toml"
        );
        assert_eq!(Store::open(Some(path)).get().volume, 50);
        let _ = fs::remove_dir_all(dir);
    }
}
