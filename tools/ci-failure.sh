#!/usr/bin/env bash
set -u
. "$(dirname "${BASH_SOURCE[0]}")/github-api.sh" || exit 1
. "$TOOLS/github-token.sh" || exit 1
GITHUB_ERROR_PREFIX='STOPPED:'
github_get 'list failed run jobs' "$P/actions/runs/$1/jobs?filter=latest&per_page=100" || exit 9
JOBS=$(printf '%s' "$GH_BODY" | python3 -c 'import json,sys
try:
 jobs=json.load(sys.stdin)["jobs"]
 for j in jobs: print(j["id"],j["name"],j.get("conclusion") or j["status"],sep="\t")
except (ValueError,TypeError,KeyError): sys.exit(1)') || { echo "STOPPED: GitHub HTTP $GH_HTTP during list failed run jobs (unreadable JSON)" >&2; exit 9; }
printf '%s\n' "$JOBS" | tr '\t' ' ' >&2
while read -r -u 3 J; do
  [ -n "$J" ] || continue
  echo "=== job $J"
  LOG=$(job_log "$J") || exit 9
  printf '%s\n' "$LOG" | awk '
    /panicked at|assertion/ { print; ctx=3; next }
    /error|FAILED|failed|panicked|test result|warning:|Diff in|^-|^\+|FAIL |SIGSEGV |SIGABRT |TIMEOUT |LEAK-FAIL |TRY [0-9]+ |left:|right:/ { print; if (ctx>0) ctx--; next }
    ctx>0 { print; ctx-- }' | tail -"${2:-120}"
done 3< <(printf '%s\n' "$JOBS" | awk -F '\t' '$3=="failure" || $3=="timed_out"{print $1}')
