use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use clap::Parser;

use anfr_scrape::scraper::{self, Interrupted, Options, PAGE_SIZE, Scraper};
use anfr_scrape::throttle::Throttle;
use anfr_scrape::{client, html_parse, indicatif, renew, search, state};
use html_parse::Record;
use indicatif::Indicatif;
use state::{CrawlState, Vides};

const SAVE_BATCH: u32 = 100;
/// Fréquence de sauvegarde de l'état de crawl (en requêtes).
const CRAWL_SAVE_EVERY: u32 = 20;
/// Un préfixe en échec est ré-empilé au plus ce nombre de fois.
const CRAWL_MAX_PREFIX_FAILS: u32 = 3;
/// Longueur minimale d'un filtre que le serveur prend en compte.
const MIN_QUERY_LEN: usize = 2;

#[derive(Parser, Debug)]
#[allow(clippy::struct_excessive_bools)] // flags CLI
#[command(about = "Scraper de l'annuaire ANFR amateur")]
struct Args {
    #[arg(long, default_value = "F4AAA", help = "indicatif de départ")]
    start: Indicatif,

    #[arg(long, default_value = "F4ZZZ", help = "indicatif de fin (inclus)")]
    end: Indicatif,

    #[arg(
        long,
        default_value_t = 1.0,
        help = "délai initial entre requêtes (s), ajusté automatiquement"
    )]
    delay: f64,

    #[arg(long = "min-delay", default_value_t = 0.5, help = "délai minimal (s)")]
    min_delay: f64,

    #[arg(
        long = "max-delay",
        default_value_t = 120.0,
        help = "délai maximal (s)"
    )]
    max_delay: f64,

    #[arg(
        long = "max-retries",
        default_value_t = 6,
        help = "essais max par requête (erreurs réseau / réponses anormales)"
    )]
    max_retries: u32,

    #[arg(
        long = "pause-every",
        default_value_t = 500,
        help = "pause longue toutes les N requêtes (0 = jamais)"
    )]
    pause_every: u32,

    #[arg(
        long = "pause-duration",
        default_value_t = 60.0,
        help = "durée pause longue (s)"
    )]
    pause_duration: f64,

    #[arg(long, default_value = "data/session.json", help = "fichier de session")]
    session: PathBuf,

    #[arg(
        long,
        default_value = "data/indicatifs.json",
        help = "fichier de sortie"
    )]
    output: PathBuf,

    #[arg(
        long,
        default_value = "data/indicatifs_vides.json",
        help = "fichier des indicatifs vides"
    )]
    vides: PathBuf,

    #[arg(
        long = "throttle-state",
        default_value = "data/throttle.json",
        help = "rythme appris (délai + plancher WAF), repris d'une exécution à l'autre"
    )]
    throttle_state: PathBuf,

    #[arg(
        long = "crawl-state",
        default_value = "data/crawl_state.json",
        help = "état de reprise du crawl"
    )]
    crawl_state: PathBuf,

    #[arg(long, help = "renouvelle la session.json avant de scraper")]
    renew: bool,

    #[arg(
        long = "waf-cooldown",
        default_value_t = 0.0,
        help = "cooldown initial (s) après rejet WAF, doublé à chaque rejet consécutif; 0 = arrêt"
    )]
    waf_cooldown: f64,

    #[arg(
        long = "update-validate",
        help = "ré-interroge les records réels existants (validation)"
    )]
    update_validate: bool,

    #[arg(
        long = "update-discover",
        help = "ré-interroge les indicatifs vides connus (redécouverte)"
    )]
    update_discover: bool,

    #[arg(
        long = "from-list",
        help = "interroge les indicatifs listés dans ce fichier (un par ligne) au lieu d'une plage"
    )]
    from_list: Option<PathBuf>,

    #[arg(
        long,
        requires = "from_list",
        help = "avec --from-list : ré-interroge aussi les indicatifs déjà connus comme vides"
    )]
    recheck: bool,

    #[arg(
        long = "crawl",
        value_delimiter = ',',
        num_args = 0..,
        default_missing_values = ["F", "T"],
        help = "rafraîchissement complet par préfixe (défaut F,T = toutes séries FX, outre-mer, TK). Reprend automatiquement après interruption"
    )]
    crawl: Option<Vec<String>>,

    #[arg(
        long,
        requires = "crawl",
        help = "avec --crawl : ignore l'état de reprise et repart de zéro"
    )]
    restart: bool,

    #[arg(
        long,
        value_name = "PREFIXE",
        help = "diagnostic : une seule requête, affiche le classement et sauve le HTML brut"
    )]
    probe: Option<String>,

    #[arg(
        long = "older-than",
        help = "en mode update, ne traite que les entrées non vérifiées depuis N jours"
    )]
    older_than: Option<i64>,
}

