#!/usr/bin/env bash
set -u
[ "$#" -eq 1 ] && [[ "$1" =~ ^[0-9]+$ ]] || { echo 'usage: ci-retry.sh <run-id>'; exit 1; }
RUN=$1
. "$(dirname "${BASH_SOURCE[0]}")/github-api.sh" || exit 1
. "$TOOLS/github-token.sh" || exit 1
GITHUB_ERROR_PREFIX='STOPPED:'
github_get 'read original run attempt' "$P/actions/runs/$RUN" || exit 9
OLD=$(printf '%s' "$GH_BODY" | field run_attempt); STATUS=$(printf '%s' "$GH_BODY" | field status)
[[ "$OLD" =~ ^[0-9]+$ ]] && [ "$STATUS" = completed ] || { echo 'STOPPED: original run is not a completed attempt'; exit 1; }
BEFORE=$(github_test_jobs "$RUN" "$OLD"); RC=$?
[ "$RC" -ne 9 ] || exit 9
[ -n "$BEFORE" ] || { echo 'STOPPED: original attempt has no test jobs'; exit 1; }
RC=0; github_call POST 'retry CI run' "$P/actions/runs/$RUN/rerun" || RC=$?
[ "$RC" -ne 9 ] || exit 9
[ "$RC" -eq 0 ] || { echo "STOPPED: GitHub HTTP $GH_HTTP during retry CI run: $GH_MESSAGE" >&2; echo "run $RUN not-retried"; exit 1; }
for i in $(seq 1 120); do
  github_get 'read retried run attempt' "$P/actions/runs/$RUN" || exit 9
  ATTEMPT=$(printf '%s' "$GH_BODY" | field run_attempt); STATUS=$(printf '%s' "$GH_BODY" | field status)
  if [[ "$ATTEMPT" =~ ^[0-9]+$ ]] && [ "$ATTEMPT" -gt "$OLD" ] && [ "$STATUS" = completed ]; then
    S=$(printf '%s' "$GH_BODY" | field conclusion)
    JOBS=$(github_test_jobs "$RUN" "$ATTEMPT"); RC=$?
    [ "$RC" -ne 9 ] || exit 9
    [ "$(cut -f2 <<< "$BEFORE" | sort)" = "$(cut -f2 <<< "$JOBS" | sort)" ] && [ -z "$(comm -12 <(cut -f1 <<< "$BEFORE" | sort) <(cut -f1 <<< "$JOBS" | sort))" ] || { echo 'STOPPED: new attempt did not replace every test job'; exit 1; }
    while IFS=$'\t' read -r JOB NAME STATUS JS; do printf 'job %s %s (%s)\n' "$JOB" "$JS" "$NAME"; done <<< "$JOBS"
    echo "run $RUN attempt $ATTEMPT ${S:-unfinished}"
    [ "$RC" -eq 0 ] && [ "$S" = success ]; exit $?
  fi
  sleep 20
done
echo "run $RUN unfinished: no higher completed attempt"; exit 1
