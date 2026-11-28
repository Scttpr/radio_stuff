//! Pilote des requêtes ANFR : débit adaptatif, retries, renouvellement de
//! session, cooldowns WAF progressifs et arrêt propre sur Ctrl-C.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reqwest::blocking::Client;

use crate::html_parse::Record;
use crate::indicatif::Indicatif;
use crate::search::{
    self, BotChallenge, Session, SessionExpired, Throttled, UnexpectedResponse, WafRejected,
};
use crate::throttle::Throttle;
use crate::{renew, state};

/// Nombre de lignes que l'annuaire ANFR renvoie au maximum par requête (plafond
/// serveur APEX, insensible à `p_widget_num_return`). Sert de seuil de troncature.
pub const PAGE_SIZE: u32 = 50;
const MAX_CONSECUTIVE_RENEWS: u32 = 3;
const MAX_CONSECUTIVE_WAF: u32 = 5;
/// 429/503 successifs tolérés sur un même indicatif avant abandon.
const MAX_THROTTLED: u32 = 10;
const MAX_WAF_COOLDOWN: Duration = Duration::from_secs(4 * 3600);

static STOP: AtomicBool = AtomicBool::new(false);

/// Installe le gestionnaire Ctrl-C : 1er appui = arrêt propre après la requête
/// en cours (sauvegarde + état de reprise), 2e appui = sortie immédiate.
pub fn install_ctrlc() -> Result<()> {
    ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::SeqCst) {
            eprintln!("\nsortie immédiate");
            std::process::exit(130);
        }
        eprintln!("\narrêt demandé : fin de la requête en cours puis sauvegarde (Ctrl-C à nouveau pour forcer)");
    })
    .context("installation du gestionnaire Ctrl-C")
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "interrompu par l'utilisateur")
    }
}

impl std::error::Error for Interrupted {}

/// Dort `d` par tranches, en sortant tôt si Ctrl-C.
fn sleep_interruptible(d: Duration) -> Result<()> {
    let deadline = Instant::now() + d;
    while Instant::now() < deadline {
        if stop_requested() {
            return Err(Interrupted.into());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(left.min(Duration::from_millis(250)));
    }
    Ok(())
}

pub struct Options {
    pub max_retries: u32,
    /// Cooldown initial après un WAF (s). 0 = arrêt immédiat.
    pub waf_cooldown: f64,
    pub pause_every: u32,
    pub pause_duration: f64,
}

#[derive(Default, Debug)]
pub struct Stats {
    pub requests: u32,
    pub errors: u32,
    pub throttled: u32,
    pub waf: u32,
    pub renews: u32,
}

pub struct Scraper<'a> {
    client: &'a Client,
    session: &'a mut Session,
    session_path: &'a Path,
    opts: Options,
    pub throttle: Throttle,
    pub stats: Stats,
    consecutive_renews: u32,
    consecutive_waf: u32,
    last_request: Option<Instant>,
}

impl<'a> Scraper<'a> {
    pub fn new(
        client: &'a Client,
        session: &'a mut Session,
        session_path: &'a Path,
        opts: Options,
        throttle: Throttle,
    ) -> Self {
        Self {
            client,
            session,
            session_path,
            opts,
            throttle,
            stats: Stats::default(),
            consecutive_renews: 0,
            consecutive_waf: 0,
            last_request: None,
        }
    }

    /// Attend le délai du limiteur (moins le temps déjà écoulé depuis la
    /// dernière requête) et applique la pause longue périodique.
    fn pace(&mut self) -> Result<()> {
        if let Some(last) = self.last_request {
            let wait = self.throttle.next_wait().saturating_sub(last.elapsed());
            sleep_interruptible(wait)?;
        }
        let n = self.stats.requests;
        if self.opts.pause_every > 0 && n > 0 && n.is_multiple_of(self.opts.pause_every) {
            eprintln!(
                "-- pause {}s après {n} requêtes (délai courant {:.2}s, plancher {:.2}s, latence {:.2}s) --",
                self.opts.pause_duration,
                self.throttle.delay,
                self.throttle.floor,
                self.throttle.latency().unwrap_or(0.0),
            );
            sleep_interruptible(Duration::from_secs_f64(self.opts.pause_duration))?;
        }
        Ok(())
    }