/// Persistence batchée : accumule les modifications et flush tous les `batch`
/// changements (et au flush final). Réduit l'I/O en /N pour le même travail.
struct Persister<'a> {
    records_path: &'a Path,
    vides_path: &'a Path,
    batch: u32,
    dirty_records: u32,
    dirty_vides: u32,
}

impl<'a> Persister<'a> {
    fn new(records_path: &'a Path, vides_path: &'a Path, batch: u32) -> Self {
        Self {
            records_path,
            vides_path,
            batch,
            dirty_records: 0,
            dirty_vides: 0,
        }
    }

    fn touch(&mut self, records: &[Record], vides: &Vides) -> Result<()> {
        self.dirty_records += 1;
        self.dirty_vides += 1;
        if self.dirty_records >= self.batch {
            self.flush(records, vides)?;
        }
        Ok(())
    }

    fn flush(&mut self, records: &[Record], vides: &Vides) -> Result<()> {
        if self.dirty_records > 0 {
            state::save_records(self.records_path, records)?;
            self.dirty_records = 0;
        }
        if self.dirty_vides > 0 {
            state::save_vides(self.vides_path, vides)?;
            self.dirty_vides = 0;
        }
        Ok(())
    }
}

fn check_modes(args: &Args) -> Result<()> {
    let modes = [
        args.update_validate,
        args.update_discover,
        args.from_list.is_some(),
        args.crawl.is_some(),
        args.probe.is_some(),
    ];
    if modes.iter().filter(|m| **m).count() > 1 {
        anyhow::bail!(
            "--update-validate, --update-discover, --from-list, --crawl et --probe sont exclusifs"
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    check_modes(&args)?;
    scraper::install_ctrlc()?;

    let client = client::build(None)?;

    let mut session = if args.renew {
        let base = state::load_session(&args.session)?;
        eprintln!("renouvellement de la session...");
        let fresh = renew::renew(&base).context("renew session")?;
        state::save_session(&args.session, &fresh)?;
        eprintln!("session renouvelée (p_instance={})", fresh.p_instance);
        fresh
    } else {
        state::load_session(&args.session)?
    };

    if let Some(prefix) = &args.probe {
        return run_probe(&client, &session, prefix);
    }

    let mut throttle = Throttle::new(args.delay, args.min_delay, args.max_delay);
    if let Some(saved) = state::load_throttle(&args.throttle_state)? {
        throttle = throttle.resume(&saved);
        eprintln!(
            "rythme repris : délai {:.2}s, plancher {:.2}s",
            throttle.delay, throttle.floor
        );
    }

    let mut records = state::load_records(&args.output)?;
    let mut vides = state::load_vides(&args.vides)?;

    let opts = Options {
        max_retries: args.max_retries,
        waf_cooldown: args.waf_cooldown,
        pause_every: args.pause_every,
        pause_duration: args.pause_duration,
    };
    let mut scraper = Scraper::new(&client, &mut session, &args.session, opts, throttle);
    let mut persister = Persister::new(&args.output, &args.vides, SAVE_BATCH);
    let mut ctx = Ctx {
        scraper: &mut scraper,
        persister: &mut persister,
        records: &mut records,
        vides: &mut vides,
    };

    let result = if let Some(seeds) = args.crawl.clone() {
        run_crawl(&mut ctx, &args, &seeds)
    } else if let Some(list_path) = args.from_list.clone() {
        run_from_list(&mut ctx, &args, &list_path)
    } else if args.update_validate {
        run_validate(&mut ctx, &args)
    } else if args.update_discover {
        run_discover(&mut ctx, &args)
    } else {
        run_scrape(&mut ctx, &args)
    };

    let flush = persister.flush(&records, &vides);
    let saved = state::save_throttle(&args.throttle_state, &scraper.throttle);
    eprintln!(
        "requêtes {} · erreurs {} · 429/503 {} · WAF {} · renews {} · délai final {:.2}s (plancher {:.2}s)",
        scraper.stats.requests,
        scraper.stats.errors,
        scraper.stats.throttled,
        scraper.stats.waf,
        scraper.stats.renews,
        scraper.throttle.delay,
        scraper.throttle.floor,
    );

    match result {
        Err(e) if e.downcast_ref::<Interrupted>().is_some() => {
            flush?;
            saved?;
            eprintln!(
                "interrompu proprement : données sauvegardées, relancer la même commande pour reprendre"
            );
            std::process::exit(130);
        }
        r => r.and(flush).and(saved),
    }
}

fn run_probe(
    client: &reqwest::blocking::Client,
    session: &search::Session,
    prefix: &str,
) -> Result<()> {
    let target = Indicatif::prefix(prefix.to_uppercase());
    let html = search::search_raw(client, session, &target, PAGE_SIZE)?;
    let out = std::env::temp_dir().join(format!("anfr_probe_{target}.html"));
    std::fs::write(&out, &html)?;
    eprintln!("{} octets → {}", html.len(), out.display());
    eprintln!(
        "waf={} session_expirée={} rapport={}",
        html_parse::is_waf_block(&html),
        html_parse::is_session_expired(&html),
        html_parse::is_report_response(&html)
    );
    match search::classify(&html) {
        Ok(rows) => {
            let truncated = if rows.len() >= PAGE_SIZE as usize {
                " (tronqué)"
            } else {
                ""
            };
            eprintln!("{} lignes{truncated}", rows.len());
            for r in rows.iter().take(10) {
                eprintln!("  {}", r.indicatif);
            }
        }
        Err(e) => eprintln!("classement : {e:#}"),
    }
    Ok(())
}

/// Tout ce qu'un mode manipule.
struct Ctx<'s, 'a> {
    scraper: &'s mut Scraper<'a>,
    persister: &'s mut Persister<'a>,
    records: &'s mut Vec<Record>,
    vides: &'s mut Vides,
}

fn in_range(i: &Indicatif, start: &Indicatif, end: &Indicatif) -> bool {
    i >= start && i <= end
}

/// Indicatif au format standard : 1-2 lettres, 1 chiffre, 1-4 lettres.
/// (Écarte F-60247, F6BII/P, FR/DL2DS… que le crawl ne sait pas énumérer.)
fn is_standard(i: &Indicatif) -> bool {
    let b = i.as_str().as_bytes();
    let Some(d) = b.iter().position(u8::is_ascii_digit) else {
        return false;
    };
    let (pre, rest) = (&b[..d], &b[d + 1..]);
    (1..=2).contains(&pre.len())
        && (1..=4).contains(&rest.len())
        && pre.iter().chain(rest).all(u8::is_ascii_uppercase)
}

/// Statut d'un indicatif ciblé après une requête.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// L'indicatif figure dans la réponse.
    Found,
    /// Réponse complète (non tronquée) sans l'indicatif : il n'est pas listé.
    Absent,
    /// Réponse tronquée à `PAGE_SIZE` sans l'indicatif : on ne peut pas conclure.
    Unknown,
}

/// Fusionne les lignes renvoyées par l'ANFR : met à jour ou ajoute chaque record,
/// et retire de `vides` tout indicatif effectivement présent. Retourne le nombre
/// de records nouveaux.
fn merge_rows(rows: Vec<Record>, records: &mut Vec<Record>, vides: &mut Vides) -> u32 {
    let mut added = 0;
    for r in rows {
        vides.remove(&r.indicatif);
        if let Some(slot) = records.iter_mut().find(|x| x.indicatif == r.indicatif) {
            *slot = r;
        } else {
            records.push(r);
            added += 1;
        }
    }
    added
}

/// Interprète la réponse pour `target` (toutes les lignes sont fusionnées) et met
/// `records`/`vides` en cohérence : un indicatif `Absent` quitte `records` et entre
/// dans `vides` avec la date du jour ; `Unknown` ne touche à rien.
///
/// Point clé : l'ANFR filtre par préfixe, donc « F1BX » renvoie aussi F1BXA…
/// Une réponse non vide ne prouve pas que la cible existe.
fn absorb(
    target: &Indicatif,
    rows: Vec<Record>,
    records: &mut Vec<Record>,
    vides: &mut Vides,
) -> Outcome {
    let truncated = rows.len() >= PAGE_SIZE as usize;
    let found = rows.iter().any(|r| &r.indicatif == target);
    merge_rows(rows, records, vides);
    if found {
        Outcome::Found
    } else if truncated {
        Outcome::Unknown
    } else {
        records.retain(|x| &x.indicatif != target);
        vides.insert(target.clone(), Utc::now());
        Outcome::Absent
    }
}

#[derive(Default)]
struct Tally {
    found: u32,
    absent: u32,
    unknown: u32,
    failed: u32,
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} présents, {} absents, {} indéterminés (réponse tronquée), {} échecs réseau",
            self.found, self.absent, self.unknown, self.failed
        )
    }
}

