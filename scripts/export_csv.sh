#!/usr/bin/env bash
set -euo pipefail

input="${1:-data/indicatifs.json}"
output="${2:-data/indicatifs.csv}"

jq -r '
  (.[0] | keys_unsorted) as $cols
  | $cols,
    (.[] | [.[$cols[]]])
  | @csv
' "$input" > "$output"

echo "$(($(wc -l < "$output") - 1)) lignes -> $output"
