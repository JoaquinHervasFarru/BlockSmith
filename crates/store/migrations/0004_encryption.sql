-- BlockSmith · F6b: volúmenes cifrados.
-- 1. fs_type admite 'unknown': un volumen cifrado aún bloqueado no deja ver qué
--    sistema de archivos contiene. Se rehace la tabla (SQLite no modifica CHECK);
--    el ejecutor desactiva las claves foráneas y las comprueba antes de confirmar.
-- 2. Más datos de cada capa de cifrado (nunca claves): identificador, etiqueta,
--    keyslots, inicio de los datos, estado de cada copia de la cabecera y sistema de
--    archivos interior una vez desbloqueado.

CREATE TABLE volumes_new (
  id               INTEGER PRIMARY KEY,
  source_id        INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
  partition_index  INTEGER,
  offset_bytes     INTEGER NOT NULL DEFAULT 0,
  length_bytes     INTEGER NOT NULL DEFAULT 0,
  fs_type          TEXT NOT NULL CHECK (fs_type IN ('hfsplus','hfsx','apfs','ntfs','ext4','unknown')),
  name             TEXT,
  block_size       INTEGER,
  total_blocks     INTEGER,
  free_blocks      INTEGER,
  file_count       INTEGER,
  folder_count     INTEGER,
  case_sensitive   INTEGER NOT NULL DEFAULT 0,
  journaled        INTEGER NOT NULL DEFAULT 0,
  journal_state    TEXT NOT NULL DEFAULT 'none' CHECK (journal_state IN ('clean','pending','none')),
  container_uuid   TEXT,
  volume_uuid      TEXT,
  role             TEXT,
  encrypted        INTEGER NOT NULL DEFAULT 0,
  encryption_kind  TEXT NOT NULL DEFAULT 'none' CHECK (encryption_kind IN ('none','software','hardware')),
  is_mounted       INTEGER NOT NULL DEFAULT 0,
  created_at_fs    TEXT,
  modified_at_fs   TEXT
);
INSERT INTO volumes_new SELECT * FROM volumes;
DROP TABLE volumes;
ALTER TABLE volumes_new RENAME TO volumes;
CREATE INDEX idx_volumes_source ON volumes(source_id);

ALTER TABLE encryption_layers ADD COLUMN uuid TEXT;
ALTER TABLE encryption_layers ADD COLUMN label TEXT;
ALTER TABLE encryption_layers ADD COLUMN keyslots INTEGER NOT NULL DEFAULT 0;
ALTER TABLE encryption_layers ADD COLUMN data_offset INTEGER NOT NULL DEFAULT 0;
ALTER TABLE encryption_layers ADD COLUMN copies_json TEXT NOT NULL DEFAULT '[]';
CREATE INDEX IF NOT EXISTS idx_encryption_volume ON encryption_layers(volume_id);
