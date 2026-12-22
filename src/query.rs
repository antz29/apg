//! The `apg query` surface: send the Cypher through the handle-free session
//! request and render its streamed rows as CSV/JSON through the shared
//! [`render_query`].
//!
//! A cohesive single-responsibility module: one rendering used by the CLI read
//! path.

use crate::find_apg_root;
use crate::session;
use crate::specs;

/// `apg query "<cypher>"`: send the query through the worktree's live session
/// (the handle-free [`session::request`], no database handle opened here) and
/// print the streamed rows as CSV with a header row in RETURN order. When
/// `APG_PROJECT` binds a registry row the read targets that project's worktree;
/// otherwise it is the checkout found by walking up from cwd.
pub(crate) fn cmd_query(args: &[String]) -> anyhow::Result<()> {
    // `--durable` is the read's durable barrier (boolean, default false):
    // true makes the session wait behind every earlier pending write's durable
    // step before replying. `--json` selects JSON rows; the two flags may
    // appear in any order before the Cypher.
    let mut json = false;
    let mut durable = false;
    let mut parts: Vec<&str> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--json" {
            json = true;
            i += 1;
            continue;
        }
        if arg == "--durable" {
            durable = true;
            i += 1;
            match args.get(i).map(String::as_str) {
                Some(v) if v.eq_ignore_ascii_case("true") => i += 1,
                Some(v) if v.eq_ignore_ascii_case("false") => {
                    durable = false;
                    i += 1;
                }
                _ => {}
            }
            continue;
        }
        if let Some(value) = arg.strip_prefix("--durable=") {
            durable = !matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no");
            i += 1;
            continue;
        }
        parts.push(arg);
        i += 1;
    }
    let query = parts.join(" ");
    if query.trim().is_empty() {
        anyhow::bail!("usage: apg query [--json] [--durable] \"<cypher>\"");
    }
    let start = std::env::current_dir()?;
    let apg_root = find_apg_root(&start)
        .ok_or_else(|| anyhow::anyhow!("no apg/ directory found from {}", start.display()))?;

    // The env-gated registry binding: with `APG_PROJECT` present the
    // read targets the registered project's own worktree and nothing else, so a
    // missing database there is refused rather than served from another
    // checkout; the seam's refusals (lost registry, unregistered, stale,
    // unauthorised) propagate unchanged.
    let bound = crate::registry::require_project(&apg_root)?;
    let read_apg = match &bound {
        Some(row) => row.worktree.join(specs::LAYOUT),
        None => apg_root,
    };

    let query = if query.trim_end().ends_with(';') {
        query
    } else {
        format!("{query};")
    };

    // A bound read targets the registered project's own worktree and nothing
    // else, so a missing database there is refused rather than served from
    // another checkout. The pre-check mirrors `open_project_db`'s wording, the
    // refusal its project-bound callers have always reported.
    if let Some(row) = &bound {
        let db_path = read_apg.join(specs::TRANS).join("db.lbug");
        if !db_path.exists() {
            anyhow::bail!(
                "refused: project `{}` at worktree `{}` has no database `{}`. Fix: run `apg scan` inside `{}`.",
                row.name,
                row.worktree.display(),
                db_path.display(),
                row.worktree.display()
            );
        }
    }

    // The Cypher runs through the handle-free session request, not on a
    // database the invocation opens itself.
    let request = session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({ "cypher": query }),
        caller: serde_json::Value::Null,
        durable,
    };
    let mut rows: Vec<serde_json::Map<String, serde_json::Value>> = Vec::new();
    let mut columns: Vec<String> = Vec::new();
    for response in session::request(&read_apg, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response.error.unwrap_or_else(|| "query failed".to_string())
            );
        }
        if !response.columns.is_empty() {
            columns = response.columns;
        }
        for row in response.rows {
            match row {
                serde_json::Value::Object(object) => rows.push(object),
                _ => anyhow::bail!("session query response row is not an object"),
            }
        }
    }
    println!("{}", render_query(&columns, &rows, json)?);
    Ok(())
}

/// Render a query result exactly as `apg query` prints it: JSON rows for
/// `--json`, otherwise CSV with a header row (no trailing newline). The one
/// rendering `apg query` and any in-process caller share, so output is
/// byte-identical. `columns` are the query result's column names in RETURN
/// order (the header is printed even for a zero-row result); `rows` are the
/// session's streamed row objects keyed by column name.
pub(crate) fn render_query(
    columns: &[String],
    rows: &[serde_json::Map<String, serde_json::Value>],
    json: bool,
) -> anyhow::Result<String> {
    if json {
        let rows: Vec<serde_json::Value> = rows
            .iter()
            .cloned()
            .map(serde_json::Value::Object)
            .collect();
        return Ok(serde_json::to_string_pretty(&serde_json::Value::Array(
            rows,
        ))?);
    }
    let mut out = columns
        .iter()
        .map(|n| csv_escape(n))
        .collect::<Vec<_>>()
        .join(",");
    for row in rows {
        out.push('\n');
        out.push_str(
            &columns
                .iter()
                .map(|name| {
                    let value = row
                        .get(name)
                        .map(|v| match v {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_default();
                    csv_escape(&value)
                })
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    Ok(out)
}

/// Renders a query result as a JSON array of objects, one per row, keyed by
/// column name with string-typed values (matching CSV's cell semantics).
pub fn emit_json_rows(result: lbug::QueryResult<'_>) -> String {
    let names = result.get_column_names();
    let rows: Vec<serde_json::Value> = result
        .map(|row| {
            let mut obj = serde_json::Map::new();
            for (i, name) in names.iter().enumerate() {
                let v = row.get(i).map(|v| v.to_string()).unwrap_or_default();
                obj.insert(name.clone(), serde_json::Value::String(v));
            }
            serde_json::Value::Object(obj)
        })
        .collect();
    serde_json::to_string_pretty(&serde_json::Value::Array(rows)).unwrap()
}

pub fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}