impl Ctx<'_, '_> {
    /// Interroge un indicatif précis et applique [`absorb`]. `None` = échec réseau.
    fn check_one(&mut self, current: &Indicatif, tally: &mut Tally) -> Result<Option<Outcome>> {
        let Some(rows) = self.scraper.query(current)? else {
            tally.failed += 1;
            return Ok(None);
        };
        let outcome = absorb(current, rows, self.records, self.vides);
        match outcome {
            Outcome::Found => {
                println!("{current}: ok");
                tally.found += 1;
            }
            Outcome::Absent => {
                println!("{current}: -");
                tally.absent += 1;
            }
            Outcome::Unknown => {
                eprintln!("{current}: réponse tronquée sans correspondance, inchangé");
                tally.unknown += 1;
            }
        }
        self.persister.touch(self.records, self.vides)?;
        Ok(Some(outcome))
    }

    fn check_all(&mut self, targets: impl IntoIterator<Item = Indicatif>) -> Result<Tally> {
        let mut tally = Tally::default();
        for current in targets {
            self.check_one(&current, &mut tally)?;
        }
        Ok(tally)
    }
}

fn run_scrape(ctx: &mut Ctx<'_, '_>, args: &Args) -> Result<()> {
    // `known` grossit au fil de l'eau : une réponse « F4AB » peut couvrir plusieurs
    // cibles à venir, inutile de les ré-interroger.
    let mut known: HashSet<Indicatif> = ctx.records.iter().map(|r| r.indicatif.clone()).collect();
    known.extend(ctx.vides.keys().cloned());
    let mut tally = Tally::default();

    for current in Indicatif::range(args.start.clone(), args.end.clone()) {
        if known.contains(&current) {
            continue;
        }
        ctx.check_one(&current, &mut tally)?;
        known.extend(ctx.records.iter().map(|r| r.indicatif.clone()));
        known.insert(current);
    }
    eprintln!("scrape terminé : {tally}");
    Ok(())
}

