#!/usr/bin/env bash
set -euo pipefail
[ "$#" -ge 2 ] || { echo "usage: update-mr.sh <number> <file> [--branch <branch>]" >&2; exit 1; }
iid="$1"; desc="$2"; shift 2; BR=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --branch) [ "$#" -ge 2 ] || { echo "STOPPED: --branch requires a value" >&2; exit 1; }; BR=$2; shift 2 ;;
    *) echo "STOPPED: unknown argument: $1" >&2; exit 1 ;;
  esac
done
. "$(dirname "${BASH_SOURCE[0]}")/github-api.sh" || exit 1
GITHUB_ERROR_PREFIX='STOPPED:'
BODY=$(github_mr_body "$BR" "$desc") || exit $?
. "$TOOLS/github-token.sh" || exit 1
DATA=$(python3 -c 'import json,sys; print(json.dumps({"body": sys.argv[1]}))' "$BODY")
github_call PATCH 'update MR' "$P/pulls/$iid" -H 'Content-Type: application/json' --data-binary "$DATA" || { [ $? -eq 9 ] || echo "$GH_ERROR: $GH_MESSAGE" >&2; exit 9; }
echo "update #$iid $GH_HTTP"
