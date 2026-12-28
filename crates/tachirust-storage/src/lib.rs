//! Split SQLite WAL storage layer, `ComicInfo.xml` metadata codec, atomic `.cbz` manager, and bounded page cache.

pub mod archive;
pub mod cache;
pub mod comicinfo;
pub mod db;
pub mod ebook;

pub use archive::{ArchiveManager, StagedPage, natural_cmp, sanitize_filename};
pub use cache::DiskPageCache;
pub use comicinfo::ComicInfo;
pub use db::{DataPaths, SqliteStorage};
