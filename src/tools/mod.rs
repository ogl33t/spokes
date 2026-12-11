//! The MCP surface: tool definitions, descriptions and server instructions.

pub mod args;
pub mod batch;

use std::sync::{Arc, Mutex};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use rusqlite::Connection;

use crate::store::ToolResult;
use args::{
    AddArgs, AnswerArgs, AskArgs, ClaimArgs, FocusArgs, GetArgs, GuideArgs, MoveArgs, NextArgs,
    RecentArgs, ReleaseArgs, SearchArgs, SetStatusArgs, UpdateArgs,
};
use batch::{BatchArgs, Call};

/// The one SQLite connection, shared by every request.
pub type Db = Arc<Mutex<Connection>>;

/// Conventions every model gets on connect. Keep it to a few lines.
pub const INSTRUCTIONS: &str = "\
Spokes is one tree of to-dos. IDs look like SPOKE-12 (a bare 12 also works). The root is SPOKE-1 \"To do\".
Areas (kind area: Home, Work) hold work forever and never finish; tasks get done or dropped. Nothing is deleted.
Nothing closes over unfinished work: done or dropped is refused while anything under the node is unfinished.
An ordered parent's children are steps: only the first unfinished one is actionable (marked <- next).
- Two or more actions? Make one batch call, not one call each: its steps run in order, and \"$N\" in an id argument is the node step N added.
- \"What should I do?\" -> next (scope narrows it to one subtree).
- To find something (\"my server\"), search first, with several keywords at once: names, synonyms, likely spellings. A number or SPOKE-958 finds that node first. Nodes matching more of the rarer words rank first; much weaker matches are left out (match: \"any\" lists them, \"all\" needs every word) and the footer gives the offset for the next page. Each result shows its last 3 ancestors with ids, so you can add under one directly; ask the user only if it is truly ambiguous.
- Search before adding, so the node lands under the right parent. add refuses a second unfinished node with the same title under one parent and names likely duplicates elsewhere.
- Write a whole plan in one add with nested children. Give every new node 2 to 5 aliases (synonyms, plain spelling, what you'd call it out loud). Long detail goes in notes, not the title.
- Priority: level 1-4 (inherits downward) for \"this matters\"; focus for the short ranked top list.
- When the user's own words started a node, pass them exactly as typed in source (never a summary). It is kept apart from notes and only grows (source_append). +source means it exists; get notes: true shows it.
- +notes means a body exists; read it with get notes: true. Record progress with update notes_append.
- Before working on a task, claim it so other agents skip it; finish with set_status done, or release it with a note. Pass the same agent label (e.g. opus-red) on every call this session; it renews your claim. Don't mention it to the user.
- Orchestrating: claim the project, write the plan as children, hand step ids to workers; each worker claims its own step with its own agent label.
- Dates are YYYY-MM-DD in the user's time zone. defer_until hides a node until then. Repeating chores and bills: add with recur (\"every 2 weeks\"); set_status done brings it back with the next due date.
- Three independent fields: status (is it finished? open, in_progress, waiting, done, dropped; claim and ask set the middle two), refinement (can an agent start it? idea, brainstormed, understood, planned, ready) and type (bug, feature, chore, idea, epic, spike). Refinement and type are optional: leave them unset unless you know. Call guide for what every state means.
- When the user asks to track a node (\"track SPOKE-1017\"), update it with tracked: true; spokes-view lists tracked nodes with their progress. Tracking changes nothing else.
- Leftover work (dead claims, finished parents left open): search with only state, claimed_by or untouched_days; next does not show all of it.
- Ask rather than guess: if you need the user, call ask with the exact question and stop work on that task. When the user replies, record it with answer.";

/// One MCP server instance. Built per request (the transport is stateless), so it only
/// holds the shared database handle and a clone of the prebuilt tool router.
#[derive(Clone)]
pub struct Spokes {
    db: Db,
    tool_router: ToolRouter<Self>,
    /// `SPOKES_TZ`: decides what "today" is for due dates and deferrals.
    tz: chrono_tz::Tz,
    /// `SPOKES_HINTS`: when false, no reply gets a "Next: " hint line.
    hints: bool,
}

#[tool_router]
impl Spokes {
    /// The tool router, built once at startup and cloned into each request's server.
    pub fn router() -> ToolRouter<Self> {
        Self::tool_router()
    }

    pub fn new(db: Db, tool_router: ToolRouter<Self>, tz: chrono_tz::Tz, hints: bool) -> Self {
        Self {
            db,
            tool_router,
            tz,
            hints,
        }
    }

    /// Runs a store operation on the blocking pool so SQLite never stalls the runtime.
    async fn run<F>(&self, op: F) -> ToolResult
    where
        F: FnOnce(&mut Connection) -> ToolResult + Send + 'static,
    {
        let db = self.db.clone();
        let hints = self.hints;
        tokio::task::spawn_blocking(move || {
            // A panic mid-call rolls its transaction back, so a poisoned lock is safe to reuse.
            let mut conn = db.lock().unwrap_or_else(|p| p.into_inner());
            crate::hints::with_enabled(hints, || op(&mut conn))
        })
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "tool task failed");
            Err("Internal error. Try again; if it persists, check the server log.".to_string())
        })
    }

    /// Runs one tool call through [`Call::run`], the one map from a tool to its store
    /// operation, so a tool behaves the same alone and as a batch step.
    async fn call(&self, call: Call) -> ToolResult {
        let tz = self.tz;
        self.run(move |c| call.run(c, tz)).await
    }

    #[tool(
        description = "Explains every field and state in one page: status, refinement, type, ordered steps, how to work a task. Call it once if unsure what a state means; it changes nothing."
    )]
    async fn guide(&self, Parameters(args): Parameters<GuideArgs>) -> ToolResult {
        self.call(Call::Guide(args)).await
    }

    #[tool(
        description = "What to work on next, one line per work item: what needs the user, the focus list, what is due or overdue, then open work by priority level, and a few stale items. Use scope to look under one node, type or refinement to filter."
    )]
    async fn next(&self, Parameters(args): Parameters<NextArgs>) -> ToolResult {
        self.call(Call::Next(args)).await
    }

    #[tool(
        description = "Find nodes by keywords. Pass several at once as alternatives (\"server homelab nas proxmox\"): names, synonyms, likely spellings. Tolerates typos. A node id (958, SPOKE-958) puts that node first. Each result shows its path (last 3 ancestors with ids; full_paths for all). Nodes matching more of the rarer words rank first and much weaker matches are left out (match: \"any\" for all, \"all\" to need every word). Search before adding. type, refinement and tracked filter; with an empty query they list every match. To find leftover work, filter by state (stalled, claimed, in_progress, waiting, open, children_done, under_closed), claimed_by or untouched_days: it also lists tasks under held or waiting parents, with the holder and claim expiry."
    )]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> ToolResult {
        self.call(Call::Search(args)).await
    }

    #[tool(
        description = "The most recently added nodes, newest first, by creation time, each with id, title, path and when it was added. Use for \"the last thing I added\" or \"start the spoke I just added\", then claim or get the id."
    )]
    async fn recent(&self, Parameters(args): Parameters<RecentArgs>) -> ToolResult {
        self.call(Call::Recent(args)).await
    }

    #[tool(
        description = "Put a node (any depth) on the short global ranked focus list, move it (rank 1 = top, or before/after another entry), or take it off (remove: true). Keep the list to about 10."
    )]
    async fn focus(&self, Parameters(args): Parameters<FocusArgs>) -> ToolResult {
        self.call(Call::Focus(args)).await
    }

    #[tool(
        description = "Show one node, its path (last 3 ancestors with ids; full_paths for all), who holds it, and an outline of its children (depth levels, default 1). Ordered steps are numbered and the actionable one is marked <- next. Notes only with notes: true; recent history with history: true."
    )]
    async fn get(&self, Parameters(args): Parameters<GetArgs>) -> ToolResult {
        self.call(Call::Get(args)).await
    }

    #[tool(
        description = "Create a task or area under a parent (default: the root), or a whole plan in one call via nested children (set ordered: true on the parent for sequential steps). To add several nodes under a parent that already exists, pass parent and children and leave title out: they go in in order, in one call, and the reply lists each new id. Returns the created tree: each new node's id, kind and title, indented by depth. before or after (a sibling id) places the new node next to it, and then parent may be omitted; without either it goes last. Include 2 to 5 aliases. A second unfinished node with the same title (case and punctuation ignored) under the same parent is refused, naming the one that exists; the reply lists likely duplicates elsewhere. Optional type (bug, feature, chore, idea, epic, spike) and refinement (idea, brainstormed, understood, planned, ready) per node, and tracked: true to mark one the user follows. A field add does not take (status, position...) is refused by name and nothing is created."
    )]
    async fn add(&self, Parameters(args): Parameters<AddArgs>) -> ToolResult {
        self.call(Call::Add(args)).await
    }

    #[tool(
        description = "Change a node's fields (title, kind, ordered, priority, type, refinement, tracked, due, defer_until, aliases), replace its notes, append to them with notes_append, or append the user's words with source_append (the source itself is never replaced)."
    )]
    async fn update(&self, Parameters(args): Parameters<UpdateArgs>) -> ToolResult {
        self.call(Call::Update(args)).await
    }

    #[tool(
        description = "Mark nodes done, dropped (won't do; there is no delete) or open (reopen). A node closes (done or dropped) only when nothing under it is unfinished: finish, drop or move what is under it first, or pass those ids in the same call; the refusal lists them and says which are claimed or waiting. Close only what is really finished or no longer wanted. Reopening needs the nodes above it open too (pass them together). Areas can be dropped but never done. A repeating task marked done comes back with its next due date; dropping it stops it."
    )]
    async fn set_status(&self, Parameters(args): Parameters<SetStatusArgs>) -> ToolResult {
        self.call(Call::SetStatus(args)).await
    }

    #[tool(
        name = "move",
        description = "Reparent a node (parent) and/or reorder it among its siblings (before or after a sibling id). Its id and children come with it."
    )]
    async fn move_node(&self, Parameters(args): Parameters<MoveArgs>) -> ToolResult {
        self.call(Call::Move(args)).await
    }

    #[tool(
        description = "Take a task before working on it: it leaves next for everyone else until you finish (set_status done), release or ask. The lease (default 60 min) renews with every write you make on it. Refused only if another agent holds that same task; claims above or below it do not block it. Claiming a task with open children names them: claim the one you are working on too."
    )]
    async fn claim(&self, Parameters(args): Parameters<ClaimArgs>) -> ToolResult {
        self.call(Call::Claim(args)).await
    }

    #[tool(
        description = "Give a claimed task back without finishing it. It returns to the queue; the note (where you got to, why) is added to its notes."
    )]
    async fn release(&self, Parameters(args): Parameters<ReleaseArgs>) -> ToolResult {
        self.call(Call::Release(args)).await
    }

    #[tool(
        description = "Hand a question to the user instead of guessing. The task waits at the top of next under NEEDS YOU until answered; stop work on it."
    )]
    async fn ask(&self, Parameters(args): Parameters<AskArgs>) -> ToolResult {
        self.call(Call::Ask(args)).await
    }

    #[tool(
        description = "Record the user's reply to a waiting task's question. The Q&A is added to its notes and the task is open again for an agent to claim."
    )]
    async fn answer(&self, Parameters(args): Parameters<AnswerArgs>) -> ToolResult {
        self.call(Call::Answer(args)).await
    }

    #[tool(
        description = "Run several Spokes tool calls in one call, in order. steps is a list of {\"tool\": name, \"args\": {...}}, where args is exactly what that tool takes on its own. Each step commits or fails on its own: a failing step does not stop the rest, and earlier steps stay applied. The reply is short: a read step (next, search, recent, get, guide) gets a \"## N tool\" section holding its reply; every other step gets one line, \"N tool ids: ok\" (an add lists the ids it created), or \"failed: \" with the error, or \"skipped: \" with the reason. At most one \"Next: \" hint, at the end. A later step can name a node an earlier add created as \"$N\" (N = that step's number) in any id argument (id, ids, parent, before, after, scope); if step N failed, was skipped or created no node, the step using it is skipped and says why. At most 50 steps; batch cannot run inside batch. agent fills in every step that takes one and names none."
    )]
    async fn batch(&self, Parameters(args): Parameters<BatchArgs>) -> ToolResult {
        let tz = self.tz;
        self.run(move |c| batch::run(c, args, tz)).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Spokes {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("spokes", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}
