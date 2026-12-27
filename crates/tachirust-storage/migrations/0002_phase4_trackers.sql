CREATE TABLE IF NOT EXISTS tracker_accounts (
    tracker_id      TEXT PRIMARY KEY,
    username        TEXT,
    access_token    TEXT NOT NULL,
    updated_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS manga_tracks (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    manga_id            INTEGER NOT NULL REFERENCES mangas(id) ON DELETE CASCADE,
    tracker_id          TEXT NOT NULL,
    remote_id           TEXT NOT NULL,
    remote_url          TEXT,
    title               TEXT NOT NULL,
    last_chapter_read   REAL NOT NULL DEFAULT 0,
    total_chapters      INTEGER NOT NULL DEFAULT 0,
    status              INTEGER NOT NULL DEFAULT 0,
    score               REAL NOT NULL DEFAULT 0,
    started_at          INTEGER,
    finished_at         INTEGER,
    sync_pending        INTEGER NOT NULL DEFAULT 0,
    UNIQUE(manga_id, tracker_id)
);

CREATE INDEX IF NOT EXISTS idx_manga_tracks_pending ON manga_tracks(sync_pending);
