//! Every change the app makes to the database is one `Op`. The phone records each
//! one it makes; the laptop replays them through this same code, so its triggers
//! derive exactly what the phone's did (laurels, study logs, garden growth, Grades).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use base64::Engine;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::commands::crud::{self, Row};
use crate::commands::reminders::ReminderInput;
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Op {
    SettingsSet { key: String, value: Value },
    RowInsert { table: String, values: Row },
    RowsInsert { table: String, rows: Vec<Row> },
    RowUpdate { table: String, id: i64, values: Row },
    RowDelete { table: String, id: i64 },
    RowsDeleteWhere { table: String, filter: Row },
    RowsReorder { table: String, ids: Vec<i64> },
    LinksSet { table: String, col: String, id: i64, other_ids: Vec<i64> },
    EntityTagsSet { entity_type: String, entity_id: i64, scope: String, names: Vec<String> },
    DbValueSet { database: String, row_id: i64, prop_id: i64, value: Value },
    SrsReview { card_id: i64, rating: i64 },
    RemindersSync { entity_type: String, entity_id: i64, items: Vec<ReminderInput> },
    ReminderCreate { input: ReminderInput },
    ReminderDelete { id: i64 },
    RemindersClearFired,
    FileDelete { rel: String },
    /// Rows written directly (the vault's encrypted rows, which only the device that
    /// holds the key can produce). Blobs travel as {"$b64": "..."}.
    Raw { changes: Vec<RawChange> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawChange {
    pub table: String,
    pub id: i64,
    /// True for a row this change created: the laptop gives it a new id of its own.
    #[serde(default)]
    pub new: bool,
    /// None deletes the row.
    pub values: Option<Row>,
}

/// Settings that belong to one device (how it looks or behaves there), never synced.
pub fn is_local_setting(key: &str) -> bool {
    key == "calendar.zoom"
        || key.starts_with("sidebar.")
        || key.starts_with("tray.")
        || key.starts_with("device.")
        || key.starts_with("sync.")
}

impl Op {
    /// Whether the other device needs this change.
    pub fn syncs(&self) -> bool {
        !matches!(self, Op::SettingsSet { key, .. } if is_local_setting(key))
    }

    /// Applies the change. The caller holds a transaction around it.
    pub fn exec(&self, conn: &Connection, data_dir: &Path) -> AppResult<Value> {
        Ok(match self {
            Op::SettingsSet { key, value } => {
                conn.execute(
                    "INSERT INTO settings(key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, serde_json::to_string(value)?],
                )?;
                Value::Null
            }
            Op::RowInsert { table, values } => Value::Object(crud::insert(conn, table, values)?),
            Op::RowsInsert { table, rows } => {
                let mut out = Vec::new();
                for r in rows {
                    out.push(Value::Object(crud::insert(conn, table, r)?));
                }
                Value::Array(out)
            }
            Op::RowUpdate { table, id, values } => Value::Object(crud::update(conn, table, *id, values)?),
            Op::RowDelete { table, id } => {
                crud::delete(conn, table, *id)?;
                Value::Null
            }
            Op::RowsDeleteWhere { table, filter } => Value::from(crud::delete_where(conn, table, filter)?),
            Op::RowsReorder { table, ids } => {
                crud::reorder(conn, table, ids)?;
                Value::Null
            }
            Op::LinksSet { table, col, id, other_ids } => {
                crud::set_links(conn, table, col, *id, other_ids)?;
                Value::Null
            }
            Op::EntityTagsSet { entity_type, entity_id, scope, names } => {
                crud::set_entity_tags(conn, entity_type, *entity_id, scope, names)?;
                Value::Null
            }
            Op::DbValueSet { database, row_id, prop_id, value } => {
                crud::set_db_value(conn, database, *row_id, *prop_id, value)?;
                Value::Null
            }
            Op::SrsReview { card_id, rating } => Value::Object(crate::commands::srs::review(conn, *card_id, *rating)?),
            Op::RemindersSync { entity_type, entity_id, items } => {
                crate::commands::reminders::sync_for(conn, entity_type, *entity_id, items)?;
                Value::Null
            }
            Op::ReminderCreate { input } => {
                crate::commands::reminders::create(conn, input)?;
                Value::Null
            }
            Op::ReminderDelete { id } => {
                conn.execute("DELETE FROM reminders WHERE id = ?1", [id])?;
                Value::Null
            }
            Op::RemindersClearFired => {
                conn.execute("DELETE FROM reminders WHERE fired_at IS NOT NULL", [])?;
                Value::Null
            }
            Op::FileDelete { rel } => {
                let p = crate::commands::files::resolve_in(data_dir, rel)?;
                if p.is_file() {
                    std::fs::remove_file(p)?;
                }
                Value::Null
            }
            Op::Raw { changes } => {
                for c in changes {
                    apply_raw(conn, c)?;
                }
                Value::Null
            }
        })
    }
}

// ---- Raw rows ------------------------------------------------------------------

/// Tables only the vault commands write. Their changes travel as raw rows.
pub const VAULT_TABLES: &[&str] = &["vault_meta", "vault_entries", "important_notes", "wishlists"];

fn check_raw_table(t: &str) -> AppResult<()> {
    if VAULT_TABLES.contains(&t) {
        Ok(())
    } else {
        Err(AppError::msg(format!("raw rows aren't allowed for '{t}'")))
    }
}

fn to_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => {
            let mut m = Map::new();
            m.insert("$b64".into(), Value::String(base64::engine::general_purpose::STANDARD.encode(b)));
            Value::Object(m)
        }
    }
}

