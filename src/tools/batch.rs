//! The `batch` tool: many tool calls in one MCP call (SPOKE-857).
//!
//! [`Call`] is the one map from a tool to its store operation. The MCP tool methods and
//! batch steps both run through [`Call::run`], so a step behaves exactly as the tool does
//! on its own: the same argument types, the same transaction, the same reply.

use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::args::{
    AddArgs, AnswerArgs, AskArgs, ClaimArgs, FocusArgs, GetArgs, GuideArgs, MoveArgs, NextArgs,
    RecentArgs, ReleaseArgs, SearchArgs, SetStatusArgs, UpdateArgs,
};
use crate::format::today_in;
use crate::model::NodeId;
use crate::store::{self, ToolResult};

/// The most steps one batch runs. All of them hold the one SQLite lock in turn.
pub const MAX_STEPS: usize = 50;

/// The tools a step may name, as the batch schema lists them.
const TOOLS: [&str; 14] = [
    "next",
    "search",
    "recent",
    "focus",
    "get",
    "add",
    "update",
    "set_status",
    "move",
    "claim",
    "release",
    "ask",
    "answer",
    "guide",
];

/// The arguments that name one node, where a step may write "$N" (SPOKE-859).
const ID_FIELDS: [&str; 5] = ["id", "parent", "before", "after", "scope"];

/// The arguments that list nodes, whose entries may each be "$N".
const ID_LIST_FIELDS: [&str; 1] = ["ids"];

/// The tools whose arguments take an `agent` label, so the batch's label fills it in.
const TAKES_AGENT: [&str; 8] = [
    "add",
    "update",
    "set_status",
    "move",
    "focus",
    "claim",
    "release",
    "ask",
];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BatchArgs {
    /// The calls to make, in order (at most 50). Each is {"tool": "update", "args": {...}}, where args is exactly what that tool takes on its own. In an id argument (id, ids, parent, before, after, scope), "$N" names the node step N created with add.
    #[schemars(with = "Vec<Step>")]
    pub steps: Vec<Value>,
    /// Your agent label, the same all session (e.g. "opus-red"). Used by every step that takes one and does not name its own. No need to mention it to the user.
    pub agent: Option<String>,
}

// Parsed per step, so a malformed step fails alone.
/// One call: a Spokes tool and its arguments.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Step {
    /// The tool to call.
    #[schemars(with = "StepTool")]
    tool: String,
    /// That tool's arguments, as it takes them on its own. Omit for none.
    args: Option<Value>,
}

// Never built: it only gives the schema the names a step's `tool` may take.
/// A Spokes tool a step can call.
#[derive(JsonSchema)]
#[schemars(rename_all = "snake_case")]
#[allow(dead_code)]
enum StepTool {
    Next,
    Search,
    Recent,
    Focus,
    Get,
    Add,
    Update,
    SetStatus,
    Move,
    Claim,
    Release,
    Ask,
    Answer,
    Guide,
}

/// A tool call with its arguments parsed.
pub enum Call {
    Guide(GuideArgs),
    Next(NextArgs),
    Search(SearchArgs),
    Recent(RecentArgs),
    Focus(FocusArgs),
    Get(GetArgs),
    Add(AddArgs),
    Update(UpdateArgs),
    SetStatus(SetStatusArgs),
    Move(MoveArgs),
    Claim(ClaimArgs),
    Release(ReleaseArgs),
    Ask(AskArgs),
    Answer(AnswerArgs),
}

impl Call {
    /// Parses `args` as the arguments of `tool`, with the same types the tool itself uses.
    fn parse(tool: &str, args: Value) -> Result<Call, String> {
        fn de<T: serde::de::DeserializeOwned>(tool: &str, args: Value) -> Result<T, String> {
            serde_json::from_value(args)
                .map_err(|e| format!("Invalid arguments for {tool}: {e}. Nothing was changed."))
        }
        Ok(match tool {
            "guide" => Call::Guide(de(tool, args)?),
            "next" => Call::Next(de(tool, args)?),
            "search" => Call::Search(de(tool, args)?),
            "recent" => Call::Recent(de(tool, args)?),
            "focus" => Call::Focus(de(tool, args)?),
            "get" => Call::Get(de(tool, args)?),
            "add" => Call::Add(de(tool, args)?),
            "update" => Call::Update(de(tool, args)?),
            "set_status" => Call::SetStatus(de(tool, args)?),
            "move" => Call::Move(de(tool, args)?),
            "claim" => Call::Claim(de(tool, args)?),
            "release" => Call::Release(de(tool, args)?),
            "ask" => Call::Ask(de(tool, args)?),
            "answer" => Call::Answer(de(tool, args)?),
            "batch" => {
                return Err(
                    "batch cannot run inside batch. Put its steps in this batch instead."
                        .to_string(),
                );
            }
            other => {
                return Err(format!(
                    "Unknown tool \"{other}\". A step takes one of: {}.",
                    TOOLS.join(", ")
                ));
            }
        })
    }

