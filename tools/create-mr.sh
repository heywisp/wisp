#!/usr/bin/env bash
set -u
[ "$#" -eq 3 ] && [ -n "$1" ] || { echo 'usage: create-mr.sh <branch> <title> <file>' >&2; exit 1; }
BR=$1; TITLE=$2; DESC=$3
. "$(dirname "${BASH_SOURCE[0]}")/github-api.sh" || exit 1
GITHUB_ERROR_PREFIX='NOT OPENING:'
BODY=$(github_mr_body "$BR" "$DESC") || exit $?
. "$TOOLS/github-token.sh" || exit 1
DATA=$(python3 -c "import json,sys; print(json.dumps({'head':sys.argv[1],'base':'main','title':sys.argv[2],'body':sys.argv[3]}))" "$BR" "$TITLE" "$BODY") || exit 1
RC=0; github_call POST "create MR" "$P/pulls" -H "Content-Type: application/json" --data-binary "$DATA" || RC=$?
[ "$RC" -ne 9 ] || exit 9
if [ "$RC" -eq 0 ]; then
  NUMBER=$(printf '%s' "$GH_BODY" | field number); URL=$(printf '%s' "$GH_BODY" | field html_url)
  [[ "$NUMBER" =~ ^[0-9]+$ ]] && [ -n "$URL" ] && { printf '#%s %s\n' "$NUMBER" "$URL"; exit 0; }
fi
echo "NOT OPENING: GitHub HTTP $GH_HTTP during create MR: $GH_MESSAGE" >&2; exit 1
