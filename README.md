<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/spokes-logo-dark.svg">
    <img alt="Spokes" src="docs/images/spokes-logo-light.svg" width="330">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/brandonnorsworthy/spokes/actions/workflows/ci.yml"><img alt="ci" src="https://github.com/brandonnorsworthy/spokes/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/brandonnorsworthy/spokes/actions/workflows/codeql.yml"><img alt="codeql" src="https://github.com/brandonnorsworthy/spokes/actions/workflows/codeql.yml/badge.svg"></a>
  <a href="https://github.com/brandonnorsworthy/spokes/tags"><img alt="release" src="https://img.shields.io/github/v/tag/brandonnorsworthy/spokes?sort=semver&label=release"></a>
  <a href="https://github.com/brandonnorsworthy/spokes/pkgs/container/spokes"><img alt="ghcr.io image" src="https://img.shields.io/badge/ghcr.io-spokes-2496ED?logo=docker&logoColor=white"></a>
  <a href="https://modelcontextprotocol.io"><img alt="MCP: Streamable HTTP" src="https://img.shields.io/badge/MCP-Streamable%20HTTP-6E56CF"></a>
  <img alt="Rust" src="https://img.shields.io/badge/rust-2024-orange?logo=rust">
  <a href="LICENSE"><img alt="license: MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
</p>

<p align="center"><b>A small, self-hosted to-do tree that keeps your AI agents on track across long sessions, many chats and many agents at once.</b></p>

> 🤖 **Agent?** Read [`docs/AGENTS.md`](docs/AGENTS.md). It has every tool, the workflow and the rules.

<p align="center">
  <a href="https://github.com/brandonnorsworthy/spokes-view"><img alt="A Spokes tree in Spokes View: areas around the root, projects and tasks radiating out, one epic selected with its details, the user's original words and notes" src="docs/images/tree.webp"></a>
  <br><sub>A Spokes tree, seen in <a href="https://github.com/brandonnorsworthy/spokes-view"><b>Spokes View</b></a>, the read-only web viewer. (Demo data.)</sub>
</p>

## Why

Every chat with an agent starts blank. It doesn't know what you did yesterday, what's half-finished, what's stuck on a question for you, or what another agent is already doing. **Spokes is the memory they share.** It's one tree of everything (areas, projects, epics, steps) that any MCP client can read and write. A fresh chat asks `next` and gets a short ranked answer. Parallel agents claim tasks so they don't collide. When an agent needs you, it asks, and the question waits at the top of the list.

It's one Rust binary with one SQLite file. No accounts, no cloud, no LLM inside.

## Why it's built this way

- **Lean, so agents can afford to use it.** There are fifteen tools (one, `batch`, runs several of the others in one call), and the replies are plain text, one line per node. Notes and history come back only when asked for. `next` shows five lines and a count (`+41 more open`); on the demo tree above, the whole answer is 570 characters. Replies can end with a one-line `Next:` hint (claim this, the next step is that), which keeps an agent moving without another call.
- **Your words, kept verbatim.** Each node has a `source` field for the exact message that started it, typos and all. It's stored apart from the notes and can only be appended to, never replaced. If an agent summarised your idea wrong, the original is right there. Agents are told to fill it in; Spokes doesn't capture prompts on its own.
- **Nothing is deleted.** There is no delete tool. Work that won't happen is *dropped*, not removed: it keeps its ID, notes and history, and search still finds it. Every write goes into an append-only event log with the agent's label. That's on purpose: when the dead end is written down, the next agent sees it was tried instead of trying again. (Notes can still be rewritten with `update notes`; agents are steered to `notes_append`.)
- **Fuzzy search that finds it anyway.** Agents describe the same thing in different words. Search matches several keywords at once, tolerates typos (`thumbnale safary` finds *Thumbnails are blank in Safari*), and checks titles, aliases and notes. Rarer words rank higher. `add` refuses a duplicate under the same parent and names likely duplicates anywhere else, so existing work gets found before it gets redone.
- **Built for many agents at once.** `claim` takes a task with a lease, so two agents never work the same one. An expired lease shows up as *stalled*. `ask` parks a question for you, and `answer` hands the task back.

## Install

You need Docker. The server listens on port `8787` and keeps its database in the `/data` volume.

**Docker Compose** (`compose.yml`):

```yaml
services:
  spokes:
    image: ghcr.io/brandonnorsworthy/spokes:0.34.0
    ports:
      - "8787:8787"
    environment:
      SPOKES_TZ: America/Chicago        # your time zone, for due dates
      SPOKES_BACKUP_DIR: /data/backups  # nightly backups inside the volume
    volumes:
      - spokes-data:/data
    restart: unless-stopped

volumes:
  spokes-data:
```

```sh
docker compose up -d
```

**Or one line:**

```sh
docker run -d --name spokes -p 8787:8787 -v spokes-data:/data ghcr.io/brandonnorsworthy/spokes:0.34.0
```

