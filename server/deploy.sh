#!/usr/bin/env bash
# Deploy the netplay matchmaker to Cloudflare with nothing but curl.
# (Same recipe as wishlist/worker/deploy.sh.)
#
# One Worker + one Durable Object class ("Room", SQLite-backed so it works on
# the free plan). It lives at netplay.sambonius.net through a Workers custom
# domain (Cloudflare makes the DNS record itself).
#
#   CF_API_TOKEN   token with Workers Scripts: Edit, Zone: Read, DNS: Edit,
#                  Workers Routes: Edit (sambonius.net). If it's not set, the
#                  script reads the Windows user env var CLOUDFLARE_API_TOKEN.
#   CF_ACCOUNT_ID  defaults to Samuel's account.
#
# Usage:  ./server/deploy.sh

set -euo pipefail

if [ -z "${CF_API_TOKEN:-}" ]; then
  CF_API_TOKEN="${CLOUDFLARE_API_TOKEN:-}"
fi
if [ -z "$CF_API_TOKEN" ] && command -v powershell.exe >/dev/null 2>&1; then
  CF_API_TOKEN="$(powershell.exe -NoProfile -Command "[Environment]::GetEnvironmentVariable('CLOUDFLARE_API_TOKEN','User')" | tr -d '\r\n')"
fi
: "${CF_API_TOKEN:?set CF_API_TOKEN (or the CLOUDFLARE_API_TOKEN user env var)}"
CF_ACCOUNT_ID="${CF_ACCOUNT_ID:-17b1fb53214a57eeb8dc71db0acd6108}"

SCRIPT_NAME="${SCRIPT_NAME:-netplay}"
HOST="${HOST:-netplay.sambonius.net}"
ZONE="${ZONE:-sambonius.net}"
MIGRATION_TAG="v2"   # v1 = Room, v2 = Limits
API="https://api.cloudflare.com/client/v4"
ACC="$API/accounts/$CF_ACCOUNT_ID"
AUTH=(-H "Authorization: Bearer $CF_API_TOKEN")
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
win() { if command -v cygpath >/dev/null 2>&1; then cygpath -m "$1"; else printf '%s' "$1"; fi; }
field() { python -c "import sys,json;d=json.load(sys.stdin);print(eval(sys.argv[1]))" "$1"; }
say() { printf '  %s\n' "$*"; }

say "1/4  uploading the worker"
# Durable Objects need a one-time "migration" that creates the Room class.
# Only send it if the script doesn't already have it (sending it twice fails).
CUR_TAG="$(curl -sS "${AUTH[@]}" "$ACC/workers/scripts" |
  field "next((s.get('migration_tag') or '' for s in d.get('result') or [] if s['id']=='$SCRIPT_NAME'), '')")"
if [ "$CUR_TAG" = "$MIGRATION_TAG" ]; then
  MIGRATIONS=""
  say "     Room + Limits classes already set up"
elif [ "$CUR_TAG" = "v1" ]; then
  MIGRATIONS=",\"migrations\":{\"old_tag\":\"v1\",\"new_tag\":\"v2\",\"new_sqlite_classes\":[\"Limits\"]}"
  say "     adding the Limits class"
else
  MIGRATIONS=",\"migrations\":{\"new_tag\":\"v2\",\"steps\":[{\"new_sqlite_classes\":[\"Room\"]},{\"new_sqlite_classes\":[\"Limits\"]}]}"
  say "     creating the Room + Limits classes (first deploy)"
fi
METADATA="{\"main_module\":\"index.js\",\"compatibility_date\":\"2026-01-01\",\"bindings\":[
  {\"type\":\"durable_object_namespace\",\"name\":\"ROOMS\",\"class_name\":\"Room\"},
  {\"type\":\"durable_object_namespace\",\"name\":\"LIMITS\",\"class_name\":\"Limits\"}],
  \"keep_bindings\":[\"secret_text\"]$MIGRATIONS}"
UP="$(curl -sS "${AUTH[@]}" -X PUT "$ACC/workers/scripts/$SCRIPT_NAME" \
  -F "metadata=$METADATA;type=application/json" \
  -F "index.js=@$(win "$HERE/index.js");type=application/javascript+module")"
printf '%s' "$UP" | grep -qE '"success":[[:space:]]*true' || { echo "upload failed:"; echo "$UP"; exit 1; }

# TEST_KEY: a secret pass so test runs skip the 15-minute limit. It lives only
# in Cloudflare and in the NETPLAY_TEST_KEY user env var, never in this repo.
if [ -z "${NETPLAY_TEST_KEY:-}" ] && command -v powershell.exe >/dev/null 2>&1; then
  NETPLAY_TEST_KEY="$(powershell.exe -NoProfile -Command "[Environment]::GetEnvironmentVariable('NETPLAY_TEST_KEY','User')" | tr -d '\r\n')"
fi
if [ -n "${NETPLAY_TEST_KEY:-}" ]; then
  SEC="$(curl -sS "${AUTH[@]}" -H "content-type: application/json" -X PUT "$ACC/workers/scripts/$SCRIPT_NAME/secrets" \
    --data "{\"name\":\"TEST_KEY\",\"text\":\"$NETPLAY_TEST_KEY\",\"type\":\"secret_text\"}")"
  printf '%s' "$SEC" | grep -qE '"success":[[:space:]]*true' && say "     test pass set" || say "     (couldn't set the test pass)"
fi

say "2/4  finding the $ZONE zone"
ZONE_ID="$(curl -sS "${AUTH[@]}" "$API/zones?name=$ZONE" | field "d['result'][0]['id']")"

say "3/4  attaching $HOST"
DOM="$(curl -sS "${AUTH[@]}" -H "content-type: application/json" -X PUT "$ACC/workers/domains" \
  --data "{\"environment\":\"production\",\"hostname\":\"$HOST\",\"service\":\"$SCRIPT_NAME\",\"zone_id\":\"$ZONE_ID\"}")"
printf '%s' "$DOM" | grep -qE '"success":[[:space:]]*true' || { echo "custom domain failed:"; echo "$DOM"; exit 1; }

say "4/4  checking it answers"
for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
  if curl -sS "https://$HOST/health" 2>/dev/null | grep -q '"ok":true'; then
    say "     https://$HOST is up"
    exit 0
  fi
  sleep 5
done
echo "  (not answering yet - new domains can take a minute; try: curl https://$HOST/health)"
