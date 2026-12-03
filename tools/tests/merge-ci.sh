#!/usr/bin/env bash
set -eu
TOOLS_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SCRATCH=$(mktemp -d)
trap 'rm -rf -- "$SCRATCH"' EXIT
cd "$SCRATCH"
mkdir bin
printf '%s\n' '#!/usr/bin/env bash' 'printf "fixture\n"' > bin/gh
printf '%s\n' '#!/usr/bin/env bash' '[[ $* == *"remote get-url origin" ]] && echo https://github.com/example/fixture' > bin/git
cat > bin/curl <<'FAKE'
#!/usr/bin/env bash
set -eu
url=${!#}
[[ $url == https://api.invalid/* ]] || exit 90
while [ "$1" != -X ]; do shift; done
request="$2 ${url#https://api.invalid}"
printf '%s\n' "$request" >> requests
case $request in
  'GET /actions/runs?head_sha=abcd&event=pull_request&per_page=100')
    n=$(grep -Fc "$request" requests)
    case $SCENARIO:$n in
      unreachable:*) exit 7 ;;
      attempt-2:*) cat failed.json ;;
      two-runs:*|head-incomplete:*|cancelled:*) cat "$SCENARIO.json" ;;
      late:1) cat initial-running.json ;;
      late:2|late:3) cat first.json ;;
      late:4) cat running.json ;;
      *:1|*:2|waiting:*) cat first.json ;;
      *:3) cat running.json ;;
      retry-failed:*) cat failed.json ;;
      *) cat passed.json ;;
    esac ;;
  'GET /actions/runs/1/attempts/1/jobs?per_page=100')
    case $SCENARIO in
      evidence-refused) printf '\n403:::\n'; exit ;;
      evidence-5xx) printf '\n500:::\n'; exit ;;
      *) if [ -f "jobs-$SCENARIO.json" ]; then cat "jobs-$SCENARIO.json"; else cat jobs.json; fi ;;
    esac ;;
  'GET /actions/runs/1')
    case $SCENARIO in
      manual) cat detail-manual.json ;;
      cancelled|cancelled-detail) cat detail-cancelled.json ;;
      *) cat detail.json ;;
    esac ;;
  'POST /actions/runs/1/rerun')
    case $SCENARIO in
      refused) printf '\n403:::\n'; exit ;;
      rate-429) printf '\n429:::\n'; exit ;;
      rate-403) printf '\n403:0::\n'; exit ;;
      write-5xx) printf '\n503:::\n'; exit ;;
      write-unreachable) exit 7 ;;
      *) printf '\n201:::\n'; exit ;;
    esac ;;
  *) exit 91 ;;
esac
printf '\n200:::\n'
FAKE
chmod +x bin/gh bin/git bin/curl
export PATH="$SCRATCH/bin:$PATH" SCENARIO
[[ $(command -v curl) == "$SCRATCH/bin/curl" && $(command -v gh) == "$SCRATCH/bin/gh" ]] || exit 1
. "$TOOLS_DIR/github-api.sh"
. "$TOOLS_DIR/merge-ci.sh"
P=https://api.invalid; GH=$(gh auth token); GITHUB_ERROR_PREFIX='NOT MERGING:'; GITHUB_SLEEP=sleep
sleep() {
  case $SCENARIO in
    waiting) SECONDS=$((SECONDS + 1800)) ;;
    late) if [ "$SECONDS" -lt 60 ]; then SECONDS=1770; else SECONDS=$((SECONDS + $1)); fi ;;
    *) SECONDS=$((SECONDS + $1)) ;;
  esac
}
python3 - <<'PY'
import json
from pathlib import Path

def save(name, data):
    Path(name + '.json').write_text(json.dumps(data))

def run(id, name, attempt, conclusion, status='completed'):
    return dict(id=id, path=f'.github/workflows/{name}.yml', head_sha='abcd', event='pull_request', run_attempt=attempt, conclusion=conclusion, status=status)

def save_runs(name, *runs, total_count=None):
    save(name, dict(workflow_runs=runs, total_count=len(runs) if total_count is None else total_count))

title = run(2, 'title', 1, 'success')
for name, attempt, result, status in [('first', 1, 'failure', 'completed'), ('initial-running', 1, None, 'in_progress'), ('running', 2, None, 'in_progress'), ('passed', 2, 'success', 'completed'), ('failed', 2, 'failure', 'completed')]:
    save_runs(name, run(1, 'ci', attempt, result, status), title)
