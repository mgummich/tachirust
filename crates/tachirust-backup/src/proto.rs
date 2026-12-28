//! Clean-room Proto2 wire structures for `.tachibk` / `.proto.gz` backup archives.

#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoBackup {
    #[prost(message, repeated, tag = "1")]
    pub backup_manga: Vec<ProtoBackupManga>,
    #[prost(message, repeated, tag = "2")]
    pub backup_categories: Vec<ProtoBackupCategory>,
    #[prost(message, repeated, tag = "101")]
    pub backup_sources: Vec<ProtoBackupSource>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoBackupCategory {
    #[prost(string, required, tag = "1")]
    pub name: String,
    #[prost(int64, optional, tag = "2")]
    pub order: Option<i64>,
    #[prost(int64, optional, tag = "100")]
    pub flags: Option<i64>,
    // TachiRust-only settings. Other apps skip unknown field numbers.
    #[prost(bool, optional, tag = "9001")]
    pub is_default: Option<bool>,
    #[prost(bool, optional, tag = "9002")]
    pub include_update: Option<bool>,
    #[prost(bool, optional, tag = "9003")]
    pub auto_download: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoBackupSource {
    #[prost(string, required, tag = "1")]
    pub name: String,
    #[prost(int64, required, tag = "2")]
    pub source_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoBackupManga {
    #[prost(int64, required, tag = "1")]
    pub source: i64,
    #[prost(string, required, tag = "2")]
    pub url: String,
    #[prost(string, optional, tag = "3")]
    pub title: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub artist: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub author: Option<String>,
    #[prost(string, optional, tag = "6")]
    pub description: Option<String>,
    #[prost(string, repeated, tag = "7")]
    pub genre: Vec<String>,
    #[prost(int32, optional, tag = "8")]
    pub status: Option<i32>,
    #[prost(string, optional, tag = "9")]
    pub thumbnail_url: Option<String>,
    #[prost(int64, optional, tag = "13")]
    pub date_added: Option<i64>,
    #[prost(int32, optional, tag = "14")]
    pub viewer: Option<i32>,
    #[prost(message, repeated, tag = "16")]
    pub chapters: Vec<ProtoBackupChapter>,
    #[prost(int64, repeated, packed = "false", tag = "17")]
    pub categories: Vec<i64>,
    #[prost(message, repeated, tag = "18")]
    pub tracking: Vec<ProtoBackupTracking>,
    #[prost(bool, optional, tag = "100")]
    pub favorite: Option<bool>,
    #[prost(int32, optional, tag = "101")]
    pub chapter_flags: Option<i32>,
    #[prost(int32, optional, tag = "103")]
    pub viewer_flags: Option<i32>,
    #[prost(message, repeated, tag = "104")]
    pub history: Vec<ProtoBackupHistory>,
    #[prost(int32, optional, tag = "105")]
    pub update_strategy: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoBackupChapter {
    #[prost(string, required, tag = "1")]
    pub url: String,
    #[prost(string, required, tag = "2")]
    pub name: String,
    #[prost(string, optional, tag = "3")]
    pub scanlator: Option<String>,
    #[prost(bool, optional, tag = "4")]
    pub read: Option<bool>,
    #[prost(bool, optional, tag = "5")]
    pub bookmark: Option<bool>,
    #[prost(int64, optional, tag = "6")]
    pub last_page_read: Option<i64>,
    #[prost(int64, optional, tag = "7")]
    pub date_fetch: Option<i64>,
    #[prost(int64, optional, tag = "8")]
    pub date_upload: Option<i64>,
    #[prost(float, optional, tag = "9")]
    pub chapter_number: Option<f32>,
    #[prost(int64, optional, tag = "10")]
    pub source_order: Option<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoBackupTracking {
    #[prost(int32, required, tag = "1")]
    pub sync_id: i32,
    #[prost(int64, required, tag = "2")]
    pub library_id: i64,
    #[prost(int32, optional, tag = "3")]
    pub media_id_int: Option<i32>,
    #[prost(string, optional, tag = "4")]
    pub tracking_url: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub title: Option<String>,
    #[prost(float, optional, tag = "6")]
    pub last_chapter_read: Option<f32>,
    #[prost(int32, optional, tag = "7")]
    pub total_chapters: Option<i32>,
    #[prost(float, optional, tag = "8")]
    pub score: Option<f32>,
    #[prost(int32, optional, tag = "9")]
    pub status: Option<i32>,
    #[prost(int64, optional, tag = "10")]
    pub started_reading_date: Option<i64>,
    #[prost(int64, optional, tag = "11")]
    pub finished_reading_date: Option<i64>,
    #[prost(int64, optional, tag = "100")]
    pub media_id: Option<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoBackupHistory {
    #[prost(string, required, tag = "1")]
    pub url: String,
    #[prost(int64, required, tag = "2")]
    pub last_read: i64,
    #[prost(int64, optional, tag = "3")]
    pub read_duration: Option<i64>,
}