fn to_sql(v: &Value) -> SqlValue {
    if let Some(b) = v.get("$b64").and_then(|b| b.as_str()) {
        return SqlValue::Blob(base64::engine::general_purpose::STANDARD.decode(b).unwrap_or_default());
    }
    crud::json_to_sql(v)
}

/// Every row of a table, blobs included, keyed by id.
pub fn table_rows(conn: &Connection, table: &str) -> AppResult<BTreeMap<i64, Row>> {
    check_raw_table(table)?;
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table}"))?;
    let names: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
    let mut rows = stmt.query([])?;
    let mut out = BTreeMap::new();
    while let Some(r) = rows.next()? {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            m.insert(n.clone(), to_json(r.get_ref(i)?));
        }
        let id = m.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        out.insert(id, m);
    }
    Ok(out)
}

/// The rows a vault command changed, from snapshots taken before and after it.
pub fn raw_diff(table: &str, before: &BTreeMap<i64, Row>, after: &BTreeMap<i64, Row>) -> Vec<RawChange> {
    let mut out = Vec::new();
    for (id, row) in after {
        match before.get(id) {
            Some(old) if old == row => {}
            Some(_) => out.push(RawChange { table: table.into(), id: *id, new: false, values: Some(row.clone()) }),
            None => out.push(RawChange { table: table.into(), id: *id, new: true, values: Some(row.clone()) }),
        }
    }
    for id in before.keys() {
        if !after.contains_key(id) {
            out.push(RawChange { table: table.into(), id: *id, new: false, values: None });
        }
    }
    out
}

fn apply_raw(conn: &Connection, c: &RawChange) -> AppResult<()> {
    check_raw_table(&c.table)?;
    let t = &c.table;
    let Some(values) = &c.values else {
        conn.execute(&format!("DELETE FROM {t} WHERE id = ?1"), [c.id])?;
        return Ok(());
    };
    let cols = table_columns(conn, t)?;
    let mut names = Vec::new();
    let mut vals = Vec::new();
    for (k, v) in values {
        if k == "id" && c.new {
            continue;
        }
        if cols.iter().any(|x| x == k) {
            names.push(k.clone());
            vals.push(to_sql(v));
        }
    }
    if c.new {
        conn.execute(
            &format!("INSERT INTO {t} ({}) VALUES ({})", names.join(", "), vec!["?"; names.len()].join(", ")),
            params_from_iter(vals),
        )?;
    } else {
        let sets: Vec<String> = names.iter().filter(|n| *n != "id").map(|n| format!("{n} = excluded.{n}")).collect();
        conn.execute(
            &format!(
                "INSERT INTO {t} ({}) VALUES ({}) ON CONFLICT(id) DO UPDATE SET {}",
                names.join(", "),
                vec!["?"; names.len()].join(", "),
                if sets.is_empty() { "id = excluded.id".to_string() } else { sets.join(", ") }
            ),
            params_from_iter(vals),
        )?;
    }
    Ok(())
}