save_runs('two-runs', dict(run(1, 'ci', 1, 'failure'), created_at='2'), dict(run(3, 'ci', 2, 'success'), created_at='1'), title)
save_runs('head-incomplete', run(1, 'ci', 1, 'failure'), title, total_count=3)
save('detail', run(1, 'ci', 1, 'failure'))
save('detail-manual', run(1, 'ci', 2, 'failure'))
save('detail-cancelled', run(1, 'ci', 1, 'cancelled'))
save_runs('cancelled', run(1, 'ci', 1, 'cancelled'), title)
mac = dict(name='macos', conclusion='cancelled', steps=[], runner_id=0, runner_name='')
test = dict(name='test (1/2)', conclusion='success')
others = [dict(name=name, conclusion='success') for name in ('changes', 'fmt', 'clippy', 'test (2/2)', 'standalone-tests')]
for name, macos, test_job in [('', mac, test), ('-null', dict(mac, runner_id=None, runner_name=None), test), ('-timed-out', dict(mac, conclusion='timed_out'), test), ('-steps', dict(mac, steps=[{'name': 'checkout'}]), test), ('-assigned', dict(mac, runner_id=7, runner_name='runner'), test), ('-failed-test', mac, dict(test, conclusion='failure')), ('-second-cancelled', mac, dict(test, conclusion='cancelled')), ('-incomplete', mac, test)]:
    jobs = [macos, test_job, *others, dict(name='ci-ok', conclusion='failure')]
    if name == '-null': jobs[-2] = dict(jobs[-2], conclusion='skipped')
    save('jobs' + name, dict(total_count=len(jobs) + (name == '-incomplete'), jobs=jobs))
Path('jobs-malformed.json').write_text('{')
Path('jobs-empty.json').write_text('')
PY
check() {
  local rc=0 posts
  SCENARIO=$1; SECONDS=0; : > requests
  wait_for_merge_ci abcd $'.github/workflows/ci.yml\n.github/workflows/title.yml' > output 2>&1 || rc=$?
  posts=$(grep -c '^POST ' requests || :)
  [[ $rc == "$2" && $posts == "$3" ]] || { printf 'FAIL %s: exit %s, %s POST(s)\n' "$1" "$rc" "$posts"; cat output; exit 1; }
  case $SCENARIO in
    retry|null|late) [[ $CI_RETRIED_ATTEMPT == 2 ]]; [[ $(grep -Fxc 'CI run 1: no runner was assigned to the macOS job; rerunning the workflow once' output) == 1 ]]; grep -Fxq 'workflow .github/workflows/ci.yml: run 1 completed success' output ;;
    retry-failed) grep -Fxq 'workflow .github/workflows/ci.yml: run 1 completed failure' output; [[ $CI_RETRIED_ATTEMPT == 2 ]] ;;
    waiting) grep -Fxq 'workflow .github/workflows/ci.yml: run 1 waiting unfinished' output; grep -Fxq 'NOT MERGING: no finished passing pull_request run for every required workflow within 30 minutes' output ;;
    attempt-2|head-incomplete|cancelled) ! grep -Fq '/attempts/1/jobs' requests || exit 1 ;;
    two-runs) ! grep -Fq '/attempts/1/jobs' requests || exit 1; grep -Fxq 'workflow .github/workflows/ci.yml: run 1 completed failure' output ;;
    cancelled-detail) grep -Fxq 'GET /actions/runs/1' requests ;;
    evidence-refused) [[ $(grep -Fc '/attempts/1/jobs' requests) == 1 ]] ;;
    evidence-5xx) [[ $(grep -Fc '/attempts/1/jobs' requests) == 6 ]] ;;
    refused) grep -Fxq 'NOT MERGING: GitHub HTTP 403 refused the automatic macOS CI rerun' output ;;
  esac
  printf 'PASS %s\n' "$1"
}
check retry 0 1
check null 0 1
check late 0 1
check retry-failed 6 1
check waiting 6 1
for scenario in timed-out steps assigned failed-test second-cancelled malformed empty incomplete attempt-2 manual; do check "$scenario" 6 0; done
check two-runs 6 0
check head-incomplete 6 0
check cancelled 6 0
check cancelled-detail 6 0
check evidence-refused 6 0
check evidence-5xx 9 0
check refused 6 1
check rate-429 9 6
check rate-403 9 6
check write-5xx 9 1
check unreachable 9 0
check write-unreachable 9 1
