#!/usr/bin/env bash
set -euo pipefail

input="${1:-data/indicatifs.json}"
output="${2:-data/departements.csv}"

jq -r '
  def departement:
    if .adresse1 == "LISTE ORANGE" then "00"
    elif (.code_postal[0:2] == "97" or .code_postal[0:2] == "98") then .code_postal[0:3]
    else .code_postal[0:2]
    end;
  ["indicatif","departement"],
  (.[] | [.indicatif, departement])
  | @csv
' "$input" > "$output"

echo "$(($(wc -l < "$output") - 1)) lignes -> $output"
