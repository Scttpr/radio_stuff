use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use anfr_scrape::html_parse::{self, LISTE_ORANGE, Record};
use anfr_scrape::state;
use anyhow::{Context, Result};
use clap::Parser;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

const HTML_TEMPLATE: &str = include_str!("map_template.html");
const PLACEHOLDER: &str = "__POINTS_JSON__";
const GEO_API: &str = "https://geo.api.gouv.fr/communes";

#[derive(Parser, Debug)]
#[command(about = "Génère une carte HTML des opérateurs par code postal")]
struct Args {
    #[arg(long, default_value = "data/indicatifs.json", help = "fichier source")]
    input: PathBuf,

    #[arg(long, default_value = "dist/map.html", help = "fichier HTML de sortie")]
    output: PathBuf,

    #[arg(
        long,
        default_value = "data/cp_geo.json",
        help = "cache CP → coordonnées"
    )]
    cache: PathBuf,

    #[arg(long, default_value_t = 50, help = "délai entre appels géo (ms)")]
    delay_ms: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct GeoEntry {
    commune: String,
    lat: f64,
    lon: f64,
}

#[derive(Serialize)]
struct Point {
    cp: String,
    commune: String,
    lat: f64,
    lon: f64,
    indicatifs: Vec<String>,
}

#[derive(Deserialize)]
struct CommuneCentre {
    coordinates: [f64; 2],
}

#[derive(Deserialize)]
struct CommuneResponse {
    nom: String,
    centre: CommuneCentre,
}

fn fetch_cp(client: &Client, cp: &str) -> Result<Option<GeoEntry>> {
    let url = format!("{GEO_API}?codePostal={cp}&fields=nom,centre&format=json");
    let body = client.get(&url).send()?.error_for_status()?.text()?;
    parse_first(&body)
}

/// Code postal « étranger » utilisé par l'ANFR : pas de géocodage possible.
const CP_ETRANGER: &str = "99999";

/// Code département au sens geo.api (3 chiffres en outre-mer, 2A/2B ignorés :
/// le filtre est seulement un garde-fou contre les homonymes).
fn dept_of(cp: &str) -> Option<&str> {
    let d = cp.get(..2)?;
    if d == "97" || d == "98" {
        cp.get(..3)
    } else {
        Some(d)
    }
}

