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
    /// The calls to make, in order (at most 50). Each is {"tool": "update", "args": {...}}, where args is exactly what that tool takes on its own.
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
        match self {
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
        }
    }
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
    let sections: Vec<String> = args
        .steps
        .into_iter()
        .enumerate()
        .map(|(i, step)| {
            let n = i + 1;
            let (tool, outcome) = run_step(conn, step, agent, tz);
            match outcome {
                Ok(text) => format!("## {n} {tool}\n{text}"),
                Err(e) => format!("## {n} {tool}: failed\n{e}"),
            }
        })
        .collect();
    Ok(sections.join("\n\n"))
}

/// Runs one step. Returns the tool name to head its section with, and its outcome.
fn run_step(
    conn: &mut Connection,
    step: Value,
    agent: Option<&str>,
    tz: chrono_tz::Tz,
) -> (String, ToolResult) {
    let step: Step = match serde_json::from_value(step) {
        Ok(s) => s,
        Err(e) => {
            return (
                "step".to_string(),
                Err(format!(
                    "A step is {{\"tool\": ..., \"args\": {{...}}}} with the tool's own arguments under args: {e}. Nothing was run for this step."
                )),
            );
        }
    };
    let outcome = step_args(&step.tool, step.args, agent)
        .and_then(|args| Call::parse(&step.tool, args))
        .and_then(|call| call.run(conn, tz));
    (step.tool, outcome)
}

/// A step's arguments as an object, with the batch's agent label filled in where the tool
/// takes one and the step names none.
fn step_args(tool: &str, args: Option<Value>, agent: Option<&str>) -> Result<Value, String> {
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
    Ok(Value::Object(map))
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
