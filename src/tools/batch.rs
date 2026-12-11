//! The `batch` tool: many tool calls in one MCP call (SPOKE-857).
//!
//! [`Call`] is the one map from a tool to its store operation. The MCP tool methods and
//! batch steps both run through [`Call::report`], so a step behaves exactly as the tool
//! does on its own: the same argument types, the same transaction, the same errors.
//!
//! The batch reply is shorter than the calls' own (SPOKE-860): a read step keeps its
//! tool's reply under a `## N tool` heading, a write step gets one line, and the "Next: "
//! hints are set aside ([`hints::set_aside`]), with at most one given at the end.

use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::args::{
    AddArgs, AnswerArgs, AskArgs, ClaimArgs, FocusArgs, GetArgs, GuideArgs, MoveArgs, NextArgs,
    RecentArgs, ReleaseArgs, SearchArgs, SetStatusArgs, UpdateArgs,
};
use crate::format::today_in;
use crate::hints;
use crate::model::{IdArg, NodeId, id_ranges};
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

/// The tools whose reply a batch keeps whole; every other step answers in one line.
const READS: [&str; 5] = ["next", "search", "recent", "get", "guide"];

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
        self.report(conn, tz).map(|report| report.reply)
    }

    /// Runs the call, also saying what a batch needs to know beyond the reply.
    fn report(self, conn: &mut Connection, tz: chrono_tz::Tz) -> Result<Report, String> {
        let reply = match self {
            Call::Add(args) => {
                return store::add_reporting(conn, args).map(|added| Report {
                    reply: added.reply,
                    created: added.ids,
                    warnings: added.likely,
                    refused: Vec::new(),
                });
            }
            Call::SetStatus(args) => {
                return store::set_status_reporting(conn, args, today_in(tz)).map(
                    |(reply, refused)| Report {
                        refused,
                        ..Report::of(reply)
                    },
                );
            }
            Call::Guide(_) => Ok(crate::guide::GUIDE.to_string()),
            Call::Next(args) => store::next(conn, args, today_in(tz)),
            Call::Search(args) => store::search(conn, args, today_in(tz), tz),
            Call::Recent(args) => store::recent(conn, args, tz),
            Call::Focus(args) => store::focus(conn, args),
            Call::Get(args) => store::get(conn, args, tz),
            Call::Update(args) => store::update(conn, args),
            Call::Move(args) => store::move_node(conn, args),
            Call::Claim(args) => store::claim(conn, args, tz),
            Call::Release(args) => store::release(conn, args, tz),
            Call::Ask(args) => store::ask(conn, args, tz),
            Call::Answer(args) => store::answer(conn, args, tz),
        }?;
        Ok(Report::of(reply))
    }
}

/// What a call that worked did.
struct Report {
    /// The tool's reply on its own.
    reply: String,
    /// The nodes an `add` created, top node first.
    created: Vec<NodeId>,
    /// An `add`'s possible duplicates: a batch keeps them on the step's line.
    warnings: Vec<String>,
    /// The ids a `set_status` refused while changing others, each with why.
    refused: Vec<String>,
}

impl Report {
    fn of(reply: String) -> Report {
        Report {
            reply,
            created: Vec::new(),
            warnings: Vec::new(),
            refused: Vec::new(),
        }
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
/// The reply has an entry per step, in order, then at most one hint.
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
    let mut reply = String::new();
    let mut after_section = false;
    let mut hints = Hints::default();
    for (i, step) in args.steps.into_iter().enumerate() {
        let (step, mut made) = hints::set_aside(|| run_step(conn, step, agent, &done, total, tz));
        if let Ran::Ok(report) = &step.ran
            && !step.is_read()
        {
            hints.overtake(&[&step.ids[..], &step.parent[..], &report.created[..]].concat());
        }
        if let Some(line) = made.pop() {
            let created = match &step.ran {
                Ran::Ok(report) => &report.created[..],
                _ => &[],
            };
            hints.keep(line, [&step.ids[..], created].concat());
        }
        let entry = step.entry(i + 1);
        // Write lines run together; a section is set off by a blank line.
        if !reply.is_empty() {
            let section = step.is_read();
            reply.push_str(if section || after_section {
                "\n\n"
            } else {
                "\n"
            });
        }
        after_section = step.is_read();
        reply.push_str(&entry);
        done.push(step.outcome());
    }
    if let Some(line) = hints.last() {
        reply.push_str(if after_section { "\n\n" } else { "\n" });
        reply.push_str(&line);
    }
    Ok(reply)
}

/// The hints a batch could still end with. A hint is about the state at its step, so a
/// later write on a node it concerns overtakes it (a "claim it" after the claim).
#[derive(Default)]
struct Hints(Vec<(String, Vec<NodeId>)>);

impl Hints {
    /// Holds `line`, which concerns its step's nodes and the ones it names.
    fn keep(&mut self, line: String, mut about: Vec<NodeId>) {
        about.extend(
            line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .filter(|word| word.starts_with("SPOKE-"))
                .filter_map(|word| word.parse::<NodeId>().ok()),
        );
        self.0.push((line, about));
    }

