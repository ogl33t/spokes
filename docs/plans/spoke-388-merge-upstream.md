---
status: Done
spoke: SPOKE-388
started: 2026-11-30
finished: 2026-11-30
summary: Merge upstream brandonnorsworthy/spokes (0.34.0) into the ogl33t fork, adopt its refinement + status model with a bridging migration for the production database, and patch spokes-view to read refinement first.
---

# spokes: merge upstream and adopt refinement

## Context

`ogl33t/spokes` (`~/dev/spokes`) is a fork of `brandonnorsworthy/spokes`. Upstream is 42 commits ahead (0.34.0); the fork is 4 ahead (0.4.0: SPOKE-8 type and stage, README fork notes, plan doc). Production runs the fork at `ghcr.io/ogl33t/spokes:sha-9ce051e` on kdev3 (stack `ogl33t/stacks` `kdev3/spokes/compose.yaml`, data bind-mounted at `/data`, nightly backups in `/data/backups`).

The schemas diverged at version 4:

| user_version | Fork (production) | Upstream |
|---|---|---|
| 4 | `work_type` (bug, feature, chore, idea, epic) + `stage` (idea, backlog, brainstormed, understood, planned, in_progress, in_review, done) | `source TEXT` |
| 5 | — | `work_type` (adds `spike`) + `refinement` (idea, brainstormed, understood, planned, ready) |
| 6 | — | `tracked_at TEXT` |

Upstream's build on the production database would skip its step 4 (no `source`) and fail on step 5 (duplicate `work_type`). Brandon decided (2026-11-30): adopt upstream's model (refinement for readiness, status for execution), map the values below, and set status where a dropped stage named execution. Production spokes-view (0.7.0, `ogl33t/spokes-view`) reads `stage` from `/api`; it gets a small patch to read `refinement` first, deployed before the spokes upgrade. The full spokes-view upstream merge is SPOKE-389 (not in this plan).

Production values on 2026-11-30 (389 nodes): stage idea 74, backlog 57 (50 open, 2 done, 5 dropped), understood 2, planned 5, in_progress 15 (13 open, 1 done, 1 waiting), in_review 4 (2 open, 1 in_progress, 1 done), done 84 (all done).

## Shared contracts

**Mapping (stage → refinement):** idea→idea, brainstormed→brainstormed, understood→understood, planned→planned, backlog→idea, in_progress→ready, in_review→ready, done→NULL, NULL→NULL.

**Status rule:** a node whose stage is `in_progress` or `in_review` **and** whose status is `open` gets status `in_progress` (no claim: `claimed_by` and `claim_expires` stay NULL). Every other status is unchanged.

**Fork-v4 detection:** `PRAGMA user_version` = 4 **and** `nodes` has a column named `stage` (`PRAGMA table_info(nodes)`). An upstream v4 database has `source` and no `stage`.

## Steps

