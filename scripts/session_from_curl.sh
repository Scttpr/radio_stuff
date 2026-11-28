#!/usr/bin/env bash
# Construit data/session.json à partir d'une requête copiée depuis le navigateur
# (DevTools → Réseau → requête « wwv_flow.ajax » → clic droit → Copier → Copier
# comme cURL). Fonctionne avec les formats Firefox et Chrome.
#
# Usage :
#   scripts/session_from_curl.sh < requete.txt
#   scripts/session_from_curl.sh            # puis coller, et Ctrl-D
#   wl-paste | scripts/session_from_curl.sh # ou xclip -o -selection clipboard
set -euo pipefail

out="${1:-data/session.json}"
curl_cmd="$(cat)"
# Recolle les lignes coupées par « \ » (et « ^ » des copies Windows)
flat="$(printf '%s' "$curl_cmd" | sed -e ':a;N;$!ba;s/\\\n/ /g' -e 's/\^//g')"

urldecode() { local s="${1//+/ }"; printf '%b' "${s//%/\\x}"; }

# Valeur entre quotes simples qui suit un motif
quoted_after() { grep -oP "$1"" *'\K[^']*" <<<"$flat" | head -1 || true; }

cookie="$(grep -oiP "(-H|--header) *'cookie: *\K[^']*" <<<"$flat" | head -1 || true)"
[[ -z $cookie ]] && cookie="$(quoted_after '(-b|--cookie)')"
data="$(quoted_after '(--data-raw|--data|-d|--data-binary)')"
p_instance="$(grep -oP 'p_context=2003:312:\K[0-9]+' <<<"$flat" | head -1 || true)"

field() {
  local kv
  kv="$(tr '&' '\n' <<<"$data" | grep -m1 "^$1=" || true)"
  urldecode "${kv#*=}"
}

[[ -z $p_instance ]] && p_instance="$(field p_instance)"
p_request="$(field p_request)"
x01="$(field x01)"
x02="$(field x02)"
p_json="$(field p_json)"

missing=()
for v in cookie p_instance p_request x01 x02 p_json; do
  [[ -z ${!v} ]] && missing+=("$v")
done
if ((${#missing[@]})); then
  echo "champs introuvables : ${missing[*]}" >&2
  echo "→ copie bien la requête POST vers wwv_flow.ajax faite APRÈS une recherche." >&2
  exit 1
fi
if [[ $cookie != *TS* ]]; then
  echo "attention : pas de cookie TS… (anti-bot) dans l'entête Cookie, le scraper risque d'être bloqué" >&2
fi

protected="$(jq -r '.pageItems.protected' <<<"$p_json")"
salt="$(jq -r '.salt' <<<"$p_json")"

backup=""
if [[ -f $out ]]; then cp "$out" "$out.bak"; backup=" (ancienne version : $out.bak)"; fi
jq -n --arg p_instance "$p_instance" --arg p_request "$p_request" \
      --arg x01 "$x01" --arg x02 "$x02" --arg protected "$protected" \
      --arg salt "$salt" --arg cookie "$cookie" \
  '{p_instance:$p_instance, p_request:$p_request, x01:$x01, x02:$x02,
    protected:$protected, salt:$salt, cookie:$cookie}' > "$out"
echo "session écrite dans $out, p_instance=$p_instance$backup"