    /// Runs the call. `tz` decides what "today" is.
    pub fn run(self, conn: &mut Connection, tz: chrono_tz::Tz) -> ToolResult {
        self.run_noting_created(conn, tz).map(|(reply, _)| reply)
    }

    /// Runs the call, also returning the node it created, if it is an `add`: the top node
    /// (see [`store::add_returning_top`]). A later batch step's "$N" names that node.
    fn run_noting_created(
        self,
        conn: &mut Connection,
        tz: chrono_tz::Tz,
    ) -> Result<(String, Option<NodeId>), String> {
        if let Call::Add(args) = self {
            return store::add_returning_top(conn, args).map(|(reply, top)| (reply, Some(top)));
        }
        let reply = match self {
            Call::Guide(_) => Ok(crate::guide::GUIDE.to_string()),
            Call::Next(args) => store::next(conn, args, today_in(tz)),
            Call::Search(args) => store::search(conn, args, today_in(tz), tz),
            Call::Recent(args) => store::recent(conn, args, tz),
            Call::Focus(args) => store::focus(conn, args),
            Call::Get(args) => store::get(conn, args, tz),
            Call::Add(args) => store::add(conn, args),
            Call::Update(args) => store::update(conn, args),
            Call::SetStatus(args) => store::set_status(conn, args, today_in(tz)),
            Call::Move(args) => store::move_node(conn, args),
            Call::Claim(args) => store::claim(conn, args, tz),
            Call::Release(args) => store::release(conn, args, tz),
            Call::Ask(args) => store::ask(conn, args, tz),
            Call::Answer(args) => store::answer(conn, args, tz),
        }?;
        Ok((reply, None))
    }
}

/// How a step ended, kept so that a later step's "$N" can name what it created.
enum Outcome {
    /// It ran and created this node (an `add`).
    Created(NodeId),
    /// It ran and created no node; the tool is kept to say so.
    Ran(String),
    Failed,
    Skipped,
}

/// Runs every step in order, each on its own; a failing step does not stop the rest.
/// The reply has one section per step, headed with its number and tool.
pub fn run(conn: &mut Connection, args: BatchArgs, tz: chrono_tz::Tz) -> ToolResult {
    if args.steps.is_empty() {
        return Err("A batch needs at least one step: steps: [{\"tool\": \"get\", \"args\": {\"id\": \"SPOKE-1\"}}].".to_string());
    }
    if args.steps.len() > MAX_STEPS {
        return Err(format!(
            "A batch takes at most {MAX_STEPS} steps; this one has {}. Nothing was run. Split it into smaller batches.",
            args.steps.len()
        ));
    }
    let agent = args.agent.as_deref();
    let total = args.steps.len();
    let mut done: Vec<Outcome> = Vec::with_capacity(total);
    let mut sections = Vec::with_capacity(total);
    for (i, step) in args.steps.into_iter().enumerate() {
        let n = i + 1;
        let (tool, ran) = run_step(conn, step, agent, &done, total, tz);
        let (section, outcome) = match ran {
            Ran::Ok(text, created) => (
                format!("## {n} {tool}\n{text}"),
                created.map_or_else(|| Outcome::Ran(tool.clone()), Outcome::Created),
            ),
            Ran::Failed(e) => (format!("## {n} {tool}: failed\n{e}"), Outcome::Failed),
            Ran::Skipped(why) => (format!("## {n} {tool}: skipped\n{why}"), Outcome::Skipped),
        };
        sections.push(section);
        done.push(outcome);
    }
    Ok(sections.join("\n\n"))
}

/// What became of one step.
enum Ran {
    /// Its reply, and the node it created if any.
    Ok(String, Option<NodeId>),
    Failed(String),
    /// Not run: a "$N" in it named no node; the reason.
    Skipped(String),
}

