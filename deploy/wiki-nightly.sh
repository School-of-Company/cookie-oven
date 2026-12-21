#!/usr/bin/env bash
# Nightly wiki update (#26, #84): small runs, batch priority, its own daily credit cap.
# Each run commits its notes, so a quota stop loses at most one small run.
# cron (02:00 KST): 0 17 * * * /opt/cookie/src/deploy/wiki-nightly.sh >> /opt/cookie/data/wiki-nightly.log 2>&1
set -uo pipefail
cd /opt/cookie
# Only the LLM settings from .env; the wiki run never sees the bot tokens.
export $(grep -E '^LLM_(API_KEY|BASE_URL|LOCK_DIR)=' .env | xargs)
export LLM_PRIORITY=batch
export LLM_DATABASE_PATH=/opt/cookie/data/llm-budget.db
export LLM_USER_DAILY_CALL_LIMIT=200
# Wiki share of the 10,000 daily credits; people keep the rest.
export LLM_DAILY_CREDIT_LIMIT=${WIKI_DAILY_CREDITS:-3000}
# Big groups need long answers: at 4096 tokens they were cut off and failed (#26).
export LLM_WIKI_MAX_TOKENS=${WIKI_MAX_TOKENS:-8192}
export DATABASE_PATH=/opt/cookie/data/cookie.db

WIKI=/opt/cookie/wiki
RUNS=${WIKI_RUNS:-6}
PER_RUN=${WIKI_PER_RUN:-30}
# Only records from this date on (KST). seq order is not time order (repos were imported one
# by one), so a date filter is how recent work gets into the wiki first. Older ones are skipped.
SINCE=${WIKI_SINCE:-2026-11-01}
IN=/opt/cookie/data/wiki-input/nightly.jsonl

for i in $(seq 1 "$RUNS"); do
  after=$(cat "$WIKI/.llm-wiki/last_seq" 2>/dev/null || echo 0)
  bin/cookie-export --after "$after" --since "$SINCE" --limit "$PER_RUN" > "$IN" 2> "$IN.trailer" || { echo "$(date -u +%FT%TZ) export failed"; exit 2; }
  rows=$(wc -l < "$IN")
  echo "$(date -u +%FT%TZ) run $i after=$after rows=$rows"
  [ "$rows" -eq 0 ] && break
  bin/llm-wiki run --wiki "$WIKI" --input "$IN" --limit "$PER_RUN"
  code=$?
  echo "$(date -u +%FT%TZ) run $i exit=$code"
  [ "$code" -ne 0 ] && break
done
