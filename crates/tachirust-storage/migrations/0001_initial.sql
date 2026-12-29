CREATE TABLE IF NOT EXISTS sources (
    slug            TEXT PRIMARY KEY,
    numeric_id      INTEGER NOT NULL UNIQUE,
    driver_kind     TEXT NOT NULL,
    name            TEXT NOT NULL,
    lang            TEXT NOT NULL DEFAULT 'multi',
    version         INTEGER NOT NULL DEFAULT 1,
    base_url        TEXT,
    content_rating  INTEGER NOT NULL DEFAULT 0,
    pkg_path        TEXT,
    repo_url        TEXT,
    config_json     TEXT NOT NULL DEFAULT '{}',
    enabled         INTEGER NOT NULL DEFAULT 1,
    installed_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS plugin_repos (
    url             TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    etag            TEXT,
    last_synced_at  INTEGER
);

CREATE TABLE IF NOT EXISTS mangas (
    id                       INTEGER PRIMARY KEY AUTOINCREMENT,
    source_slug              TEXT NOT NULL REFERENCES sources(slug) ON DELETE RESTRICT,
    source_numeric_id        INTEGER NOT NULL,
    source_key               TEXT NOT NULL,
    title                    TEXT NOT NULL,
    author                   TEXT,
    artist                   TEXT,
    description              TEXT,
    genres_json              TEXT NOT NULL DEFAULT '[]',
    status                   INTEGER NOT NULL DEFAULT 0,
    cover_url                TEXT,
    custom_cover_path        TEXT,
    in_library               INTEGER NOT NULL DEFAULT 0,
    in_library_at            INTEGER,
    update_strategy          INTEGER NOT NULL DEFAULT 0,
    reader_flags             INTEGER NOT NULL DEFAULT 0,
    chapter_flags            INTEGER NOT NULL DEFAULT 0,
    details_initialized      INTEGER NOT NULL DEFAULT 0,
    chapters_last_fetched_at INTEGER,
    updated_at               INTEGER NOT NULL,
    UNIQUE(source_numeric_id, source_key)
);

CREATE INDEX IF NOT EXISTS idx_mangas_in_library ON mangas(in_library, title COLLATE NOCASE);

CREATE VIRTUAL TABLE IF NOT EXISTS mangas_fts USING fts5(
    title,
    author,
    artist,
    description,
    genres_json,
    content='mangas',
    content_rowid='id'
);

CREATE TRIGGER IF NOT EXISTS mangas_ai AFTER INSERT ON mangas BEGIN
    INSERT INTO mangas_fts(rowid, title, author, artist, description, genres_json)
    VALUES (new.id, new.title, COALESCE(new.author, ''), COALESCE(new.artist, ''), COALESCE(new.description, ''), new.genres_json);
END;

CREATE TRIGGER IF NOT EXISTS mangas_ad AFTER DELETE ON mangas BEGIN
    INSERT INTO mangas_fts(mangas_fts, rowid, title, author, artist, description, genres_json)
    VALUES ('delete', old.id, old.title, COALESCE(old.author, ''), COALESCE(old.artist, ''), COALESCE(old.description, ''), old.genres_json);
END;

CREATE TRIGGER IF NOT EXISTS mangas_au AFTER UPDATE OF title, author, artist, description, genres_json ON mangas BEGIN
    INSERT INTO mangas_fts(mangas_fts, rowid, title, author, artist, description, genres_json)
    VALUES ('delete', old.id, old.title, COALESCE(old.author, ''), COALESCE(old.artist, ''), COALESCE(old.description, ''), old.genres_json);
    INSERT INTO mangas_fts(rowid, title, author, artist, description, genres_json)
    VALUES (new.id, new.title, COALESCE(new.author, ''), COALESCE(new.artist, ''), COALESCE(new.description, ''), new.genres_json);
END;

CREATE TABLE IF NOT EXISTS categories (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    name            TEXT NOT NULL UNIQUE,
    sort_order      INTEGER NOT NULL,
    is_default      INTEGER NOT NULL DEFAULT 0,
    include_update  INTEGER NOT NULL DEFAULT 1,
    auto_download   INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS manga_categories (
    manga_id        INTEGER NOT NULL REFERENCES mangas(id) ON DELETE CASCADE,
    category_id     INTEGER NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    PRIMARY KEY (manga_id, category_id)
);

CREATE TABLE IF NOT EXISTS chapters (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    manga_id            INTEGER NOT NULL REFERENCES mangas(id) ON DELETE CASCADE,
    source_key          TEXT NOT NULL,
    url                 TEXT,
    title               TEXT NOT NULL,
    chapter_number      REAL,
    volume_number       REAL,
    source_order        INTEGER NOT NULL,
    scanlator           TEXT,
    uploaded_at         INTEGER,
    fetched_at          INTEGER NOT NULL,
    page_count          INTEGER,
    is_read             INTEGER NOT NULL DEFAULT 0,
    last_page_read      INTEGER NOT NULL DEFAULT 0,
    last_read_at        INTEGER,
    is_bookmarked       INTEGER NOT NULL DEFAULT 0,
    is_downloaded       INTEGER NOT NULL DEFAULT 0,
    archive_rel_path    TEXT,
    archive_size_bytes  INTEGER,
    UNIQUE(manga_id, source_key)
);

CREATE INDEX IF NOT EXISTS idx_chapters_manga_order ON chapters(manga_id, source_order DESC);
CREATE INDEX IF NOT EXISTS idx_chapters_unread ON chapters(manga_id, is_read);

CREATE TABLE IF NOT EXISTS download_jobs (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    chapter_id      INTEGER NOT NULL UNIQUE REFERENCES chapters(id) ON DELETE CASCADE,
    priority        INTEGER NOT NULL,
    state           TEXT NOT NULL,
    pages_total     INTEGER,
    pages_done      INTEGER NOT NULL DEFAULT 0,
    retry_count     INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_download_jobs_queue ON download_jobs(state, priority ASC, id ASC);

CREATE TABLE IF NOT EXISTS settings (
    key             TEXT PRIMARY KEY,
    value_json      TEXT NOT NULL,
    updated_at      INTEGER NOT NULL
);
