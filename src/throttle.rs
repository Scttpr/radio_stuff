//! Limiteur de débit adaptatif piloté par les réponses du serveur.
//!
//! Principe (AIMD, comme TCP) :
//! - réponses saines → on accélère doucement (×0.9 tous les `SPEEDUP_EVERY` succès) ;
//! - erreur réseau / 5xx / réponse anormale → on ralentit (×2) ;
//! - 429/503 → on respecte `Retry-After` puis on ralentit ;
//! - latence qui explose (> 3× la moyenne) → on ralentit (×1.5) avant l'erreur ;
//! - rejet WAF → on ralentit fort et on relève un **plancher appris** : on ne
//!   réaccélérera plus jamais jusqu'au rythme qui a déclenché le WAF.
//!
//! L'état (délai courant + plancher) est sérialisable pour reprendre au bon
//! rythme d'une exécution à l'autre.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const SPEEDUP_EVERY: u32 = 25;
const SPEEDUP_FACTOR: f64 = 0.9;
const ERROR_FACTOR: f64 = 2.0;
const SLOW_FACTOR: f64 = 1.5;
const WAF_FACTOR: f64 = 3.0;
/// Marge appliquée au délai qui a déclenché un WAF pour fixer le plancher.
const WAF_FLOOR_MARGIN: f64 = 1.5;
const LATENCY_ALPHA: f64 = 0.2;
const SLOW_RATIO: f64 = 3.0;
/// En dessous, une latence n'est jamais jugée « lente » (bruit réseau).
const SLOW_MIN_SECS: f64 = 2.0;
const JITTER: f64 = 0.2;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Throttle {
    /// Délai courant entre deux requêtes (s).
    pub delay: f64,
    /// Plancher appris (s) : relevé à chaque rejet WAF, jamais abaissé.
    pub floor: f64,
    /// Bornes fixées par l'utilisateur (non persistées).
    #[serde(skip)]
    min: f64,
    #[serde(skip)]
    max: f64,
    #[serde(skip)]
    streak: u32,
    #[serde(skip)]
    latency: Option<f64>,
}

impl Throttle {
    pub fn new(initial: f64, min: f64, max: f64) -> Self {
        let min = min.max(0.0);
        let max = max.max(min);
        Self {
            delay: initial.clamp(min, max),
            floor: min,
            min,
            max,
            streak: 0,
            latency: None,
        }
    }

    /// Reprend un état sauvegardé en le recalant sur les bornes courantes.
    #[must_use]
    pub fn resume(mut self, saved: &Throttle) -> Self {
        self.floor = saved.floor.clamp(self.min, self.max);
        self.delay = saved.delay.clamp(self.floor, self.max);
        self
    }

    fn lower_bound(&self) -> f64 {
        self.floor.max(self.min)
    }

    fn set(&mut self, d: f64) {
        self.delay = d.clamp(self.lower_bound(), self.max);
    }

    /// Délai à attendre avant la prochaine requête, avec ±20 % de gigue pour ne
    /// pas présenter un rythme parfaitement régulier.
    pub fn next_wait(&self) -> Duration {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let r = f64::from(nanos % 10_000) / 10_000.0; // [0, 1)
        let factor = 1.0 + JITTER * (2.0 * r - 1.0);
        Duration::from_secs_f64((self.delay * factor).max(0.0))
    }

    pub fn on_success(&mut self, latency_secs: f64) {
        let slow = self
            .latency
            .is_some_and(|avg| latency_secs > SLOW_RATIO * avg && latency_secs > SLOW_MIN_SECS);
        self.latency = Some(match self.latency {
            Some(avg) => avg + LATENCY_ALPHA * (latency_secs - avg),
            None => latency_secs,
        });
        if slow {
            self.streak = 0;
            self.set(self.delay * SLOW_FACTOR);
            return;
        }
        self.streak += 1;
        if self.streak >= SPEEDUP_EVERY {
            self.streak = 0;
            self.set(self.delay * SPEEDUP_FACTOR);
        }
    }

    pub fn on_error(&mut self) {
        self.streak = 0;
        self.set(self.delay * ERROR_FACTOR);
    }

    /// 429 / 503 : ralentit et renvoie l'attente supplémentaire à observer.
    pub fn on_throttled(&mut self, retry_after: Option<Duration>) -> Duration {
        self.on_error();
        retry_after
            .unwrap_or_else(|| Duration::from_secs_f64(self.delay * 5.0))
            .min(Duration::from_secs(3600))
    }

    pub fn on_waf(&mut self) {
        self.streak = 0;
        let triggered_at = self.delay;
        self.floor = (triggered_at * WAF_FLOOR_MARGIN).clamp(self.floor, self.max);
        self.set((triggered_at * WAF_FACTOR).max(self.floor));
    }

    pub fn latency(&self) -> Option<f64> {
        self.latency
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn speeds_up_after_streak_but_not_below_min() {
        let mut t = Throttle::new(1.0, 0.5, 60.0);
        for _ in 0..SPEEDUP_EVERY {
            t.on_success(0.3);
        }
        assert!(approx(t.delay, 0.9));
        for _ in 0..(SPEEDUP_EVERY * 50) {
            t.on_success(0.3);
        }
        assert!(approx(t.delay, 0.5));
    }

    #[test]
    fn error_doubles_and_caps_at_max() {
        let mut t = Throttle::new(1.0, 0.5, 5.0);
        t.on_error();
        assert!(approx(t.delay, 2.0));
        t.on_error();
        t.on_error();
        assert!(approx(t.delay, 5.0));
    }

    #[test]
    fn slow_response_backs_off() {
        let mut t = Throttle::new(1.0, 0.5, 60.0);
        for _ in 0..5 {
            t.on_success(0.5);
        }
        t.on_success(5.0);
        assert!(approx(t.delay, 1.5));
    }

    #[test]
    fn waf_raises_permanent_floor() {
        let mut t = Throttle::new(1.0, 0.5, 60.0);
        t.on_waf();
        assert!(approx(t.floor, 1.5));
        assert!(approx(t.delay, 3.0));
        for _ in 0..(SPEEDUP_EVERY * 100) {
            t.on_success(0.3);
        }
        assert!(approx(t.delay, 1.5), "ne repasse pas sous le plancher");
    }

    #[test]
    fn throttled_honours_retry_after() {
        let mut t = Throttle::new(1.0, 0.5, 60.0);
        let w = t.on_throttled(Some(Duration::from_secs(42)));
        assert_eq!(w, Duration::from_secs(42));
        assert!(approx(t.delay, 2.0));
    }

    #[test]
    fn resume_keeps_learned_floor() {
        let mut a = Throttle::new(1.0, 0.5, 60.0);
        a.on_waf();
        let json = serde_json::to_string(&a).unwrap();
        let saved: Throttle = serde_json::from_str(&json).unwrap();
        let b = Throttle::new(1.0, 0.5, 60.0).resume(&saved);
        assert!(approx(b.floor, 1.5));
        assert!(approx(b.delay, 3.0));
    }

    #[test]
    fn jitter_stays_within_bounds() {
        let t = Throttle::new(1.0, 0.5, 60.0);
        let w = t.next_wait().as_secs_f64();
        assert!((0.8..=1.2).contains(&w));
    }
}
