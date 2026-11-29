-- Laptop ↔ phone sync (src-tauri/src/sync).
--
-- On the phone: every change waits in sync_outbox until the laptop has it. `created`
-- lists the rows (table, id) the change made, so the laptop can tell which of its new
-- ids stand for which of the phone's. `epoch` names the copy of the laptop's data the
-- phone was working on when it made the change.
CREATE TABLE sync_outbox (
  seq      INTEGER PRIMARY KEY AUTOINCREMENT,
  epoch    TEXT NOT NULL,
  op       TEXT NOT NULL,                 -- JSON (sync::ops::Op)
  created  TEXT NOT NULL DEFAULT '[]',    -- JSON [[table, id], ...]
  made_at  TEXT NOT NULL DEFAULT (datetime('now','localtime'))
);

-- On the laptop: which of its ids each phone's new rows became, and the last change
-- it has applied from each phone (so a change sent twice is applied once). The phone's
-- numbering starts again with each copy of the data it takes, so both are per epoch.
CREATE TABLE sync_idmap (
  device    TEXT NOT NULL,
  epoch     TEXT NOT NULL,
  tbl       TEXT NOT NULL,
  remote_id INTEGER NOT NULL,
  local_id  INTEGER NOT NULL,
  PRIMARY KEY (device, epoch, tbl, remote_id)
);

CREATE TABLE sync_applied (
  device   TEXT NOT NULL,
  epoch    TEXT NOT NULL,
  last_seq INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (device, epoch)
);