    /// Interroge un indicatif ou un préfixe. `Ok(Some(rows))` = réponse fiable
    /// (éventuellement vide), `Ok(None)` = abandon après retries (on ne conclut
    /// rien), `Err` = fatal (WAF persistant, renew impossible, Ctrl-C).
    pub fn query(&mut self, target: &Indicatif) -> Result<Option<Vec<Record>>> {
        let mut errors = 0u32;
        let mut throttled = 0u32;
        loop {
            if stop_requested() {
                return Err(Interrupted.into());
            }
            self.pace()?;
            let t0 = Instant::now();
            self.last_request = Some(t0);
            self.stats.requests += 1;
            let result = search::search(self.client, self.session, target, PAGE_SIZE);
            let latency = t0.elapsed().as_secs_f64();

            let e = match result {
                Ok(rows) => {
                    self.throttle.on_success(latency);
                    self.consecutive_renews = 0;
                    self.consecutive_waf = 0;
                    return Ok(Some(rows));
                }
                Err(e) => e,
            };

            if e.downcast_ref::<BotChallenge>().is_some() {
                // Ni un résultat, ni transitoire : on s'arrête (état sauvegardé) et on
                // retient qu'il faudra repartir plus lentement.
                self.throttle.on_waf();
                return Err(e.context(format!("{target}: arrêt")));
            } else if e.downcast_ref::<WafRejected>().is_some() {
                self.stats.waf += 1;
                self.throttle.on_waf();
                self.handle_waf(target)?;
            } else if e.downcast_ref::<SessionExpired>().is_some() {
                eprintln!("{target}: session expirée, renouvellement...");
                self.handle_renew(target)?;
            } else if let Some(t) = e.downcast_ref::<Throttled>() {
                self.stats.throttled += 1;
                throttled += 1;
                let wait = self.throttle.on_throttled(t.retry_after);
                if throttled > MAX_THROTTLED {
                    eprintln!("{target}: abandon après {MAX_THROTTLED} réponses 429/503");
                    return Ok(None);
                }
                eprintln!(
                    "{target}: {t}, attente {}s, délai → {:.2}s",
                    wait.as_secs(),
                    self.throttle.delay
                );
                sleep_interruptible(wait)?;
            } else {
                self.stats.errors += 1;
                errors += 1;
                self.throttle.on_error();
                if errors > self.opts.max_retries {
                    eprintln!("{target}: abandon après {} essais ({e})", errors - 1);
                    return Ok(None);
                }
                let backoff = Duration::from_secs((1u64 << errors.min(7)).min(120));
                let kind = if e.downcast_ref::<UnexpectedResponse>().is_some() {
                    "réponse anormale"
                } else {
                    "erreur"
                };
                eprintln!(
                    "{target}: {kind} {e:#} (essai {errors}, attente {}s, délai → {:.2}s)",
                    backoff.as_secs(),
                    self.throttle.delay
                );
                sleep_interruptible(backoff)?;
            }
        }
    }

    fn handle_renew(&mut self, target: &Indicatif) -> Result<()> {
        self.consecutive_renews += 1;
        if self.consecutive_renews > MAX_CONSECUTIVE_RENEWS {
            anyhow::bail!(
                "{target}: {MAX_CONSECUTIVE_RENEWS} renouvellements consécutifs ont échoué, arrêt"
            );
        }
        let fresh = renew::renew(self.session).context("renew session")?;
        state::save_session(self.session_path, &fresh)?;
        eprintln!("session renouvelée (p_instance={})", fresh.p_instance);
        *self.session = fresh;
        self.stats.renews += 1;
        Ok(())
    }

    /// Cooldown progressif : `waf_cooldown`, ×2 à chaque WAF consécutif (max 4 h).
    /// Après le cooldown, la session est renouvelée (le WAF l'invalide souvent).
    fn handle_waf(&mut self, target: &Indicatif) -> Result<()> {
        if self.opts.waf_cooldown <= 0.0 {
            anyhow::bail!("{}", waf_abort_message(target));
        }
        self.consecutive_waf += 1;
        if self.consecutive_waf > MAX_CONSECUTIVE_WAF {
            anyhow::bail!(
                "{}\n\n  ({MAX_CONSECUTIVE_WAF} cooldowns WAF consécutifs sans succès)",
                waf_abort_message(target)
            );
        }
        let factor = f64::from(1u32 << (self.consecutive_waf - 1));
        let cooldown =
            Duration::from_secs_f64(self.opts.waf_cooldown * factor).min(MAX_WAF_COOLDOWN);
        eprintln!(
            "{target}: WAF ({}/{MAX_CONSECUTIVE_WAF}), cooldown {}s ; délai → {:.2}s, plancher → {:.2}s",
            self.consecutive_waf,
            cooldown.as_secs(),
            self.throttle.delay,
            self.throttle.floor,
        );
        sleep_interruptible(cooldown)?;
        if let Err(e) = self.handle_renew(target) {
            eprintln!("{target}: renew après WAF échoué ({e:#}), on réessaie quand même");
        }
        Ok(())
    }
}

fn waf_abort_message(target: &Indicatif) -> String {
    format!(
        "{target}: WAF détecté\n\nConseils :\n  1. Ouvre https://teleservice-amateurs.anfr.fr/teleservices/f?p=2003:312 dans un onglet privé\n  2. Si la page charge → c'est notre profil de requête, pas l'IP\n  3. Si elle est rejetée → IP en cool-down, attends 30+ min\n  4. Relance la même commande : le crawl reprend où il s'était arrêté\n  5. Ou utilise --waf-cooldown <secondes> pour attendre et réessayer automatiquement"
    )
}