    /// Drops what a write on `written` overtakes. A hint about no node in particular
    /// ("claim the one you pick") is overtaken by any write.
    fn overtake(&mut self, written: &[NodeId]) {
        self.0
            .retain(|(_, about)| !about.is_empty() && !about.iter().any(|id| written.contains(id)));
    }

    /// The latest hint left standing.
    fn last(mut self) -> Option<String> {
        self.0.pop().map(|(line, _)| line)
    }
}

/// One step after it was tried.
struct Tried {
    /// The tool it named, or "step" if it was not a step at all.
    tool: String,
    /// The nodes its `id` or `ids` argument names, as far as they could be read.
    ids: Vec<NodeId>,
    /// Those arguments as the reply's line shows them: an unresolved "$N" stays.
    named: Vec<String>,
    /// The node its `parent` argument names.
    parent: Vec<NodeId>,
    ran: Ran,
}

/// What became of one step.
enum Ran {
    Ok(Report),
    Failed(String),
    /// Not run: a "$N" in it named no node; the reason.
    Skipped(String),
}

impl Tried {
    /// A step that failed before its arguments could be read.
    fn unread(tool: &str, why: String) -> Tried {
        Tried {
            tool: tool.to_string(),
            ids: Vec::new(),
            named: Vec::new(),
            parent: Vec::new(),
            ran: Ran::Failed(why),
        }
    }

    fn new(tool: String, args: &Map<String, Value>, ran: Ran) -> Tried {
        let id = args.get("id").into_iter();
        let ids = args.get("ids").and_then(Value::as_array);
        let mut tried = Tried {
            tool,
            ids: Vec::new(),
            named: Vec::new(),
            parent: args.get("parent").and_then(node_id).into_iter().collect(),
            ran,
        };
        for value in id.chain(ids.into_iter().flatten()) {
            if let Some(id) = node_id(value) {
                tried.ids.push(id);
                tried.named.push(id.to_string());
            } else if let Some(text) = value.as_str().filter(|t| step_ref(t).is_some()) {
                tried.named.push(text.to_string());
            }
        }
        tried
    }

    fn is_read(&self) -> bool {
        READS.contains(&self.tool.as_str())
    }

    /// Its part of the batch reply: a section for a read, one line for a write (more
    /// only when the error it carries has several).
    fn entry(&self, n: usize) -> String {
        let tool = &self.tool;
        if self.is_read() {
            return match &self.ran {
                Ran::Ok(report) => format!("## {n} {tool}\n{}", report.reply),
                Ran::Failed(e) => format!("## {n} {tool}: failed\n{e}"),
                Ran::Skipped(why) => format!("## {n} {tool}: skipped\n{why}"),
            };
        }
        let mut named = self.named.join(", ");
        let status = match &self.ran {
            Ran::Ok(report) => {
                if !report.created.is_empty() {
                    named = id_ranges(&report.created);
                }
                let mut status = if report.refused.is_empty() {
                    "ok".to_string()
                } else {
                    format!("ok except: {}", report.refused.join("\n"))
                };
                if !report.warnings.is_empty() {
                    status.push_str(". ");
                    status.push_str(&report.warnings.join(" "));
                }
                status
            }
            Ran::Failed(e) => format!("failed: {e}"),
            Ran::Skipped(why) => format!("skipped: {why}"),
        };
        let space = if named.is_empty() { "" } else { " " };
        format!("{n} {tool}{space}{named}: {status}")
    }