/// Runs one step. Returns the tool name to head its section with, and its outcome.
/// `done` holds the outcomes of the steps before it, `total` counts every step.
fn run_step(
    conn: &mut Connection,
    step: Value,
    agent: Option<&str>,
    done: &[Outcome],
    total: usize,
    tz: chrono_tz::Tz,
) -> (String, Ran) {
    let step: Step = match serde_json::from_value(step) {
        Ok(s) => s,
        Err(e) => {
            return (
                "step".to_string(),
                Ran::Failed(format!(
                    "A step is {{\"tool\": ..., \"args\": {{...}}}} with the tool's own arguments under args: {e}. Nothing was run for this step."
                )),
            );
        }
    };
    let mut args = match step_args(&step.tool, step.args, agent) {
        Ok(args) => args,
        Err(e) => return (step.tool, Ran::Failed(e)),
    };
    // Resolved just before the step runs, so it sees every earlier step's outcome.
    if let Err(why) = resolve_refs(&mut args, done, total) {
        return (step.tool, Ran::Skipped(why));
    }
    let ran = match Call::parse(&step.tool, Value::Object(args))
        .and_then(|call| call.run_noting_created(conn, tz))
    {
        Ok((reply, created)) => Ran::Ok(reply, created),
        Err(e) => Ran::Failed(e),
    };
    (step.tool, ran)
}

/// Replaces each "$N" in the step's node-id arguments with the node step N created.
/// `done` holds the earlier steps' outcomes, so this step is number `done.len() + 1`.
/// Text arguments (title, notes...) are left as written. An Err is why the step is
/// skipped: "$N" names a later step, no step, or one that failed, was skipped or made no node.
fn resolve_refs(
    args: &mut Map<String, Value>,
    done: &[Outcome],
    total: usize,
) -> Result<(), String> {
    for (key, value) in args.iter_mut() {
        if ID_FIELDS.contains(&key.as_str()) {
            resolve_one(key, value, done, total)?;
        } else if ID_LIST_FIELDS.contains(&key.as_str())
            && let Value::Array(items) = value
        {
            for item in items {
                resolve_one(key, item, done, total)?;
            }
        }
    }
    Ok(())
}

/// Resolves `value` in place if it is a "$N" reference; any other value is left alone.
fn resolve_one(key: &str, value: &mut Value, done: &[Outcome], total: usize) -> Result<(), String> {
    let Some(text) = value.as_str() else {
        return Ok(());
    };
    let Some(n) = step_ref(text) else {
        return Ok(());
    };
    let here = done.len() + 1;
    let skipped = |why: String| {
        Err(format!(
            "{key} \"{text}\" {why}, so this step was not run and nothing was changed."
        ))
    };
    if n == 0 || n > total {
        return skipped(format!("names no step: steps are numbered 1 to {total}"));
    }
    if n >= here {
        let which = if n == here {
            "this step itself"
        } else {
            "a later step"
        };
        return skipped(format!(
            "is a forward reference to {which}: \"$N\" can only name an earlier step"
        ));
    }
    match &done[n - 1] {
        Outcome::Created(id) => {
            *value = Value::String(id.to_string());
            Ok(())
        }
        Outcome::Ran(tool) => skipped(format!(
            "names step {n}, a {tool}, which created no node (only add does)"
        )),
        Outcome::Failed => skipped(format!("names step {n}, which failed")),
        Outcome::Skipped => skipped(format!("names step {n}, which was skipped")),
    }
}

/// The step number in a "$N" reference, or None if `text` is not one.
fn step_ref(text: &str) -> Option<usize> {
    let digits = text.strip_prefix('$')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Too many digits to be a step number is still a reference: to no step.
    Some(digits.parse().unwrap_or(usize::MAX))
}

