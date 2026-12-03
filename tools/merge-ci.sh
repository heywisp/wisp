read_ci_retry_evidence() {
  local rc=0
  github_call GET "$@" || rc=$?
  if [ "$rc" -eq 9 ] && [ "$GH_CURL_EXIT" -eq 0 ] && [[ $GH_HTTP == 2?? ]]; then return 1; fi
  return "$rc"
}

retry_unassigned_macos() {
  local run=$1 conclusion=$2 rc=0
  read_ci_retry_evidence 'read first CI attempt jobs' "$P/actions/runs/$run/attempts/1/jobs?per_page=100" || return $?
  printf '%s' "$GH_BODY" | python3 -c 'import json,sys
try:
 d=json.load(sys.stdin); jobs=d["jobs"]; count=d["total_count"]
 if not isinstance(jobs,list) or type(count) is not int or not len(jobs)==count<=100: sys.exit(1)
 names=[j["name"] for j in jobs]
 if not all(isinstance(name,str) and name for name in names) or names.count("macos")!=1 or names.count("ci-ok")!=1: sys.exit(1)
 for j in jobs:
  name=j["name"]; result=j["conclusion"]
  if name=="macos":
   runner=j["runner_id"]
   if not (result=="cancelled" and j["steps"]==[] and (runner is None or type(runner) is int and runner==0) and j["runner_name"] in (None,"")): sys.exit(1)
  elif name=="ci-ok":
   if result!="failure": sys.exit(1)
  elif result not in ("success","skipped"): sys.exit(1)
except (ValueError,TypeError,KeyError): sys.exit(1)' || return 1
  read_ci_retry_evidence 'recheck CI run before automatic retry' "$P/actions/runs/$run" || return $?
  printf '%s' "$GH_BODY" | python3 -c 'import json,sys
try:
 r=json.load(sys.stdin); attempt=r["run_attempt"]
 sys.exit(not (r["status"]=="completed" and r["conclusion"]==sys.argv[1] and type(attempt) is int and attempt==1))
except (ValueError,TypeError,KeyError): sys.exit(1)' "$conclusion" || return 1
  github_call POST 'retry unassigned macOS CI' "$P/actions/runs/$run/rerun" || rc=$?
  [ "$rc" -ne 9 ] || return 9
  if [ "$GH_CURL_EXIT" -ne 0 ] || [[ $GH_HTTP == 000 || $GH_HTTP == 5?? ]]; then printf '%s\n' "$GH_ERROR" >&2; return 9; fi
  [ "$rc" -eq 0 ] || { echo "NOT MERGING: GitHub HTTP $GH_HTTP refused the automatic macOS CI rerun" >&2; return 6; }
  echo "CI run $run: no runner was assigned to the macOS job; rerunning the workflow once"
}

wait_for_merge_ci() {
  local sha=$1 workflows=$2 budget=1800 done= retried= waiting= run status conclusion attempt matches path wait rc
  local deadline=$((SECONDS + budget))
  local -A checked=()
  REPORT=; CI_RETRIED_ATTEMPT=
  while [ "$SECONDS" -lt "$deadline" ]; do
    github_get 'read head workflow runs' "$P/actions/runs?head_sha=$sha&event=pull_request&per_page=100" || return 9
    REPORT=$(printf '%s' "$GH_BODY" | python3 -c 'import json,sys
try:
 data=json.load(sys.stdin); runs=data["workflow_runs"]; count=data.get("total_count")
 complete=isinstance(runs,list) and type(count) is int and count==len(runs) and all(
  isinstance(r,dict) and all(isinstance(r.get(k),str) and r[k] for k in ("path","head_sha","event")) for r in runs)
 for path in sys.argv[2].splitlines():
  matches=[r for r in runs if (r.get("path") or "").split("@",1)[0]==path and r.get("head_sha")==sys.argv[1] and r.get("event")=="pull_request"]
  r=max(matches,key=lambda r:(r.get("created_at",""),r["id"])) if matches else {}
  attempt=r.get("run_attempt")
  print(path,r.get("id",0),r.get("status") or "missing",r.get("conclusion") or "unfinished",attempt if type(attempt) is int and attempt>0 else 0,len(matches) if complete else 0,sep="\t")
except (ValueError,TypeError,KeyError): sys.exit(1)' "$sha" "$workflows") || { echo 'NOT MERGING: unreadable workflow runs'; return 6; }
    read -r run status conclusion attempt matches < <(awk -F '\t' '$1==".github/workflows/ci.yml"{print $2,$3,$4,$5,$6}' <<< "$REPORT")
    if [ -n "$retried" ]; then
      waiting=1; CI_RETRIED_ATTEMPT=
      if [ "$run" = "$retried" ] && [ "$status" = completed ] && [[ $attempt =~ ^[1-9][0-9]*$ && $attempt != 1 ]]; then
        waiting=; CI_RETRIED_ATTEMPT=$attempt
      fi
    elif [[ $run =~ ^[1-9][0-9]*$ && $status = completed && $conclusion = failure && $attempt = 1 && $matches = 1 && ! ${checked[$run]+yes} ]]; then
      checked[$run]=1; rc=0; retry_unassigned_macos "$run" "$conclusion" || rc=$?
      case $rc in
        0) retried=$run; waiting=1; deadline=$((SECONDS + budget)); continue ;;
        6|9) return "$rc" ;;
      esac
    fi
    if [ -n "$waiting" ] || ! printf '%s\n' "$REPORT" | awk -F '\t' '$3!="completed"{exit 1}'; then
      wait=$((deadline - SECONDS)); [ "$wait" -gt 0 ] || break; [ "$wait" -le 30 ] || wait=30; sleep "$wait"; continue
    fi
    done=1; break
  done
  printf '%s\n' "$REPORT" | while IFS=$'\t' read -r path run status conclusion attempt matches; do
    if [ "$path" = .github/workflows/ci.yml ] && [ -n "$waiting" ]; then run=$retried; status=waiting; conclusion=unfinished; fi
    echo "workflow $path: run $run $status $conclusion"
  done
  [ -n "$done" ] && printf '%s\n' "$REPORT" | awk -F '\t' '$3!="completed" || $4!="success"{exit 1}' || { echo "NOT MERGING: no finished passing pull_request run for every required workflow within $((budget / 60)) minutes"; return 6; }
}
