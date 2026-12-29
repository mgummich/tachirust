//! Split SQLite WAL storage layer, `ComicInfo.xml` metadata codec, atomic `.cbz` manager, and bounded page cache.

mod archive;
mod cache;
mod comicinfo;
mod db;
mod ebook;

pub use archive::{
    ArchiveManager, StagedPage, count_cbz_pages, is_valid_archive_image_name,
    list_cbz_page_entries, natural_cmp, read_cbz_comic_info, read_cbz_page, read_zip_image_entry,
    sanitize_filename, write_bytes_atomic,
};
pub use cache::DiskPageCache;
pub use comicinfo::ComicInfo;
pub use db::{BackupChapterMerge, DataPaths, SqliteStorage, UpsertTrackerToken, WriteTx};
pub use ebook::{
    EbookMetadata, count_pdf_pages, list_epub_page_entries, read_epub_metadata, read_epub_page,
    read_pdf_page,
};
