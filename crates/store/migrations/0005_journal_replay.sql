-- BlockSmith · F6: reproducción del journal de ext4.
-- diff_entries admite 'journal_replayed': la reconstrucción aplica las transacciones
-- pendientes del journal (calculadas sobre una copia en memoria). Se rehace la tabla
-- porque SQLite no modifica CHECK; el ejecutor desactiva las claves foráneas y las
-- comprueba antes de confirmar.

CREATE TABLE diff_entries_new (
  id          INTEGER PRIMARY KEY,
  rebuild_id  INTEGER NOT NULL REFERENCES rebuilds(id) ON DELETE CASCADE,
  cnid        INTEGER NOT NULL,
  change      TEXT NOT NULL CHECK (change IN ('recovered','moved_to_recovered','renamed','valence_fixed','dropped','data_truncated','data_cloned','unchanged_flagged','journal_replayed')),
  old_path    TEXT,
  new_path    TEXT,
  item_type   TEXT NOT NULL CHECK (item_type IN ('file','folder')),
  size_bytes  INTEGER,
  note        TEXT
);
INSERT INTO diff_entries_new SELECT * FROM diff_entries;
DROP TABLE diff_entries;
ALTER TABLE diff_entries_new RENAME TO diff_entries;
CREATE INDEX idx_diff_rebuild_change ON diff_entries(rebuild_id, change);