Check it: `curl http://localhost:8787/health` prints `ok`. The MCP endpoint is `http://localhost:8787/mcp` (Streamable HTTP).

> There is no auth. Run it on your machine, your LAN or a private network (Tailscale), never on the open internet.

## Let your agent set it up

Paste one of these to your agent. Swap `localhost` for the server's address if Spokes runs on another machine.

**OpenCode**, tell it this:

> Add the Spokes MCP server to OpenCode. It's a remote Streamable HTTP server at `http://localhost:8787/mcp`. Run `opencode mcp add spokes --url http://localhost:8787/mcp --global`, then run `opencode mcp list` and check that `spokes` shows as connected. Then call the Spokes `guide` tool once, read https://github.com/brandonnorsworthy/spokes/blob/main/docs/AGENTS.md, and tell me what's `next`.

`opencode mcp add` writes the config in whatever format your OpenCode version expects. OpenCode 2.3 writes this to `opencode.json`:

```json
{ "mcp": { "servers": { "spokes": { "type": "remote", "url": "http://localhost:8787/mcp" } } } }
```

**Claude Code**, tell it this:

> Add the Spokes MCP server for me in every project: run `claude mcp add --transport http --scope user spokes http://localhost:8787/mcp`, then `claude mcp get spokes` and check it says Connected. Then read https://github.com/brandonnorsworthy/spokes/blob/main/docs/AGENTS.md and tell me what's `next` in Spokes.

For one project only, put this in `.mcp.json` at the project root instead:

```json
{ "mcpServers": { "spokes": { "type": "http", "url": "http://localhost:8787/mcp" } } }
```

Any other MCP client that speaks Streamable HTTP works the same way: point it at `/mcp`. Then try *"add Home, Work and Hobbies, then tell me what's next"*.

## See your project: Spokes View

Spokes has no UI of its own; agents talk to it over MCP. To *see* what your agents are doing, run [**Spokes View**](https://github.com/brandonnorsworthy/spokes-view) next to it. It's a read-only web app with the radial tree, a Kanban board, a backlog, tracked epics and a replay of history.

<p align="center">
  <a href="https://github.com/brandonnorsworthy/spokes-view"><img alt="Spokes View Kanban board for a project with epics: open, in progress, waiting, done and dropped columns" src="docs/images/kanban-status.webp" width="820"></a>
  <br><sub>A project full of epics on the Spokes View Kanban board. (Demo data.)</sub>
</p>

## Works great with the goal skill

The [**goal skill**](https://github.com/brandonnorsworthy/goal-skill) is a plain-markdown skill for coding agents. It turns a big request into a gated flow: play back what you asked for, write the plan, wait for your go-ahead, carry it out, report. Spokes is where that plan lives. Point the agent at a node (`work on SPOKE-123`) and it reads the node and its children, plays the work back, writes the steps as ordered children, claims each step as it works, and marks it done. You can watch the progress in Spokes View. The skill doesn't name Spokes itself: you link the two with one line in your agent instructions ("for a to-do with children, use the goal skill and track the steps in Spokes").

## Configuration

Environment variables only. The ones you're most likely to set:

| Variable | Default | What it does |
| --- | --- | --- |
| `SPOKES_TZ` | `UTC` | Your time zone (e.g. `Europe/Berlin`), for due dates and "today" |
| `SPOKES_BACKUP_DIR` | unset | Turns on daily backups into this folder (keeps `SPOKES_BACKUP_KEEP`, default 14) |
| `SPOKES_ALLOWED_HOSTS` | any | `Host` names to accept, e.g. `spokes.lan,192.168.1.10` |
| `SPOKES_HINTS` | `1` | `0` leaves out the `Next:` hint lines |

All of them, plus backup and restore, the read-only JSON API and development notes, are in [`docs/reference.md`](docs/reference.md).

## Roadmap

| Phase | Scope | Status |
| --- | --- | --- |
| M0–M4 | Tree, nested plans, ranked `next`, fuzzy search, priorities and focus, claims and questions, due dates, recurrence, deferral, backups | ✅ Done |
| After v1 | Read-only JSON API for [Spokes View](https://github.com/brandonnorsworthy/spokes-view) ✅; auth and multiple users, links between nodes, notifications, semantic search | 🚧 In progress |

The full product spec is [`docs/spec.md`](docs/spec.md).

## More

- [`docs/AGENTS.md`](docs/AGENTS.md): the agent's manual (tools, workflow, rules, examples)
- [`docs/reference.md`](docs/reference.md): every tool's exact behaviour, configuration, backups, the JSON API, CI, development
- [Spokes View](https://github.com/brandonnorsworthy/spokes-view): see your tree in a browser
- [goal skill](https://github.com/brandonnorsworthy/goal-skill): run big work through a play-back → plan → execute flow

## License

[MIT](LICENSE) © Brandon Norsworthy