/// Nettoie une localité ANFR pour la recherche par nom : retire CEDEX / RP / BP,
/// les chiffres et les mentions de territoire, et développe ST/STE.
fn clean_localite(raw: &str) -> String {
    const NOISE: &[&str] = &[
        "CEDEX",
        "RP",
        "BP",
        "NLE",
        "NVLE",
        "NOUVELLE",
        "CALEDONIE",
        "POLYNESIE",
        "FRANCAISE",
    ];
    raw.split(|c: char| c.is_whitespace() || c == '-')
        .filter(|w| !w.is_empty() && !w.bytes().all(|b| b.is_ascii_digit()))
        .filter(|w| !NOISE.contains(w))
        .map(|w| match w {
            "ST" => "SAINT",
            "STE" => "SAINTE",
            other => other,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_first(body: &str) -> Result<Option<GeoEntry>> {
    let arr: Vec<CommuneResponse> = serde_json::from_str(body)?;
    Ok(arr.into_iter().next().map(|c| GeoEntry {
        commune: c.nom,
        lat: c.centre.coordinates[1],
        lon: c.centre.coordinates[0],
    }))
}

/// Repli quand le CP est inconnu de geo.api (CP de BP/CEDEX, fréquents en
/// outre-mer : 98713 Papeete, 98846 Nouméa…) : recherche par nom de commune
/// restreinte au département.
fn fetch_by_name(client: &Client, cp: &str, localite: &str) -> Result<Option<GeoEntry>> {
    let name = clean_localite(localite);
    let Some(dept) = dept_of(cp) else {
        return Ok(None);
    };
    if name.is_empty() {
        return Ok(None);
    }
    let mut url = reqwest::Url::parse(GEO_API)?;
    url.query_pairs_mut()
        .append_pair("nom", &name)
        .append_pair("codeDepartement", dept)
        .append_pair("fields", "nom,centre")
        .append_pair("boost", "population")
        .append_pair("limit", "1");
    let body = client.get(url).send()?.error_for_status()?.text()?;
    parse_first(&body)
}

struct Group {
    localite: String,
    indicatifs: Vec<String>,
}

fn group_records(records: &[Record]) -> BTreeMap<String, Group> {
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for r in records {
        let Some(cp) = r.code_postal.as_deref() else {
            continue;
        };
        if html_parse::is_blank(cp) || cp == CP_ETRANGER {
            continue;
        }
        if r.nom.is_none() {
            continue;
        }
        if r.adresse1.as_deref() == Some(LISTE_ORANGE) {
            continue;
        }
        groups
            .entry(cp.to_string())
            .or_insert_with(|| Group {
                localite: r.localite.clone().unwrap_or_default(),
                indicatifs: Vec::new(),
            })
            .indicatifs
            .push(r.indicatif.to_string());
    }
    for g in groups.values_mut() {
        g.indicatifs.sort();
    }
    groups
}

fn main() -> Result<()> {
    let args = Args::parse();

    let records: Vec<Record> = state::read_json(&args.input, "records")?;
    eprintln!("{} enregistrements chargés", records.len());

    let groups = group_records(&records);
    eprintln!("{} codes postaux après filtrage", groups.len());

    let mut cache: HashMap<String, GeoEntry> = state::read_json_or_default(&args.cache, "cache")?;
    let client = Client::builder()
        .user_agent("anfr_map/0.1")
        .timeout(Duration::from_secs(10))
        .build()?;

    let to_fetch: Vec<&String> = groups
        .keys()
        .filter(|cp| !cache.contains_key(*cp))
        .collect();
    eprintln!(
        "{} CP à géocoder ({} déjà en cache)",
        to_fetch.len(),
        cache.len()
    );

    for (i, cp) in to_fetch.iter().enumerate() {
        let n = to_fetch.len();
        let localite = &groups[*cp].localite;
        let result = fetch_cp(&client, cp).and_then(|hit| {
            if hit.is_some() {
                return Ok(hit);
            }
            std::thread::sleep(Duration::from_millis(args.delay_ms));
            fetch_by_name(&client, cp, localite)
        });
        match result {
            Ok(Some(g)) => {
                eprintln!("[{}/{n}] {cp} ({localite}) → {}", i + 1, g.commune);
                cache.insert((*cp).clone(), g);
            }
            Ok(None) => eprintln!("[{}/{n}] {cp} ({localite}) → aucune commune trouvée", i + 1),
            Err(e) => eprintln!("[{}/{n}] {cp} → erreur: {e}", i + 1),
        }
        std::thread::sleep(Duration::from_millis(args.delay_ms));
    }

    state::write_json_pretty(&args.cache, &cache, "cache")?;

    let mut points: Vec<Point> = Vec::new();
    let mut unmapped = 0u32;
    for (cp, group) in groups {
        if let Some(g) = cache.get(&cp) {
            points.push(Point {
                cp,
                commune: g.commune.clone(),
                lat: g.lat,
                lon: g.lon,
                indicatifs: group.indicatifs,
            });
        } else {
            eprintln!(
                "non cartographié : {cp} {} ({} opérateurs)",
                group.localite,
                group.indicatifs.len()
            );
            unmapped += 1;
        }
    }
    eprintln!(
        "{} points cartographiés ({unmapped} CP non géocodés)",
        points.len()
    );

    let json = serde_json::to_string(&points)?;
    let html = HTML_TEMPLATE.replace(PLACEHOLDER, &json);
    std::fs::write(&args.output, html)
        .with_context(|| format!("écriture {}", args.output.display()))?;
    eprintln!("→ {}", args.output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_localite_strips_noise() {
        assert_eq!(clean_localite("PAPEETE CEDEX"), "PAPEETE");
        assert_eq!(clean_localite("PAPEETE RP"), "PAPEETE");
        assert_eq!(clean_localite("MONT DORE NLE CALEDONIE"), "MONT DORE");
        assert_eq!(clean_localite("ST DENIS"), "SAINT DENIS");
        assert_eq!(clean_localite("NOUMEA CEDEX 5"), "NOUMEA");
    }

    #[test]
    fn dept_of_handles_outre_mer() {
        assert_eq!(dept_of("98713"), Some("987"));
        assert_eq!(dept_of("97400"), Some("974"));
        assert_eq!(dept_of("75011"), Some("75"));
    }
}
