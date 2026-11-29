# Review

Every change is reviewed by agents before it merges, and how much review it needs depends on what it touches. The project's review table says so, and `wisp flow classify` reads it. The kernel's part is `wisp_core::flow`: pure, with no I/O and no clock.

## The review table

`.wisp/flow.toml` is the project's committed table. For now it holds only `[review]`:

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
- Every changed name counts: the old and new names of a rename, deletions, mode changes and links. The strictest class among the rules naming a path wins, whatever the rules' order. A path no rule names gets the strictest class, so a new folder is reviewed at the top class until a rule names it.
- A test fails when a tracked file is unnamed, so the table names every tracked path.
- **Routes** are shorter ways through a class. The class's own requirement is the route `full`. A listed route says how many reviews and whether a sign-off it needs, and who may choose it: `user` (the user, now or by a standing rule) or `main` (the main session, while the user is away). A route needs at least 1 review, and its name is unique in the class and never `full`.
- The table is read from `origin/main`. A branch's own edit applies once it merges, and since `.wisp/` is careful, an edit to the table is itself reviewed at the top class.
- With no table on `origin/main`, the built-in table applies: one class, `careful`, with 2 reviews, a sign-off and no shorter route. A table on `origin/main` that doesn't parse stops every check.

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
- A model is named as the agent list shows it, such as `gemini-4-neon-high` or `gpt-6.2-sol`.
- Independence is judged by model family, taken from the shipped model file: a model's `effort_variant` family, else its own id. `gemini-4-neon-high` and `gemini-4-neon-xhigh` are one family, `gpt-6.2-sol` and `gpt-6.2-astra` are two. No approval may come from an author's family, and review approvals count once per family. More approvals than the route needs always pass, so a change the table calls normal that is raised to careful by judgment gets its extra reviews on a record that still uses route `full`.

## `wisp flow classify`

```
wisp flow classify [--base REV] [--head REV] [--reviews FILE]
```

- `--base` is the commit the change sits on, `git merge-base HEAD origin/main` by default. `--head` is the commit holding the change; without it the change is the working tree, untracked and deleted files included, read through a temporary index so no index, ref or file of the worktree changes.
- Without `--reviews` it prints the class, the paths that set it, the shorter routes and the tree, and exits 0.
- With `--reviews` it also checks the record: its base and tree are the ones checked, its route is allowed for the class and chosen by an allowed chooser, its approvals cover the route, and independence holds. A pass prints one line and exits 0; a shortfall prints one line and exits 1. The line holds the class, route, counts, models and short ids, never the record's path.
- It exits 2, with `wisp: ...` on stderr, when it can't check: git fails, `origin/main` is missing, or the table, the record or the shipped model file doesn't parse.
- It reads no config, keychain or network, and runs `git` from `PATH`. Only a `wisp` built from main can be trusted to check, since the check is the one on main.
