//! The database side of sync, independent of the network: recording the phone's
//! changes, replaying them on the laptop, and copying the laptop's data to the phone.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::ops::{self, Op, Refs};
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutItem {
    pub seq: i64,
    pub epoch: String,
    pub op: Op,
    pub created: Vec<(String, i64)>,
}

pub fn record(conn: &Connection, epoch: &str, op: &Op, created: &[(String, i64)]) -> AppResult<()> {
    conn.execute(
        "INSERT INTO sync_outbox(epoch, op, created) VALUES (?1, ?2, ?3)",
        params![epoch, serde_json::to_string(op)?, serde_json::to_string(created)?],
    )?;
    Ok(())
}

pub fn outbox(conn: &Connection) -> AppResult<Vec<OutItem>> {
    let mut stmt = conn.prepare("SELECT seq, epoch, op, created FROM sync_outbox ORDER BY seq")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (seq, epoch, op, created) = row?;
        out.push(OutItem { seq, epoch, op: serde_json::from_str(&op)?, created: serde_json::from_str(&created)? });
    }
    Ok(out)
}

pub fn outbox_len(conn: &Connection) -> AppResult<i64> {
    Ok(conn.query_row("SELECT count(*) FROM sync_outbox", [], |r| r.get(0))?)
}

/// The laptop has everything up to `seq`.
pub fn ack(conn: &Connection, seq: i64) -> AppResult<()> {
    conn.execute("DELETE FROM sync_outbox WHERE seq <= ?1", [seq])?;
    Ok(())
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PushResult {
    pub acked: i64,
    /// Changes the laptop couldn't apply (e.g. editing something deleted there).
    pub skipped: Vec<String>,
    /// Rows the phone made that got a different id here: (table, phone id, laptop id).
    pub remapped: Vec<(String, i64, i64)>,
}

/// Replays a phone's changes, in order, translating the ids of rows the phone made.
pub fn apply_push(conn: &Connection, data_dir: &Path, device: &str, items: &[OutItem]) -> AppResult<PushResult> {
    let tables = ops::row_tables(conn)?;
    let refs = Refs::load(conn, &tables)?;
    let mut result = PushResult::default();
    let tx = conn.unchecked_transaction()?;
    let mut last: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for it in items {
        if !last.contains_key(&it.epoch) {
            let seen: i64 = tx
                .query_row("SELECT last_seq FROM sync_applied WHERE device = ?1 AND epoch = ?2", params![device, it.epoch], |r| r.get(0))
                .optional()?
                .unwrap_or(0);
            last.insert(it.epoch.clone(), seen);
        }
        if it.seq <= last[&it.epoch] {
            result.acked = result.acked.max(it.seq);
            continue;
        }
        let mut op = it.op.clone();
        {
            let mut q = tx.prepare_cached(
                "SELECT local_id FROM sync_idmap WHERE device = ?1 AND epoch = ?2 AND tbl = ?3 AND remote_id = ?4",
            )?;
            let lookup = |t: &str, id: i64| -> Option<i64> {
                q.query_row(params![device, it.epoch, t, id], |r| r.get(0)).optional().ok().flatten()
            };
            // `lookup` needs &mut access to the statement; wrap it for the Fn the remapper takes.
            let cell = std::cell::RefCell::new(lookup);
            ops::remap(&mut op, &refs, &|t, id| (cell.borrow_mut())(t, id));
        }
        let before = ops::max_ids(&tx, &tables)?;
        tx.execute_batch("SAVEPOINT sync_op")?;
        let local = match op.exec(&tx, data_dir) {
            Ok(_) => {
                tx.execute_batch("RELEASE sync_op")?;
                ops::created_since(&tx, &before)?
            }
            Err(e) => {
                tx.execute_batch("ROLLBACK TO sync_op; RELEASE sync_op")?;
                result.skipped.push(format!("{}: {e}", op_name(&op)));
                Vec::new()
            }
        };
        // Every row the phone made gets an entry; one with no counterpart here maps to
        // -1, so later changes to it touch nothing instead of an unrelated row.
        let pairs = ops::pair_created(&it.created, &local);
        let mut ins = tx.prepare_cached(
            "INSERT OR REPLACE INTO sync_idmap(device, epoch, tbl, remote_id, local_id) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let paired: HashSet<(&str, i64)> = pairs.iter().map(|(t, r, _)| (t.as_str(), *r)).collect();
        for (t, r, l) in &pairs {
            ins.execute(params![device, it.epoch, t, r, l])?;
            if r != l {
                result.remapped.push((t.clone(), *r, *l));
            }
        }
        for (t, r) in &it.created {
            if !paired.contains(&(t.as_str(), *r)) {
                ins.execute(params![device, it.epoch, t, r, -1])?;
            }
        }
        last.insert(it.epoch.clone(), it.seq);
        result.acked = result.acked.max(it.seq);
    }
    for (epoch, seq) in &last {
        tx.execute(
            "INSERT INTO sync_applied(device, epoch, last_seq) VALUES (?1, ?2, ?3)
             ON CONFLICT(device, epoch) DO UPDATE SET last_seq = excluded.last_seq",
            params![device, epoch, seq],
        )?;
    }
    tx.commit()?;
    Ok(result)
}

fn op_name(op: &Op) -> String {
    serde_json::to_value(op)
        .ok()
        .and_then(|v| v.get("cmd").and_then(|c| c.as_str()).map(String::from))
        .unwrap_or_default()
}

/// A consistent copy of the whole database.
pub fn snapshot(conn: &Connection, tmp: &Path) -> AppResult<Vec<u8>> {
    if tmp.exists() {
        std::fs::remove_file(tmp)?;
    }
    conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy()])?;
    let bytes = std::fs::read(tmp)?;
    let _ = std::fs::remove_file(tmp);
    Ok(bytes)
}

