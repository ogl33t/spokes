//! One-off bridge from the ogl33t fork's own schema 4 to upstream's schema 5.
//!
//! The fork shipped its own step 4 (`work_type` without `spike`, and `stage`) where upstream
//! has `source`. Upstream's steps would skip 4 and fail on 5 against such a database, so
//! [`convert`] reshapes it into upstream's schema 5 in place: it adds `source`, re-types
//! `work_type` to allow `spike`, maps `stage` onto `refinement` (and started work onto
//! status), logs one `updated` event per node it changed, and drops `stage`.

use std::collections::BTreeMap;

use rusqlite::{Connection, Transaction, params};

use crate::model::NodeId;

/// The agent named on the events the bridge writes.
const AGENT: &str = "migration";

/// True for the fork's schema 4: `user_version` 4 and a `stage` column on `nodes`.
/// Upstream's schema 4 has `source` and no `stage`.
pub fn is_fork_v4(conn: &Connection) -> rusqlite::Result<bool> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != 4 {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('nodes') WHERE name = 'stage')",
        [],
        |r| r.get(0),
    )
}

/// The refinement a fork stage becomes; `None` for `done` (and no stage).
fn refinement_for(stage: &str) -> Option<&'static str> {
    match stage {
        "idea" | "backlog" => Some("idea"),
        "brainstormed" => Some("brainstormed"),
        "understood" => Some("understood"),
        "planned" => Some("planned"),
        "in_progress" | "in_review" => Some("ready"),
        _ => None,
    }
}

/// Started work that is still `open` becomes `in_progress` (no claim is made).
fn status_for(stage: &str, status: &str) -> Option<&'static str> {
    let started = matches!(stage, "in_progress" | "in_review");
    (started && status == "open").then_some("in_progress")
}

/// One node the bridge changes, and what it becomes.
struct Change {
    id: i64,
    stage: String,
    status: String,
    refinement: Option<&'static str>,
    new_status: Option<&'static str>,
}

impl Change {
    /// Same shape as `update`'s detail (changed fields joined by ", "), with the values and
    /// the stage they came from, since the stage column is gone afterwards.
    fn detail(&self) -> String {
        let mut parts = Vec::new();
        if let Some(r) = self.refinement {
            parts.push(format!("refinement {r}"));
        }
        if let Some(s) = self.new_status {
            parts.push(format!("status {} -> {s}", self.status));
        }
        format!("{} (from stage {})", parts.join(", "), self.stage)
    }
}

/// Converts a fork schema-4 database to upstream's schema 5 inside `tx`. The caller sets
/// `user_version` and commits.
pub fn convert(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let counts = stage_counts(tx)?;
    let changes = planned_changes(tx)?;

    tx.execute_batch(
        "ALTER TABLE nodes ADD COLUMN source TEXT;
         ALTER TABLE nodes ADD COLUMN work_type_new TEXT
           CHECK (work_type_new IN ('bug','feature','chore','idea','epic','spike'));
         UPDATE nodes SET work_type_new = work_type;
         ALTER TABLE nodes DROP COLUMN work_type;
         ALTER TABLE nodes RENAME COLUMN work_type_new TO work_type;
         ALTER TABLE nodes ADD COLUMN refinement TEXT
           CHECK (refinement IN ('idea','brainstormed','understood','planned','ready'));",
    )?;

    let now = crate::db::now();
    for c in &changes {
        if let Some(r) = c.refinement {
            tx.execute(
                "UPDATE nodes SET refinement = ?1 WHERE id = ?2",
                params![r, c.id],
            )?;
        }
        if let Some(s) = c.new_status {
            tx.execute(
                "UPDATE nodes SET status = ?1 WHERE id = ?2",
                params![s, c.id],
            )?;
        }
        crate::store::log_event(tx, NodeId(c.id), &now, Some(AGENT), "updated", &c.detail())?;
    }

    tx.execute_batch("ALTER TABLE nodes DROP COLUMN stage")?;

    let started = changes.iter().filter(|c| c.new_status.is_some()).count();
    tracing::info!(
        stages = ?counts,
        changed = changes.len(),
        started_to_in_progress = started,
        "bridged the fork's schema 4 to upstream's schema 5 (stage -> refinement)"
    );
    Ok(())
}