fn table_columns(conn: &Connection, table: &str) -> AppResult<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// ---- Rows an op creates ----------------------------------------------------------

/// Tables whose new rows can stand for a record (everything but sync's own tables,
/// SQLite's internals and the search index).
pub fn row_tables(conn: &Connection) -> AppResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table'
           AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'sync_%' AND name NOT LIKE 'search_fts%'
           AND sql NOT LIKE 'CREATE VIRTUAL%' AND upper(sql) NOT LIKE '%WITHOUT ROWID%'
         ORDER BY name",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub type MaxIds = Vec<(String, i64)>;

pub fn max_ids(conn: &Connection, tables: &[String]) -> AppResult<MaxIds> {
    let mut out = Vec::with_capacity(tables.len());
    for t in tables {
        let m: i64 = conn.query_row(&format!("SELECT coalesce(max(rowid), 0) FROM \"{t}\""), [], |r| r.get(0))?;
        out.push((t.clone(), m));
    }
    Ok(out)
}

/// Rows added since `before`, as (table, id) in table then id order.
pub fn created_since(conn: &Connection, before: &MaxIds) -> AppResult<Vec<(String, i64)>> {
    let mut out = Vec::new();
    for (t, m) in before {
        let mut stmt = conn.prepare_cached(&format!("SELECT rowid FROM \"{t}\" WHERE rowid > ?1 ORDER BY rowid"))?;
        let ids = stmt.query_map([m], |r| r.get::<_, i64>(0))?;
        for id in ids {
            out.push((t.clone(), id?));
        }
    }
    Ok(out)
}

