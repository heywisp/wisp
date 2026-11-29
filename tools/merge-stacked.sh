#!/usr/bin/env bash
set -u
IID=$1; BR=$2
. "$(dirname "${BASH_SOURCE[0]}")/github-api.sh" || exit 1
cd "$MAIN" || exit 1
github_scrub_tokens 2>/dev/null || { echo "could not clear token overrides"; exit 1; }
GIT_SSH_COMMAND="$SSH_OPTIONS" git fetch -q origin main "$BR" || { echo 'NOT MERGING: git fetch failed (network or auth); wait a minute and rerun'; exit 7; }
CUR=$(git rev-parse "origin/$BR") || { echo "NOT MERGING: origin has no branch $BR"; exit 4; }
MARKED=$(git rev-parse --verify -q "refs/wisp/reviewed/$BR^{commit}") || { echo "NOT MERGING: no review is marked for $BR"; exit 5; }
W=$(mktemp -d) || exit 1
drop() { git worktree remove --force "$W" 2>/dev/null || rmdir "$W" 2>/dev/null; }
trap drop EXIT
git worktree add -q --detach "$W" "$MARKED" || exit 1
( cd "$W" && git rebase -q --onto origin/main "$MARKED^" ) || { echo "NOT MERGING: restack conflicted"; (cd "$W" && git rebase --abort); exit 7; }
NEW=$(git -C "$W" rev-parse HEAD)
OUT=$("$TOOLS/review-gate.sh" check "$BR" "$NEW" origin/main </dev/null) || { echo "NOT MERGING: $OUT"; exit 5; }
echo "restacked ${NEW:0:8} on $(git rev-parse --short=8 origin/main): $OUT"
PUSH=$(git push -q --force-with-lease="$BR:$CUR" origin "$NEW:refs/heads/$BR" 2>&1); RC=$?
[ -z "$PUSH" ] || printf '%s\n' "$PUSH" | grep -vi '^remote:' | head -3
[ "$RC" -eq 0 ] || { echo "NOT MERGING: the restack push did not go through"; exit 5; }
drop
sleep 10
"$TOOLS/merge-reviewed.sh" "$IID" "$BR"
