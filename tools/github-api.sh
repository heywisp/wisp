. "$(dirname "${BASH_SOURCE[0]}")/lane.sh" || return 1
SLUG=$(github_slug "$(git -C "$MAIN" remote get-url origin)") || { echo "STOPPED: origin is not a GitHub remote" >&2; return 1; }
P=https://api.github.com/repos/$SLUG
GRAPHQL=https://api.github.com/graphql
SSH_OPTIONS='ssh -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=4'
github_scrub_tokens() { unset OP_SERVICE_ACCOUNT_TOKEN GH GH_TOKEN GITHUB_TOKEN GH_ENTERPRISE_TOKEN GITHUB_ENTERPRISE_TOKEN; }
field() { python3 -c 'import json,sys
try:
 v=json.load(sys.stdin)
 for k in sys.argv[1].split("."): v=v.get(k) if isinstance(v,dict) else None
 print("" if v is None else v)
except (ValueError,TypeError): print("")' "$1"; }
github_call() { github_attempts 6 "$@"; }
github_attempts() {
  local attempts=$1 method=$2 step=$3 url=$4 reply meta after remaining reset delay=10 wait attempt reason retry limited body=
  shift 4
  GH_BODY=; GH_HTTP=000; GH_CURL_EXIT=0; GH_MESSAGE='no readable message'; GH_ERROR=
  if [ "${1:-}" = --data-binary ] && [ "${2:-}" = @- ]; then IFS= read -r body || return 1; fi
  for ((attempt=1; attempt<=attempts; attempt++)); do
    GH_CURL_EXIT=0
    reply=$(curl -s --connect-timeout 10 --max-time 30 -X "$method" -H @<(printf 'Authorization: Bearer %s\n' "$GH") \
      -H 'Accept: application/vnd.github+json' -H 'X-GitHub-Api-Version: 2022-11-28' "$@" -w $'\n%{http_code}:%header{retry-after}:%header{x-ratelimit-remaining}:%header{x-ratelimit-reset}' "$url" 2>/dev/null <<< "$body") || GH_CURL_EXIT=$?
    meta=${reply##*$'\n'}; IFS=: read -r GH_HTTP after remaining reset <<< "$meta"; GH_BODY=${reply%$'\n'*}
    [[ "$GH_HTTP" =~ ^[0-9]{3}$ && "$reply" == *$'\n'* ]] || { GH_HTTP=000; GH_BODY=; after=; remaining=; reset=; }
    if [ "$GH_CURL_EXIT" -eq 0 ] && [[ "$GH_HTTP" == 2?? ]] && { [ "$method" != GET ] || [[ "$GH_BODY" == *[![:space:]]* ]]; }; then break; fi
    reason='request rejected'; retry=; limited=
    if [ "$GH_HTTP" = 429 ] || { [ "$GH_HTTP" = 403 ] && { [ "$remaining" = 0 ] || [ -n "$after" ]; }; }; then limited=1; fi
    if [ "$GH_CURL_EXIT" -ne 0 ]; then reason="curl exit $GH_CURL_EXIT"
    elif [ -n "$limited" ]; then reason='too many requests'
    elif [[ "$GH_HTTP" == 5?? ]]; then reason='server error'
    elif [[ "$GH_BODY" != *[![:space:]]* ]]; then reason='empty reply'; fi
    if [ "$GH_CURL_EXIT" -eq 0 ] && [ -n "$limited" ]; then retry=1
    elif [ "$method" = GET ] && { [ "$GH_CURL_EXIT" -ne 0 ] || [[ "$GH_HTTP" == 5?? ]] || { [[ "$GH_HTTP" == 2?? ]] && [[ "$GH_BODY" != *[![:space:]]* ]]; }; }; then retry=1; fi
    GH_ERROR="${GITHUB_ERROR_PREFIX:-STOPPED:} GitHub HTTP $GH_HTTP ($reason) during $step after $attempt attempts; wait a few minutes and rerun"
    if [ "$method" != GET ] && [ -z "$limited" ]; then GH_ERROR="${GH_ERROR%;*}; check GitHub before rerunning; the write may have taken effect"; fi
    if [ -n "$retry" ] && [ "$attempt" -lt "$attempts" ]; then
      wait=$delay
      if [[ "$after" =~ ^[0-9]+$ ]]; then
        after=${after#"${after%%[!0]*}"}; after=${after:-0}
        if [ "${#after}" -gt 2 ]; then wait=60; else wait=$((10#$after)); [ "$wait" -le 60 ] || wait=60; fi
      fi
      if [[ "$reset" =~ ^[0-9]{1,10}$ ]]; then
        reset=$((10#$reset - $(date +%s))); [ "$reset" -le 60 ] || reset=60
        [ "$reset" -le "$wait" ] || wait=$reset
      fi
      printf 'GitHub HTTP %s during %s; retry %s of %s in %s s\n' "$GH_HTTP" "$step" "$((attempt + 1))" "$attempts" "$wait" >&2
      "${GITHUB_SLEEP:-sleep}" "$wait" || return 1
      delay=$((delay * 2)); [ "$delay" -le 60 ] || delay=60
      continue
    fi
    break
  done
  if [ "$method" != GET ]; then
    GH_MESSAGE=$(printf '%s' "$GH_BODY" | python3 -c 'import json,sys
try:
 d=json.load(sys.stdin); m=(d.get("errors") or d.get("message") or d.get("error")) if isinstance(d,dict) else None
 if isinstance(m,list): m="; ".join(str(e.get("message", "error")) if isinstance(e,dict) else str(e) for e in m)
 print(str(m).replace("\n"," ").replace("\r"," ") if m else "no readable message")
except (ValueError,TypeError): print("no readable message")')
    [ -z "$GH" ] || GH_MESSAGE=${GH_MESSAGE//"$GH"/[redacted]}
  fi
  if [ "$GH_CURL_EXIT" -eq 0 ] && [[ "$GH_HTTP" == 2?? ]] && { [ "$method" != GET ] || [[ "$GH_BODY" == *[![:space:]]* ]]; }; then return 0; fi
  if [ -n "${retry:-}" ] && [ "$attempt" -eq "$attempts" ]; then printf '%s\n' "$GH_ERROR" >&2; return 9; fi
  return 1
}
github_get() { github_call GET "$@" || { [ $? -eq 9 ] || printf '%s\n' "$GH_ERROR" >&2; return 9; }; }
github_get_once() { github_attempts 1 GET "$@"; }
github_test_jobs() {
  github_get 'read attempt test jobs' "$P/actions/runs/$1/attempts/$2/jobs?per_page=100" || return 9
  printf '%s' "$GH_BODY" | python3 -c 'import json,re,sys
try:
 jobs=[j for j in json.load(sys.stdin)["jobs"] if re.fullmatch(r"test(?: \([^)\t\r\n]+\)| [0-9]+/[0-9]+)?",j.get("name",""))]
 if len({j["name"] for j in jobs})!=len(jobs) or len({j["id"] for j in jobs})!=len(jobs): raise ValueError()
 for j in jobs: print(j["id"],j["name"],j.get("status") or "unknown",j.get("conclusion") or "unfinished",sep="\t")
except (ValueError,TypeError,KeyError):
 print("STOPPED: unreadable attempt test jobs",file=sys.stderr); sys.exit(9)
sys.exit(0 if jobs and all(j.get("status")=="completed" and j.get("conclusion")=="success" for j in jobs) else 1)'
}
job_log() {
  github_get 'read job log' "$P/actions/jobs/$1/logs" -L --proto-redir =https || return 9
  while IFS= read -r LINE; do
    if [[ "${LINE,,}" != *token* && "$LINE" != *"$GH"* ]]; then printf '%s\n' "$LINE"; fi
  done <<< "$GH_BODY" | sed -E 's/\x1b\[[0-9;]*[[:alpha:]]//g; s/^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z //'
}
github_mr_body() {
  local br=$1 file=$2 pfx=${GITHUB_ERROR_PREFIX:-STOPPED:} line base checks footer=
  if [ -n "$br" ]; then
    [[ $br != -* ]] || { echo "$pfx invalid branch name: $br" >&2; return 1; }
    GIT_SSH_COMMAND="$SSH_OPTIONS" git -C "$MAIN" fetch -q origin main "$br" || { echo "$pfx git fetch failed (network or auth, or the branch isn't pushed); wait a minute and rerun" >&2; return 7; }
    line=$("$TOOLS/review-gate.sh" check "$br" "origin/$br" 2>/dev/null </dev/null) || { echo "$pfx $line" >&2; return 1; }
    base=$(git -C "$MAIN" merge-base origin/main "origin/$br") || { echo "$pfx could not find merge-base for origin/$br" >&2; return 1; }
    checks=$(python3 -c 'import os,subprocess,sys,tomllib
repo,base,head=sys.argv[1:]
def git(*args): return subprocess.check_output(["git","-C",repo,*args])
def lints(rev,path):
    if not git("ls-tree","-z",rev,"--",path): return (None,None)
    table=tomllib.loads(git("show",rev+":"+path).decode())
    return table.get("lints"),table.get("workspace",{}).get("lints")
checks={".config/nextest.toml",".cargo/config.toml","clippy.toml","crates/wisp-protocol/tests/no_comments.rs"}
paths=[os.fsdecode(p) for p in git("diff","--no-renames","--name-only","-z",base,head).split(b"\0") if p]
print(", ".join(p for p in paths if p in checks or p.startswith(".github/workflows/") or (os.path.basename(p)=="Cargo.toml" and lints(base,p)!=lints(head,p))))' "$MAIN" "$base" "origin/$br" 2>/dev/null) || { echo "$pfx could not compare the lint tables" >&2; return 1; }
    footer="Reviewed: $line"
    [ -z "$checks" ] || footer+=$'\n'"Checks changed: $checks"
  fi
  python3 -c 'import sys
text=open(sys.argv[1]).read()
if sys.argv[2]: text+=("\n" if text.endswith("\n") else "\n\n")+sys.argv[2]+"\n"
sys.stdout.write(text)' "$file" "$footer"
}
github_report_flakes() {
  local jobs rc=0 job name status js log out=
  jobs=$(github_test_jobs "$1" "$2") || rc=$?
  [ "$rc" -ne 9 ] || return 9
  while IFS=$'\t' read -r -u 3 job name status js; do
    [ -n "$job" ] && [ "$status" = completed ] && [ "$js" != skipped ] || continue
    log=$(job_log "$job") || return 9
    out+=$'\n'$(printf '%s\n' "$log" | grep -E '^ *(FLAKY|TRY 2) ' || true)
  done 3< <(printf '%s\n' "$jobs")
  [ -z "${out//$'\n'/}" ] || printf '%s\n' "$out" | sed '/^$/d; s/^ *//' | sort -u
}