const CRAWL_LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const CRAWL_DIGITS: &[u8] = b"0123456789";

/// Caractères à essayer après `prefix`. Un indicatif français ne contient qu'un
/// seul chiffre (juste après le préfixe pays) : une fois ce chiffre présent, on
/// ne descend plus que sur des lettres.
fn crawl_next_chars(prefix: &str) -> impl Iterator<Item = u8> {
    let has_digit = prefix.bytes().any(|b| b.is_ascii_digit());
    let digits = if has_digit { &[][..] } else { CRAWL_DIGITS };
    CRAWL_LETTERS.iter().chain(digits).copied()
}

/// Empile préfixe + 1 caractère (une seule fois par enfant). Ordre inversé pour
/// que la pile dépile A avant Z.
fn push_children(st: &mut CrawlState, prefix: &str) {
    let children: Vec<String> = crawl_next_chars(prefix)
        .map(|c| format!("{prefix}{}", c as char))
        .collect();
    for child in children.into_iter().rev() {
        if st.visited.insert(child.clone()) {
            st.stack.push(child);
        }
    }
}

fn new_crawl_state(seeds: &[String]) -> CrawlState {
    CrawlState {
        seeds: seeds.to_vec(),
        started: Some(Utc::now()),
        stack: seeds.iter().rev().cloned().collect(),
        visited: seeds.iter().cloned().collect(),
        ..CrawlState::default()
    }
}

