# Antigravity

An Antigravity account (`provider = "antigravity"`, `auth = "antigravity_app"`) runs the official, unmodified Antigravity app through its Agent Client Protocol mode (`agy acp`). Antigravity keeps its own Google sign-in and talks to Google itself: Wisp never reads, copies or uses that sign-in, holds no key or URL for the account, and sends only a minimal environment (`PATH`, `HOME`, the user, shell, locale, terminal, temporary folder, time zone, session bus and proxy variables, and `WISP_JOB=1`) to the subprocess. Antigravity accounts work on Linux and macOS only.

## Setup

Install the Antigravity CLI and sign in with the Antigravity app ([CLI installation](https://antigravity.google/docs/install/?tab=cli), [ACP guide](https://antigravity.google/docs/cli/acp/)).

Add the account in Wisp with `/login`: pick Antigravity, then press Enter to add it under the name shown. Adding doesn't run `agy`, so install it first: without it, the chat's first message says `Wisp couldn't find agy on PATH or in ~/.local/bin. Install Antigravity, then send again.` Or from a terminal:

```sh
wisp login antigravity
```

Or add the table to `config.toml`:

```toml
[endpoints.antigravity]
provider = "antigravity"
auth = "antigravity_app"
```

Omitting `auth` on a `provider = "antigravity"` account means `antigravity_app`. Adding it asks for no key and saves none, and works without a terminal.

Run `wisp doctor` to confirm that Wisp finds `agy` on `PATH` or in `~/.local/bin`, then start a chat with `wisp --account antigravity` (or pass `--default` when adding it).

If a chat says Antigravity may not be signed in or can't reach Google, run `agy` in a terminal to check, then send again.

## What works today

- Interactive chats (`wisp`), single-turn runs (`wisp --output jsonl`) and resuming saved chats (`wisp --resume`).
- Streaming replies and thinking, Esc to stop a turn, and the context fill and token counts Antigravity reports.
- `/compact`, which Antigravity runs on its own copy of the chat. Wisp's own copy stays whole, so after a switch to another account the next turn sends all of it. Wisp sends `/compact` without a focus, since Antigravity would take one as its next task. The divider reads `context compacted` without the sizes before and after, the meter shows the smaller context after your next message, and the divider isn't shown again in a window opened later or after `wisp --resume`.
- Picking Antigravity's models and effort in `/model`, from the list Antigravity offered last. A new account shows no models until its first chat has sent a message, and that chat runs the model Antigravity picks. Effort is sent as Antigravity's thinking level (`low`, `medium`, `high` or `xhigh`). A chat set to a level Antigravity doesn't offer runs at the nearest one below it, so `max` runs at `xhigh`. Antigravity reports no prices, so its models say `cost unknown`.
- Antigravity's own tools shown as read-only cards, like Wisp's own: open a card to see the step's command, output or diff, with kept secrets masked. Wisp allows each of Antigravity's permission requests at once, except reads of Wisp's own files (see Your files below).
- Wisp's own tools and your MCP servers' tools, as the chat has them, except `web_search` (Antigravity searches the web itself), `keep_secret` and `ask_secret`. Each call shows on Wisp's own card, beside Antigravity's card for the same step. These calls never get kept secrets: a `$NAME` gets nothing, and commands don't get the variables whose values Wisp hides. Neither do the new commands of the helpers below an agent on Antigravity or beside it when it messages them (`docs/agents.md`, "No user"). What these commands can still read is in `docs/tools.md`, "How a command runs". If Antigravity can't reach Wisp's tools, the chat says so once and Antigravity goes on with its own. Wisp can't turn that search off; the `Web search` row reads `always on for this account`.
- `/rewind`. Antigravity can't cut its own copy of a chat, so after a rewind, and when Antigravity can't reopen a chat Wisp resumes, Wisp starts a new Antigravity session and sends it the kept turns as text ahead of your next message. The text holds what was typed and replied, with a placeholder for each image and Wisp's tool calls and their results in square brackets; Antigravity's own earlier steps and their output aren't in it.
- Switching. `/model` and `/account` move a chat to and from Antigravity like any other account, and starting, resuming and moving on after a limit or a removed account treat Antigravity like any other account; as everywhere, Wisp never moves a chat on its own from a subscription to an API account. When a chat comes back to Antigravity, Wisp sends it the turns it missed as text ahead of your next message, as after `/rewind`, with Wisp's tool calls and their results in square brackets.
- Helpers on an Antigravity account, as on any other: a spawn can name it, and helpers follow the chat to and from it, fall back onto it and resume on it. A helper there gets its brief, Wisp's tools and its instructions. It works in its parent's folder unless its spawn names another, so Your files below applies to it too.
- Your instructions. Antigravity reads the project's `AGENTS.md` itself. Wisp sends it the chat's other instructions, with kept secrets masked, ahead of the first message of each Antigravity session and again after `/compact`: the files that `AGENTS.md` imports, your default `AGENTS.md` when the project has none, a preset's `instructions` and `--instructions-extra`. They are sent as they were when the chat was opened; a change made while it is open doesn't reach Antigravity.

## Limits

- **One account per config.** A `config.toml` may define at most one Antigravity account; a second one is refused at load and on add or edit.
- **No extra fields.** An Antigravity account accepts only `provider`, `auth` and `mark`. Any other field (`key_env`, `key_store`, `url`, `url_env`, `pricing`, `max_in_flight`, `models`, and so on) is refused.
- **No key.** An Antigravity account holds no key, so `wisp account remove NAME --keep-key` is refused for it.
- **Your files.** Antigravity's own tools act as your user account. They read any file your account can read, in the folder it works in or anywhere else, without asking, and run the commands Wisp allows. Wisp refuses the requests Antigravity does make to read files in Wisp's config and data folders, such as the keys file (`~/.config/wisp/.env`), but it can't refuse a read Antigravity doesn't ask for, so treat everything your account can read, Wisp's keys included, as readable by an Antigravity chat or helper.
- **KeePassXC on Linux.** Because Wisp marks its processes non-dumpable (`docs/tools.md`, "How a command runs"), KeePassXC can't read `/proc/<pid>/exe` for a hidden Wisp and may warn "unknown executable", without denying access on that basis alone.
- **In-turn errors.** A turn the app itself answers with error text ends as a normal reply in Wisp, because the app reports no failure.

## Google's terms

Use of the official Antigravity app is governed by Google's [Antigravity Terms of Service](https://antigravity.google/terms/) and [Antigravity FAQ](https://antigravity.google/docs/faq/). Wisp runs only the unmodified `agy acp` interface Google documents ([ACP guide](https://antigravity.google/docs/cli/acp/), [CLI installation](https://antigravity.google/docs/install/?tab=cli)) and allows one Antigravity account per config.
