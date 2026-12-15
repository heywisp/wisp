# Review

Every change is reviewed by agents before it merges, and how much review it needs depends on what it touches. The project's review table says so, and `wisp flow classify` reads it. The kernel's part is `wisp_core::flow`: pure, with no I/O and no clock, except `flow::git`, which runs `git` for the checker and for a project's flow. The merge tools in `tools/` run the same check before every push and every merge.

## The review table

`.wisp/flow.toml` is the project's committed table. Its `[review]` is optional (a file without it uses the built-in table, below), and its optional top-level `flow = "flows/projects"` names the folder of the flow a new chat in the project starts on (`docs/agents.md`, "A project's flow"). `[review]` reads:

```toml
[[review.class]]
name = "normal"
reviews = 1

[[review.class]]
name = "careful"
reviews = 2
signoff = true
routes = [
    { name = "one-review", reviews = 1, signoff = true, chosen_by = ["user", "main"] },
    { name = "review-only", reviews = 1, chosen_by = ["user"] },
]

[[review.rule]]
class = "careful"
paths = ["tools/", "clippy.toml"]
```

- **Classes** are listed from lighter to stricter, and that order is the ladder. Each class needs at least the reviews and the sign-off of the one before it, and at least one review. A table that breaks this is refused, as is an unknown key.
- **Rules** put paths in a class. A path is a file (`clippy.toml`) or a folder ending in `/` (`tools/`); there are no globs, and a path appears in one rule only.
- Every changed name counts: the old and new names of a rename, deletions, mode changes and links. The strictest class among the rules naming a path wins, whatever the rules' order. A path no rule names gets the strictest class, so a new folder is reviewed at the top class until a rule names it, and so does a change with no changed path.
- A test fails when a tracked file is unnamed, so the table names every tracked path.
- **Routes** are shorter ways through a class. The class's own requirement is the route `full`. A listed route says how many reviews and whether a sign-off it needs, and who may choose it: `user` (the user, now or by a standing rule) or `main` (the main session, while the user is away). A route needs at least 1 review, and its name is unique in the class and never `full`.
- **Independence** is the optional `independence` key under `[review]`: `"family"` (the default when absent) or `"none"`; any other value is refused. `"family"` judges reviewers by model family, as the record below says. `"none"` drops only the model-file lookup and the family check: models are free text (not blank), and each review line counts. Wisp's own table sets `"none"`, and its reviewer rule lives in the project's flow instructions.
- The table is read from `origin/main`. A branch's own edit applies once it merges, and since `.wisp/` is careful, an edit to the table is itself reviewed at the top class.
- With no table on `origin/main`, the built-in table applies: one class, `careful`, with 2 reviews, a sign-off, no shorter route and `"family"` independence. A table on `origin/main` that doesn't parse stops every check.

## The review record

One TOML file per reviewed tree, named by the tree's git id, kept outside the repository. The coordinator writes it once the route's approvals are in.

```toml
base = "<40-hex commit the reviewed change sits on>"
tree = "<40-hex git tree id>"
authors = ["<model that wrote the change>"]
route = "full"
chosen_by = "user"

[[approval]]
stage = "review"
model = "<model the reviewer ran on>"
```

- `route` is `full` or a route the class lists; `chosen_by` (`user` or `main`) is read only for a shorter route, and the route must list it; with `full` it is ignored. `stage` is `review` or `signoff`. Every line is an approval; nothing else is recorded. Unknown keys are refused.
- A model is named as the agent list shows it, such as `gemini-4-neon-high` or `gpt-6.2-sol`. With `"family"`, a record that names a model the shipped model file doesn't list is refused, and an alias the file lists counts as its model; with `"none"` the name is free text, never blank.
- With `"family"`, independence is judged by model family, taken from the shipped model file: a model's `effort_variant` family, else its own id. `gemini-4-neon-high` and `gemini-4-neon-xhigh` are one family, `gpt-6.2-sol` and `gpt-6.2-astra` are two. No approval may come from an author's family, and review approvals count once per family. With `"none"`, each review line counts. More approvals than the route needs always pass.
- A change the table calls normal that the coordinator raises to careful by judgment (provider requests, caching, pricing, the protocol, secrets) records route `full` with the extra reviews and the sign-off. A careful change reviewed under a standing user rule, such as the Opus fallback or "astra only", records the table's shorter route with `chosen_by = "user"`, for example `route = "one-review"`.

## `wisp flow classify`

```
wisp flow classify [--base REV] [--head REV] [--reviews FILE]
```

