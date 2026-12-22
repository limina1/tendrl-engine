//! Media preferences — which hosts the reader loads images from on its own.
//!
//! Rendering an image fetches it from its host, which tells that host who is
//! reading what; so, like relays, it is a network-trust choice the user
//! makes, not a default-open fetch. An image whose host is on the list
//! renders inline; any other shows a placeholder the reader can load once or
//! add the host from. Lives in `<data_dir>/media.json` — local state, never a
//! Nostr event.
//!
//! An entry is a bare host (`nostr.build`) and also covers its subdomains
//! (`image.nostr.build`, `i.nostr.build`).

use crate::error::{EngineError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Hosts a fresh install trusts — a common Nostr image host.
pub const DEFAULT_IMAGE_HOSTS: &[&str] = &["nostr.build"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPrefs {
    /// Hosts whose images render without asking, normalized, sorted.
    pub image_hosts: Vec<String>,
}

impl Default for MediaPrefs {
    fn default() -> Self {
        Self {
            image_hosts: DEFAULT_IMAGE_HOSTS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// A host entry from what the user typed: a bare host, or a URL whose host
/// is taken. Lowercased; scheme, path, port, `www.` and a leading `*.` /
/// `.` dropped. `None` when nothing host-shaped is left.
pub fn normalize_host(input: &str) -> Option<String> {
    let mut s = input.trim().to_ascii_lowercase();
    if let Some(i) = s.find("://") {
        s = s[i + 3..].to_string();
    }
    let s = s.split(['/', '?', '#']).next().unwrap_or("");
    let s = s.rsplit('@').next().unwrap_or(""); // userinfo
    let s = s.split(':').next().unwrap_or(""); // port
    let s = s.trim_start_matches("*.").trim_start_matches('.');
    let s = s.strip_prefix("www.").unwrap_or(s).trim_end_matches('.');
    let ok = !s.is_empty()
        && s.contains('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && !s.split('.').any(str::is_empty);
    ok.then(|| s.to_string())
}

impl MediaPrefs {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("media.json")
    }

    /// `<data_dir>/media.json`; missing → defaults, corrupt → reported + defaults.
    pub fn load(data_dir: &Path) -> Self {
        match std::fs::read_to_string(Self::path(data_dir)) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                tracing::warn!("media.json: {e}; using the defaults");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = Self::path(data_dir);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn add_host(&mut self, input: &str) -> Result<()> {
        let h = normalize_host(input)
            .ok_or_else(|| EngineError::BadRequest(format!("not a host: {input:?}")))?;
        if !self.image_hosts.contains(&h) {
            self.image_hosts.push(h);
            self.image_hosts.sort();
        }
        Ok(())
    }

    pub fn remove_host(&mut self, input: &str) {
        if let Some(h) = normalize_host(input) {
            self.image_hosts.retain(|x| *x != h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hosts_and_urls() {
        assert_eq!(normalize_host("nostr.build").as_deref(), Some("nostr.build"));
        assert_eq!(
            normalize_host("https://Image.Nostr.Build/abc.jpg?x=1").as_deref(),
            Some("image.nostr.build")
        );
        assert_eq!(normalize_host("*.blossom.band").as_deref(), Some("blossom.band"));
        assert_eq!(normalize_host("www.example.com:8080").as_deref(), Some("example.com"));
        assert_eq!(normalize_host("localhost"), None);
        assert_eq!(normalize_host("not a host"), None);
        assert_eq!(normalize_host(""), None);
    }

    #[test]
    fn add_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = MediaPrefs::load(dir.path());
        assert_eq!(p.image_hosts, vec!["nostr.build"]);
        p.add_host("https://blossom.band/x").unwrap();
        p.add_host("blossom.band").unwrap();
        assert!(p.add_host("nope").is_err());
        p.save(dir.path()).unwrap();
        let mut back = MediaPrefs::load(dir.path());
        assert_eq!(back.image_hosts, vec!["blossom.band", "nostr.build"]);
        back.remove_host("NOSTR.build");
        assert_eq!(back.image_hosts, vec!["blossom.band"]);
    }
}
