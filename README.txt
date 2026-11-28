anfr_annuaire
=============

Scraper de l'annuaire des radioamateurs ANFR + outils de visualisation.


Architecture
------------

    anfr_scrape  ──► data/indicatifs.json       ┐
                     data/indicatifs_vides.json ┤
                                                ├──► anfr_stats ──► dist/stats.html
                                                ┘
                     data/indicatifs.json       ─┐
                     data/cp_geo.json (cache)   ─┴──► anfr_map  ──► dist/map.html

Trois binaires Cargo, deux dossiers de données :

    src/             code Rust
      main.rs        anfr_scrape — scraper ANFR (lit l'annuaire APEX)
      bin/map.rs     anfr_map    — rend une carte Leaflet par code postal
      bin/stats.rs   anfr_stats  — rend un dashboard de statistiques
      bin/*.html     templates HTML inlinés via include_str!

    data/            entrées et état (scraping, cache, session)
      session.json                 état APEX (cookie + tokens), à bootstrapper
      indicatifs.json              records scrapés (sortie scraper, entrée map/stats)
      indicatifs_vides.json        indicatifs sans titulaire, avec date de check
      cp_geo.json                  cache code postal → (commune, lat, lon)

    dist/            sorties HTML (publiables sur GitHub Pages)
      map.html
      stats.html


Build
-----
    cargo build --release

Produit les trois binaires dans target/release/ :
    anfr_scrape, anfr_map, anfr_stats


Bootstrap session (anfr_scrape)
-------------------------------
Méthode rapide : dans l'onglet Réseau, clic droit sur la requête POST vers
wwv_flow.ajax (faite après une recherche) → Copier → Copier comme cURL,
puis :
    wl-paste | scripts/session_from_curl.sh     (ou xclip -o -selection clipboard)
Le script extrait les 7 champs ci-dessous et sauvegarde l'ancien fichier en .bak.

Méthode manuelle :
1. Ouvre https://teleservice-amateurs.anfr.fr/teleservices/f?p=2003:312 dans un navigateur.
2. Fais une recherche pour initialiser la région du rapport.
3. Copie les valeurs depuis l'onglet Réseau (requête vers wwv_flow.ajax)
   dans data/session.json :

    {
      "p_instance":  "<depuis l'URL p_context=2003:312:XXX>",
      "p_request":   "PLUGIN=<ajaxIdentifier>",
      "x01":         "<worksheet_id>",
      "x02":         "<report_id>",
      "protected":   "<pPageItemsProtected>",
      "salt":        "<pSalt>",
      "cookie":      "<entête Cookie complet>"
    }

Une fois la première session initialisée, le scraper sait la renouveler tout
seul (--renew, et auto-renew quand la session expire en cours de scrape).


anfr_scrape — usage
-------------------
    ./target/release/anfr_scrape [FLAGS]

Principaux flags :
    --start <IND>          indicatif de départ                    [F4AAA]
    --end <IND>            indicatif de fin (inclus)              [F4ZZZ]
    --delay <SEC>          délai initial (ajusté automatiquement)  [1.0]
    --min-delay / --max-delay <SEC>  bornes du délai adaptatif   [0.5 / 120]
    --renew                renouvelle data/session.json au démarrage
    --waf-cooldown <SEC>   attente après rejet WAF, sinon arrêt   [0]
    --pause-every <N>      pause longue tous les N indicatifs     [500]
    --pause-duration <SEC> durée de la pause longue               [60]
    --max-retries <N>      essais max par indicatif               [6]
    --session <PATH>       fichier de session              [data/session.json]
    --output <PATH>        fichier de sortie               [data/indicatifs.json]
    --vides <PATH>         fichier indicatifs vides  [data/indicatifs_vides.json]
    --update-validate      ré-interroge les records réels existants (validation)
    --update-discover      ré-interroge les indicatifs vides connus (redécouverte)
    --older-than <N>       en mode update, ne traite que les entrées non vérifiées depuis N jours
    --crawl [P1,P2]        rafraîchissement complet (défaut F,T) : couvre toutes
                           les séries, y compris outre-mer (FG/FM/FR/FK/FO/…) et TK
    --from-list <PATH>     interroge les indicatifs d'un fichier (un par ligne)
    --recheck              avec --from-list : ré-interroge aussi les vides connus
    --restart              avec --crawl : abandonne l'état de reprise
    --probe <PREFIXE>      diagnostic : 1 requête, rien n'est modifié

    --help                 voir tous les flags

Interprétation d'une réponse (tous modes) : l'ANFR filtre par préfixe, donc
« F1BX » renvoie aussi F1BXA, F1BXB… Toutes les lignes reçues sont fusionnées ;
la cible est « présente » si elle y figure, « absente » (→ vides) si la réponse
est complète sans elle, et « indéterminée » (rien n'est modifié) si la réponse
est tronquée à 50 lignes. Les fichiers JSON sont écrits de façon atomique
(.tmp + rename) : un Ctrl-C ne peut pas les corrompre.

Exemples :
    Reprise normale :
        ./target/release/anfr_scrape

    Renouveler la session puis scraper avec retry WAF de 30 min :
        ./target/release/anfr_scrape --renew --waf-cooldown 1800

    Plage restreinte :
        ./target/release/anfr_scrape --start F4IMA --end F4IMZ

    Tout découvrir (métropole + outre-mer + Corse) :
        ./target/release/anfr_scrape --renew --waf-cooldown 1800 --crawl F,T

    Revérifier les indicatifs de la liste de référence absents des données :
        scripts/coverage.sh
        ./target/release/anfr_scrape --from-list data/a_verifier.txt --recheck


Mise à jour complète — scripts/update.sh
----------------------------------------
    scripts/update.sh                  # rafraîchit toute la base puis les sorties
    SKIP_SCRAPE=1 scripts/update.sh    # régénère seulement dist/ et les exports

Étapes : build release → sauvegarde horodatée dans data/backup/ (une par
crawl) → anfr_scrape --crawl F,T → anfr_stats → anfr_map → exports CSV →
rapport de couverture (si data/reference.csv existe).
Variables : CRAWL, DELAY, WAF_COOLDOWN.

Interrompu (Ctrl-C, WAF, défi anti-bot, coupure) ? Relancer la même commande :
le crawl reprend depuis data/crawl_state.json.


Rafraîchissement complet — anfr_scrape --crawl
----------------------------------------------
--crawl sans argument = --crawl F,T : toutes les séries F0–F9 (indicatifs à
2, 3 ou 4 lettres), outre-mer (FG/FM/FY/FR/FH/FK/FO/FP/FW/FJ/FS/FT) et TK.
~7 000 requêtes au lieu de 17 576 par chiffre en énumération exhaustive.

1. Exploration : chaque préfixe est interrogé ; une réponse pleine (50 lignes,
   donc peut-être tronquée) déclenche la descente préfixe + 1 caractère. Toute
   feuille non tronquée contient tous les indicatifs de son préfixe : à la fin,
   tout indicatif listé par l'ANFR a été vu. Les records vus sont mis à jour
   (last_checked) et retirés des vides.
2. Vérification : les records connus mais non vus sont ré-interrogés un par un
   avant d'être déplacés vers les vides. Garde-fou : si plus de 10 % (min 200)
   sont « non vus », rien n'est supprimé (liste dans data/crawl_non_vus.txt).
3. Préfixes en échec réseau : retentés en fin de file (3 fois), puis conservés
   dans l'état pour la prochaine exécution ; leurs records ne sont jamais
   supprimés.

--restart abandonne un crawl en cours et repart de zéro.


Débit adaptatif
---------------
Le délai entre requêtes part de --delay et s'ajuste aux réponses :
- 25 réponses saines d'affilée → ×0.9 (jamais sous --min-delay ni le plancher) ;
- erreur réseau / 5xx / réponse anormale → ×2 (max --max-delay) ;
- latence > 3× la moyenne (et > 2 s) → ×1.5, avant que le serveur ne cède ;
- 429/503 → attente Retry-After (ou 5× le délai) puis ×2 ;
- WAF → cooldown --waf-cooldown, doublé à chaque WAF consécutif (max 4 h),
  délai ×3 et plancher appris = 1.5× le délai qui a déclenché le WAF.
Gigue ±20 %. Le délai et le plancher sont sauvés dans data/throttle.json et
repris au lancement suivant (supprimer le fichier pour réinitialiser).


Défi anti-bot (F5 « TSPD »)
---------------------------
L'ANFR peut répondre par une page de défi JavaScript au lieu des résultats.
Le scraper la détecte, ne l'interprète jamais comme « aucun résultat », et
s'arrête proprement (état sauvegardé). Il faut alors refaire le bootstrap de
session depuis un navigateur (section « Bootstrap session », entête Cookie
complet), puis relancer. Diagnostic sans rien modifier :
    ./target/release/anfr_scrape --probe F2


Couverture — scripts/coverage.sh
--------------------------------
Compare data/indicatifs.json à une liste de référence (data/reference.csv :
CSV avec l'indicatif en 1re colonne, ex. l'export ANFR 2025). Affiche par
préfixe (outre-mer en tête) : trouvés, absents (interrogés mais non listés),
jamais interrogés, et records hors référence. Écrit data/a_verifier.txt.


anfr_map — usage
----------------
Génère une carte Leaflet (HTML autonome) des opérateurs par code postal.
Géocode via https://geo.api.gouv.fr/communes en utilisant data/cp_geo.json
comme cache persistant. Si le CP est inconnu (CP de BP/CEDEX, fréquents en
outre-mer : 98713 Papeete, 98846 Nouméa…), repli sur une recherche par nom de
commune dans le département. Les CP 99999 (étranger) sont ignorés.

    ./target/release/anfr_map [FLAGS]

    --input <PATH>     fichier source                  [data/indicatifs.json]
    --output <PATH>    fichier HTML de sortie          [dist/map.html]
    --cache <PATH>     cache CP → coordonnées          [data/cp_geo.json]
    --delay-ms <N>     délai entre appels géo (ms)     [50]


anfr_stats — usage
------------------
Génère un dashboard HTML autonome : répartition par classe d'indicatif (FX),
par région, par département, top communes, top prénoms, et estimation du
nombre de femmes (par liste de prénoms français usuels).

    ./target/release/anfr_stats [FLAGS]

    --input <PATH>     fichier des opérateurs   [data/indicatifs.json]
    --output <PATH>    fichier HTML de sortie   [dist/stats.html]


Déploiement GitHub Pages
------------------------
- L'action .github/workflows/pages.yml déploie dist/ vers GitHub Pages à
  chaque push sur main qui touche dist/ (ou via workflow_dispatch).
- Prérequis côté repo : Settings → Pages → Source = "GitHub Actions".
- Le scraper et les données restent locaux (data/ est gitignored — PII et
  session). Workflow type :
    1. localement : scripts/update.sh  (scrape + dist/)
    2. git add dist/ && git commit && git push
    3. l'action publie automatiquement
- .github/workflows/ci.yml lance fmt, clippy (-D warnings) et les tests à
  chaque push touchant src/ ou Cargo.*.


Comportement du scraper face aux erreurs
----------------------------------------
- Erreur réseau / 5xx / réponse anormale : retry avec backoff exponentiel
  (jusqu'à --max-retries), puis abandon de la cible (rien n'est conclu).
- 429/503 : Retry-After respecté (jusqu'à 10 fois par cible).
- Session APEX expirée : auto-renew (jusqu'à 3 renew consécutifs).
- WAF (rejet) : arrêt immédiat par défaut, ou cooldown progressif puis renew et
  retry (jusqu'à 5 cooldowns consécutifs).
- Défi anti-bot : arrêt propre, session navigateur à refaire.
- Ctrl-C : fin de la requête en cours, sauvegarde, état de reprise (2e Ctrl-C =
  sortie immédiate). Les JSON sont écrits atomiquement.


Sortie
------
- data/indicatifs.json : tableau JSON, trié par indicatif, champs
  indicatif/nom/prenom/adresse1/adresse2/localite/code_postal/last_checked.
- data/indicatifs_vides.json : carte indicatif → date du dernier check, pour
  ne pas ré-interroger les indicatifs absents lors d'une reprise.
- data/session.json : mis à jour à chaque renouvellement.
- dist/*.html : artefacts publiables (GitHub Pages, etc.).