The spokes gate: `cd ~/dev/spokes && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
The spokes-view gate: `cd ~/dev/spokes-view/web && npm run lint && npm run format:check && npm run typecheck && npm test && npm run build`, then `cd .. && cargo test && cargo clippy --all-targets -- -D warnings`.

### Step 1: Merge upstream into a spokes branch
**Independent.** Repo `~/dev/spokes`, branch `sync-upstream` (the main session creates it off `main` before dispatch and runs `git merge --no-ff --no-commit upstream/main`; the step resolves the 17 conflicts and the main session commits).
- Conflicted files: `Cargo.toml`, `Cargo.lock`, `README.md`, `docs/plans/spoke-8-type-and-stage.md`, `src/db/migrations.rs`, `src/db/mod.rs`, `src/format.rs`, `src/model.rs`, `src/store/{add,mod,next,search,update,view}.rs`, `src/tools/{args,mod}.rs`, `tests/api_http.rs`.
- Rule: **take upstream's side for all code and tests** (upstream already contains SPOKE-8, reworked as `refinement`). `Cargo.toml`/`Cargo.lock`: upstream's, then set `version = "0.35.0"` in `Cargo.toml` and the `spokes` entry of `Cargo.lock` (the git hooks are not used on macOS). `docs/plans/spoke-8-type-and-stage.md`: upstream's. `README.md`: upstream's, plus the fork's section about the ogl33t fork (images at `ghcr.io/ogl33t/spokes`, deployed from `ogl33t/stacks` `kdev3/spokes`) from commit `e757d46`, adapted so it does not contradict upstream's deploy text (say the fork deploys from `ogl33t/stacks`, image pinned to `sha-<7>`).
- `src/db/migrations.rs` must equal upstream's exactly after this step (the bridge is Step 2).
- Check `.github/workflows/release.yml` still uses `ghcr.io/${{ github.repository_owner }}/spokes`.
**Acceptance:** no conflict markers (`git diff --check` and `grep -rn '^<<<<<<<\|^>>>>>>>' src tests README.md Cargo.toml` print nothing); `git diff upstream/main -- src tests` is empty except `Cargo` version; the gate passes.
**Verify:** the spokes gate.

### Step 2: Bridging migration for the fork's v4 database
**Depends on Step 1.** Files: `src/db/migrations.rs`, new `src/db/fork_bridge.rs` (declare it in `src/db/mod.rs`), tests in `fork_bridge.rs`.
- In `apply_to` (before the version loop), if the database is fork-v4 (Shared contracts), run `fork_bridge::convert(&tx)` in one transaction, then set `PRAGMA user_version = 5`, then let the normal loop apply step 6. Do not edit any shipped step in `STEPS`.
- `convert` does, in order, with plain SQL (rusqlite is bundled, SQLite ≥ 3.35, so `DROP COLUMN` and `RENAME COLUMN` work; no table rebuild):
  1. `ALTER TABLE nodes ADD COLUMN source TEXT`.
  2. Re-type `work_type` so it allows `spike`: add `work_type_new` with upstream's CHECK (`'bug','feature','chore','idea','epic','spike'`), copy, `DROP COLUMN work_type`, `RENAME COLUMN work_type_new TO work_type`.
  3. `ADD COLUMN refinement TEXT CHECK (refinement IN ('idea','brainstormed','understood','planned','ready'))`; fill it with the mapping.
  4. Status rule from Shared contracts.
  5. For every node whose refinement or status changed, write one `events` row with type `updated`, agent `migration`, and a detail in the same shape `src/store/update.rs` uses for field changes (read `log_event` and the detail format there and reuse them), naming the old stage and the new refinement/status.
  6. `DROP COLUMN stage`.
  7. If any `nodes` index or the FTS index references the changed columns, keep it valid (check `src/db` and `src/store/fts.rs`; the FTS table is keyed by node id and does not hold work_type/stage, so no reindex is expected; confirm).
- Log one `tracing::info!` line with counts per mapping.
**Acceptance:** unit tests build a fork-v4 database by applying upstream steps 1–3 and then the fork's old step 4 SQL (copy it into the test as a constant: `ALTER TABLE nodes ADD COLUMN work_type TEXT CHECK (work_type IN ('bug','feature','chore','idea','epic')); ALTER TABLE nodes ADD COLUMN stage TEXT CHECK (stage IN ('idea','backlog','brainstormed','understood','planned','in_progress','in_review','done'));`), insert nodes covering every stage × status pair from Context plus a node with type and no stage, run `apply`, and assert: user_version = `latest()`; the column set of `nodes` equals a freshly created upstream database's; every refinement and status per the contracts; claims untouched; `spike` accepted by `work_type`; one `updated` event per changed node; an upstream v4 database (with `source`) is **not** touched by the bridge; a fresh database still migrates to latest. The whole existing suite passes.
**Verify:** the spokes gate.

### Step 3: Rehearsal on a copy of production (main session)
**Depends on Step 2.**
- On kdev3: `ssh kdev3 docker exec spokes /usr/local/bin/spokes backup /data/backups` (one more backup file in the existing rotation). Copy the newest `spokes-*.db` from `/host/path/to/projects/spokes/data/backups/` to the scratchpad with `scp`.
- Before snapshot: `sqlite3 <copy> "SELECT id,status,stage,work_type,claimed_by FROM nodes"` to a file; count rows.
- Run the merged debug build on a second copy (`SPOKES_DB=<copy2>` or the server's DB setting from README, bound to `127.0.0.1:<port>`), let it start, then compare with a Python script: same ids; refinement/status per contracts for every row; `PRAGMA user_version` = 6; `GET /api/tree?root=1&depth=10&include_closed=true` returns 389+ nodes with `refinement`; an MCP `get`/`search`/`next` over HTTP works (stalled section lists the 15 converted nodes).
**Acceptance:** the script reports zero mismatches; numbers go into the PR body.
**Verify:** the script's output.

### Step 4: spokes-view reads refinement
**Independent** (other repo). Repo `~/dev/spokes-view`, branch `refinement-compat` off `main`. Files: `web/src/types.ts`, `web/src/format.ts`, `web/src/format.test.ts`, `web/src/kanban.ts`, `web/src/kanban.test.ts`, `web/src/backlog.ts`, `web/src/backlog.test.ts`, `web/src/TypeStageChips.tsx`, `web/src/palette.test.ts` (only if a new chip colour needs a contrast test), `Cargo.toml`, `Cargo.lock`.
- `ViewNode` gains `refinement?: Refinement | null` (`'idea' | 'brainstormed' | 'understood' | 'planned' | 'ready'`). A single helper (in `format.ts`) returns the node's stage-or-refinement value: `refinement` when the key is present on the node, else `stage`. Every place that reads `n.stage` goes through it.
- Labels and chip colours exist for `ready` (label "Ready").
- Kanban grouped by stage: if any loaded node has a `refinement` key, the columns are idea, brainstormed, understood, planned, ready (plus "None"); otherwise the current stage columns. Backlog's Stage filter offers the same set as the data.
- UI text keeps the word "Stage" (no rename in this patch).
- Bump version to `0.7.1` in `Cargo.toml` and `Cargo.lock`.
**Acceptance:** tests cover both shapes (a node with `stage` only, a node with `refinement`), the Kanban column set for each, and the `ready` label; the gate passes; a run against production (`SPOKES_VIEW_SERVERS="Home=http://kdev3:10050"`, still the old server) shows stage chips and Kanban Stage columns as before.
**Verify:** the spokes-view gate.

## Batches

| Batch | Steps | Model | Notes |
|---|---|---|---|
| 1 | 1, 4 in parallel | 1: opus (conflict resolution across 17 files); 4: default | Different repos |
| 2 | 2 | opus (schema migration on production data) | |
| 3 | 3 | main session | Rehearsal |

## Delivery path

No new stack or image name: both images already exist and deploy through `ogl33t/stacks`. Order matters: spokes-view first.

1. **spokes-view:** commit Step 4 on `refinement-compat`, push, open a PR (`Part of SPOKE-388`; gate output pasted, since the fork has no PR CI), `/triage`. After Brandon approves: fast-forward `main`, push, delete the branch (`-d`, local and remote). The `release` run publishes `ghcr.io/ogl33t/spokes-view:sha-<7>`; confirm from the run log. Re-read stacks `AGENTS.md` "Deploying a new image"; set the tag on the spokes-view `image:` line of `kdev3/spokes/compose.yaml`; commit `spokes: deploy sha-<7>` to stacks `main`, push. Check `http://kdev3:10060` serves the new JS (contains `"Ready"`) and still shows stage chips.
2. **spokes:** commit Steps 1–2 on `sync-upstream` (the merge commit, then `feat:` for the bridge), push, PR (`Part of SPOKE-388`; gate and rehearsal output pasted), `/triage`. After Brandon approves: fast-forward `main`, push, delete the branch. The `release` run publishes `ghcr.io/ogl33t/spokes:sha-<7>`; confirm from the run log.
3. **Backup right before deploy:** `ssh kdev3 docker exec spokes /usr/local/bin/spokes backup /data/backups/pre-0.35.0.db`; confirm the file exists and its size is close to the nightly ones.
4. Set the tag on the spokes `image:` line of `kdev3/spokes/compose.yaml`, commit `spokes: deploy sha-<7>` to stacks `main`, push. Git Sync redeploys within ~5 minutes.
5. **Production check:** `curl http://kdev3:10050/api/tree?root=1&depth=1` reports version 0.35.0; the full tree has every node with `refinement`; Spokes MCP in this session: `get SPOKE-388`, `search`, `next` (the converted nodes show as stalled), `update` with `refinement`, a `tracked` read; container log has the bridge's counts line. `http://kdev3:10060` shows refinement chips and a Kanban Stage view with idea…ready columns.
6. Docs: README fork section (Step 1), the plan's "What shipped". Then Stage Done on SPOKE-388.

