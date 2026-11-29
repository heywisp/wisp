#!/usr/bin/env bash
set -u
IID=$1; BR=$2
SOAK=${SOAK:-1}; [[ $SOAK =~ ^[1-9][0-9]*$ ]] || { echo 'NOT MERGING: SOAK must be a whole number from 1'; exit 6; }
. "$(dirname "${BASH_SOURCE[0]}")/github-api.sh" || exit 1
cd "$MAIN" || exit 1
GIT_SSH_COMMAND="$SSH_OPTIONS" git fetch -q origin main "$BR" || { echo 'NOT MERGING: git fetch failed (network or auth); wait a minute and rerun'; exit 7; }
SHA=$(git rev-parse "origin/$BR") || { echo 'NOT MERGING: fetched branch is missing'; exit 4; }
TREE=$(git rev-parse "$SHA^{tree}") || { echo 'NOT MERGING: could not read the reviewed tree'; exit 3; }
MERGED_TREE=$(git merge-tree --write-tree origin/main "$SHA") && [ "$MERGED_TREE" = "$TREE" ] || { echo 'NOT MERGING: the squash would not keep the tested tree; restack with merge-stacked.sh'; exit 3; }
GATE=$("$TOOLS/review-gate.sh" check "$BR" "$SHA" origin/main </dev/null) || { echo "NOT MERGING: $GATE"; exit 5; }
echo "review: $GATE"
. "$TOOLS/github-token.sh" || exit 1
GITHUB_ERROR_PREFIX='NOT MERGING:'
API=$P/pulls/$IID
get() { github_get "$1" "$API" && MR=$GH_BODY; }
get 'read reviewed MR' || exit 9; TITLE=$(printf '%s' "$MR" | field title); NODE=$(printf '%s' "$MR" | field node_id)
echo "#$IID $TITLE | head ${SHA:0:8}"
[ "$(printf '%s' "$MR" | field head.sha)" = "$SHA" ] || { echo 'NOT MERGING: fetched branch != MR head'; exit 4; }
BASE=$(git rev-parse origin/main)
BODY=${SQUASH_MSG-}; OWN_BODY=
if [ -n "$BODY" ]; then OWN_BODY=1; BODY=$(printf '%s\n' "$BODY" | sed '1d' | sed '1{/^$/d;}')
elif [ "$(git rev-list --count "$BASE..$SHA")" = 1 ] && [ "$(git log -1 --format=%s "$SHA")" = "$TITLE" ]; then OWN_BODY=1; BODY=$(git log -1 --format=%b "$SHA"); fi
MAIN_WORKFLOWS=$(git ls-tree -r --name-only origin/main -- .github/workflows/) || exit 6
HEAD_WORKFLOWS=$(git ls-tree -r --name-only "$SHA" -- .github/workflows/) || exit 6
WORKFLOWS=$(printf '%s\n' "$MAIN_WORKFLOWS" "$HEAD_WORKFLOWS" | sed '/^$/d' | sort -u)
[ -n "$WORKFLOWS" ] || { echo 'NOT MERGING: no required workflows'; exit 6; }
DONE=; DEADLINE=$((SECONDS + 1800)); REPORT=
while [ "$SECONDS" -lt "$DEADLINE" ]; do
  github_get 'read head workflow runs' "$P/actions/runs?head_sha=$SHA&event=pull_request&per_page=100" || exit 9
  REPORT=$(printf '%s' "$GH_BODY" | python3 -c 'import json,sys
try:
 runs=json.load(sys.stdin)["workflow_runs"]
 for path in sys.argv[2].splitlines():
  matches=[r for r in runs if (r.get("path") or "").split("@",1)[0]==path and r.get("head_sha")==sys.argv[1] and r.get("event")=="pull_request"]
  r=max(matches,key=lambda r:(r.get("created_at",""),r["id"])) if matches else {}
  print(path,r.get("id",0),r.get("status") or "missing",r.get("conclusion") or "unfinished",sep="\t")
except (ValueError,TypeError,KeyError): sys.exit(1)' "$SHA" "$WORKFLOWS") || { echo 'NOT MERGING: unreadable workflow runs'; exit 6; }
  if ! printf '%s\n' "$REPORT" | awk -F '\t' '$3!="completed"{exit 1}'; then
    WAIT=$((DEADLINE - SECONDS)); [ "$WAIT" -gt 0 ] || break; [ "$WAIT" -le 30 ] || WAIT=30; sleep "$WAIT"; continue
  fi
  DONE=1; break
done
printf '%s\n' "$REPORT" | while IFS=$'\t' read -r PATHNAME RUN STATUS CONCLUSION; do echo "workflow $PATHNAME: run $RUN $STATUS $CONCLUSION"; done
[ -n "$DONE" ] && printf '%s\n' "$REPORT" | awk -F '\t' '$3!="completed" || $4!="success"{exit 1}' || { echo 'NOT MERGING: no finished passing pull_request run for every required workflow within 30 minutes'; exit 6; }
if ! github_get 'read main branch rules' "$P/rules/branches/main" 2>/dev/null || ! printf '%s' "$GH_BODY" | python3 -c 'import json,sys
rules=json.load(sys.stdin)
sys.exit(not (isinstance(rules,list) and any(isinstance(r,dict) and r.get("type")=="required_signatures" for r in rules)))' 2>/dev/null; then
  echo 'NOT MERGING: main does not require signed commits'; exit 6
fi
PIPE=$(printf '%s\n' "$REPORT" | awk -F '\t' '$1==".github/workflows/ci.yml"{print $2}')
if [[ $PIPE =~ ^[1-9][0-9]*$ ]]; then
  github_get 'read CI run attempt' "$P/actions/runs/$PIPE" || exit 9
  ATTEMPT=$(printf '%s' "$GH_BODY" | field run_attempt)
  [[ "$ATTEMPT" =~ ^[0-9]+$ ]] || { echo 'NOT MERGING: unreadable CI run attempt'; exit 6; }
fi
if [ "$SOAK" -gt 1 ]; then
  [[ $PIPE =~ ^[1-9][0-9]*$ ]] || { echo 'NOT MERGING: soak has no CI workflow run'; exit 6; }
  for k in $(seq 1 "$SOAK"); do
    if [ "$k" -gt 1 ]; then
      OUT=$("$TOOLS/ci-retry.sh" "$PIPE" 2>&1); CR=$?
      if [ "$CR" -ne 0 ]; then printf '%s\n' "$OUT" | sed 's/^/  /'; [ "$CR" -ne 9 ] || exit 9; echo "NOT MERGING: soak run $k did not succeed"; exit 6; fi
      ATTEMPT=$(sed -nE "s/^run $PIPE attempt ([0-9]+) success$/\\1/p" <<< "$OUT")
      [[ "$ATTEMPT" =~ ^[0-9]+$ ]] || { echo "NOT MERGING: soak run $k has no completed attempt"; exit 6; }
    fi
    JOBS=$(github_test_jobs "$PIPE" "$ATTEMPT"); RC=$?
    [ "$RC" -ne 9 ] || exit 9
    [ "$RC" -eq 0 ] || { echo "NOT MERGING: soak run $k has unfinished or failed test jobs"; exit 6; }
    while IFS=$'\t' read -r JOB NAME STATUS JS; do echo "soak run $k/$SOAK: test job $JOB ($NAME) $JS"; done <<< "$JOBS"
    FLAKES=$(github_report_flakes "$PIPE" "$ATTEMPT") || exit 9
    [ -z "$FLAKES" ] || printf '%s\n' "$FLAKES" | sed "s/^/  soak run $k: /"
  done
elif [[ $PIPE =~ ^[1-9][0-9]*$ ]]; then
  FLAKES=$(github_report_flakes "$PIPE" "$ATTEMPT") || exit 9
  [ -z "$FLAKES" ] || printf '%s\n' "$FLAKES" | sed 's/^/  ci flake: /'
fi
CLEAN=
for i in $(seq 1 12); do
  get 'read MR mergeability' || exit 9; STATE=$(printf '%s' "$MR" | field mergeable_state)
  [ "$STATE" != behind ] || { echo 'NOT MERGING: branch is behind; restack with merge-stacked.sh'; exit 3; }
  [ "$STATE" = clean ] && { CLEAN=1; break; }; sleep 10
done
[ -n "$CLEAN" ] || { echo 'NOT MERGED: GitHub mergeability is not clean within 2 minutes'; exit 8; }
AUTHOR=$(git config --local user.email 2>/dev/null) && [ -n "$AUTHOR" ] || { echo 'NOT MERGED: local commit identity is missing'; exit 12; }
GLOBAL_AUTHOR=$(git config --global user.email 2>/dev/null) && [ -n "$GLOBAL_AUTHOR" ] || { echo 'NOT MERGED: global commit identity is missing'; exit 12; }
[ "$AUTHOR" = "$GLOBAL_AUTHOR" ] || { echo 'NOT MERGED: local commit identity differs from the global one'; exit 12; }
IDENT_EMAIL=' <([^<>]+)> [0-9]+ [+-][0-9]{4}$'
for IDENT_KIND in GIT_AUTHOR_IDENT GIT_COMMITTER_IDENT; do
  IDENT=$(git var "$IDENT_KIND" 2>/dev/null) &&
    [[ $IDENT =~ $IDENT_EMAIL && ${BASH_REMATCH[1]} == "$AUTHOR" ]] ||
    { echo 'NOT MERGED: effective Git author or committer email differs or could not be read'; exit 12; }
done
ACCOUNT_API=${P%/repos/*}/user
github_get 'read signed-in account' "$ACCOUNT_API" 2>/dev/null || { echo 'NOT MERGED: could not read the signed-in account'; exit 9; }
if ! printf '%s\0%s' "$AUTHOR" "$GH_BODY" | python3 -c 'import json,sys
author,body=sys.stdin.read().split("\0",1)
d=json.loads(body); account,login=d["id"],d["login"]
sys.exit(not (type(account) is int and account > 0 and isinstance(login,str) and login and
              author == f"{account}+{login}@users.noreply.github.com"))' 2>/dev/null; then
  echo 'NOT MERGED: could not confirm the local commit identity is the account no-reply address'; exit 12
fi
echo 'commit identity: matches'
EMAILS_PER_PAGE=100
github_get 'read public account emails' "$ACCOUNT_API/public_emails?per_page=$EMAILS_PER_PAGE" 2>/dev/null || { echo 'NOT MERGED: could not read public account emails'; exit 9; }
if ! python3 -c 'import json,sys
emails=json.load(sys.stdin)
sys.exit(not (isinstance(emails,list) and len(emails) < int(sys.argv[1]) and all(
    type(e["primary"]) is bool and (not e["primary"] or e["visibility"] == "private") for e in emails
)))' "$EMAILS_PER_PAGE" 2>/dev/null <<< "$GH_BODY"; then
  echo 'NOT MERGED: the primary email is public or its visibility could not be read'; exit 12
fi
echo 'primary email public: no'
DATA=$(printf '%s\0' "$NODE" "$SHA" "$TITLE" "$BODY" "$OWN_BODY" | python3 -c 'import json,sys
node,head,title,body,own,_=sys.stdin.read().split("\0")
i={"pullRequestId":node,"mergeMethod":"SQUASH","expectedHeadOid":head,"commitHeadline":title}
if own: i["commitBody"]=body
print(json.dumps({"query":"mutation($input: MergePullRequestInput!) { mergePullRequest(input: $input) { pullRequest { merged mergeCommit { oid } } } }","variables":{"input":i}}))') || exit 8
CRC=0; github_call POST 'merge MR' "$GRAPHQL" --data-binary @- -H 'Content-Type: application/json' <<< "$DATA" || CRC=$?
[ "$CRC" -ne 9 ] || exit 9
GH_MESSAGE=${GH_MESSAGE//"$AUTHOR"/[commit identity]}
MST=$(printf '%s' "$GH_BODY" | field data.mergePullRequest.pullRequest.merged); ERRORS=$(printf '%s' "$GH_BODY" | field errors)
[ "$CRC" -eq 0 ] && [ "$MST" = True ] && [ -z "$ERRORS" ] || { echo "NOT MERGED: GitHub did not merge (HTTP $GH_HTTP): $GH_MESSAGE"; exit 8; }
MERGE_OID=$(printf '%s' "$GH_BODY" | field data.mergePullRequest.pullRequest.mergeCommit.oid)
[[ "$MERGE_OID" =~ ^[0-9a-f]{40}$ ]] || { echo "merged, but main's newest commit is not verified"; exit 11; }
echo "merge: merged ${MERGE_OID:0:8}"
SAME_TREE=differs; SAME_AUTHOR=differs
if ! GIT_SSH_COMMAND="$SSH_OPTIONS" git fetch -q origin main 2>/dev/null; then echo 'merged, but main could not be fetched to compare its tree and author'; exit 11; fi
[ "$(git rev-parse 'origin/main^{tree}')" != "$TREE" ] || SAME_TREE=same
[ "$(git log -1 --format=%ae origin/main)" != "$AUTHOR" ] || SAME_AUTHOR=same
echo "after merge: main tree $SAME_TREE; author $SAME_AUTHOR"
[ "$SAME_TREE" = same ] && [ "$SAME_AUTHOR" = same ] || { echo 'merged, but main differs from what was tested or from the commit identity'; exit 11; }
if [ "$(git rev-parse origin/main)" != "$MERGE_OID" ] ||
   ! github_get_once 'verify landed commit' "$P/commits/$MERGE_OID" 2>/dev/null ||
   ! printf '%s' "$GH_BODY" | python3 -c 'import json,sys; sys.exit(json.load(sys.stdin)["commit"]["verification"]["verified"] is not True)' 2>/dev/null; then
  echo "merged, but main's newest commit is not verified"; exit 11
fi