pub fn check_db_bytes(bytes: &[u8]) -> AppResult<()> {
    if bytes.len() < 100 || &bytes[..16] != b"SQLite format 3\0" {
        return Err(AppError::msg("not a StudyMed database"));
    }
    Ok(())
}

/// Replaces the phone's data with the laptop's copy, keeping this device's own settings.
pub fn restore(conn: &mut Connection, bytes: &[u8], tmp: &Path) -> AppResult<()> {
    check_db_bytes(bytes)?;
    let local: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(k, _)| ops::is_local_setting(k))
            .collect()
    };
    std::fs::write(tmp, bytes)?;
    let result = (|| -> AppResult<()> {
        {
            let src = Connection::open(tmp)?;
            let v = crate::db::schema_version(&src)?;
            if v as usize != crate::db::SCHEMA_VERSION {
                return Err(AppError::msg("The laptop and phone run different StudyMed versions. Update both."));
            }
        }
        conn.restore(rusqlite::MAIN_DB, tmp, None::<fn(rusqlite::backup::Progress)>)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let tx = conn.transaction()?;
        tx.execute_batch("DELETE FROM sync_outbox; DELETE FROM sync_idmap; DELETE FROM sync_applied;")?;
        for (k, v) in &local {
            tx.execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            )?;
        }
        // This phone has already shown (or missed) everything due before now.
        tx.execute(
            "UPDATE reminders SET fired_at = datetime('now','localtime')
             WHERE fired_at IS NULL AND remind_at <= strftime('%Y-%m-%dT%H:%M','now','localtime')",
            [],
        )?;
        tx.commit()?;
        Ok(())
    })();
    let _ = std::fs::remove_file(tmp);
    result
}