fn load_or_start_crawl(args: &Args, seeds: &[String]) -> Result<CrawlState> {
    if args.restart {
        return Ok(new_crawl_state(seeds));
    }
    match state::load_crawl_state(&args.crawl_state)? {
        Some(s) if s.seeds == seeds => {
            eprintln!(
                "reprise du crawl démarré le {} : {} requêtes faites, {} préfixes en attente, {} indicatifs vus",
                s.started
                    .map_or_else(|| "?".into(), |d| d.format("%Y-%m-%d %H:%M").to_string()),
                s.queries,
                s.stack.len(),
                s.seen.len()
            );
            Ok(s)
        }
        Some(s) => anyhow::bail!(
            "un crawl {:?} est en cours ({}) ; relance avec les mêmes préfixes, ou --restart pour l'abandonner",
            s.seeds,
            args.crawl_state.display()
        ),
        None => Ok(new_crawl_state(seeds)),
    }
}

/// Rafraîchissement complet par préfixe.
///
/// 1. **Exploration** : interroge un préfixe ; si la réponse est pleine
///    (`PAGE_SIZE`, donc peut-être tronquée), empile préfixe + 1 caractère.
///    Toute feuille non tronquée renvoie *tous* les indicatifs de son préfixe :
///    à la fin, chaque indicatif listé par l'ANFR a été vu.
/// 2. **Vérification** : les records connus non vus (disparus ?) sont
///    ré-interrogés un par un avant d'être déplacés vers les vides — jamais de
///    suppression sur la seule foi du crawl.
///
/// L'état est sauvegardé régulièrement ; Ctrl-C / WAF / crash → relancer reprend.
fn run_crawl(ctx: &mut Ctx<'_, '_>, args: &Args, seeds: &[String]) -> Result<()> {
    let seeds: Vec<String> = seeds.iter().map(|s| s.trim().to_uppercase()).collect();
    let mut st = load_or_start_crawl(args, &seeds)?;
    let result =
        crawl_explore(ctx, &mut st, &args.crawl_state).and_then(|()| crawl_verify(ctx, &mut st));
    match &result {
        Ok(()) if st.failed.is_empty() => {
            if args.crawl_state.exists() {
                std::fs::remove_file(&args.crawl_state)?;
            }
        }
        Ok(()) => {
            // Préfixes en échec : on les remet en pile pour la prochaine exécution.
            st.stack = st.failed.keys().cloned().collect();
            st.failed.clear();
            state::save_crawl_state(&args.crawl_state, &st)?;
            eprintln!(
                "{} préfixes en échec conservés dans {} : relancer pour les reprendre",
                st.stack.len(),
                args.crawl_state.display()
            );
        }
        Err(_) => state::save_crawl_state(&args.crawl_state, &st)?,
    }
    result
}

