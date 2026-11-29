#!/usr/bin/env bash
set -u
. "$(dirname "${BASH_SOURCE[0]}")/lane.sh" || exit 2
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
refuse() { printf '%s\n' "$1"; exit 1; }
cannot() { printf '%s\n' "$1"; exit 2; }
git() { command git "$@" 2>/dev/null; }
on_origin() { [ -n "$(git for-each-ref --count=1 --contains "$1" refs/remotes/origin)" ]; }
reviewed() {
  local out tree rc=0 extra
  read -r _ PARENT extra <<< "$(git rev-list --parents -n1 "$1")"
  [ -n "$PARENT" ] && [ -z "$extra" ] || refuse "${1:0:12} is not one commit on one parent"
  out=$(wisp flow classify --base "$PARENT" --head "$1" 2>&1) || cannot "${out%%$'\n'*}"
  tree=${out##*$'\n'}; tree=${tree#  tree }
  [[ $tree =~ ^[0-9a-f]{40}$ ]] || cannot 'wisp flow classify printed no tree'
  [ -f "$NOTES/reviews/$tree.toml" ] || refuse "no review record for tree ${tree:0:12}"
  out=$(wisp flow classify --base "$PARENT" --head "$1" --reviews "$NOTES/reviews/$tree.toml" 2>&1) || rc=$?
  [ "$rc" -eq 0 ] || { printf '%s\n' "${out%%$'\n'*}"; exit "$rc"; }
  LINE=${out##*$'\n'}
}
base_of() {
  local first
  first=$(git rev-list --topo-order --reverse "$1" --not --exclude="origin/$2" --remotes=origin | head -n1)
  if [ -n "$first" ]; then git rev-parse --verify "$first^"; else git merge-base "$1" origin/main; fi
}
mark() {
  local commit
  commit=$(git rev-parse --verify "$2^{commit}") || refuse "no commit $2"
  reviewed "$commit"
  on_origin "$PARENT" || refuse "the reviewed base ${PARENT:0:12} is not on origin"
  git update-ref "refs/wisp/reviewed/$1" "$commit" || cannot "could not mark $1"
  printf '%s\n' "$LINE"
}
check() {
  local marked head base
  marked=$(git rev-parse --verify "refs/wisp/reviewed/$1^{commit}") || refuse "no review is marked for $1"
  head=$(git rev-parse --verify "$2^{commit}") || refuse "no commit $2"
  reviewed "$marked"
  if [ -n "${3:-}" ]; then base=$(git rev-parse --verify "$3^{commit}"); else base=$(base_of "$head" "$1"); fi || refuse 'no base to check against'
  on_origin "$base" || refuse "the base ${base:0:12} is not on origin"
  [ "$(git merge-tree --write-tree "$base" "$PARENT")" = "$(git rev-parse "$base^{tree}")" ] ||
    refuse "the reviewed base ${PARENT:0:12} is not in ${base:0:12}"
  [ "$(git merge-tree --write-tree --merge-base="$PARENT" "$base" "$marked")" = "$(git rev-parse "$head^{tree}")" ] ||
    refuse "${head:0:12} holds more or less than the reviewed change"
  printf '%s\n' "$LINE"
}
cd "$MAIN" || exit 2
version=$(git version); version=${version#git version }
[ "$(printf '%s\n' 2.40 "${version%% *}" | sort -V | head -n1)" = 2.40 ] || cannot 'git 2.40 or newer is needed'
wisp flow classify --help >/dev/null 2>&1 || cannot 'the installed wisp has no flow classify; install a wisp built from main'
trusted || cannot 'the gate runs only from a clean main checkout: HEAD must be main and tools/ unchanged'
case ${1:-} in
  mark) [ "$#" -eq 3 ] || cannot 'usage: review-gate.sh mark <branch> <commit>'; [ "$2" != main ] || refuse 'main takes no mark'; mark "$2" "$3" ;;
  check) [ "$#" -ge 3 ] && [ "$#" -le 4 ] || cannot 'usage: review-gate.sh check <branch> <head> [<base>]'; [ "$2" != main ] || refuse 'a push to main has no reviewed change'; check "$2" "$3" "${4:-}" ;;
  *) cannot 'usage: review-gate.sh mark <branch> <commit> | check <branch> <head> [<base>]' ;;
esac