- `--base` is the commit the change sits on, `git merge-base <head> origin/main` by default, with `HEAD` for the head when `--head` is not given. `--head` is the commit holding the change; without it the change is the working tree, untracked and deleted files included, read through a temporary index so no index, ref or file of the worktree changes. That read writes unreferenced git objects (blobs and trees), which git's gc later prunes.
- Without `--reviews` it prints the class, the paths that set it, the shorter routes and the tree, and exits 0.
- With `--reviews` it also checks the record: its base and tree are the ones checked, its route is allowed for the class and chosen by an allowed chooser, its approvals cover the route, and, when the table's `independence` is `"family"`, independence holds. A pass prints one line and exits 0; a shortfall, or under `"family"` a record that names a model the model file doesn't list, prints one line and exits 1, for example `the record names claude-opus-5.5, which the model file doesn't list`. The line holds the class, route, counts, models and short ids, never the record's path.
- It exits 2, with `wisp: ...` on stderr, when it can't check: git fails, `origin/main` is missing, or the table, the record or the shipped model file doesn't parse.
- It reads no config, keychain or network, and runs `git` from `PATH`. Only a `wisp` built from main can be trusted to check, since the check is the one on main.

## The gate

`tools/review-gate.sh` runs the installed `wisp` against the review table on `origin/main`; the candidate change is only its input. It loads no token or credential and fetches nothing: it reads the last fetched `origin/main`.

- `review-gate.sh mark <branch> <commit>` is the merge agent's step right after it snapshots a coordinator's worktree as one commit on the record's base. `<branch>` is the MR's branch on `origin`, whatever the local branch is called. The commit's one parent must be on `origin`; `check` doesn't ask for that, since its first proof ties the parent's change to a base that is on `origin`, so a head ahead's branch that GitHub deleted and a fetch pruned doesn't stop its stacked MR at restack or at merge. Opening or updating a stacked MR that hasn't been restacked yet still refuses in that state, because the default base is then the parent of the head ahead's oldest commit, not the head ahead. It runs `wisp flow classify --base <parent> --head <commit> --reviews <notes>/reviews/<tree>.toml`, with the tree id taken from the last line `wisp flow classify` prints, and on a pass sets the local ref `refs/wisp/reviewed/<branch>` to the commit and prints the check line. A branch named `main` takes no mark.
- `review-gate.sh check <branch> <head> [<base>]` runs that check again for the marked commit on the current table, then proves that `<head>` carries exactly the reviewed change on `<base>`, in two `git merge-tree --write-tree` runs. First, the marked parent's change is already in `<base>`: merging the marked parent into `<base>` gives `<base>`'s tree. Second, `<head>` holds exactly the marked commit's own diff replayed onto `<base>`: its tree equals the merge of `<base>` and the marked commit on the marked parent as merge base. A clean replay next to lines main changed passes; a conflict, or any extra edit, is refused. `<base>` must be on `origin`. It defaults to the parent of the oldest commit of `<head>` that no `origin` ref other than `origin/<branch>` holds, so the default is the same before and after the branch is pushed, and a stacked MR keeps the head ahead as its base; when every commit is held by another ref, it is `git merge-base <head> origin/main`. On a pass it prints the check line.
- A refusal prints one line and exits 1; a gate that can't check prints one line, the first line of the checker's message, and exits 2: the main checkout isn't on `main` or `tools/` has local changes, git is older than 2.40, the installed `wisp` has no `flow classify`, or `wisp` can't read the table or the record.
- A pass is the check line `wisp flow classify` prints, for example `careful, route full: 2 reviews and a sign-off on record for tree 4b825dc642cb`. It is the only text of the gate that goes into a public MR description.

### The three points

1. Every push: `tools/hooks/pre-push` keeps its GitHub-history check and reads each stdin line `<local ref> <local oid> <remote ref> <remote oid>`, keying on the remote ref. A non-deletion line whose remote ref is under `refs/heads/` runs `check <branch> <local oid>` and stops with `Not pushing: <reason>`. Any other ref passes only when its commit (an annotated tag peeled to its commit) is already on `origin/main`. A push to `main` has no mark and is refused. Deletions pass.
2. Before a restack push: `merge-stacked.sh` runs `check <branch> <restacked> origin/main`, then pushes; the hook checks again.
3. At merge: `merge-reviewed.sh` runs `check <branch> <MR head> origin/main` after its fresh fetch and before it loads the GitHub token. A refusal, or a gate that can't check, is `NOT MERGING: <reason>`, exit 5.

### The lane's order

The merge lane works in a merge worktree and compiles nothing; GitHub's CI is the build and test gate, and its passing `pull_request` run of every workflow on the exact pushed head (`ci.yml`'s `ci-ok` and `title.yml`) is the pass `merge-reviewed.sh` waits for. If the first CI attempt failed only because the macOS job was cancelled before it got a runner, the merge tool reruns CI once and still waits for all required checks to pass.