/// Every stored file, as paths relative to the data folder ("files/<sub>/<name>").
pub fn list_files(data_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let root = data_dir.join("files");
    let Ok(subs) = std::fs::read_dir(&root) else { return out };
    for sub in subs.flatten() {
        if !sub.path().is_dir() {
            continue;
        }
        let sname = sub.file_name().to_string_lossy().into_owned();
        let Ok(files) = std::fs::read_dir(sub.path()) else { continue };
        for f in files.flatten() {
            if f.path().is_file() {
                out.push(format!("files/{sname}/{}", f.file_name().to_string_lossy()));
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::crud::Row;
    use serde_json::{json, Value};

    fn row(v: Value) -> Row {
        v.as_object().unwrap().clone()
    }

    /// Runs `op` on the phone the way the app does, recording it.
    fn phone_write(conn: &Connection, epoch: &str, op: Op) -> Value {
        let tables = ops::row_tables(conn).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let before = ops::max_ids(&tx, &tables).unwrap();
        let out = op.exec(&tx, Path::new(".")).unwrap();
        let created = ops::created_since(&tx, &before).unwrap();
        record(&tx, epoch, &op, &created).unwrap();
        tx.commit().unwrap();
        out
    }

    fn copy(conn: &Connection) -> Connection {
        let tmp = std::env::temp_dir().join(format!("studymed-sync-test-{}.db", wire_rand()));
        let bytes = snapshot(conn, &tmp).unwrap();
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate(&mut c).unwrap();
        restore(&mut c, &bytes, &tmp).unwrap();
        c
    }

    fn wire_rand() -> u64 {
        u64::from_be_bytes(super::super::wire::random::<8>().unwrap())
    }

    fn count(c: &Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn phone_changes_replay_on_the_laptop_with_new_ids() {
        let laptop = crate::db::test_conn();
        laptop.execute("INSERT INTO modules(code, name) VALUES ('HBS','Human Biosciences')", []).unwrap();
        let phone = copy(&laptop);
        let epoch = "e1";

        // Meanwhile on the laptop: a to-do that takes the id the phone will also use.
        laptop.execute("INSERT INTO todos(title) VALUES ('Laptop to-do')", []).unwrap();

        // On the phone: a module-linked exam (a trigger adds its Grades row), a to-do
        // planned for that exam, then that to-do ticked off (a trigger adds laurels).
        let exam = phone_write(&phone, epoch, Op::RowInsert { table: "exams".into(), values: row(json!({"module_id": 1, "name": "Midterm", "start_at": "2026-12-10T09:00", "weight_pct": 30})) });
        let exam_id = exam["id"].as_i64().unwrap();
        let todo = phone_write(&phone, epoch, Op::RowInsert { table: "todos".into(), values: row(json!({"title": "Revise", "plan_exam_id": exam_id})) });
        let todo_id = todo["id"].as_i64().unwrap();
        phone_write(&phone, epoch, Op::RowUpdate { table: "todos".into(), id: todo_id, values: row(json!({"done": 1})) });
        phone_write(&phone, epoch, Op::EntityTagsSet { entity_type: "todos".into(), entity_id: todo_id, scope: "todo_category".into(), names: vec!["School".into()] });
        // The phone edits the Grades row the trigger made for its exam.
        let gc: i64 = phone.query_row("SELECT id FROM grading_components WHERE exam_id = ?1", [exam_id], |r| r.get(0)).unwrap();
        phone_write(&phone, epoch, Op::RowUpdate { table: "grading_components".into(), id: gc, values: row(json!({"score_text": "20/30"})) });

        let items = outbox(&phone).unwrap();
        assert_eq!(items.len(), 5);
        let res = apply_push(&laptop, Path::new("."), "phone-1", &items).unwrap();
        assert!(res.skipped.is_empty(), "{:?}", res.skipped);
        assert_eq!(res.acked, items.last().unwrap().seq);

        // The laptop's own to-do is untouched; the phone's to-do got a new id and is
        // linked to the laptop's id for the phone's exam.
        assert_eq!(count(&laptop, "SELECT count(*) FROM todos WHERE title = 'Laptop to-do' AND done = 0"), 1);
        let (lt_todo, lt_exam): (i64, i64) = laptop.query_row("SELECT id, plan_exam_id FROM todos WHERE title = 'Revise'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_ne!(lt_todo, todo_id);
        assert_eq!(count(&laptop, &format!("SELECT count(*) FROM exams WHERE id = {lt_exam} AND name = 'Midterm'")), 1);
        assert_eq!(count(&laptop, &format!("SELECT done FROM todos WHERE id = {lt_todo}")), 1);
        assert_eq!(count(&laptop, &format!("SELECT count(*) FROM beats WHERE source_type = 'todos' AND source_id = {lt_todo}")), 1);
        assert_eq!(count(&laptop, &format!("SELECT count(*) FROM entity_tags WHERE entity_type = 'todos' AND entity_id = {lt_todo}")), 1);
        assert_eq!(count(&laptop, &format!("SELECT count(*) FROM grading_components WHERE exam_id = {lt_exam} AND score_text = '20/30'")), 1);

        // Sending the same changes again applies nothing twice.
        apply_push(&laptop, Path::new("."), "phone-1", &items).unwrap();
        assert_eq!(count(&laptop, "SELECT count(*) FROM todos WHERE title = 'Revise'"), 1);

        // The phone takes the laptop's copy: both now hold the same data.
        let tmp = std::env::temp_dir().join(format!("studymed-sync-test-{}.db", wire_rand()));
        let bytes = snapshot(&laptop, &tmp).unwrap();
        let mut phone = phone;
        ack(&phone, res.acked).unwrap();
        restore(&mut phone, &bytes, &tmp).unwrap();
        assert_eq!(count(&phone, "SELECT count(*) FROM todos"), 2);
        assert_eq!(count(&phone, "SELECT count(*) FROM sync_outbox"), 0);
    }

    #[test]
    fn numbering_that_restarts_after_taking_the_laptops_copy_is_not_mistaken_for_repeats() {
        let laptop = crate::db::test_conn();
        let mut phone = copy(&laptop);
        phone_write(&phone, "e1", Op::RowInsert { table: "todos".into(), values: row(json!({"title": "First"})) });
        phone_write(&phone, "e1", Op::RowInsert { table: "todos".into(), values: row(json!({"title": "Second"})) });
        let res = apply_push(&laptop, Path::new("."), "p", &outbox(&phone).unwrap()).unwrap();
        ack(&phone, res.acked).unwrap();
        let tmp = std::env::temp_dir().join(format!("studymed-sync-test-{}.db", wire_rand()));
        restore(&mut phone, &snapshot(&laptop, &tmp).unwrap(), &tmp).unwrap();
        // The restored copy's outbox counts from 1 again.
        phone_write(&phone, "e2", Op::RowInsert { table: "todos".into(), values: row(json!({"title": "Third"})) });
        let items = outbox(&phone).unwrap();
        assert_eq!(items[0].seq, 1);
        apply_push(&laptop, Path::new("."), "p", &items).unwrap();
        assert_eq!(count(&laptop, "SELECT count(*) FROM todos WHERE title = 'Third'"), 1);
    }

    #[test]
    fn changes_to_rows_the_laptop_deleted_are_skipped() {
        let laptop = crate::db::test_conn();
        laptop.execute("INSERT INTO todos(title) VALUES ('Old')", []).unwrap();
        let phone = copy(&laptop);
        laptop.execute("DELETE FROM todos", []).unwrap();
        phone_write(&phone, "e", Op::RowUpdate { table: "todos".into(), id: 1, values: row(json!({"title": "Renamed"})) });
        phone_write(&phone, "e", Op::RowInsert { table: "todos".into(), values: row(json!({"title": "New"})) });
        let res = apply_push(&laptop, Path::new("."), "p", &outbox(&phone).unwrap()).unwrap();
        assert_eq!(res.skipped.len(), 1);
        assert_eq!(count(&laptop, "SELECT count(*) FROM todos WHERE title = 'New'"), 1);
        assert_eq!(count(&laptop, "SELECT count(*) FROM todos"), 1);
    }

    #[test]
    fn vault_rows_travel_encrypted_as_they_are() {
        let laptop = crate::db::test_conn();
        laptop
            .execute("INSERT INTO vault_meta(id, kdf_params, salt, verifier_enc, verifier_nonce) VALUES (1, '{}', x'01', x'02', x'03')", [])
            .unwrap();
        laptop.execute("INSERT INTO vault_entries(payload_enc, nonce) VALUES (x'AA', x'BB')", []).unwrap();
        let phone = copy(&laptop);
        // On the laptop meanwhile, an entry the phone doesn't know about.
        laptop.execute("INSERT INTO vault_entries(payload_enc, nonce) VALUES (x'CC', x'DD')", []).unwrap();
        // On the phone: a new entry, and the existing one re-saved.
        let before = ops::table_rows(&phone, "vault_entries").unwrap();
        let ids = ops::max_ids(&phone, &ops::row_tables(&phone).unwrap()).unwrap();
        phone.execute("INSERT INTO vault_entries(payload_enc, nonce) VALUES (x'EE', x'FF')", []).unwrap();
        phone.execute("UPDATE vault_entries SET payload_enc = x'A1' WHERE id = 1", []).unwrap();
        let changes = ops::raw_diff("vault_entries", &before, &ops::table_rows(&phone, "vault_entries").unwrap());
        let created = ops::created_since(&phone, &ids).unwrap();
        record(&phone, "e", &Op::Raw { changes }, &created).unwrap();
        let res = apply_push(&laptop, Path::new("."), "p", &outbox(&phone).unwrap()).unwrap();
        assert!(res.skipped.is_empty(), "{:?}", res.skipped);
        let blobs: Vec<Vec<u8>> = {
            let mut st = laptop.prepare("SELECT payload_enc FROM vault_entries ORDER BY id").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect()
        };
        assert_eq!(blobs, vec![vec![0xA1], vec![0xCC], vec![0xEE]]);
    }

    #[test]
    fn device_settings_stay_on_the_device() {
        let laptop = crate::db::test_conn();
        laptop.execute("INSERT INTO settings(key, value) VALUES ('calendar.zoom', '0.8'), ('home.why', '\"laptop\"')", []).unwrap();
        let mut phone = copy(&laptop);
        phone.execute("UPDATE settings SET value = '0.2' WHERE key = 'calendar.zoom'", []).unwrap();
        phone.execute("UPDATE settings SET value = '\"phone\"' WHERE key = 'home.why'", []).unwrap();
        let tmp = std::env::temp_dir().join(format!("studymed-sync-test-{}.db", wire_rand()));
        let bytes = snapshot(&laptop, &tmp).unwrap();
        restore(&mut phone, &bytes, &tmp).unwrap();
        let get = |k: &str| phone.query_row("SELECT value FROM settings WHERE key = ?1", [k], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(get("calendar.zoom"), "0.2");
        assert_eq!(get("home.why"), "\"laptop\"");
    }
}