/// Pairs the rows one op created on the phone with the rows the same op created on
/// the laptop: the n-th new row of a table on one side is the n-th on the other.
pub fn pair_created(remote: &[(String, i64)], local: &[(String, i64)]) -> Vec<(String, i64, i64)> {
    let mut by_table: HashMap<&str, Vec<i64>> = HashMap::new();
    for (t, id) in local {
        by_table.entry(t.as_str()).or_default().push(*id);
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut out = Vec::new();
    for (t, rid) in remote {
        let n = seen.entry(t.as_str()).or_insert(0);
        if let Some(lid) = by_table.get(t.as_str()).and_then(|v| v.get(*n)) {
            out.push((t.clone(), *rid, *lid));
        }
        *n += 1;
    }
    out
}

// ---- Translating the phone's ids -------------------------------------------------

/// Which table each id column points at.
pub struct Refs(HashMap<String, HashMap<String, String>>);

/// (type column, id column) pairs whose type names a table.
const POLY: &[(&str, &str)] = &[("entity_type", "entity_id"), ("a_type", "a_id"), ("b_type", "b_id"), ("source_type", "source_id")];

impl Refs {
    pub fn load(conn: &Connection, tables: &[String]) -> AppResult<Self> {
        let mut map: HashMap<String, HashMap<String, String>> = HashMap::new();
        for t in tables {
            let mut stmt = conn.prepare(&format!("PRAGMA foreign_key_list(\"{t}\")"))?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?;
            for row in rows {
                let (target, from) = row?;
                map.entry(t.clone()).or_default().insert(from, target);
            }
        }
        // Not declared as foreign keys in the schema.
        map.entry("tick_goal_ticks".into()).or_default().insert("step_id".into(), "tick_goal_steps".into());
        map.entry("garden_credits".into()).or_default().insert("log_id".into(), "study_logs".into());
        Ok(Refs(map))
    }

    fn target(&self, table: &str, col: &str) -> Option<&str> {
        self.0.get(table).and_then(|m| m.get(col)).map(String::as_str)
    }
}

/// Rewrites every id in `op` that names a row the phone created, using `map`
/// ((table, phone id) → laptop id). Ids it doesn't know are the laptop's already.
pub fn remap(op: &mut Op, refs: &Refs, map: &dyn Fn(&str, i64) -> Option<i64>) {
    let m = |t: &str, id: i64| map(t, id).unwrap_or(id);
    let row = |table: &str, r: &mut Row| remap_row(table, r, refs, map);
    match op {
        Op::SettingsSet { .. } | Op::RemindersClearFired | Op::FileDelete { .. } | Op::ReminderCreate { .. } => {}
        Op::RowInsert { table, values } => row(table, values),
        Op::RowsInsert { table, rows } => rows.iter_mut().for_each(|r| row(table, r)),
        Op::RowUpdate { table, id, values } => {
            *id = m(table, *id);
            row(table, values);
        }
        Op::RowDelete { table, id } => *id = m(table, *id),
        Op::RowsDeleteWhere { table, filter } => {
            for (k, v) in filter.iter_mut() {
                let target = if k == "id" { Some(table.as_str()) } else { refs.target(table, k) };
                let Some(target) = target else { continue };
                match v {
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            *v = Value::from(m(target, i));
                        }
                    }
                    Value::Object(ops) => {
                        if let Some(Value::Array(list)) = ops.get_mut("in") {
                            for x in list.iter_mut() {
                                if let Some(i) = x.as_i64() {
                                    *x = Value::from(m(target, i));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            remap_poly(filter, map);
        }
        Op::RowsReorder { table, ids } => ids.iter_mut().for_each(|i| *i = m(table, *i)),
        Op::LinksSet { table, col, id, other_ids } => {
            let other = crud::LINKS.iter().find(|(t, _, _)| t == table).map(|(_, a, b)| if a == col { *b } else { *a });
            if let Some(t) = refs.target(table, col) {
                *id = m(t, *id);
            }
            if let Some(t) = other.and_then(|o| refs.target(table, o)) {
                other_ids.iter_mut().for_each(|i| *i = m(t, *i));
            }
        }
        Op::EntityTagsSet { entity_type, entity_id, .. } => *entity_id = m(entity_type, *entity_id),
        Op::DbValueSet { database, row_id, prop_id, .. } => {
            let t = database.split(':').next().unwrap_or_default().to_string();
            *row_id = m(&t, *row_id);
            *prop_id = m("db_properties", *prop_id);
        }
        Op::SrsReview { card_id, .. } => *card_id = m("cards", *card_id),
        Op::RemindersSync { entity_type, entity_id, .. } => *entity_id = m(entity_type, *entity_id),
        Op::ReminderDelete { id } => *id = m("reminders", *id),
        Op::Raw { changes } => {
            for c in changes.iter_mut() {
                if !c.new {
                    c.id = m(&c.table, c.id);
                }
                let t = c.table.clone();
                if let Some(v) = c.values.as_mut() {
                    if !c.new {
                        v.insert("id".into(), Value::from(c.id));
                    }
                    row(&t, v);
                }
            }
        }
    }
}

fn remap_row(table: &str, r: &mut Row, refs: &Refs, map: &dyn Fn(&str, i64) -> Option<i64>) {
    for (k, v) in r.iter_mut() {
        if let (Some(target), Some(i)) = (refs.target(table, k), v.as_i64()) {
            if let Some(n) = map(target, i) {
                *v = Value::from(n);
            }
        }
    }
    remap_poly(r, map);
}

fn remap_poly(r: &mut Row, map: &dyn Fn(&str, i64) -> Option<i64>) {
    for (tcol, icol) in POLY {
        let Some(t) = r.get(*tcol).and_then(|v| v.as_str()).map(String::from) else { continue };
        if let Some(i) = r.get(*icol).and_then(|v| v.as_i64()) {
            if let Some(n) = map(&t, i) {
                r.insert((*icol).into(), Value::from(n));
            }
        }
    }
}