fn crawl_explore(ctx: &mut Ctx<'_, '_>, st: &mut CrawlState, state_path: &Path) -> Result<()> {
    let mut added = 0u32;
    while let Some(prefix) = st.stack.last().cloned() {
        // Le serveur ignore les filtres d'1 caractère (« F » → 0 ligne, constaté
        // le 2026-11-28) : on ne les interroge pas, on descend directement.
        if prefix.len() < MIN_QUERY_LEN {
            st.stack.pop();
            push_children(st, &prefix);
            continue;
        }
        let Some(rows) = ctx.scraper.query(&Indicatif::prefix(prefix.clone()))? else {
            st.stack.pop();
            let fails = st.failed.entry(prefix.clone()).or_insert(0);
            *fails += 1;
            if *fails < CRAWL_MAX_PREFIX_FAILS {
                eprintln!("{prefix}: échec, remis en fin de file");
                st.stack.insert(0, prefix);
            } else {
                eprintln!("{prefix}: échec définitif pour cette exécution");
            }
            continue;
        };
        st.stack.pop();
        st.failed.remove(&prefix);
        st.queries += 1;

        let n = rows.len();
        if n == 0 && st.seeds.contains(&prefix) {
            eprintln!("ATTENTION : la racine {prefix} ne renvoie rien (session ? filtre ?)");
        }
        st.seen.extend(rows.iter().map(|r| r.indicatif.clone()));
        let newly = merge_rows(rows, ctx.records, ctx.vides);
        added += newly;
        ctx.persister.touch(ctx.records, ctx.vides)?;

        if n >= PAGE_SIZE as usize {
            push_children(st, &prefix);
            eprintln!(
                "{prefix}: {n} (plein) → descente · file {} · délai {:.2}s",
                st.stack.len(),
                ctx.scraper.throttle.delay
            );
        } else {
            eprintln!("{prefix}: {n} (+{newly}) · file {}", st.stack.len());
        }

        if st.queries.is_multiple_of(CRAWL_SAVE_EVERY) {
            // Sauvegarde cohérente : records d'abord, puis l'état qui les référence.
            ctx.persister.flush(ctx.records, ctx.vides)?;
            state::save_crawl_state(state_path, st)?;
        }
    }
    eprintln!(
        "exploration terminée : {} requêtes, {added} nouveaux records, {} indicatifs vus",
        st.queries,
        st.seen.len()
    );
    Ok(())
}

fn crawl_verify(ctx: &mut Ctx<'_, '_>, st: &mut CrawlState) -> Result<()> {
    let in_scope = |i: &Indicatif| {
        is_standard(i)
            && st.seeds.iter().any(|s| i.as_str().starts_with(s.as_str()))
            && !st.failed.keys().any(|p| i.as_str().starts_with(p.as_str()))
    };
    let scope_count = ctx
        .records
        .iter()
        .filter(|r| in_scope(&r.indicatif))
        .count();
    let unseen: Vec<Indicatif> = ctx
        .records
        .iter()
        .map(|r| r.indicatif.clone())
        .filter(|i| in_scope(i) && !st.seen.contains(i))
        .collect();

    if unseen.is_empty() {
        eprintln!("vérification : aucun record disparu");
        return Ok(());
    }
    // Garde-fou : une avalanche de « disparus » trahit un crawl faussé (session
    // dégradée, filtre changé côté ANFR…) plutôt qu'une vraie vague de départs.
    let limit = (scope_count / 10).max(200);
    if unseen.len() > limit {
        let out = Path::new("data/crawl_non_vus.txt");
        let list: String = unseen
            .iter()
            .map(|i| i.as_str().to_owned() + "\n")
            .collect();
        std::fs::write(out, list)?;
        anyhow::bail!(
            "{} records non vus par le crawl (> seuil {limit}) : vérification annulée par sécurité.\n\
             Liste dans {} ; contrôle manuel puis : anfr_scrape --update-validate ou --from-list",
            unseen.len(),
            out.display()
        );
    }

    eprintln!(
        "vérification : {} records non vus, ré-interrogation un par un",
        unseen.len()
    );
    let mut tally = Tally::default();
    for i in unseen {
        if ctx.check_one(&i, &mut tally)? == Some(Outcome::Found) {
            st.seen.insert(i);
        }
    }
    eprintln!("vérification terminée : {tally}");
    Ok(())
}

