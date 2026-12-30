//! Clean-room `.tachibk` / `.proto.gz` backup exporter, decompression-bounded monotonic importer,
//! and disk backup rotation manager.

mod proto;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use prost::Message;

use tachirust_domain::{
    BackupFileInfo, BackupImportReport, CategoryId, CategoryPatch, ContentRating, CreateCategory,
    DomainError, DomainResult, DriverKind, MangaDetails, MangaFilter, MangaId, PublicationStatus,
    SourceDescriptor, SourceNumericId, SourceSlug, UnmappedBackupSource, UpdateStrategy,
    UpsertMangaTrack,
};
use tachirust_storage::{BackupChapterMerge, SqliteStorage, sanitize_filename, write_bytes_atomic};

use crate::proto::{
    ProtoBackup, ProtoBackupCategory, ProtoBackupChapter, ProtoBackupHistory, ProtoBackupManga,
    ProtoBackupSource, ProtoBackupTracking,
};

/// Upper bound on uncompressed protobuf backup size (64 MiB) to defeat gzip decompression bombs.
const MAX_UNCOMPRESSED_BACKUP_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct BackupManager {
    backups_dir: PathBuf,
    max_retained: usize,
}

impl BackupManager {
    pub async fn new(backups_dir: PathBuf, max_retained: usize) -> DomainResult<Self> {
        tokio::fs::create_dir_all(&backups_dir)
            .await
            .map_err(|e| DomainError::Storage(format!("failed creating backups dir: {e}")))?;
        Ok(Self {
            backups_dir,
            max_retained: max_retained.max(1),
        })
    }

    #[must_use]
    pub fn backups_dir(&self) -> &Path {
        &self.backups_dir
    }

