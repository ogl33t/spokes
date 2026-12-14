# Spokes: manual for agents

**This document is for LLM agents** that use the Spokes MCP server, or help a human set it up. Humans: the [README](../README.md) is shorter. Exact per-tool edge cases are in [reference.md](reference.md); this file is what you need to work well.

Spokes is one tree of to-dos shared by every agent and the user. You read it to know what to do; you write to it so the next agent (or your next session) knows what happened. Keep both cheap.

---

## 1. Connect

| Item | Value |
| --- | --- |
| Transport | MCP Streamable HTTP, stateless (2026-07-28 protocol and older initialize-based clients both work) |
| Endpoint | `http://<host>:8787/mcp` (container port `8787`; the host port is whatever the deploy maps) |
| Health | `GET http://<host>:8787/health` → `ok` |
| Auth | None on the LAN listener (LAN or private network only). A public listener, where the deploy has one, needs a token on `/mcp`: see [Over the internet](#over-the-internet) |
| Browser calls | Refused: a request with an `Origin` header gets 403 unless `SPOKES_ALLOWED_ORIGINS` lists it. MCP clients send none |

Client setup:

```sh
# Claude Code (all projects; drop --scope user for this project only)
claude mcp add --transport http --scope user spokes http://localhost:8787/mcp
claude mcp get spokes            # expect: Status: ✔ Connected

# OpenCode (writes the right format for the installed version; --global for all projects)
opencode mcp add spokes --url http://localhost:8787/mcp --global
opencode mcp list                # expect: ✓ spokes  connected
```

Project-file forms:

```jsonc
// Claude Code: .mcp.json
{ "mcpServers": { "spokes": { "type": "http", "url": "http://localhost:8787/mcp" } } }
// OpenCode 2.3: opencode.json
{ "mcp": { "servers": { "spokes": { "type": "remote", "url": "http://localhost:8787/mcp" } } } }
```

### Over the internet

A deploy with the [public listener](reference.md#google-sign-in-oauth-on-the-public-listener) serves `https://<host>/mcp`, and `/mcp` there always needs a token.

- **claude.ai and ChatGPT:** add `https://<host>/mcp` as a custom connector by URL. Leave the client id and secret empty: the connector registers itself and sends you to Google. Only the one allowed account gets in. A connector added on claude.ai on the web is also there on the phone.
- **Claude Code and other clients that take headers:** send the static token, `SPOKES_MCP_TOKEN`, as a bearer token. No browser is needed, so headless sessions work.

```sh
claude mcp remove spokes --scope user   # only if an older entry exists
claude mcp add --transport http --scope user spokes https://<host>/mcp \
  --header "Authorization: Bearer <SPOKES_MCP_TOKEN>"
claude mcp get spokes                   # expect: Status: ✔ Connected
```

On connect the server sends short instructions. If a state or field is unclear, call `guide` once (no arguments; it changes nothing).

## 2. The model in one screen

- **One tree.** Root is `SPOKE-1` "To do". Every node has one parent. IDs are `SPOKE-<n>`, global, never reused. `SPOKE-12`, `12` and `"12"` are all accepted.
- **Two kinds.** `area`: a permanent bucket (Home, Work, a product); never finishes; can only sit under areas. `task`: anything that can be finished. A project is a task with children.
- **Three independent fields.** Changing one never changes another.

  | Field | Question | Values |
  | --- | --- | --- |
  | `status` | Is it finished? | `open`, `in_progress` (claimed), `waiting` (asked the user), `done`, `dropped` |
  | `refinement` | Can an agent start it? | `idea`, `brainstormed`, `understood`, `planned`, `ready` (optional) |
  | `type` | What kind of work? | `bug`, `feature`, `chore`, `idea`, `epic`, `spike` (optional) |

  Leave `refinement` and `type` unset unless you know them.
- **Ordered parents.** `ordered: true` makes children sequential steps. Only the first unfinished step is actionable (`<- next` in `get`). Later steps stay out of `next`.
- **Position means rank.** Under an unordered parent, sibling order ranks work within a priority level. Move a task up to rank it higher.
- **Priority** `1` (highest) to `4`, inherited downward. **Focus** is a separate short global ranked list (about 10).
- **Derived flags** in listings: `+notes` (has a body), `+source` (has the user's words), `unplanned` (open task, no children, no notes), `(2/5)` progress, `tracked`, `repeats`, `deferred until`, `due` / `overdue`, `stalled`.

## 3. Rules that never bend

1. **Nothing is deleted.** There is no delete tool and none will be added. To remove work from view, `set_status dropped`. Dropped and done nodes keep their ID, notes and history and stay findable (`search include_done: true`, `get`).
2. **Nothing closes over unfinished work.** `done`/`dropped` is refused while anything beneath is unfinished. The refusal lists what's open and who holds it. Pass parent and children in one call to close a finished branch together, but only close what is really finished or unwanted.
3. **The event log is append-only.** Every write is logged with your `agent` label.
4. **`source` only grows.** Set it once on `add`; add later messages with `update source_append`. `update source` is refused.
5. **Notes: append, don't replace.** `update notes` replaces the whole body and the old text is **not** kept anywhere. Use `notes_append` for progress, findings and hand-offs. Replace only to fix your own mistake, never someone else's text.
6. **Areas never finish.** They can be dropped, never done; they can't be claimed, repeat, or sit under a task.
7. **Duplicates are refused.** An unfinished sibling with the same title (case, accents, punctuation and spacing ignored) blocks `add`, `move` and a rename.

## 4. Workflow

```text
orient:   next  (or get <id> / search)          what matters now
pick:     claim <id> agent=<label>              take it; it leaves next for everyone else
work:     update notes_append                    record progress as you go (renews the lease)
blocked:  ask <id> question=...                  stop; it waits under NEEDS YOU
finish:   set_status done                        or release <id> note=... if you stop early
```

- **Use one `agent` label for the whole session** (e.g. `opus-red`) on every write. It logs who acted and renews your claims. No need to mention it to the user.
- **Claim before working.** A claim lasts `lease_minutes` (default 60, max 1440) and renews to at least 60 minutes on any write you make on the node or beneath it. If it lapses, the task shows as `stalled` and anyone may take it over.
- **Orchestrating:** claim the project, write the plan as ordered children in one `add`, hand step IDs to workers. Each worker claims its own step with its own label. Claims above or below a node don't block it.
- **Asking:** `ask` sets `waiting` and puts the question at the top of `next` under NEEDS YOU. Stop work on that task. When the user replies, record it with `answer` (the Q&A goes into notes and the task reopens as `answered` until claimed).
- **Hints:** a reply may end with `Next: ...` (e.g. "SPOKE-4 is now the next step; claim it before starting"). Follow it unless you know better.

## 5. Tools

All replies are plain text. Arguments are JSON. `agent` is optional on writes except `claim`, `release` and `ask`, where it's required.

### Reading

| Tool | Use it for | Key arguments |
| --- | --- | --- |
| `next` | "What should I do?" A ranked queue in sections: NEEDS YOU (questions, stalled claims, answered), FOCUS, DUE SOON, UP NEXT (by level, then tree order), STALE (≤3 items untouched 30+ days) | `scope`, `limit` (default 5), `type`, `refinement` |
| `get` | One node: header, path (last 3 ancestors with ids), who holds it, an outline of children | `id` (omit for root), `depth` (1–10, default 1), `notes`, `history` (last 10 events), `full_paths` |
| `search` | Find nodes by keywords, or list leftover work by state | `query`, `scope`, `include_done`, `limit` (default 10, max 50), `offset`, `match` (`best`/`any`/`all`), `type`, `refinement`, `tracked`, `state`, `claimed_by`, `untouched_days`, `full_paths` |
| `recent` | The newest nodes ("the one I just added") | `scope`, `include_done`, `limit` (default 10, max 50) |
| `guide` | One page explaining every field and state | none |

### Writing

| Tool | Use it for | Key arguments |
| --- | --- | --- |
| `add` | One node, a whole nested plan (≤200 nodes, depth ≤8, one transaction), or several children under an existing node (pass `parent` + `children`, no `title`) | `title`, `parent` (default root), `before`/`after` (sibling id), `kind`, `ordered`, `priority`, `due`, `defer_until`, `aliases` (2–5), `recur`, `type`, `refinement`, `tracked`, `notes`, `source`, `children[]`, `agent` |
| `update` | Change fields | `id`, `title`, `kind`, `ordered`, `priority` (`0` clears), `due`/`defer_until` (`""` clears), `aliases` (`[]` clears), `recur` (`""` stops), `type`/`refinement` (`""` clears), `tracked`, `notes` (replace!), `notes_append`, `source_append`, `agent` |
| `set_status` | `done`, `dropped` or `open` on several ids at once. A repeating task marked done comes back with its next due date | `ids[]`, `status`, `agent` |
| `move` | Reparent and/or reorder; the id and subtree come along | `id`, `parent`, `before`/`after`, `agent` |
| `focus` | Put a node on the global focus list, rerank it, or take it off | `id`, `rank` (1 = top), `before`/`after`, `remove`, `agent` |

### Coordination

| Tool | Use it for | Key arguments |
| --- | --- | --- |
| `claim` | Take a task before working (sets `in_progress`). Same agent again renews | `id`, `agent`, `lease_minutes` |
| `release` | Give it back unfinished; the note goes into its notes | `id`, `agent`, `note` |
| `ask` | Hand the user a question; the task waits | `id`, `agent`, `question` |
| `answer` | Record the user's reply in their words | `id`, `text` |

Fields `add` doesn't take (`status`, `id`, `position`, `claimed_by`, ...) are refused by name and nothing is written. `update` doesn't take `children`; use `add` with `parent`.

### Batching

| Tool | Use it for | Key arguments |
| --- | --- | --- |
| `batch` | Two or more of the calls above in one | `steps[]` of `{"tool", "args"}` (at most 50), `agent` |

**Whenever you have two or more actions, send one `batch`.** It saves a round trip, and the reply text, for every action after the first.

- `args` is exactly what that tool takes on its own. `agent` on the batch fills in every step that takes one and names none.
- Steps run in order and each stands alone: a failing step does not stop the rest, and what already ran stays. Read every line of the reply.
- `"$N"` in an id argument (`id`, `ids`, `parent`, `before`, `after`, `scope`) is the node that step N's `add` created. It is not replaced in text such as `title` or `notes`. If step N created nothing, the step using it is skipped.
- Reads (`next`, `search`, `recent`, `get`, `guide`) answer in full under `## N tool`; writes answer in one line.
- Use separate calls when you need to see a result before you can choose the next action (search first, then batch the writes).

A worked example that runs as written: it makes its own scratch node, plans a step under it, does the step, and drops the scratch node. Nothing is deleted, so both nodes stay in the tree, closed, at the top level: try it on a scratch server, or once. Put your own label in `agent`.

<!-- batch-example -->
```json
{
  "agent": "opus-red",
  "steps": [
    {"tool": "add", "args": {"title": "Scratch: trying batch", "aliases": ["batch demo", "scratch node"], "ordered": true}},
    {"tool": "add", "args": {"parent": "$1", "title": "Write the first step", "aliases": ["step one", "first demo step"]}},
    {"tool": "claim", "args": {"id": "$2"}},
    {"tool": "update", "args": {"id": "$2", "notes_append": "Done in the same call that made it."}},
    {"tool": "set_status", "args": {"ids": ["$2"], "status": "done"}},
    {"tool": "get", "args": {"id": "$1"}},
    {"tool": "set_status", "args": {"ids": ["$1"], "status": "dropped"}}
  ]
}
```

The reply, from an empty tree (your ids will differ):

<!-- batch-reply -->
```text
1 add SPOKE-2: ok
2 add SPOKE-3: ok
3 claim SPOKE-3: ok
4 update SPOKE-3: ok
5 set_status SPOKE-3: ok

## 6 get
SPOKE-2 task ordered (1/1)  Scratch: trying batch
(top level)
  1. SPOKE-3 done +notes  Write the first step

7 set_status SPOKE-2: ok
```

## 6. Examples

Real replies, from a demo tree.

**What's next:**

```text
→ next {}
NEEDS YOU
  SPOKE-15  waiting   HEIC photos import rotated: "Fix rotation on import, or keep the original and rotate on display?" (sonnet-blue, 3m ago)
  SPOKE-52  waiting   Point the domain at it: "Which registrar holds the domain?" (opus-red, 3m ago)
  SPOKE-26  stalled   Face clustering prototype  (claim by sonnet-gray expired 2m ago)
  SPOKE-60  stalled   Encrypt backups before upload  (claim by local-qwen expired 2m ago)
  SPOKE-21  answered  Pick a cross-platform framework  (answered 3m ago; claim it and read the notes)
(+41 more open. Pass scope or limit.)
```

With nothing waiting on the user, the same call shows the other sections, e.g.:

```text
FOCUS
  1. SPOKE-34  p1 overdue Nov 30 bug ready  Thumbnails are blank in Safari  unplanned
  2. SPOKE-5   p1 epic planned tracked      Epic: Albums and sharing (2/7)  next: SPOKE-8 Public album page
  3. SPOKE-29  due Dec 9 chore planned      Release 1.0 (1/4)
```

**Search with several keywords, typos welcome:**

```text
→ search {"query": "thumbnale safary"}
1 match for thumbnale, safary:
  SPOKE-34 task p1 bug ready focus #1 overdue Nov 30 unplanned  Thumbnails are blank in Safari  in Development (SPOKE-2) / Projects (SPOKE-3) / Lumen (self-hosted photo library) (SPOKE-4)
```

**Look at a plan:**

```text
→ get {"id": "SPOKE-29"}
SPOKE-29 task chore planned due Dec 9 ordered (1/4)  Release 1.0
Development (SPOKE-2) / Projects (SPOKE-3) / Lumen (self-hosted photo library) (SPOKE-4)
  1. SPOKE-30 done  Freeze features
  2. SPOKE-31 in_progress by opus-red  Write release notes
  3. SPOKE-32 open  Tag and publish the image
  4. SPOKE-33 open  Announce on the project page
```

**Write a whole plan in one call:**

```json
{
  "parent": "SPOKE-4",
  "title": "Dark mode for the web UI",
  "type": "feature",
  "refinement": "planned",
  "ordered": true,
  "aliases": ["dark theme", "night mode"],
  "source": "can we get a dark mode?? my eyes at 2am",
  "agent": "opus-red",
  "children": [
    {"title": "Pick the colour tokens"},
    {"title": "Theme toggle in settings"},
    {"title": "Check contrast in both themes"}
  ]
}
```

The reply lists every new id, indented by depth, so you can hand step ids on without another call.

**Duplicates are refused, not created:**

```text
→ add {"parent": "SPOKE-29", "title": "update the screenshots!"}
add refused: SPOKE-29 Release 1.0 already has SPOKE-109 Update the screenshots (open) with "Update the screenshots", the same title, so nothing was changed. Use SPOKE-109 instead (add under it, or update it), give this one a different title, or close SPOKE-109 first if it is finished or unwanted.
```

**Closing over open work is refused, with who holds what:**

```text
→ set_status {"ids": ["SPOKE-13"], "status": "done"}
set_status refused: SPOKE-13 Epic: Import pipeline was not marked done: 3 unfinished under it: SPOKE-15 HEIC photos import rotated, SPOKE-16 Detect duplicate photos, SPOKE-17 Bulk import progress bar. Held right now: SPOKE-15 waiting on the user (asked by sonnet-blue), SPOKE-16 claimed by opus-red, SPOKE-17 claimed by opus-red. ...
```

**Find leftover work:**

```text
→ search {"state": "stalled"}
2 matches for state stalled:
  SPOKE-60 task in_progress p2 feature planned  Encrypt backups before upload  in Homelab (SPOKE-57) / Offsite backups (SPOKE-58)  (claim by local-qwen expired 2m ago)
  ...
Next: To take over a stalled task, claim it and read its notes (get notes: true).
```

## 7. Searching well

- **Search before you add, and before you start.** The work may exist, be done, or have been tried and dropped. For "has this been tried?" add `include_done: true`.
- **Send several keywords at once**, as alternatives: names, synonyms, plain spellings, what the user would say out loud (`"server homelab nas proxmox"`). Don't run five one-word searches.
- Typos are fine (edit distance 1–2, shared trigrams). `home-lab`, `home lab` and `homelab` match each other. Words under 3 letters (`pc`, `tv`) match whole words only. Filler words are ignored.
- **A number or `SPOKE-958` in the query** puts that node first, even if it's closed.
- **Ranking:** rarer words count more; title beats aliases beats notes. `match: "best"` (default) drops much weaker matches and says how many. Use `"any"` to see them all, `"all"` to require every word. `(matched 2 of 3: a, b)` tells you which words hit.
- **Each result shows its path with ids**, so you can `add` under a parent straight from the results.
- **Leftover work** that `next` hides: leave `query` empty and pass `state` (`stalled`, `claimed`, `in_progress`, `waiting`, `open`, `children_done`, `under_closed`), `claimed_by`, or `untouched_days`.
- Page with `offset` when the footer says `Pass offset: N`.

## 8. Writing good entries

- **Title:** short and specific, the thing to do (`Thumbnails are blank in Safari`, not `Bug` or `Fix stuff`). Detail goes in `notes`.
- **Aliases:** always give 2–5: synonyms, abbreviations, what you'd call it out loud. They're how the next agent finds it.
- **Source:** whenever a human message started the node, pass the message **exactly as typed** in `source` (not a summary, not edited). For a later message about the same node, `update source_append`. Nodes you invent yourself (plan steps) have no source.
- **Notes:** the plan, findings, links, what you tried and why it failed. Append; don't rewrite history.
- **Place it:** search for the best parent. Don't leave tasks at the root. If two parents are equally plausible, ask the user.
- **Plans:** one `add` with nested `children` and `ordered: true`. Use `before`/`after` to insert a step.
- **Spikes** end in a written answer: `notes_append` the findings, then `set_status done`. Add any follow-up work as new nodes.
- **Tracking:** when the user says "track SPOKE-n", `update tracked: true`. It changes nothing else; Spokes View lists tracked nodes with progress.
- Set `type`/`refinement` only when you know them.

## 9. Staying token-efficient

- Start with `next` (5 lines by default). Narrow with `scope` instead of raising `limit`.
- `get` without `notes`/`history` is a few lines. Ask for `notes: true` only when you're about to work on the node; `depth` 2–3 only to plan.
- Two or more actions: one [`batch`](#batching). Within a step, still use one `add` for a whole plan, one `set_status` for many ids and several keywords in one `search`.
- Don't re-read what a reply already told you: `add` returns the created ids, `set_status` names the next step.
- Write short notes the next agent can act on: what's done, what's next, what failed.
- Operators running benchmarks or scripts can set `SPOKES_HINTS=0` to drop `Next:` lines.

## 10. Common mistakes

| Mistake | Do this instead |
| --- | --- |
| Working without `claim` | `claim` first; otherwise another agent may take the same task |
| A different `agent` label per call | One label for the whole session |
| `update notes` to add progress | `notes_append`. `notes` replaces and loses the old body |
| Summarising the user's request into `source` | Paste it verbatim |
| Adding without searching | `search` with several keywords first; reuse what exists |
| Guessing when blocked | `ask` and stop work on that task |
| Trying to delete | `set_status dropped` |
| Closing a parent with open children | Finish or drop the children (same call is fine), or move them out |
| Leaving a task claimed when you stop | `release` with a note saying where you got to |
| Setting `in_progress` by hand | There's no such call; `claim` sets it |
| Repeating a dead end | `search include_done: true` and read the dropped node's notes |

## 11. With the goal skill

The [goal skill](https://github.com/brandonnorsworthy/goal-skill) runs big build-and-deliver work as a gated flow: (1) understand and play back, wait for a yes; (2) plan with ordered iterations and "done when" checks, wait for a go-ahead; (3) execute; (4) report. It is harness-agnostic and doesn't name Spokes. The user connects the two in their agent instructions.

How they fit:

- **Entry:** the user says `work on SPOKE-123`. Read it with `get id depth 2 notes: true`. A small task: just claim it and do it. A task with children or a large goal: run the goal skill.
- **After the go-ahead:** record the plan's iterations in Spokes as ordered children of the node (one `add`), with the user's original words in `source`. The tree is what survives the session.
- **Executing:** claim the project with your label; workers claim their own steps. `notes_append` findings; `set_status done` each step when its "done when" check passes. The reply names the next step.
- **Stops:** when the plan needs the user, `ask` on that step; it surfaces under NEEDS YOU.
- **Report:** finished steps are done; anything left stays open with notes saying why. Spokes View shows the epic's progress (`tracked: true`).
