github_scrub_tokens() { unset OP_SERVICE_ACCOUNT_TOKEN GH GH_TOKEN GITHUB_TOKEN GH_ENTERPRISE_TOKEN GITHUB_ENTERPRISE_TOKEN; }
github_scrub_tokens 2>/dev/null || { echo 'STOPPED: could not clear token overrides' >&2; return 1; }
MAIN=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
TOOLS=$MAIN/tools
NOTES=$(git -C "$MAIN" config --get --type=path wisp.notes) || NOTES=$MAIN/notes
github_slug() {
  local url=${1%.git}
  case $url in
    git@github.com:*) url=${url#git@github.com:} ;;
    ssh://git@github.com/*) url=${url#ssh://git@github.com/} ;;
    https://github.com/*) url=${url#https://github.com/} ;;
    *) return 1 ;;
  esac
  [[ $url =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] && printf '%s\n' "$url"
}
trusted() {
  [ "$(git -C "$MAIN" symbolic-ref --short -q HEAD)" = main ] &&
    [ -z "$(git -C "$MAIN" status --porcelain --untracked-files=all -- tools)" ]
}