    /// Encodes the full library, categories, chapters, and tracker bindings into `.tachibk` gzipped protobuf bytes.
    pub async fn export_bytes(&self, db: &SqliteStorage) -> DomainResult<Vec<u8>> {
        let categories = db.list_categories().await?;
        let mangas = db
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                ..MangaFilter::default()
            })
            .await?;
        let sources = db.list_all_stored_sources().await?;

        let mut cat_id_to_order_idx: HashMap<CategoryId, i64> = HashMap::new();
        let mut backup_categories = Vec::with_capacity(categories.len());
        for (idx, cat) in categories.iter().enumerate() {
            let order_val = idx as i64;
            cat_id_to_order_idx.insert(cat.id, order_val);
            backup_categories.push(ProtoBackupCategory {
                name: cat.name.clone(),
                order: Some(order_val),
                flags: Some(0),
                is_default: Some(cat.is_default),
                include_update: Some(cat.include_update),
                auto_download: Some(cat.auto_download),
            });
        }

        let backup_sources: Vec<ProtoBackupSource> = sources
            .into_iter()
            .map(|(_, num_id, name)| ProtoBackupSource {
                name,
                source_id: num_id.get(),
            })
            .collect();

        let manga_ids: Vec<MangaId> = mangas.iter().map(|m| m.id).collect();
        let mut chapters_by_manga = db.list_chapters_for_mangas(&manga_ids).await?;
        let mut tracks_by_manga = db.list_tracks_for_mangas(&manga_ids).await?;

        let mut backup_manga = Vec::with_capacity(mangas.len());
        for m in mangas {
            let chapters = chapters_by_manga.remove(&m.id).unwrap_or_default();
            let tracks = tracks_by_manga.remove(&m.id).unwrap_or_default();

            let history: Vec<ProtoBackupHistory> = chapters
                .iter()
                .filter_map(|c| {
                    Some(ProtoBackupHistory {
                        url: c.source_key.clone(),
                        last_read: c.last_read_at?.saturating_mul(1000),
                        read_duration: None,
                    })
                })
                .collect();
            let proto_chapters: Vec<ProtoBackupChapter> = chapters
                .into_iter()
                .map(|c| ProtoBackupChapter {
                    url: c.source_key,
                    name: c.title,
                    scanlator: c.scanlator,
                    read: Some(c.is_read),
                    bookmark: Some(c.is_bookmarked),
                    last_page_read: Some(i64::from(c.last_page_read)),
                    date_fetch: Some(c.fetched_at.saturating_mul(1000)),
                    date_upload: c.uploaded_at.map(|ts| ts.saturating_mul(1000)),
                    chapter_number: c.chapter_number.map(|n| n as f32),
                    source_order: Some(c.source_order),
                })
                .collect();

            let proto_tracks: Vec<ProtoBackupTracking> = tracks
                .into_iter()
                .map(|t| {
                    let numeric_remote = t.remote_id.parse::<i64>().unwrap_or(0);
                    ProtoBackupTracking {
                        sync_id: tracker_id_to_sync_id(&t.tracker_id),
                        library_id: 0,
                        media_id_int: i32::try_from(numeric_remote).ok(),
                        tracking_url: t.remote_url,
                        title: Some(t.title),
                        last_chapter_read: Some(t.last_chapter_read as f32),
                        total_chapters: Some(t.total_chapters),
                        score: Some(t.score as f32),
                        status: Some(t.status),
                        started_reading_date: t.started_at,
                        finished_reading_date: t.finished_at,
                        media_id: Some(numeric_remote),
                    }
                })
                .collect();

            let mapped_cats: Vec<i64> = m
                .category_ids
                .iter()
                .filter_map(|cid| cat_id_to_order_idx.get(cid).copied())
                .collect();

            backup_manga.push(ProtoBackupManga {
                source: m.source_numeric_id.get(),
                url: m.source_key,
                title: Some(m.title),
                artist: m.artist,
                author: m.author,
                description: m.description,
                genre: m.genres,
                status: Some(m.status as i32),
                thumbnail_url: m.cover_url,
                date_added: m.in_library_at.map(|ts| ts.saturating_mul(1000)),
                viewer: None,
                chapters: proto_chapters,
                categories: mapped_cats,
                tracking: proto_tracks,
                favorite: Some(m.in_library),
                chapter_flags: Some(i32::try_from(m.chapter_flags).unwrap_or(0)),
                viewer_flags: Some(i32::try_from(m.reader_flags).unwrap_or(0)),
                history,
                update_strategy: Some(m.update_strategy as i32),
            });
        }

        let root = ProtoBackup {
            backup_manga,
            backup_categories,
            backup_sources,
        };

        tokio::task::spawn_blocking(move || {
            let raw_proto = root.encode_to_vec();
            let mut gz = GzEncoder::new(Vec::new(), Compression::default());
            gz.write_all(&raw_proto)
                .map_err(|e| DomainError::Internal(format!("gzip backup encode failed: {e}")))?;
            gz.finish()
                .map_err(|e| DomainError::Internal(format!("gzip backup finish failed: {e}")))
        })
        .await
        .map_err(|e| DomainError::Internal(format!("backup encode task failed: {e}")))?
    }

    /// Writes a new timestamped `.tachibk` archive to disk atomically and rotates older archives.
    pub async fn create_snapshot_on_disk(
        &self,
        db: &SqliteStorage,
    ) -> DomainResult<BackupFileInfo> {
        let bytes = self.export_bytes(db).await?;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let now_secs = (now_ms / 1000) as i64;
        let filename = format!("tachirust_{now_ms}.tachibk");
        let final_path = self.backups_dir.join(&filename);
        write_bytes_atomic(&final_path, &bytes).await?;

        let _ = self.rotate_old_backups().await;

        Ok(BackupFileInfo {
            filename,
            size_bytes: bytes.len() as u64,
            created_at: now_secs,
        })
    }

    pub async fn list_snapshots(&self) -> DomainResult<Vec<BackupFileInfo>> {
        let mut rd = tokio::fs::read_dir(&self.backups_dir)
            .await
            .map_err(|e| DomainError::Storage(format!("failed reading backups dir: {e}")))?;
        let mut list = Vec::new();

        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| DomainError::Storage(format!("backup entry read failed: {e}")))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            if !(name.ends_with(".tachibk") || name.ends_with(".proto.gz")) {
                continue;
            }
            if let Ok(meta) = entry.metadata().await
                && meta.is_file()
            {
                let created_at = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                list.push(BackupFileInfo {
                    filename: name,
                    size_bytes: meta.len(),
                    created_at,
                });
            }
        }

        list.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.filename.cmp(&a.filename))
        });
        Ok(list)
    }

    pub async fn read_snapshot_bytes(&self, filename: &str) -> DomainResult<Vec<u8>> {
        let safe = sanitize_filename(filename);
        if safe != filename || !(filename.ends_with(".tachibk") || filename.ends_with(".proto.gz"))
        {
            return Err(DomainError::Validation(format!(
                "invalid backup filename '{filename}'"
            )));
        }
        let path = self.backups_dir.join(safe);
        tokio::fs::read(&path)
            .await
            .map_err(|_| DomainError::NotFound(format!("backup '{filename}' not found")))
    }

    async fn rotate_old_backups(&self) -> DomainResult<()> {
        let snapshots = self.list_snapshots().await?;
        if snapshots.len() <= self.max_retained {
            return Ok(());
        }
        for stale in &snapshots[self.max_retained..] {
            let _ = tokio::fs::remove_file(self.backups_dir.join(&stale.filename)).await;
        }
        Ok(())
    }

    /// Stream-decompresses and imports a `.tachibk` / `.proto.gz` backup monotonically.
    /// Runs in one transaction: an error leaves the library exactly as it was.
    pub async fn import_bytes(
        &self,
        db: &SqliteStorage,
        gz_or_raw_bytes: &[u8],
    ) -> DomainResult<BackupImportReport> {
        let input = gz_or_raw_bytes.to_vec();
        let decoded = tokio::task::spawn_blocking(move || decode_backup_payload(&input))
            .await
            .map_err(|e| DomainError::Internal(format!("backup decode worker failed: {e}")))??;

        let source_names: HashMap<i64, String> = decoded
            .backup_sources
            .into_iter()
            .map(|s| (s.source_id, s.name))
            .collect();

        // 1. Upsert categories and map backup category order/index -> TachiRust CategoryId
        let existing_cats = db.list_categories().await?;
        let mut cat_by_name: HashMap<String, CategoryId> = existing_cats
            .into_iter()
            .map(|c| (c.name.to_ascii_lowercase(), c.id))
            .collect();

        let mut backup_order_to_cat_id: HashMap<i64, CategoryId> = HashMap::new();
        let mut categories_restored = 0_usize;
        let mut default_categories = Vec::new();
        let mut tx = db.begin_write().await?;

        for (idx, bcat) in decoded.backup_categories.iter().enumerate() {
            let key = bcat.name.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            let cid = if let Some(&existing_id) = cat_by_name.get(&key) {
                existing_id
            } else {
                let created = tx
                    .create_category(&CreateCategory {
                        name: bcat.name.trim().to_owned(),
                        is_default: false,
                        include_update: bcat.include_update.unwrap_or(true),
                        auto_download: bcat.auto_download.unwrap_or(false),
                    })
                    .await?;
                if bcat.is_default == Some(true) {
                    default_categories.push(created.id);
                }
                cat_by_name.insert(key, created.id);
                categories_restored += 1;
                created.id
            };
            let order_key = bcat.order.unwrap_or(idx as i64);
            backup_order_to_cat_id.insert(order_key, cid);
            backup_order_to_cat_id.entry(idx as i64).or_insert(cid);
        }

        // 2. Restore mangas, monotonic chapters, categories, and tracker bindings
        let mut mangas_restored = 0_usize;
        let mut chapters_merged = 0_usize;
        let mut tracks_restored = 0_usize;
        let mut unmapped_counts: BTreeMap<i64, (String, usize)> = BTreeMap::new();
        let mut resolved_sources: HashMap<i64, (SourceSlug, bool)> = HashMap::new();

        for bm in decoded.backup_manga {
            let num_id = SourceNumericId(bm.source);
            let src_name = source_names
                .get(&bm.source)
                .cloned()
                .unwrap_or_else(|| format!("Source {}", bm.source));
            let (slug, is_mapped) = if let Some(cached) = resolved_sources.get(&bm.source) {
                cached.clone()
            } else {
                let resolved = tx
                    .resolve_or_create_backup_source(num_id, &src_name)
                    .await?;
                resolved_sources.insert(bm.source, resolved.clone());
                resolved
            };
            if !is_mapped {
                let entry = unmapped_counts
                    .entry(bm.source)
                    .or_insert_with(|| (src_name.clone(), 0));
                entry.1 += 1;
            }

            let temp_desc = SourceDescriptor {
                slug,
                numeric_id: num_id,
                driver_kind: DriverKind::Native,
                name: src_name,
                lang: "multi".to_owned(),
                version: 1,
                base_url: None,
                content_rating: ContentRating::Safe,
                supports_latest: true,
            };

            let details = MangaDetails {
                source_key: bm.url.clone(),
                title: bm.title.unwrap_or_else(|| bm.url.clone()),
                author: bm.author,
                artist: bm.artist,
                description: bm.description,
                genres: bm.genre,
                status: PublicationStatus::from_i64(i64::from(bm.status.unwrap_or(0))),
                cover_url: bm.thumbnail_url,
            };

            let in_lib = bm.favorite.unwrap_or(true);
            let manga = tx.upsert_manga(&temp_desc, &details, in_lib).await?;
            mangas_restored += 1;

            if bm.update_strategy.is_some()
                || bm.viewer_flags.is_some()
                || bm.chapter_flags.is_some()
            {
                tx.update_manga_flags(
                    manga.id,
                    bm.update_strategy
                        .map(|u| UpdateStrategy::from_i64(i64::from(u))),
                    bm.viewer_flags.map(i64::from),
                    bm.chapter_flags.map(i64::from),
                )
                .await?;
            }

            if !bm.categories.is_empty() {
                let mut target_cats: Vec<CategoryId> = manga.category_ids.clone();
                for ord in &bm.categories {
                    if let Some(&cid) = backup_order_to_cat_id.get(ord)
                        && !target_cats.contains(&cid)
                    {
                        target_cats.push(cid);
                    }
                }
                tx.set_manga_categories(manga.id, &target_cats).await?;
            }

            let to_secs = |ts: i64| if ts > 10_000_000_000 { ts / 1000 } else { ts };
            let last_read: HashMap<&str, i64> = bm
                .history
                .iter()
                .filter(|h| h.last_read > 0)
                .map(|h| (h.url.as_str(), to_secs(h.last_read)))
                .collect();
            let chapter_merges: Vec<BackupChapterMerge<'_>> = bm
                .chapters
                .iter()
                .enumerate()
                .map(|(idx, bch)| {
                    let last_page =
                        u32::try_from(bch.last_page_read.unwrap_or(0).max(0)).unwrap_or(0);
                    BackupChapterMerge {
                        manga_id: manga.id,
                        source_key: &bch.url,
                        title: &bch.name,
                        scanlator: bch.scanlator.as_deref(),
                        chapter_number: bch.chapter_number.filter(|&n| n >= 0.0).map(f64::from),
                        source_order: bch.source_order.unwrap_or((idx + 1) as i64),
                        uploaded_at: bch.date_upload.map(to_secs),
                        is_read: bch.read.unwrap_or(false),
                        is_bookmarked: bch.bookmark.unwrap_or(false),
                        last_page_read: last_page,
                        last_read_at: last_read.get(bch.url.as_str()).copied(),
                    }
                })
                .collect();
            tx.merge_backup_chapters(&chapter_merges).await?;
            chapters_merged += chapter_merges.len();

            for bt in bm.tracking {
                let Some(tracker_id) = sync_id_to_tracker_id(bt.sync_id) else {
                    continue;
                };
                let remote_num = bt
                    .media_id
                    .filter(|&v| v > 0)
                    .or_else(|| bt.media_id_int.map(i64::from))
                    .unwrap_or(0);
                if remote_num <= 0 {
                    continue;
                }
                let _ = tx
                    .upsert_manga_track(
                        manga.id,
                        &UpsertMangaTrack {
                            tracker_id: tracker_id.to_owned(),
                            remote_id: remote_num.to_string(),
                            remote_url: bt.tracking_url,
                            title: bt.title.unwrap_or_else(|| manga.title.clone()),
                            last_chapter_read: f64::from(bt.last_chapter_read.unwrap_or(0.0)),
                            total_chapters: bt.total_chapters.unwrap_or(0),
                            status: bt.status.unwrap_or(0),
                            score: f64::from(bt.score.unwrap_or(0.0)),
                        },
                        false,
                    )
                    .await?;
                tracks_restored += 1;
            }
        }

        // Set last: a default category would otherwise catch every restored manga.
        for id in default_categories {
            tx.patch_category(
                id,
                &CategoryPatch {
                    is_default: Some(true),
                    ..CategoryPatch::default()
                },
            )
            .await?;
        }
        tx.commit().await?;

        let unmapped_sources = unmapped_counts
            .into_iter()
            .map(|(id, (name, manga_count))| UnmappedBackupSource {
                numeric_id: SourceNumericId(id),
                name,
                manga_count,
            })
            .collect();

        Ok(BackupImportReport {
            categories_restored,
            mangas_restored,
            chapters_merged,
            tracks_restored,
            unmapped_sources,
        })
    }
}

