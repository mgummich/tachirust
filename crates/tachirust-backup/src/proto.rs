//! Clean-room Proto2 wire structures for `.tachibk` / `.proto.gz` backup archives.

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ProtoBackup {
    #[prost(message, repeated, tag = "1")]
    pub(crate) backup_manga: Vec<ProtoBackupManga>,
    #[prost(message, repeated, tag = "2")]
    pub(crate) backup_categories: Vec<ProtoBackupCategory>,
    #[prost(message, repeated, tag = "101")]
    pub(crate) backup_sources: Vec<ProtoBackupSource>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ProtoBackupCategory {
    #[prost(string, required, tag = "1")]
    pub(crate) name: String,
    #[prost(int64, optional, tag = "2")]
    pub(crate) order: Option<i64>,
    #[prost(int64, optional, tag = "100")]
    pub(crate) flags: Option<i64>,
    // TachiRust-only settings. Other apps skip unknown field numbers.
    #[prost(bool, optional, tag = "9001")]
    pub(crate) is_default: Option<bool>,
    #[prost(bool, optional, tag = "9002")]
    pub(crate) include_update: Option<bool>,
    #[prost(bool, optional, tag = "9003")]
    pub(crate) auto_download: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ProtoBackupSource {
    #[prost(string, required, tag = "1")]
    pub(crate) name: String,
    #[prost(int64, required, tag = "2")]
    pub(crate) source_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ProtoBackupManga {
    #[prost(int64, required, tag = "1")]
    pub(crate) source: i64,
    #[prost(string, required, tag = "2")]
    pub(crate) url: String,
    #[prost(string, optional, tag = "3")]
    pub(crate) title: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub(crate) artist: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub(crate) author: Option<String>,
    #[prost(string, optional, tag = "6")]
    pub(crate) description: Option<String>,
    #[prost(string, repeated, tag = "7")]
    pub(crate) genre: Vec<String>,
    #[prost(int32, optional, tag = "8")]
    pub(crate) status: Option<i32>,
    #[prost(string, optional, tag = "9")]
    pub(crate) thumbnail_url: Option<String>,
    #[prost(int64, optional, tag = "13")]
    pub(crate) date_added: Option<i64>,
    #[prost(int32, optional, tag = "14")]
    pub(crate) viewer: Option<i32>,
    #[prost(message, repeated, tag = "16")]
    pub(crate) chapters: Vec<ProtoBackupChapter>,
    #[prost(int64, repeated, packed = "false", tag = "17")]
    pub(crate) categories: Vec<i64>,
    #[prost(message, repeated, tag = "18")]
    pub(crate) tracking: Vec<ProtoBackupTracking>,
    #[prost(bool, optional, tag = "100")]
    pub(crate) favorite: Option<bool>,
    #[prost(int32, optional, tag = "101")]
    pub(crate) chapter_flags: Option<i32>,
    #[prost(int32, optional, tag = "103")]
    pub(crate) viewer_flags: Option<i32>,
    #[prost(message, repeated, tag = "104")]
    pub(crate) history: Vec<ProtoBackupHistory>,
    #[prost(int32, optional, tag = "105")]
    pub(crate) update_strategy: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ProtoBackupChapter {
    #[prost(string, required, tag = "1")]
    pub(crate) url: String,
    #[prost(string, required, tag = "2")]
    pub(crate) name: String,
    #[prost(string, optional, tag = "3")]
    pub(crate) scanlator: Option<String>,
    #[prost(bool, optional, tag = "4")]
    pub(crate) read: Option<bool>,
    #[prost(bool, optional, tag = "5")]
    pub(crate) bookmark: Option<bool>,
    #[prost(int64, optional, tag = "6")]
    pub(crate) last_page_read: Option<i64>,
    #[prost(int64, optional, tag = "7")]
    pub(crate) date_fetch: Option<i64>,
    #[prost(int64, optional, tag = "8")]
    pub(crate) date_upload: Option<i64>,
    #[prost(float, optional, tag = "9")]
    pub(crate) chapter_number: Option<f32>,
    #[prost(int64, optional, tag = "10")]
    pub(crate) source_order: Option<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ProtoBackupTracking {
    #[prost(int32, required, tag = "1")]
    pub(crate) sync_id: i32,
    #[prost(int64, required, tag = "2")]
    pub(crate) library_id: i64,
    #[prost(int32, optional, tag = "3")]
    pub(crate) media_id_int: Option<i32>,
    #[prost(string, optional, tag = "4")]
    pub(crate) tracking_url: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub(crate) title: Option<String>,
    #[prost(float, optional, tag = "6")]
    pub(crate) last_chapter_read: Option<f32>,
    #[prost(int32, optional, tag = "7")]
    pub(crate) total_chapters: Option<i32>,
    #[prost(float, optional, tag = "8")]
    pub(crate) score: Option<f32>,
    #[prost(int32, optional, tag = "9")]
    pub(crate) status: Option<i32>,
    #[prost(int64, optional, tag = "10")]
    pub(crate) started_reading_date: Option<i64>,
    #[prost(int64, optional, tag = "11")]
    pub(crate) finished_reading_date: Option<i64>,
    #[prost(int64, optional, tag = "100")]
    pub(crate) media_id: Option<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ProtoBackupHistory {
    #[prost(string, required, tag = "1")]
    pub(crate) url: String,
    #[prost(int64, required, tag = "2")]
    pub(crate) last_read: i64,
    #[prost(int64, optional, tag = "3")]
    pub(crate) read_duration: Option<i64>,
}
