#!/usr/bin/env bash
# Pipeline complet : sauvegarde → rafraîchissement complet (crawl F,T) → sorties.
#
#   scripts/update.sh                 # rafraîchit toute la base (reprend si interrompu)
#   SKIP_SCRAPE=1 scripts/update.sh   # régénère seulement dist/ et les exports
#
# Variables : CRAWL (défaut "F,T"), DELAY (délai initial, défaut 1.0),
#             WAF_COOLDOWN (défaut 1800, doublé à chaque WAF consécutif).
# Le rythme s'ajuste seul (data/throttle.json) ; Ctrl-C = arrêt propre.
set -euo pipefail
cd "$(dirname "$0")/.."

CRAWL="${CRAWL:-F,T}"
DELAY="${DELAY:-1.0}"
WAF_COOLDOWN="${WAF_COOLDOWN:-1800}"

cargo build --release --quiet
bin=target/release

if [[ -z ${SKIP_SCRAPE:-} ]]; then
  # Une sauvegarde par crawl (pas à chaque reprise)
  if [[ ! -f data/crawl_state.json ]]; then
    stamp="$(date +%Y%m%d-%H%M%S)"
    mkdir -p data/backup
    for f in data/indicatifs.json data/indicatifs_vides.json; do
      if [[ -f $f ]]; then cp "$f" "data/backup/$(basename "$f" .json).$stamp.json"; fi
    done
  fi
  # Pas de --renew : le défi anti-bot bloque le renouvellement automatique ;
  # le scraper renouvelle seul si la session APEX expire et s'arrête proprement
  # s'il faut une session navigateur fraîche.
  "$bin/anfr_scrape" --delay "$DELAY" --waf-cooldown "$WAF_COOLDOWN" --crawl "$CRAWL"
fi

"$bin/anfr_stats"
"$bin/anfr_map"
scripts/export_csv.sh
scripts/export_departements.sh

if [[ -f data/reference.csv ]]; then
  scripts/coverage.sh
fi

echo
echo "Terminé. Vérifie dist/ puis : git add dist/ && git commit && git push"