fn decode_backup_payload(bytes: &[u8]) -> DomainResult<ProtoBackup> {
    if bytes.is_empty() {
        return Err(DomainError::Validation(
            "backup payload is empty".to_owned(),
        ));
    }

    // Gzip magic bytes: 0x1F 0x8B
    let raw_proto: Cow<'_, [u8]> = if bytes.len() >= 2 && bytes[0] == 0x1F && bytes[1] == 0x8B {
        let decoder = GzDecoder::new(bytes);
        let mut out = Vec::new();
        decoder
            .take((MAX_UNCOMPRESSED_BACKUP_BYTES + 1) as u64)
            .read_to_end(&mut out)
            .map_err(|e| DomainError::Validation(format!("invalid gzip backup stream: {e}")))?;
        if out.len() > MAX_UNCOMPRESSED_BACKUP_BYTES {
            return Err(DomainError::Validation(
                "uncompressed backup exceeded 64 MiB safety limit".to_owned(),
            ));
        }
        Cow::Owned(out)
    } else {
        if bytes.len() > MAX_UNCOMPRESSED_BACKUP_BYTES {
            return Err(DomainError::Validation(
                "backup payload exceeded 64 MiB safety limit".to_owned(),
            ));
        }
        Cow::Borrowed(bytes)
    };

    ProtoBackup::decode(raw_proto.as_ref())
        .map_err(|e| DomainError::Validation(format!("invalid .tachibk protobuf payload: {e}")))
}

