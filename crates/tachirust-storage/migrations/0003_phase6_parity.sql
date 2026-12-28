CREATE TABLE IF NOT EXISTS entity_meta (
    entity_kind TEXT NOT NULL,
    entity_id   INTEGER NOT NULL,
    key         TEXT NOT NULL,
    value       TEXT NOT NULL,
    PRIMARY KEY (entity_kind, entity_id, key)
);