## Stops

- Step 1 finds a conflict where upstream's side drops something the fork needs beyond the README section.
- The rehearsal reports any mismatch, a lost node, or the server refusing the copy.
- SSH to kdev3 or the backup command fails.
- The release run fails for a reason not plainly fixable, or Git Sync has not redeployed after 15 minutes.
- The production check shows a missing node or a wrong refinement/status: stop and restore (Rollback).

## What "go ahead" authorizes

- Branches `sync-upstream` (spokes) and `refinement-compat` (spokes-view): commits, pushes, PRs, `/triage`.
- After Brandon approves each PR: fast-forward `main`, push, delete the branch locally and remotely.
- Let the `release` workflows publish `ghcr.io/ogl33t/spokes:sha-<7>` and `ghcr.io/ogl33t/spokes-view:sha-<7>`.
- On kdev3: `docker exec spokes /usr/local/bin/spokes backup ...` (writes backup files only) and `scp` of a backup to the Mac scratchpad.
- Two commits to `ogl33t/stacks` `main`: `spokes: deploy sha-<7>` for spokes-view, then for spokes (image lines in `kdev3/spokes/compose.yaml` only), and push.
- Spokes node updates on SPOKE-388 and its batch/step nodes.

Not authorized: tags, `spokes restore` on production (only after asking), other stacks, pushes to upstream, changes to bk-flow, new dependencies, Postgres.