#[must_use]
pub fn tracker_id_to_sync_id(tracker_id: &str) -> i32 {
    match tracker_id {
        "myanimelist" => 1,
        "anilist" => 2,
        "kitsu" => 3,
        "shikimori" => 4,
        "mangaupdates" => 7,
        _ => 0,
    }
}

#[must_use]
pub fn sync_id_to_tracker_id(sync_id: i32) -> Option<&'static str> {
    match sync_id {
        1 => Some("myanimelist"),
        2 => Some("anilist"),
        3 => Some("kitsu"),
        4 => Some("shikimori"),
        7 => Some("mangaupdates"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tachirust_domain::{ChapterPatch, RemoteChapter};

    #[tokio::test]
    async fn tachibk_export_import_monotonic_merge_unmapped_source_and_rotation() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("test setup failed: dir")
        };
        let Ok(db1) = SqliteStorage::open(&dir.path().join("db1.sqlite"), 2).await else {
            panic!("test setup failed: db1")
        };
        let Ok(mgr) = BackupManager::new(dir.path().join("backups"), 2).await else {
            panic!("test setup failed: mgr")
        };

        // Seed db1 with a custom source not present in db2, category, manga, chapter (page 12, read), and AniList track!
        let Ok(slug) = SourceSlug::parse("wasm.customsrc") else {
            panic!("test setup failed: slug")
        };
        let src = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::WasmWit,
            name: "Custom WASM Source".to_owned(),
            lang: "en".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: true,
        };
        assert!(db1.upsert_source(&src).await.is_ok());

        let Ok(cat) = db1
            .create_category(&CreateCategory {
                name: "Seinen".to_owned(),
                is_default: true,
                include_update: true,
                auto_download: false,
            })
            .await
        else {
            panic!("test setup failed: cat")
        };
        let _ = cat;

        let Ok(manga) = db1
            .upsert_manga(
                &src,
                &MangaDetails {
                    source_key: "/series/iron-crab".to_owned(),
                    title: "Iron Crab".to_owned(),
                    author: Some("Ferris".to_owned()),
                    artist: None,
                    description: Some("Clean-room backup test".to_owned()),
                    genres: vec!["Mecha".to_owned()],
                    status: PublicationStatus::Ongoing,
                    cover_url: None,
                },
                true,
            )
            .await
        else {
            panic!("test setup failed: manga")
        };

        let Ok(chs) = db1
            .sync_chapters(
                manga.id,
                &[RemoteChapter {
                    source_key: "/ch/1".to_owned(),
                    url: None,
                    title: "Chapter 1".to_owned(),
                    chapter_number: Some(1.0),
                    volume_number: None,
                    scanlator: None,
                    uploaded_at: Some(1_700_000_000),
                }],
            )
            .await
        else {
            panic!("test setup failed: chs")
        };
        let _ = db1
            .patch_chapter(
                chs[0].id,
                &ChapterPatch {
                    is_read: Some(true),
                    last_page_read: Some(12),
                    is_bookmarked: Some(true),
                },
            )
            .await;
        let _ = db1
            .upsert_manga_track(
                manga.id,
                &UpsertMangaTrack {
                    tracker_id: "anilist".to_owned(),
                    remote_id: "998877".to_owned(),
                    remote_url: Some("https://anilist.co/manga/998877".to_owned()),
                    title: "Iron Crab".to_owned(),
                    last_chapter_read: 1.0,
                    total_chapters: 50,
                    status: 1,
                    score: 9.0,
                },
                false,
            )
            .await;

        // Create 3 snapshots with max_retained = 2 -> rotation must keep only 2 files!
        for _ in 0..3 {
            assert!(mgr.create_snapshot_on_disk(&db1).await.is_ok());
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let snaps = mgr.list_snapshots().await.unwrap_or_default();
        assert_eq!(snaps.len(), 2);

        let Ok(tachibk_bytes) = mgr.read_snapshot_bytes(&snaps[0].filename).await else {
            panic!("test setup failed: tachibk_bytes")
        };
        // Verify gzip header (1F 8B)
        assert_eq!(&tachibk_bytes[..2], &[0x1F, 0x8B]);

        // Restore into a brand-new db2 where `wasm.customsrc` is NOT installed!
        let Ok(db2) = SqliteStorage::open(&dir.path().join("db2.sqlite"), 2).await else {
            panic!("test setup failed: db2")
        };
        let report_res = mgr.import_bytes(&db2, &tachibk_bytes).await;
        assert!(report_res.is_ok(), "import err: {:?}", report_res.err());
        let Ok(report) = report_res else {
            panic!("test setup failed: report")
        };

        assert_eq!(report.categories_restored, 1);
        assert_eq!(report.mangas_restored, 1);
        assert_eq!(report.chapters_merged, 1);
        assert_eq!(report.tracks_restored, 1);
        assert_eq!(report.unmapped_sources.len(), 1);

        // Advance progress in db2 to page 25, then re-import older backup (page 12) -> MUST stay page 25!
        let restored_mangas = db2
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                ..MangaFilter::default()
            })
            .await
            .unwrap_or_default();
        assert_eq!(restored_mangas.len(), 1);
        let restored_chs = db2
            .list_chapters(restored_mangas[0].id)
            .await
            .unwrap_or_default();
        assert_eq!(restored_chs[0].last_page_read, 12);
        let original_chs = db1.list_chapters(manga.id).await.unwrap_or_default();
        assert!(original_chs[0].last_read_at.is_some());
        assert_eq!(restored_chs[0].last_read_at, original_chs[0].last_read_at);
        let restored_cats = db2.list_categories().await.unwrap_or_default();
        assert!(restored_cats[0].is_default);
        let _ = db2
            .patch_chapter(
                restored_chs[0].id,
                &ChapterPatch {
                    is_read: Some(true),
                    last_page_read: Some(25),
                    is_bookmarked: None,
                },
            )
            .await;

        assert!(mgr.import_bytes(&db2, &tachibk_bytes).await.is_ok());
        let after_reimport = db2
            .list_chapters(restored_mangas[0].id)
            .await
            .unwrap_or_default();
        assert_eq!(
            after_reimport[0].last_page_read, 25,
            "monotonic merge must not regress newer reading progress"
        );
    }
}
