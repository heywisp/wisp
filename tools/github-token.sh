{ set +ax; } 2>/dev/null
github_scrub_tokens 2>/dev/null || { echo "could not read token"; exit 1; }
GH=$(gh auth token -h github.com 2>/dev/null)
[ "$?" -eq 0 ] && [ -n "$GH" ] || { unset GH; echo "could not read token"; exit 1; }