1. Snapshot the coordinator's worktree as one commit on the record's base.
2. `review-gate.sh mark <branch> <snapshot>`.
3. Fetch, then replay only the marked commit onto freshly fetched `origin/main` with `git rebase --onto origin/main <marked parent> <marked>`; a stacked MR replays onto the pushed head ahead instead.
4. Privacy and secret scans.
5. One push, through the hook.
6. `create-mr.sh`, then `merge-reviewed.sh`, which waits for CI to pass; `merge-stacked.sh` when it says the branch needs a restack.

A fix round, or a conflict resolution that changes the change, needs a new record (a new tree id) and a new mark.

A refusal at the first push of a restack that looks unchanged means main edited lines the head ahead added before the stacked MR restacked: the first proof uses git's own merge base and is refused. The change is safe and the case is rare; read it as a new record and a new review for the stacked MR, not as a fault. A stacked MR whose head ahead never merged is refused at merge for the same proof.

## Setup

- git 2.40 or newer, `python3` and `curl` on the pushing machine; the GitHub CLI signed in (its token is read only inside the tools that call GitHub).
- `git config --local core.hooksPath <main checkout>/tools/hooks`, the main checkout on `main` with `tools/` clean, and `git config wisp.githubroot <root commit of the GitHub history>`. `git config wisp.notes <folder>` only when the notes aren't in `<main checkout>/notes`; records are `<notes>/reviews/<tree id>.toml`.
- Every worktree of the repository shares that configuration, so a push from any of them needs a mark.
- A `wisp` with `flow classify` on `PATH`. The gate trusts only a `wisp` built from a clean checkout of an `origin/main` commit, built off the pushing machine; the lane writes the commit it built from in its handoff file, which is what to check. Rebuild it after any change to the checker's files (`crates/wisp-core/src/flow*`, `crates/wisp-cli/src/flow.rs`, `ModelTable::family`) or to an `effort_variant` row of the model file.

## The tools

Tools find the main checkout from their own place (`tools/..`), the notes from `git config wisp.notes`, and the GitHub repository from `git remote get-url origin`. Every tool that calls GitHub reads the token from the signed-in GitHub CLI only inside the call, and never prints it.

| Tool | Use | Exit codes |
|---|---|---|
| `review-gate.sh` | `mark <branch> <commit>`, `check <branch> <head> [<base>]` | 0 pass, 1 refused, 2 can't check |
| `hooks/pre-push` | run by git on every push | 0 pass, 1 refused |
| `create-mr.sh` | `<branch> <title> <file>`; the branch is already pushed; the description file gets a `Reviewed:` line holding the check line, and a `Checks changed:` line when CI's own settings changed | 0 opened (prints `#<number> <url>`), 1 bad arguments, refused, or rejected or unreachable at GitHub, 7 fetch failed, 9 GitHub rate limit still on after 6 attempts |
| `update-mr.sh` | `<number> <file> [--branch <branch>]`; with `--branch` it adds the same lines | 0 updated, 1 bad arguments or refused, 7 fetch failed, 9 GitHub rejected, rate-limited or unreachable |
| `merge-reviewed.sh` | `<number> <branch>`; `SOAK=<n>` (default 1) re-runs the whole CI run n-1 times, checking every test half; `SQUASH_MSG` is the title, a blank line and the footer, else a single matching-title commit keeps its body | 0 merged and verified, 1 setup, 3 the squash would not keep the tested tree, 4 fetched branch is not the MR head, 5 the gate refused, 6 CI, signed commits or `SOAK` failed, 7 fetch failed, 8 GitHub did not merge, 9 GitHub unreachable, 11 merged but main differs or is not verified, 12 commit identity |
| `merge-stacked.sh` | `<number> <branch>`; replays the marked commit onto `origin/main` in a temporary worktree, checks it, pushes it and runs `merge-reviewed.sh` | 1 setup, 4 no such branch, 5 no mark, the gate refused or the push failed, 7 fetch failed or the restack conflicted, then `merge-reviewed.sh`'s |
| `ci-failure.sh` | `<run id> [<lines>]`; failed jobs and the tail of their sanitised logs | 0, 1 setup (bad arguments, origin or token), 9 GitHub rejected, rate-limited or unreachable |
| `ci-retry.sh` | `<run id>`; re-runs the whole CI run and requires every test half to pass | 0 passed, 1 not passed, 9 GitHub unreachable |

`lane.sh` is sourced by the others, holds the paths, `github_slug` and `trusted` (the main checkout is on `main` and `tools/` has no local changes), clears the token overrides (`GH_TOKEN`, `GH` and the like) and loads nothing. `github-api.sh` holds the GitHub calls and `github_mr_body`, and `github-token.sh`, sourced only after `lane.sh`, loads the token.

No tracked script, hook, test or workflow may run an external `kill` on a negative pid without `--`: write `kill -9 -- -<pgid>`, or Python's `os.killpg(pgid, sig)` guarded by `pgid > 1`. A test reads every tracked script and workflow for it.