/// How many nodes carry each stage (`none` for no stage), for the log line.
fn stage_counts(conn: &Connection) -> rusqlite::Result<BTreeMap<String, i64>> {
    conn.prepare("SELECT COALESCE(stage, 'none'), COUNT(*) FROM nodes GROUP BY stage")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// Every node whose refinement or status the mapping changes.
fn planned_changes(conn: &Connection) -> rusqlite::Result<Vec<Change>> {
    let rows: Vec<(i64, String, String)> = conn
        .prepare("SELECT id, stage, status FROM nodes WHERE stage IS NOT NULL ORDER BY id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .map(|(id, stage, status)| Change {
            refinement: refinement_for(&stage),
            new_status: status_for(&stage, &status),
            id,
            stage,
            status,
        })
        .filter(|c| c.refinement.is_some() || c.new_status.is_some())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrations::{apply, apply_to, latest};

    /// The fork's shipped step 4, verbatim.
    const FORK_STEP_4: &str = "ALTER TABLE nodes ADD COLUMN work_type TEXT CHECK (work_type IN ('bug','feature','chore','idea','epic')); ALTER TABLE nodes ADD COLUMN stage TEXT CHECK (stage IN ('idea','backlog','brainstormed','understood','planned','in_progress','in_review','done'));";

    /// (id, stage, status, claimed_by): every stage x status pair in the fork's production data.
    const NODES: &[(i64, Option<&str>, &str, Option<&str>)] = &[
        (2, None, "done", None),
        (3, None, "dropped", None),
        (4, None, "open", None),
        (5, Some("backlog"), "done", None),
        (6, Some("backlog"), "dropped", None),
        (7, Some("backlog"), "open", None),
        (8, Some("done"), "done", None),
        (9, Some("idea"), "in_progress", Some("opus-red")),
        (10, Some("idea"), "open", None),
        (11, Some("in_progress"), "done", None),
        (12, Some("in_progress"), "open", Some("opus-blue")),
        (13, Some("in_progress"), "waiting", None),
        (14, Some("in_review"), "done", None),
        (15, Some("in_review"), "in_progress", None),
        (16, Some("in_review"), "open", None),
        (17, Some("planned"), "open", None),
        (18, Some("understood"), "done", None),
        (19, Some("understood"), "open", None),
    ];

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        // Production opens with foreign keys on before migrating.
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn
    }

    fn fork_v4() -> Connection {
        let mut conn = conn();
        apply_to(&mut conn, 3).unwrap();
        conn.execute_batch(FORK_STEP_4).unwrap();
        conn.execute_batch("PRAGMA user_version = 4").unwrap();
        conn.execute(
            "INSERT INTO nodes (id, parent_id, position, kind, title, created_at, updated_at, touched_at)
             VALUES (1, NULL, 'a', 'area', 'To do', 't', 't', 't')",
            [],
        )
        .unwrap();
        for (id, stage, status, claimed_by) in NODES {
            let claim_expires = claimed_by.map(|_| "2099-01-01T00:00:00Z");
            conn.execute(
                "INSERT INTO nodes (id, parent_id, position, title, status, stage, claimed_by, claim_expires,
                                    created_at, updated_at, touched_at)
                 VALUES (?1, 1, ?1, ?2, ?3, ?4, ?5, ?6, 't', 't', 't')",
                params![id, format!("node {id}"), status, stage, claimed_by, claim_expires],
            )
            .unwrap();
        }
        // A node with a type and no stage.
        conn.execute(
            "INSERT INTO nodes (id, parent_id, position, title, work_type, created_at, updated_at, touched_at)
             VALUES (20, 1, 'z', 'typed', 'bug', 't', 't', 't')",
            [],
        )
        .unwrap();
        conn
    }

    fn version(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    type ColumnInfo = (String, String, bool, Option<String>, i64);

    fn columns(conn: &Connection) -> Vec<ColumnInfo> {
        conn.prepare(
            "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('nodes')",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    /// Indexes, triggers and views, with their SQL.
    fn schema_objects(conn: &Connection) -> Vec<(String, String, Option<String>)> {
        conn.prepare(
            "SELECT type, name, sql FROM sqlite_master
             WHERE type IN ('index', 'trigger', 'view') ORDER BY type, name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn fresh() -> Connection {
        let mut conn = conn();
        apply(&mut conn).unwrap();
        conn
    }

    #[test]
    fn detects_only_the_fork_schema_four() {
        assert!(is_fork_v4(&fork_v4()).unwrap());
        let mut upstream = conn();
        apply_to(&mut upstream, 4).unwrap();
        assert!(!is_fork_v4(&upstream).unwrap());
        assert!(!is_fork_v4(&fresh()).unwrap());
    }

    #[test]
    fn fork_v4_has_nothing_that_blocks_dropping_columns() {
        let conn = fork_v4();
        let refs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type IN ('index', 'trigger', 'view')
                   AND (sql LIKE '%stage%' OR sql LIKE '%work_type%')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(refs, 0);
    }

    #[test]
    fn bridged_schema_matches_a_fresh_database() {
        let mut conn = fork_v4();
        apply(&mut conn).unwrap();
        assert_eq!(version(&conn), latest());
        let fresh = fresh();
        assert_eq!(columns(&conn), columns(&fresh));
        assert_eq!(schema_objects(&conn), schema_objects(&fresh));
        let ok: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
        let fk_violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fk_violations, 0);
    }

    #[test]
    fn maps_stage_to_refinement_and_started_work_to_in_progress() {
        let mut conn = fork_v4();
        apply(&mut conn).unwrap();
        for (id, stage, status, claimed_by) in NODES {
            let want_refinement = stage.and_then(refinement_for);
            let want_status = match (*stage, *status) {
                (Some("in_progress" | "in_review"), "open") => "in_progress",
                _ => status,
            };
            let row: (Option<String>, String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT refinement, status, claimed_by, claim_expires FROM nodes WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(row.0.as_deref(), want_refinement, "refinement of {id}");
            assert_eq!(row.1, want_status, "status of {id}");
            assert_eq!(row.2.as_deref(), *claimed_by, "claim of {id}");
            assert_eq!(
                row.3.as_deref(),
                claimed_by.map(|_| "2099-01-01T00:00:00Z"),
                "claim expiry of {id}"
            );
        }
        // Spot checks of the contract, independent of the helpers above.
        let get = |id: i64| -> (Option<String>, String) {
            conn.query_row(
                "SELECT refinement, status FROM nodes WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(get(7), (Some("idea".into()), "open".into()));
        assert_eq!(get(8), (None, "done".into()));
        assert_eq!(get(12), (Some("ready".into()), "in_progress".into()));
        assert_eq!(get(13), (Some("ready".into()), "waiting".into()));
        assert_eq!(get(15), (Some("ready".into()), "in_progress".into()));
        assert_eq!(get(16), (Some("ready".into()), "in_progress".into()));
        let typed: (Option<String>, Option<String>, String) = conn
            .query_row(
                "SELECT work_type, refinement, status FROM nodes WHERE id = 20",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(typed, (Some("bug".into()), None, "open".into()));
    }

    #[test]
    fn logs_one_updated_event_per_changed_node() {
        let mut conn = fork_v4();
        apply(&mut conn).unwrap();
        let events: Vec<(i64, String)> = conn
            .prepare(
                "SELECT node_id, detail FROM events
                 WHERE agent = 'migration' AND type = 'updated' ORDER BY node_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let ids: Vec<i64> = events.iter().map(|e| e.0).collect();
        assert_eq!(ids, [5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
        let detail = |id: i64| events.iter().find(|e| e.0 == id).unwrap().1.as_str();
        assert_eq!(
            detail(12),
            "refinement ready, status open -> in_progress (from stage in_progress)"
        );
        assert_eq!(detail(15), "refinement ready (from stage in_review)");
        assert_eq!(detail(7), "refinement idea (from stage backlog)");
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, events.len() as i64);
    }

    #[test]
    fn bridged_work_type_accepts_spike_and_checks_still_hold() {
        let mut conn = fork_v4();
        apply(&mut conn).unwrap();
        conn.execute("UPDATE nodes SET work_type = 'spike' WHERE id = 20", [])
            .unwrap();
        for bad in [
            "work_type = 'nonsense'",
            "refinement = 'backlog'",
            "refinement = 'done'",
        ] {
            let sql = format!("UPDATE nodes SET {bad} WHERE id = 20");
            assert!(conn.execute(&sql, []).is_err(), "{bad}");
        }
    }

    #[test]
    fn leaves_an_upstream_schema_four_alone() {
        let mut conn = conn();
        apply_to(&mut conn, 4).unwrap();
        conn.execute_batch(
            "INSERT INTO nodes (id, parent_id, position, kind, title, source, created_at, updated_at, touched_at)
             VALUES (1, NULL, 'a', 'area', 'To do', NULL, 't', 't', 't'),
                    (2, 1, 'a', 'task', 'Old', 'my words', 't', 't', 't');",
        )
        .unwrap();
        apply(&mut conn).unwrap();
        assert_eq!(version(&conn), latest());
        assert_eq!(columns(&conn), columns(&fresh()));
        let source: Option<String> = conn
            .query_row("SELECT source FROM nodes WHERE id = 2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(source.as_deref(), Some("my words"));
        let events: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(events, 0);
    }

    #[test]
    fn a_fresh_database_still_migrates_to_latest() {
        let conn = fresh();
        assert_eq!(version(&conn), latest());
        let stage: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('nodes') WHERE name = 'stage'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stage, 0);
    }
}
