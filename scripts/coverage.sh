#!/usr/bin/env bash
# Compare les données scrapées à une liste de référence d'indicatifs
# (CSV avec l'indicatif en 1re colonne, ou un indicatif par ligne).
#
# Affiche la couverture par préfixe (outre-mer en tête) et écrit la liste des
# indicatifs de référence absents de data/indicatifs.json, à repasser avec :
#     anfr_scrape --from-list data/a_verifier.txt --recheck
#
# Usage : scripts/coverage.sh [reference] [records] [vides] [sortie]
set -euo pipefail

ref="${1:-data/reference.csv}"
records="${2:-data/indicatifs.json}"
vides="${3:-data/indicatifs_vides.json}"
out="${4:-data/a_verifier.txt}"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# Normalise : 1re colonne, sans CR/espaces, majuscules, format indicatif simple
# (lettres+chiffre+lettres ; les F-xxxxx SWL, /P, etc. sont écartés).
tr -d '\r' < "$ref" | cut -d, -f1 | tr -d ' \t"' | tr '[:lower:]' '[:upper:]' \
  | grep -E '^[A-Z]{1,2}[0-9][A-Z]{1,4}$' | sort -u > "$tmp/ref"
jq -r '.[].indicatif' "$records" | sort -u > "$tmp/have"
jq -r 'keys[]' "$vides" | sort -u > "$tmp/vides"

comm -23 "$tmp/ref" "$tmp/have" > "$tmp/missing"
comm -12 "$tmp/missing" "$tmp/vides" > "$tmp/missing_vide"
comm -23 "$tmp/missing" "$tmp/vides" > "$tmp/missing_never"
cp "$tmp/missing" "$out"

prefix() { grep -oE '^[A-Z]+[0-9]' | sort | uniq -c | awk '{print $2, $1}'; }
prefix < "$tmp/ref" > "$tmp/p_ref"
comm -12 "$tmp/ref" "$tmp/have" | prefix > "$tmp/p_have"
comm -13 "$tmp/ref" "$tmp/have" | prefix > "$tmp/p_extra"
prefix < "$tmp/missing_vide" > "$tmp/p_vide"
prefix < "$tmp/missing_never" > "$tmp/p_never"

# Outre-mer : FG FM FY FR FH FK FO FP FW FJ FS FT (+ TK Corse, à part)
is_om='^F[GMYRHKOPWJST][0-9]$'

printf '%-7s %6s %7s %7s %9s %7s %9s\n' préfixe réf trouvés couv% "absents*" jamais "+hors-réf"
join -a1 -e0 -o 0,1.2,2.2 "$tmp/p_ref" "$tmp/p_have" \
  | join -a1 -e0 -o 0,1.2,1.3,2.2 - "$tmp/p_vide" \
  | join -a1 -e0 -o 0,1.2,1.3,1.4,2.2 - "$tmp/p_never" \
  | join -a1 -e0 -o 0,1.2,1.3,1.4,1.5,2.2 - "$tmp/p_extra" \
  | awk -v om="$is_om" '{
      tag = ($1 ~ om) ? "0" : "1"
      printf "%s %-7s %6d %7d %6.1f%% %9d %7d %9d\n", tag, $1, $2, $3, ($2 ? 100*$3/$2 : 0), $4, $5, $6
    }' \
  | sort -k1,1 -k2,2 | cut -d' ' -f2-

echo
echo "réf: $(wc -l < "$tmp/ref")  présents: $(comm -12 "$tmp/ref" "$tmp/have" | wc -l)" \
     " absents (déjà interrogés, vides): $(wc -l < "$tmp/missing_vide")" \
     " jamais interrogés: $(wc -l < "$tmp/missing_never")"
echo "hors référence (nouveaux depuis la liste) : $(comm -13 "$tmp/ref" "$tmp/have" | wc -l)"
echo "* absents = interrogés mais non listés par l'ANFR (licence expirée, liste rouge…)"
echo "$(wc -l < "$out") indicatifs à revérifier -> $out"
