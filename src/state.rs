use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::html_parse::Record;
use crate::indicatif::Indicatif;
use crate::search::Session;
use crate::throttle::Throttle;

pub type Vides = BTreeMap<Indicatif, DateTime<Utc>>;

pub fn read_json<T: DeserializeOwned>(path: &Path, label: &str) -> Result<T> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("lecture {label} {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {label} {}", path.display()))
}

pub fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path, label: &str) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("parsing {label} {}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("lecture {label} {}", path.display())),
    }
}

/// Écriture atomique : on écrit dans `<path>.tmp` puis on renomme. Un crash ou
/// un Ctrl-C pendant l'écriture laisse l'ancien fichier intact au lieu d'un
/// JSON tronqué.
pub fn write_json_pretty<T: Serialize>(path: &Path, value: &T, label: &str) -> Result<()> {
    let json = serde_json::to_string_pretty(value)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, json).with_context(|| format!("écriture {label} {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renommage {label} {}", path.display()))
}

pub fn load_session(path: &Path) -> Result<Session> {
    read_json(path, "session")
}

pub fn save_session(path: &Path, session: &Session) -> Result<()> {
    write_json_pretty(path, session, "session")
}

pub fn load_records(path: &Path) -> Result<Vec<Record>> {
    read_json_or_default(path, "records")
}

pub fn save_records(path: &Path, records: &[Record]) -> Result<()> {
    let mut sorted: Vec<&Record> = records.iter().collect();
    sorted.sort_by(|a, b| a.indicatif.as_str().cmp(b.indicatif.as_str()));
    write_json_pretty(path, &sorted, "records")
}

pub fn load_vides(path: &Path) -> Result<Vides> {
    read_json_or_default(path, "vides")
}

pub fn save_vides(path: &Path, vides: &Vides) -> Result<()> {
    write_json_pretty(path, vides, "vides")
}

/// État de reprise d'un crawl (`--crawl`), sauvegardé régulièrement.
#[derive(Debug, Default, Serialize, serde::Deserialize)]
pub struct CrawlState {
    pub seeds: Vec<String>,
    pub started: Option<DateTime<Utc>>,
    /// Préfixes restant à interroger (pile DFS).
    pub stack: Vec<String>,
    /// Préfixes déjà empilés (jamais ré-empilés).
    pub visited: BTreeSet<String>,
    /// Indicatifs vus pendant ce crawl.
    pub seen: BTreeSet<Indicatif>,
    /// Préfixes en échec → nombre d'échecs.
    pub failed: BTreeMap<String, u32>,
    pub queries: u32,
}

pub fn load_crawl_state(path: &Path) -> Result<Option<CrawlState>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).with_context(|| {
            format!("parsing état de crawl {}", path.display())
        })?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("lecture état de crawl {}", path.display())),
    }
}

pub fn save_crawl_state(path: &Path, s: &CrawlState) -> Result<()> {
    // Compact : `visited`/`seen` peuvent dépasser 20 000 entrées.
    let json = serde_json::to_string(s)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, json).with_context(|| format!("écriture {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renommage {}", path.display()))
}

pub fn load_throttle(path: &Path) -> Result<Option<Throttle>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(serde_json::from_str(&text).ok()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("lecture {}", path.display())),
    }
}

pub fn save_throttle(path: &Path, t: &Throttle) -> Result<()> {
    write_json_pretty(path, t, "throttle")
}
