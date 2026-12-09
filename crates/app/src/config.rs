//! Settings and paired computers, stored as JSON in `~/.config/lindesk/config.json`.

use std::path::PathBuf;

use lindesk_proto::Identity;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Balanced,
    HighQuality,
    LowBandwidth,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::Balanced, Quality::HighQuality, Quality::LowBandwidth];

    /// (fps, max kbit/s)
    pub fn params(self) -> (u32, u32) {
        match self {
            Quality::Balanced => (60, 20_000),
            Quality::HighQuality => (60, 40_000),
            Quality::LowBandwidth => (30, 6_000),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lang {
    Pt,
    En,
}

impl Lang {
    pub const ALL: [Lang; 2] = [Lang::Pt, Lang::En];

    /// Portuguese for pt_* locales, English otherwise.
    pub fn detect() -> Self {
        let loc = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_default();
        if loc.to_lowercase().starts_with("pt") { Lang::Pt } else { Lang::En }
    }
}

impl std::fmt::Display for Lang {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Lang::Pt => "Português (Brasil)",
            Lang::En => "English",
        })
    }
}

/// A computer we connected to before (can be renamed and starred as a favorite).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recent {
    pub name: String,
    /// 10-digit ID (digits only).
    pub id: String,
    #[serde(default)]
    pub favorite: bool,
}

/// A computer allowed to connect without asking.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Trusted {
    /// Hex public key.
    pub key: String,
    pub name: String,
}

/// First-use pinned identity of a host we connected to.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KnownHost {
    pub id: String,
    pub key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub lang: Lang,
    pub port: u16,
    /// Network interface the ID is built from (None = best available).
    pub route_pref: Option<String>,
    pub trusted: Vec<Trusted>,
    pub known_hosts: Vec<KnownHost>,
    /// Optional salted hash for unattended password access (`v1$<salt>$<digest>`).
    pub unattended_hash: Option<String>,
    pub quality: Quality,
    pub encoder: String,
    pub decoder: String,
    pub cursor: bool,
    pub allow_control: bool,
    pub allow_clipboard: bool,
    pub allow_audio: bool,
    pub fullscreen: bool,
    pub auto_update: bool,
    pub recent: Vec<Recent>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            lang: Lang::detect(),
            port: 7000,
            route_pref: None,
            trusted: Vec::new(),
            known_hosts: Vec::new(),
            unattended_hash: None,
            quality: Quality::Balanced,
            encoder: "auto".into(),
            decoder: "auto".into(),
            cursor: true,
            allow_control: true,
            allow_clipboard: true,
            allow_audio: true,
            fullscreen: false,
            auto_update: true,
            recent: Vec::new(),
        }
    }
}

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LINDESK_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    directories::ProjectDirs::from("", "", "lindesk")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn path() -> PathBuf {
    dir().join("config.json")
}

impl Config {
    /// Reads the file without writing it: only the window saves, so the host and
    /// viewer processes can never overwrite what the window changed.
    pub fn load() -> Self {
        std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(dir());
        let tmp = path().with_extension("tmp");
        if let Ok(json) = serde_json::to_string_pretty(self) {
            if std::fs::write(&tmp, json).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // the file holds the secret key
                    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::rename(&tmp, path());
            }
        }
    }

    pub fn remember(&mut self, id: &str, name: String) {
        let prev = self.recent.iter().find(|r| r.id == id).cloned();
        let favorite = prev.as_ref().is_some_and(|r| r.favorite);
        let kept_name = prev
            .map(|r| r.name)
            .filter(|n| !n.trim().is_empty() && n != id)
            .unwrap_or(name);
        self.recent.retain(|r| r.id != id);
        self.recent.insert(0, Recent { name: kept_name, id: id.to_string(), favorite });
        self.sort_and_trim_recent();
        self.save();
    }

    pub fn toggle_favorite(&mut self, idx: usize) {
        if let Some(r) = self.recent.get_mut(idx) {
            r.favorite = !r.favorite;
            self.sort_and_trim_recent();
            self.save();
        }
    }

    pub fn rename_recent(&mut self, idx: usize, alias: String) {
        if let Some(r) = self.recent.get_mut(idx) {
            r.name = alias.trim().chars().take(48).collect();
            self.save();
        }
    }

    /// Keeps favorites pinned at the top; caps non-favorites at 12 entries.
    fn sort_and_trim_recent(&mut self) {
        let mut favs: Vec<Recent> = self.recent.iter().filter(|r| r.favorite).cloned().collect();
        let mut rest: Vec<Recent> = self.recent.iter().filter(|r| !r.favorite).cloned().collect();
        rest.truncate(12);
        favs.extend(rest);
        self.recent = favs;
    }

    pub fn pinned_for(&self, id: &str) -> Option<[u8; 32]> {
        self.known_hosts.iter().find(|k| k.id == id).and_then(|k| lindesk_proto::session::from_hex32(&k.key).ok())
    }

    pub fn pin(&mut self, id: &str, key: &str) {
        self.known_hosts.retain(|k| k.id != id);
        self.known_hosts.push(KnownHost { id: id.to_string(), key: key.to_string() });
        self.save();
    }
}

/// This computer's long-term identity, created on first use (owner-only file).
pub fn identity() -> Identity {
    let path = dir().join("identity.key");
    if let Some(id) = std::fs::read_to_string(&path).ok().and_then(|t| Identity::from_hex(&t).ok()) {
        return id;
    }
    let id = Identity::generate();
    let _ = std::fs::create_dir_all(dir());
    if std::fs::write(&path, id.to_hex()).is_ok() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    id
}

/// Name shown to the other side's owner.
pub fn computer_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "Linux".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorites_stay_pinned_and_preserve_alias() {
        let mut cfg = Config::default();
        cfg.recent.push(Recent { name: "Office PC".into(), id: "0441330607".into(), favorite: true });
        for i in 0..15u32 {
            cfg.recent.push(Recent { name: format!("PC {i}"), id: format!("21307064{:02}", i), favorite: false });
        }
        cfg.sort_and_trim_recent();
        assert_eq!(cfg.recent[0].id, "0441330607");
        assert!(cfg.recent[0].favorite);
        assert_eq!(cfg.recent.len(), 13); // 1 favorite + 12 non-favorites
    }
}