/// Lit un fichier d'indicatifs (un par ligne ; espaces, lignes vides et `#`
/// commentaires ignorés ; formats invalides signalés).
fn read_list(path: &Path) -> Result<Vec<Indicatif>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("lecture liste {}", path.display()))?;
    let mut out = Vec::new();
    let mut queued = HashSet::new();
    for line in text.lines() {
        let raw = line.split('#').next().unwrap_or("").trim().to_uppercase();
        if raw.is_empty() {
            continue;
        }
        match Indicatif::new(raw.as_str()) {
            Ok(i) => {
                if queued.insert(i.clone()) {
                    out.push(i);
                }
            }
            Err(e) => eprintln!("ignoré \"{raw}\" : {e}"),
        }
    }
    Ok(out)
}

fn run_from_list(ctx: &mut Ctx<'_, '_>, args: &Args, list_path: &Path) -> Result<()> {
    let mut skip: HashSet<Indicatif> = ctx.records.iter().map(|r| r.indicatif.clone()).collect();
    if !args.recheck {
        skip.extend(ctx.vides.keys().cloned());
    }
    let targets: Vec<Indicatif> = read_list(list_path)?
        .into_iter()
        .filter(|i| !skip.contains(i))
        .collect();

    eprintln!("liste : {} indicatifs à interroger", targets.len());
    let tally = ctx.check_all(targets)?;
    eprintln!("liste terminée : {tally}");
    Ok(())
}

fn run_validate(ctx: &mut Ctx<'_, '_>, args: &Args) -> Result<()> {
    let cutoff = args
        .older_than
        .map(|d| Utc::now() - chrono::Duration::days(d));

    let targets: Vec<Indicatif> = ctx
        .records
        .iter()
        .filter(|r| in_range(&r.indicatif, &args.start, &args.end))
        .filter(|r| cutoff.is_none_or(|c| r.last_checked < c))
        .map(|r| r.indicatif.clone())
        .collect();

    eprintln!("validation : {} records à ré-interroger", targets.len());
    let tally = ctx.check_all(targets)?;
    eprintln!("validation terminée : {tally}");
    Ok(())
}