    fn outcome(self) -> Outcome {
        match self.ran {
            Ran::Ok(report) => match report.created.first() {
                Some(&top) => Outcome::Created(top),
                None => Outcome::Ran(self.tool),
            },
            Ran::Failed(_) => Outcome::Failed,
            Ran::Skipped(_) => Outcome::Skipped,
        }
    }
}

/// The node an id argument names, if it names one.
fn node_id(value: &Value) -> Option<NodeId> {
    IdArg::deserialize(value).ok()?.parse().ok()
}

/// Runs one step. `done` holds the outcomes of the steps before it, `total` counts every
/// step.
fn run_step(
    conn: &mut Connection,
    step: Value,
    agent: Option<&str>,
    done: &[Outcome],
    total: usize,
    tz: chrono_tz::Tz,
) -> Tried {
    let step: Step = match serde_json::from_value(step) {
        Ok(s) => s,
        Err(e) => {
            return Tried::unread(
                "step",
                format!(
                    "A step is {{\"tool\": ..., \"args\": {{...}}}} with the tool's own arguments under args: {e}. Nothing was run for this step."
                ),
            );
        }
    };
    let mut args = match step_args(&step.tool, step.args, agent) {
        Ok(args) => args,
        Err(e) => return Tried::unread(&step.tool, e),
    };
    // Resolved just before the step runs, so it sees every earlier step's outcome.
    if let Err(why) = resolve_refs(&mut args, done, total) {
        return Tried::new(step.tool, &args, Ran::Skipped(why));
    }
    let ran = match Call::parse(&step.tool, Value::Object(args.clone()))
        .and_then(|call| call.report(conn, tz))
    {
        Ok(report) => Ran::Ok(report),
        Err(e) => Ran::Failed(e),
    };
    Tried::new(step.tool, &args, ran)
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

        // The refusal is the one set_status gives on its own.
        let alone = Call::parse("set_status", json!({"ids": ["SPOKE-2"], "status": "done"}))
            .unwrap()
            .run(&mut conn, chrono_tz::UTC)
            .unwrap_err();
        let s = entries(&out);
        assert!(s[0].starts_with("## 1 get\nSPOKE-1 area  To do"), "{out}");
        assert_eq!(s[1], "2 update SPOKE-4: ok", "{out}");
        assert_eq!(
            s[2],
            format!("3 set_status SPOKE-2: failed: {alone}"),
            "{out}"
        );
        assert!(s[3].starts_with("4 update SPOKE-4: ok\nNext: "), "{out}");

        let body = notes(&mut conn, "SPOKE-4");
        let first = body.find("from a batch").expect(&body);
        let second = body.find("after the failure").expect(&body);
        assert!(first < second, "{body}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `reply` as the tool gives it with hints off: what a batch section holds.
    fn alone(conn: &mut Connection, tool: &str, args: Value) -> String {
        hints::with_enabled(false, || call(conn, tool, args))
    }

    #[test]
    fn read_steps_give_what_each_gives_alone_without_its_hint() {
        let (mut conn, dir) = temp_db("batch-same-reply");
        call(
            &mut conn,
            "add",
            json!({"title": "Water the ferns", "notes": "Next: ask Sam which ones"}),
        );
        let search = json!({"query": "ferns"});
        let get = json!({"id": "SPOKE-2", "notes": true});
        // The get alone ends with a hint, so there is one to take off.
        let hinted = call(&mut conn, "get", get.clone());
        let hint = hinted.lines().last().unwrap().to_string();
        assert!(hint.starts_with(hints::PREFIX), "{hinted}");
        let found = alone(&mut conn, "search", search.clone());
        let got = alone(&mut conn, "get", get.clone());
        // A line the user wrote that looks like a hint is not one, and stays.
        assert!(got.contains("Next: ask Sam which ones"), "{got}");

        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "search", "args": search},
                {"tool": "get", "args": get},
            ]}),
        )
        .unwrap();
        assert_eq!(
            out,
            format!("## 1 search\n{found}\n\n## 2 get\n{got}\n\n{hint}")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn five_note_appends_answer_in_five_lines_and_one_hint() {
        let (mut conn, dir) = temp_db("batch-five");
        let steps: Vec<Value> = (2..7)
            .map(|id| {
                call(&mut conn, "add", json!({"title": format!("Task {id}")}));
                json!({"tool": "update", "args": {"id": id, "notes_append": "progress"}})
            })
            .collect();
        let out = batch(&mut conn, json!({"agent": "red", "steps": steps})).unwrap();
        assert_eq!(
            out,
            format!(
                "1 update SPOKE-2: ok\n2 update SPOKE-3: ok\n3 update SPOKE-4: ok\n\
                 4 update SPOKE-5: ok\n5 update SPOKE-6: ok\n{}{}",
                hints::PREFIX,
                hints::CLAIM_ON_NOTES
            )
        );
        let off = hints::with_enabled(false, || batch(&mut conn, json!({"steps": steps}))).unwrap();
        assert!(!off.contains(hints::PREFIX), "{off}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_write_tool_answers_ok_in_one_line() {
        let (mut conn, dir) = temp_db("batch-writes");
        call(&mut conn, "add", json!({"title": "Scratch"}));
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "add", "args": {"parent": 2, "title": "Plan", "children": [
                    {"title": "One"}, {"title": "Two"}, {"title": "Three"},
                ]}},
                {"tool": "update", "args": {"id": "$1", "title": "The plan"}},
                {"tool": "claim", "args": {"id": 4}},
                {"tool": "release", "args": {"id": 4}},
                {"tool": "ask", "args": {"id": 4, "question": "Which?"}},
                {"tool": "answer", "args": {"id": 4, "text": "That one"}},
                {"tool": "move", "args": {"id": 6, "before": 5}},
                {"tool": "focus", "args": {"id": "spoke-3"}},
                {"tool": "set_status", "args": {"ids": [5, 6], "status": "done"}},
            ]}),
        )
        .unwrap();
        let lines: Vec<&str> = out
            .lines()
            .filter(|l| !l.starts_with(hints::PREFIX))
            .collect();
        assert_eq!(
            lines,
            [
                "1 add SPOKE-3..SPOKE-6: ok",
                "2 update SPOKE-3: ok",
                "3 claim SPOKE-4: ok",
                "4 release SPOKE-4: ok",
                "5 ask SPOKE-4: ok",
                "6 answer SPOKE-4: ok",
                "7 move SPOKE-6: ok",
                "8 focus SPOKE-3: ok",
                "9 set_status SPOKE-5, SPOKE-6: ok",
            ],
            "{out}"
        );
        assert!(out.lines().count() <= lines.len() + 1, "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_set_status_that_refuses_some_ids_says_which() {
        let (mut conn, dir) = temp_db("batch-partly");
        call(&mut conn, "add", json!({"title": "Parent"}));
        call(&mut conn, "add", json!({"parent": 2, "title": "Child"}));
        call(&mut conn, "add", json!({"title": "Free"}));
        let refusal = Call::parse("set_status", json!({"ids": [2], "status": "done"}))
            .unwrap()
            .run(&mut conn, chrono_tz::UTC)
            .unwrap_err();
        let out = batch(
            &mut conn,
            json!({"steps": [{"tool": "set_status", "args": {"ids": [2, 4], "status": "done"}}]}),
        )
        .unwrap();
        assert_eq!(
            out,
            format!("1 set_status SPOKE-2, SPOKE-4: ok except: {refusal}")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_add_keeps_its_possible_duplicates_on_its_line() {
        let (mut conn, dir) = temp_db("batch-dupes");
        call(&mut conn, "add", json!({"title": "Garage"}));
        call(&mut conn, "add", json!({"title": "Fix the door"}));
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "add", "args": {"parent": 2, "title": "Fix the door", "aliases": ["a", "b"]}},
            ]}),
        )
        .unwrap();
        assert!(
            out.starts_with("1 add SPOKE-4: ok. Possible duplicates of SPOKE-4: SPOKE-3 "),
            "{out}"
        );
        assert_eq!(out.lines().count(), 1, "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_end_hint_is_never_one_a_later_step_overtook() {
        let (mut conn, dir) = temp_db("batch-hints");
        call(&mut conn, "add", json!({"title": "One"}));
        call(&mut conn, "add", json!({"title": "Two"}));
        // "Claim it" after the claim would be wrong.
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "update", "args": {"id": 2, "notes_append": "x"}},
                {"tool": "claim", "args": {"id": 2}},
            ]}),
        )
        .unwrap();
        assert_eq!(out, "1 update SPOKE-2: ok\n2 claim SPOKE-2: ok");
        // One about another node still stands after it.
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "update", "args": {"id": 3, "notes_append": "x"}},
                {"tool": "release", "args": {"id": 2, "note": "done for now"}},
            ]}),
        )
        .unwrap();
        assert_eq!(
            out,
            format!(
                "1 update SPOKE-3: ok\n2 release SPOKE-2: ok\n{}{}",
                hints::PREFIX,
                hints::CLAIM_ON_NOTES
            )
        );
        // Of several, only the latest is given.
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "update", "args": {"id": 3, "notes_append": "x"}},
                {"tool": "ask", "args": {"id": 2, "question": "Which?"}},
            ]}),
        )
        .unwrap();
        assert_eq!(
            out,
            "1 update SPOKE-3: ok\n2 ask SPOKE-2: ok\n\
             Next: When the user replies, record it with answer on SPOKE-2."
        );
        // The queue's footer names no node, so any write overtakes it.
        let out = batch(
            &mut conn,
            json!({"agent": "red", "steps": [
                {"tool": "next"},
                {"tool": "claim", "args": {"id": 3}},
            ]}),
        )
        .unwrap();
        assert!(!out.contains(hints::PREFIX), "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_claim_keeps_its_error_and_its_hint_moves_to_the_end() {
        let (mut conn, dir) = temp_db("batch-claim-refused");
        call(&mut conn, "add", json!({"title": "Held"}));
        call(&mut conn, "claim", json!({"id": 2, "agent": "blue"}));
        let claim = json!({"id": 2, "agent": "red"});
        let refused = Call::parse("claim", claim.clone())
            .unwrap()
            .run(&mut conn, chrono_tz::UTC)
            .unwrap_err();
        let (error, hint) = refused.split_once('\n').expect(&refused);
        let out = batch(
            &mut conn,
            json!({"steps": [
                {"tool": "claim", "args": claim},
                {"tool": "get", "args": {"id": 1}},
            ]}),
        )
        .unwrap();
        assert!(
            out.starts_with(&format!("1 claim SPOKE-2: failed: {error}\n\n## 2 get\n")),
            "{out}"
        );
        assert!(out.ends_with(&format!("\n\n{hint}")), "{out}");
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
        let s = entries(&out);
        assert_eq!(s.len(), 8, "{out}");
        assert!(
            s[0].starts_with("1 batch: failed: batch cannot run inside batch"),
            "{out}"
        );
        assert!(
            s[1].starts_with("2 nope: failed: Unknown tool \"nope\""),
            "{out}"
        );
        assert!(s[1].contains("set_status"), "{out}");
        assert!(s[2].starts_with("3 step: failed: "), "{out}");
        assert!(s[2].contains("unknown field `id`"), "{out}");
        assert!(
            s[3].starts_with("4 update: failed: args must be an object"),
            "{out}"
        );
        assert!(s[4].starts_with("5 update SPOKE-2: failed: "), "{out}");
        assert!(
            s[5].starts_with("6 set_status SPOKE-2: failed: Invalid arguments for set_status"),
            "{out}"
        );
        assert!(s[6].starts_with("7 step: failed: "), "{out}");
        assert!(s[7].starts_with("8 update SPOKE-2: ok"), "{out}");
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
        assert!(out.contains("\n50 update SPOKE-2: ok"), "{out}");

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
        assert!(
            out.starts_with("1 claim SPOKE-2: ok\n\n## 2 get\n"),
            "{out}"
        );
        assert!(out.contains("claimed by red"), "{out}");
        // The step's own label wins: blue does not hold it, so release is refused.
        assert!(out.contains("\n\n3 release SPOKE-2: failed: "), "{out}");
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
        for tool in TAKES_AGENT.iter().chain(&READS) {
            assert!(TOOLS.contains(tool), "{tool}");
        }
        assert!(Call::parse("batch", json!({})).is_err());
    }

    /// A batch reply split where each step's entry starts: "N tool..." or "## N tool".
    /// A hint at the end stays with the last entry.
    fn entries(out: &str) -> Vec<String> {
        let mut entries: Vec<String> = Vec::new();
        for line in out.lines() {
            let next = entries.len() + 1;
            let starts =
                line.starts_with(&format!("{next} ")) || line.starts_with(&format!("## {next} "));
            match entries.last_mut() {
                Some(entry) if !starts => {
                    entry.push('\n');
                    entry.push_str(line);
                }
                _ => entries.push(line.to_string()),
            }
        }
        entries.iter().map(|e| e.trim_end().to_string()).collect()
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
        let s = entries(&out);
        assert!(s[0].starts_with("1 add SPOKE-3: ok"), "{out}");
        assert_eq!(s[1], "2 claim SPOKE-3: ok", "{out}");
        assert_eq!(s[2], "3 update SPOKE-3: ok", "{out}");
        assert!(s[3].starts_with("4 set_status SPOKE-3: ok"), "{out}");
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
        let s = entries(&out);
        assert_eq!(s.len(), 6, "{out}");
        assert!(s[0].starts_with("1 add: failed: "), "{out}");
        for (i, head) in [
            (1, "2 claim $1: skipped: "),
            (2, "3 update SPOKE-4: skipped: "),
            (3, "4 add: skipped: "),
            (4, "5 set_status SPOKE-4, $1: skipped: "),
        ] {
            assert!(s[i].starts_with(head), "{out}");
            assert!(s[i].contains("\"$1\" names step 1, which failed"), "{out}");
            assert!(s[i].contains("nothing was changed"), "{out}");
        }
        // A step naming a skipped step is skipped too.
        assert!(
            s[5].starts_with("## 6 get: skipped\nid \"$4\" names step 4, which was skipped"),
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
        let s = entries(&out);
        assert!(
            s[1].starts_with(
                "2 update $3: skipped: id \"$3\" is a forward reference to a later step"
            ),
            "{out}"
        );
        assert!(s[2].starts_with("3 add SPOKE-4: ok"), "{out}");
        assert!(
            s[3].starts_with(
                "4 update $4: skipped: id \"$4\" is a forward reference to this step itself"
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
        assert!(out.starts_with("1 add SPOKE-3..SPOKE-6: ok"), "{out}");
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
        assert!(out.starts_with("1 add SPOKE-3, SPOKE-4: ok"), "{out}");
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
        let s = entries(&out);
        assert!(
            s.iter()
                .all(|x| !x.contains(": skipped") && !x.contains(": failed")),
            "{out}"
        );
        // parent, before and after named the anchor, SPOKE-4.
        assert!(s[1].starts_with("2 add SPOKE-5: ok"), "{out}");
        assert!(s[4].starts_with("5 move SPOKE-7: ok"), "{out}");
        assert!(s[7].contains("SPOKE-5"), "{out}");
        let anchor = call(&mut conn, "get", json!({"id": "SPOKE-4"}));
        assert!(anchor.contains("SPOKE-5"), "{anchor}");
        let scratch = call(&mut conn, "get", json!({"id": "SPOKE-2"}));
        let order: Vec<usize> = ["Before anchor", "Anchor ("]
            .iter()
            .map(|title| scratch.find(title).unwrap_or(usize::MAX))
            .collect();
        assert!(order[0] < order[1], "{scratch}");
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
        let s = entries(&out);
        assert!(
            s[1].starts_with(
                "2 update $1: skipped: id \"$1\" names step 1, a get, which created no node"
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