## Rollback

- PRs: close them; delete the branches.
- Merges to `main`: `git revert` on a branch, PR, merge.
- spokes-view deploy: pin the previous `sha-f86d32b` (it reads `stage` only; harmless while spokes is old).
- spokes deploy: the old 0.4.0 image refuses the upgraded database. Pin `sha-9ce051e` back **and** run `docker run --rm -v <data path>:/data ghcr.io/ogl33t/spokes:sha-9ce051e restore /data/backups/pre-0.35.0.db` with the container stopped (writes after the deploy are lost). Ask Brandon first.
- Images: nothing to delete; old tags stay in GHCR.

## Risks

- **Data:** the bridge rewrites columns on production. Covered by unit tests, the rehearsal on a real copy, and the pre-deploy backup.
- **MCP clients:** `stage` is refused after the deploy; this session's Spokes tools must use `refinement`. bk-flow's notes `Stage:` lines are unaffected.
- **Stalled noise:** 15 nodes become unclaimed `in_progress` and show as stalled in `next` until claimed, finished or released. Intended.
- **Future upstream merges:** the bridge only runs on a fork-v4 database, so later upstream steps apply normally; keep `STEPS` identical to upstream.
- **spokes-view between deploys:** the patch handles both API shapes, so the order cannot break it.

## What shipped (2026-11-30)

All four steps, merged and deployed on kdev3.

- **spokes 0.35.0** (`ogl33t/spokes#2`, risk:full): upstream 0.34.0 merged (code and tests verbatim), README fork deploy notes, and `src/db/fork_bridge.rs` hooked into `apply_to`. Image `ghcr.io/ogl33t/spokes:sha-c3ecc7d`, stacks commit `spokes: deploy sha-c3ecc7d`.
- **spokes-view 0.7.1** (`ogl33t/spokes-view#7`, risk:light): `stageOf` reads `refinement` when the key is present, `stageSetFor` picks the Kanban columns and Backlog filter set, `ready` label and chip. Image `ghcr.io/ogl33t/spokes-view:sha-d5aed63`, deployed first (stacks `spokes: deploy sha-d5aed63`).

**Tested how**
- Gates: spokes 150 unit (8 bridge tests) + 18 api_http + 1 backup + 43 mcp_http; spokes-view 217 web tests, cargo test, clippy, lint, format, typecheck, build.
- Rehearsal on `spokes-20261130-164347.db`: 398 -> 398 nodes, 0 mismatches (refinement, status, work_type, claims), 16 conversions, 158 migration events, user_version 6; API and MCP get/search/next/update exercised; view against it shows idea…ready columns.
- Production: backup `pre-0.35.0.db` (1,540,096 bytes) taken right before the pin. Bridge log: `changed=157 started_to_in_progress=15`. Live tree vs that backup: 398 -> 398 nodes, 0 mismatches, 15 conversions, no `stage` keys. MCP over HTTP: get, search, next (converted nodes stalled under NEEDS YOU), `update refinement: ready` on SPOKE-388, `search tracked: true`. `kdev3:10060` shows Ready chips and Kanban columns Idea, Brainstormed, Understood, Planned, Ready, No stage.

**Deviations**
- Plan copy lives in this repo (spokes), not spokes-view.
- Counts moved since planning: 16 conversions at rehearsal, 15 in production (one in_progress node was finished in between).
- Nodes with stage `done` get no event; their old stage survives only in backups.
- Step 4 also touched `BacklogApp.tsx`, `styles.css`, `kanban.css`. `Legend.tsx` still lists the old 8 stages (left for SPOKE-389).
- README said `compose.yml`; corrected to `compose.yaml`.
- This Claude Code session's Spokes MCP tool schemas were cached from before the upgrade (still listing `stage`), so the `update refinement` and tracked checks ran over HTTP. A new session picks up the new schemas.

**Untested / open**
- Triage questions not acted on: spokes-view Backlog filter keeping a stage value that is no longer offered (e.g. `backlog` after the switch); `stageOf` ignoring `stage` when a `refinement` key exists. Upstream additions came along unreviewed by the fork: `.trivyignore` waiver for a libzstd CVE until 2026-12-26, scheduled `base-image-watch.yml`, docker/login-action bump.
- Kanban cards overlap neighbouring columns in long columns; pre-existing in 0.7.0, not caused by this work.