fn run_discover(ctx: &mut Ctx<'_, '_>, args: &Args) -> Result<()> {
    let cutoff = args
        .older_than
        .map(|d| Utc::now() - chrono::Duration::days(d));

    let targets: Vec<Indicatif> = ctx
        .vides
        .iter()
        .filter(|(i, _)| in_range(i, &args.start, &args.end))
        .filter(|(_, t)| cutoff.is_none_or(|c| **t < c))
        .map(|(i, _)| i.clone())
        .collect();

    eprintln!(
        "redécouverte : {} indicatifs vides à ré-interroger",
        targets.len()
    );
    let tally = ctx.check_all(targets)?;
    eprintln!("redécouverte terminée : {tally}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(i: &str) -> Record {
        Record {
            indicatif: Indicatif::new(i).unwrap(),
            nom: Some("X".into()),
            prenom: None,
            adresse1: None,
            adresse2: None,
            localite: None,
            code_postal: None,
            last_checked: Utc::now(),
        }
    }

    fn ind(s: &str) -> Indicatif {
        Indicatif::new(s).unwrap()
    }

    #[test]
    fn absorb_found_removes_from_vides() {
        let mut records = vec![];
        let mut vides = Vides::new();
        vides.insert(ind("FM5BW"), Utc::now());
        let out = absorb(&ind("FM5BW"), vec![rec("FM5BW")], &mut records, &mut vides);
        assert_eq!(out, Outcome::Found);
        assert_eq!(records.len(), 1);
        assert!(vides.is_empty());
    }

    #[test]
    fn absorb_prefix_matches_only_means_absent() {
        // « F1BX » renvoie F1BXA/F1BXB mais pas F1BX : la cible est absente,
        // les autres sont quand même enregistrés.
        let mut records = vec![rec("F1BX")];
        let mut vides = Vides::new();
        let out = absorb(
            &ind("F1BX"),
            vec![rec("F1BXA"), rec("F1BXB")],
            &mut records,
            &mut vides,
        );
        assert_eq!(out, Outcome::Absent);
        assert!(vides.contains_key(&ind("F1BX")));
        let names: Vec<_> = records.iter().map(|r| r.indicatif.as_str()).collect();
        assert_eq!(names, vec!["F1BXA", "F1BXB"]);
    }

    #[test]
    fn absorb_truncated_without_match_is_unknown() {
        let mut records = vec![rec("F4AA")];
        let mut vides = Vides::new();
        let rows: Vec<Record> = (0..PAGE_SIZE)
            .map(|n| rec(&format!("F4AA{}", indicatif::int_to_suffix(n))))
            .collect();
        let out = absorb(&ind("F4AA"), rows, &mut records, &mut vides);
        assert_eq!(out, Outcome::Unknown);
        // Le record existant n'est pas supprimé sur une réponse tronquée.
        assert!(records.iter().any(|r| r.indicatif.as_str() == "F4AA"));
        assert!(!vides.contains_key(&ind("F4AA")));
    }

    #[test]
    fn absorb_empty_is_absent() {
        let mut records = vec![rec("F4ABC")];
        let mut vides = Vides::new();
        let out = absorb(&ind("F4ABC"), vec![], &mut records, &mut vides);
        assert_eq!(out, Outcome::Absent);
        assert!(records.is_empty());
        assert!(vides.contains_key(&ind("F4ABC")));
    }

    #[test]
    fn crawl_children_stop_digits_after_first() {
        assert_eq!(crawl_next_chars("F").count(), 36);
        assert_eq!(crawl_next_chars("FR5").count(), 26);
    }

    #[test]
    fn one_letter_seed_expands_without_query() {
        let mut st = new_crawl_state(&["F".to_string()]);
        let root = st.stack.pop().unwrap();
        assert!(root.len() < MIN_QUERY_LEN);
        push_children(&mut st, &root);
        assert_eq!(st.stack.len(), 36);
        assert_eq!(st.stack.last().map(String::as_str), Some("FA"));
        // Pas de doublon si on ré-empile.
        push_children(&mut st, &root);
        assert_eq!(st.stack.len(), 36);
    }

    #[test]
    fn standard_callsigns() {
        for ok in ["F4ABC", "F1BX", "FR5DX", "TK5ABC", "FK8KAB", "FY5KAC"] {
            assert!(is_standard(&ind(ok)), "{ok}");
        }
        for ko in ["F-60247", "F6BII/P", "FR/DL2DS", "F4JWk", "F6AFL-6W7SS"] {
            assert!(!is_standard(&ind(ko)), "{ko}");
        }
    }

    #[test]
    fn crawl_default_seeds_are_f_and_t() {
        let a = Args::try_parse_from(["x", "--crawl"]).unwrap();
        assert_eq!(a.crawl, Some(vec!["F".to_string(), "T".to_string()]));
        let b = Args::try_parse_from(["x", "--crawl", "F2,F3"]).unwrap();
        assert_eq!(b.crawl, Some(vec!["F2".to_string(), "F3".to_string()]));
    }
}
