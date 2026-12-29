-- Narrow FTS5 update trigger strictly to text columns so chapter rollup updates never re-tokenize FTS5.
DROP TRIGGER IF EXISTS mangas_au;
CREATE TRIGGER mangas_au AFTER UPDATE OF title, author, artist, description, genres_json ON mangas BEGIN
    INSERT INTO mangas_fts(mangas_fts, rowid, title, author, artist, description, genres_json)
    VALUES ('delete', old.id, old.title, COALESCE(old.author, ''), COALESCE(old.artist, ''), COALESCE(old.description, ''), old.genres_json);
    INSERT INTO mangas_fts(rowid, title, author, artist, description, genres_json)
    VALUES (new.id, new.title, COALESCE(new.author, ''), COALESCE(new.artist, ''), COALESCE(new.description, ''), new.genres_json);
END;

-- Maintain materialized manga chapter counters and sort timestamps automatically on chapter mutations.
CREATE TRIGGER IF NOT EXISTS chapters_rollup_ai AFTER INSERT ON chapters BEGIN
    UPDATE mangas
    SET chapter_count = chapter_count + 1,
        unread_count = unread_count + CASE WHEN new.is_read = 0 THEN 1 ELSE 0 END,
        downloaded_count = downloaded_count + CASE WHEN new.is_downloaded != 0 THEN 1 ELSE 0 END,
        last_read_at = MAX(last_read_at, COALESCE(new.last_read_at, 0)),
        latest_upload_at = MAX(latest_upload_at, COALESCE(new.uploaded_at, new.fetched_at, 0))
    WHERE id = new.manga_id;
END;

CREATE TRIGGER IF NOT EXISTS chapters_rollup_au AFTER UPDATE OF
    manga_id, is_read, is_downloaded, last_read_at, uploaded_at, fetched_at
ON chapters
WHEN old.manga_id = new.manga_id
  AND (
    (old.is_read = 0) != (new.is_read = 0)
    OR (old.is_downloaded != 0) != (new.is_downloaded != 0)
    OR COALESCE(old.last_read_at, 0) != COALESCE(new.last_read_at, 0)
    OR COALESCE(old.uploaded_at, old.fetched_at, 0) != COALESCE(new.uploaded_at, new.fetched_at, 0)
  )
BEGIN
    UPDATE mangas
    SET unread_count = MAX(
            0,
            unread_count
            + CASE WHEN new.is_read = 0 THEN 1 ELSE 0 END
            - CASE WHEN old.is_read = 0 THEN 1 ELSE 0 END
        ),
        downloaded_count = MAX(
            0,
            downloaded_count
            + CASE WHEN new.is_downloaded != 0 THEN 1 ELSE 0 END
            - CASE WHEN old.is_downloaded != 0 THEN 1 ELSE 0 END
        ),
        last_read_at = CASE
            WHEN COALESCE(new.last_read_at, 0) >= last_read_at THEN COALESCE(new.last_read_at, 0)
            WHEN COALESCE(old.last_read_at, 0) < last_read_at THEN last_read_at
            ELSE (SELECT COALESCE(MAX(c.last_read_at), 0) FROM chapters c WHERE c.manga_id = new.manga_id)
        END,
        latest_upload_at = CASE
            WHEN COALESCE(new.uploaded_at, new.fetched_at, 0) >= latest_upload_at THEN COALESCE(new.uploaded_at, new.fetched_at, 0)
            WHEN COALESCE(old.uploaded_at, old.fetched_at, 0) < latest_upload_at THEN latest_upload_at
            ELSE (SELECT COALESCE(MAX(COALESCE(c.uploaded_at, c.fetched_at)), 0) FROM chapters c WHERE c.manga_id = new.manga_id)
        END
    WHERE id = new.manga_id;
END;

CREATE TRIGGER IF NOT EXISTS chapters_rollup_au_rebind AFTER UPDATE OF manga_id ON chapters
WHEN old.manga_id != new.manga_id
BEGIN
    UPDATE mangas
    SET chapter_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id),
        unread_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_read = 0),
        downloaded_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_downloaded = 1),
        last_read_at = (SELECT COALESCE(MAX(c.last_read_at), 0) FROM chapters c WHERE c.manga_id = mangas.id),
        latest_upload_at = (SELECT COALESCE(MAX(COALESCE(c.uploaded_at, c.fetched_at)), 0) FROM chapters c WHERE c.manga_id = mangas.id)
    WHERE id IN (old.manga_id, new.manga_id);
END;

CREATE TRIGGER IF NOT EXISTS chapters_rollup_ad AFTER DELETE ON chapters BEGIN
    UPDATE mangas
    SET chapter_count = MAX(0, chapter_count - 1),
        unread_count = MAX(0, unread_count - CASE WHEN old.is_read = 0 THEN 1 ELSE 0 END),
        downloaded_count = MAX(0, downloaded_count - CASE WHEN old.is_downloaded != 0 THEN 1 ELSE 0 END),
        last_read_at = CASE
            WHEN COALESCE(old.last_read_at, 0) < last_read_at THEN last_read_at
            ELSE (SELECT COALESCE(MAX(c.last_read_at), 0) FROM chapters c WHERE c.manga_id = old.manga_id)
        END,
        latest_upload_at = CASE
            WHEN COALESCE(old.uploaded_at, old.fetched_at, 0) < latest_upload_at THEN latest_upload_at
            ELSE (SELECT COALESCE(MAX(COALESCE(c.uploaded_at, c.fetched_at)), 0) FROM chapters c WHERE c.manga_id = old.manga_id)
        END
    WHERE id = old.manga_id;
END;

-- Composite covering sort indexes for O(log N) keyset cursor pagination on materialized rollup metrics.
CREATE INDEX IF NOT EXISTS idx_mangas_lib_unread
    ON mangas(in_library, unread_count DESC, title COLLATE NOCASE ASC, id ASC);
CREATE INDEX IF NOT EXISTS idx_mangas_lib_last_read
    ON mangas(in_library, last_read_at DESC, title COLLATE NOCASE ASC, id ASC);
CREATE INDEX IF NOT EXISTS idx_mangas_lib_latest_upload
    ON mangas(in_library, latest_upload_at DESC, title COLLATE NOCASE ASC, id ASC);
CREATE INDEX IF NOT EXISTS idx_mangas_lib_added
    ON mangas(in_library, in_library_at DESC, title COLLATE NOCASE ASC, id ASC);