/// A step's arguments as an object, with the batch's agent label filled in where the tool
/// takes one and the step names none.
fn step_args(
    tool: &str,
    args: Option<Value>,
    agent: Option<&str>,
) -> Result<Map<String, Value>, String> {
    let mut map = match args {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err(format!(
                "args must be an object of {tool}'s arguments. Nothing was run for this step."
            ));
        }
    };
    if let Some(agent) = agent
        && TAKES_AGENT.contains(&tool)
        && map.get("agent").is_none_or(Value::is_null)
    {
        map.insert("agent".to_string(), Value::String(agent.to_string()));
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::test_support::temp_db;

    fn batch(conn: &mut Connection, args: Value) -> ToolResult {
        let args: BatchArgs = serde_json::from_value(args).unwrap();
        run(conn, args, chrono_tz::UTC)
    }

    fn call(conn: &mut Connection, tool: &str, args: Value) -> String {
        Call::parse(tool, args)
            .unwrap()
            .run(conn, chrono_tz::UTC)
            .unwrap()
    }

    fn notes(conn: &mut Connection, id: &str) -> String {
        call(conn, "get", json!({"id": id, "notes": true}))
    }

    #[test]
    fn steps_run_in_order_and_a_failure_does_not_stop_the_rest() {
        let (mut conn, dir) = temp_db("batch-keep-going");
        call(&mut conn, "add", json!({"title": "Parent", "agent": "t"}));
        call(
            &mut conn,
            "add",
            json!({"parent": "SPOKE-2", "title": "Child"}),
        );
        call(&mut conn, "add", json!({"title": "Notes here"}));

        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "get", "args": {"id": "SPOKE-1"}},
                {"tool": "update", "args": {"id": "SPOKE-4", "notes_append": "from a batch"}},
                {"tool": "set_status", "args": {"ids": ["SPOKE-2"], "status": "done"}},
                {"tool": "update", "args": {"id": "SPOKE-4", "notes_append": "after the failure"}},
            ]}),
        )
        .unwrap();

        let sections: Vec<&str> = out.split("\n\n## ").collect();
        assert_eq!(sections.len(), 4, "{out}");
        assert!(
            sections[0].starts_with("## 1 get\nSPOKE-1 area  To do"),
            "{out}"
        );
        assert!(sections[1].starts_with("2 update\n"), "{out}");
        // The refusal is the one set_status gives on its own.
        let alone = Call::parse("set_status", json!({"ids": ["SPOKE-2"], "status": "done"}))
            .unwrap()
            .run(&mut conn, chrono_tz::UTC)
            .unwrap_err();
        assert_eq!(
            sections[2],
            format!("3 set_status: failed\n{alone}"),
            "{out}"
        );
        assert!(sections[3].starts_with("4 update\n"), "{out}");

        let body = notes(&mut conn, "SPOKE-4");
        let first = body.find("from a batch").expect(&body);
        let second = body.find("after the failure").expect(&body);
        assert!(first < second, "{body}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_step_reply_is_what_the_tool_gives_alone() {
        let (mut conn, dir) = temp_db("batch-same-reply");
        call(
            &mut conn,
            "add",
            json!({"title": "A", "aliases": ["x", "y"]}),
        );
        let alone = call(&mut conn, "get", json!({"id": "SPOKE-2", "history": true}));
        let out = batch(
            &mut conn,
            json!({"steps": [{"tool": "get", "args": {"id": "SPOKE-2", "history": true}}]}),
        )
        .unwrap();
        assert_eq!(out, format!("## 1 get\n{alone}"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_steps_fail_alone_with_a_reason() {
        let (mut conn, dir) = temp_db("batch-bad-steps");
        call(&mut conn, "add", json!({"title": "Target"}));
        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "batch", "args": {"steps": []}},
                {"tool": "nope"},
                {"tool": "get", "id": "SPOKE-2"},
                {"tool": "update", "args": "SPOKE-2"},
                {"tool": "update", "args": {"id": "SPOKE-2", "priority": "high"}},
                {"tool": "set_status", "args": {"ids": ["SPOKE-2"], "status": "finished"}},
                "get",
                {"tool": "update", "args": {"id": "SPOKE-2", "notes_append": "still ran"}},
            ]}),
        )
        .unwrap();
        let sections: Vec<&str> = out.split("\n\n## ").collect();
        assert_eq!(sections.len(), 8, "{out}");
        assert!(
            sections[0].starts_with("## 1 batch: failed\nbatch cannot run inside batch"),
            "{out}"
        );
        assert!(
            sections[1].starts_with("2 nope: failed\nUnknown tool \"nope\""),
            "{out}"
        );
        assert!(sections[1].contains("set_status"), "{out}");
        assert!(sections[2].starts_with("3 step: failed\n"), "{out}");
        assert!(sections[2].contains("unknown field `id`"), "{out}");
        assert!(
            sections[3].starts_with("4 update: failed\nargs must be an object"),
            "{out}"
        );
        assert!(sections[4].starts_with("5 update: failed\n"), "{out}");
        assert!(
            sections[5].starts_with("6 set_status: failed\nInvalid arguments for set_status"),
            "{out}"
        );
        assert!(sections[6].starts_with("7 step: failed\n"), "{out}");
        assert!(sections[7].starts_with("8 update\n"), "{out}");
        assert!(notes(&mut conn, "SPOKE-2").contains("still ran"));
        // Nothing the failed steps named was changed.
        let node = call(&mut conn, "get", json!({"id": "SPOKE-2"}));
        assert!(node.starts_with("SPOKE-2 task +notes  Target"), "{node}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn more_than_fifty_steps_or_none_is_refused_and_nothing_runs() {
        let (mut conn, dir) = temp_db("batch-cap");
        call(&mut conn, "add", json!({"title": "Target"}));
        let step = json!({"tool": "update", "args": {"id": "SPOKE-2", "notes_append": "x"}});
        let err = batch(&mut conn, json!({"steps": vec![step.clone(); 51]})).unwrap_err();
        assert!(err.contains("at most 50 steps; this one has 51"), "{err}");
        assert!(err.contains("Nothing was run"), "{err}");
        assert!(
            !notes(&mut conn, "SPOKE-2").contains("NOTES"),
            "nothing applied"
        );

        let out = batch(&mut conn, json!({"steps": vec![step; 50]})).unwrap();
        assert!(out.contains("## 50 update\n"), "{out}");

        let err = batch(&mut conn, json!({"steps": []})).unwrap_err();
        assert!(err.contains("at least one step"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_batch_agent_fills_steps_that_take_one_and_name_none() {
        let (mut conn, dir) = temp_db("batch-agent");
        call(&mut conn, "add", json!({"title": "Task"}));
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "claim", "args": {"id": "SPOKE-2"}},
                {"tool": "get", "args": {"id": "SPOKE-2"}},
                {"tool": "release", "args": {"id": "SPOKE-2", "agent": "blue"}},
            ]}),
        )
        .unwrap();
        // claim needs an agent and got the batch's; get takes none and still runs.
        assert!(out.contains("## 1 claim\nClaimed SPOKE-2"), "{out}");
        assert!(out.contains("for red"), "{out}");
        assert!(out.contains("## 2 get\n"), "{out}");
        // The step's own label wins: blue does not hold it, so release is refused.
        assert!(out.contains("## 3 release: failed\n"), "{out}");
        assert!(out.contains("red"), "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_listed_tool_parses_and_batch_does_not() {
        for tool in TOOLS {
            let err = Call::parse(tool, json!({"__bad": [1]}))
                .err()
                .unwrap_or_default();
            assert!(!err.starts_with("Unknown tool"), "{tool}: {err}");
        }
        for tool in TAKES_AGENT {
            assert!(TOOLS.contains(&tool), "{tool}");
        }
        assert!(Call::parse("batch", json!({})).is_err());
    }

    /// The sections of a batch reply, each without its leading "## ".
    fn sections(out: &str) -> Vec<String> {
        out.strip_prefix("## ")
            .expect(out)
            .split("\n\n## ")
            .map(str::to_string)
            .collect()
    }

    /// The node count, so a test can tell that nothing was created.
    fn nodes(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn later_steps_act_on_the_node_an_earlier_add_created() {
        let (mut conn, dir) = temp_db("batch-refs");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "add", "args": {"parent": "SPOKE-2", "title": "batch ref test"}},
                {"tool": "claim", "args": {"id": "$1"}},
                {"tool": "update", "args": {"id": "$1", "notes_append": "x"}},
                {"tool": "set_status", "args": {"ids": ["$1"], "status": "dropped"}},
            ]}),
        )
        .unwrap();
        let s = sections(&out);
        assert!(s[0].starts_with("1 add\nAdded SPOKE-3 "), "{out}");
        assert!(s[1].starts_with("2 claim\nClaimed SPOKE-3 "), "{out}");
        assert!(s[2].starts_with("3 update\n"), "{out}");
        assert!(s[3].starts_with("4 set_status\n"), "{out}");
        let node = notes(&mut conn, "SPOKE-3");
        assert!(node.starts_with("SPOKE-3 task dropped"), "{node}");
        assert!(node.contains("batch ref test"), "{node}");
        assert!(node.contains("NOTES\nx"), "{node}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn steps_naming_a_refused_add_are_skipped_and_change_nothing() {
        let (mut conn, dir) = temp_db("batch-refs-refused");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        call(
            &mut conn,
            "add",
            json!({"parent": "SPOKE-2", "title": "Twin"}),
        );
        call(&mut conn, "add", json!({"title": "Other"}));
        let before = notes(&mut conn, "SPOKE-2");
        let other = notes(&mut conn, "SPOKE-4");
        let count = nodes(&conn);
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "add", "args": {"parent": "SPOKE-2", "title": "twin"}},
                {"tool": "claim", "args": {"id": "$1"}},
                {"tool": "update", "args": {"id": "SPOKE-4", "notes_append": "y", "after": "$1"}},
                {"tool": "add", "args": {"parent": "$1", "title": "Under the twin"}},
                {"tool": "set_status", "args": {"ids": ["SPOKE-4", "$1"], "status": "done"}},
                {"tool": "get", "args": {"id": "$4"}},
            ]}),
        )
        .unwrap();
        let s = sections(&out);
        assert_eq!(s.len(), 6, "{out}");
        assert!(s[0].starts_with("1 add: failed\n"), "{out}");
        for (i, tool) in [(1, "claim"), (2, "update"), (3, "add"), (4, "set_status")] {
            let head = format!("{} {tool}: skipped\n", i + 1);
            assert!(s[i].starts_with(&head), "{out}");
            assert!(s[i].contains("\"$1\" names step 1, which failed"), "{out}");
            assert!(s[i].contains("nothing was changed"), "{out}");
        }
        // A step naming a skipped step is skipped too.
        assert!(
            s[5].starts_with("6 get: skipped\nid \"$4\" names step 4, which was skipped"),
            "{out}"
        );
        assert_eq!(nodes(&conn), count, "nothing was created");
        assert_eq!(notes(&mut conn, "SPOKE-2"), before, "{out}");
        assert_eq!(notes(&mut conn, "SPOKE-4"), other, "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reference_to_this_or_a_later_step_or_no_step_is_skipped() {
        let (mut conn, dir) = temp_db("batch-refs-forward");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "add", "args": {"parent": "SPOKE-2", "title": "One"}},
                {"tool": "update", "args": {"id": "$3", "notes_append": "z"}},
                {"tool": "add", "args": {"parent": "SPOKE-2", "title": "Three"}},
                {"tool": "update", "args": {"id": "$4", "notes_append": "z"}},
                {"tool": "get", "args": {"id": "$0"}},
                {"tool": "get", "args": {"id": "$9"}},
                {"tool": "get", "args": {"id": "$99999999999999999999999"}},
            ]}),
        )
        .unwrap();
        let s = sections(&out);
        assert!(
            s[1].starts_with("2 update: skipped\nid \"$3\" is a forward reference to a later step"),
            "{out}"
        );
        assert!(s[2].starts_with("3 add\nAdded SPOKE-4 "), "{out}");
        assert!(
            s[3].starts_with(
                "4 update: skipped\nid \"$4\" is a forward reference to this step itself"
            ),
            "{out}"
        );
        for section in &s[4..7] {
            assert!(
                section.contains("names no step: steps are numbered 1 to 7"),
                "{out}"
            );
        }
        // Step 3's node got no note: the forward reference did not run late.
        assert!(!notes(&mut conn, "SPOKE-4").contains("NOTES"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_nested_add_resolves_to_its_top_node() {
        let (mut conn, dir) = temp_db("batch-refs-nested");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "add", "args": {"parent": "SPOKE-2", "title": "Plan", "children": [
                    {"title": "Step A", "children": [{"title": "Deep"}]},
                    {"title": "Step B"},
                ]}},
                {"tool": "update", "args": {"id": "$1", "notes_append": "on the plan"}},
            ]}),
        )
        .unwrap();
        assert!(out.contains("Added SPOKE-3 task  Plan"), "{out}");
        let plan = notes(&mut conn, "SPOKE-3");
        assert!(plan.contains("on the plan"), "{plan}");
        for child in ["SPOKE-4", "SPOKE-5", "SPOKE-6"] {
            assert!(!notes(&mut conn, child).contains("NOTES"), "{child}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_titleless_add_resolves_to_its_first_child() {
        let (mut conn, dir) = temp_db("batch-refs-children");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "add", "args": {"parent": "SPOKE-2", "children": [
                    {"title": "First"},
                    {"title": "Second"},
                ]}},
                {"tool": "update", "args": {"id": "$1", "notes_append": "on the first"}},
            ]}),
        )
        .unwrap();
        assert!(out.contains("SPOKE-3 task  First"), "{out}");
        assert!(notes(&mut conn, "SPOKE-3").contains("on the first"));
        assert!(!notes(&mut conn, "SPOKE-4").contains("NOTES"));
        assert!(!notes(&mut conn, "SPOKE-2").contains("NOTES"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_id_argument_resolves_and_text_is_left_as_written() {
        let (mut conn, dir) = temp_db("batch-refs-fields");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        call(&mut conn, "add", json!({"title": "Elsewhere"}));
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "add", "args": {"parent": "SPOKE-2", "title": "Anchor"}},
                {"tool": "add", "args": {"parent": "$1", "title": "$1 literal", "notes": "see $1"}},
                {"tool": "add", "args": {"before": "$1", "title": "Before anchor"}},
                {"tool": "add", "args": {"after": "$1", "title": "After anchor"}},
                {"tool": "move", "args": {"id": "$4", "parent": "SPOKE-3"}},
                {"tool": "focus", "args": {"id": "$1"}},
                {"tool": "focus", "args": {"id": "$3", "before": "$1"}},
                {"tool": "search", "args": {"query": "literal", "scope": "$1"}},
                {"tool": "next", "args": {"scope": "$1"}},
                {"tool": "recent", "args": {"scope": "$1"}},
                {"tool": "update", "args": {"id": "$2", "notes_append": "$2 stays"}},
                {"tool": "set_status", "args": {"ids": ["$2", "$3"], "status": "done"}},
            ]}),
        )
        .unwrap();
        let s = sections(&out);
        assert!(
            s.iter()
                .all(|x| !x.contains(": skipped") && !x.contains(": failed")),
            "{out}"
        );
        // parent, before and after named the anchor, SPOKE-4.
        assert!(
            s[1].contains("Added SPOKE-5 task  $1 literal  (under SPOKE-4 Anchor)"),
            "{out}"
        );
        assert!(s[2].contains("before SPOKE-4 Anchor"), "{out}");
        assert!(s[3].contains("after SPOKE-4 Anchor"), "{out}");
        assert!(s[4].contains("SPOKE-7"), "{out}");
        assert!(s[7].contains("SPOKE-5"), "{out}");
        let child = notes(&mut conn, "SPOKE-5");
        assert!(child.starts_with("SPOKE-5 task done"), "{child}");
        assert!(child.contains("$1 literal"), "{child}");
        assert!(child.contains("see $1"), "{child}");
        assert!(child.contains("$2 stays"), "{child}");
        assert!(notes(&mut conn, "SPOKE-6").starts_with("SPOKE-6 task done"));
        let moved = call(&mut conn, "get", json!({"id": "SPOKE-7"}));
        assert!(moved.contains("Elsewhere (SPOKE-3)"), "{moved}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_step_that_created_no_node_cannot_be_named() {
        let (mut conn, dir) = temp_db("batch-refs-nothing");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "get", "args": {"id": "SPOKE-2"}},
                {"tool": "update", "args": {"id": "$1", "notes_append": "never"}},
            ]}),
        )
        .unwrap();
        let s = sections(&out);
        assert!(
            s[1].starts_with(
                "2 update: skipped\nid \"$1\" names step 1, a get, which created no node"
            ),
            "{out}"
        );
        assert!(!notes(&mut conn, "SPOKE-2").contains("never"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_dollar_that_is_not_a_step_number_is_passed_through() {
        for text in ["$", "$x", "$1a", "1", "SPOKE-1", " $1"] {
            assert_eq!(step_ref(text), None, "{text}");
        }
        assert_eq!(step_ref("$12"), Some(12));
        assert_eq!(step_ref("$012"), Some(12));
    }

    #[test]
    fn the_schema_lists_the_allowed_tools_only() {
        let schema = serde_json::to_value(schemars::schema_for!(BatchArgs)).unwrap();
        let text = schema.to_string();
        for tool in TOOLS {
            assert!(text.contains(&format!("\"{tool}\"")), "{tool}: {text}");
        }
        assert!(!text.contains("\"batch\""), "{text}");
    }
}
