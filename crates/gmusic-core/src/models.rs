use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SourceKind {
    Local,
    Smb,
    Dlna,
}

impl SourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Smb => "smb",
            Self::Dlna => "dlna",
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value {
            "smb" => Self::Smb,
            "dlna" => Self::Dlna,
            _ => Self::Local,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceCapability {
    pub writable_metadata: bool,
    pub offline_cache: bool,
    pub browseable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub kind: SourceKind,
    pub uri: String,
    pub capabilities: SourceCapability,
    pub last_scan_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum MediaAvailability {
    Available,
    CachedOffline,
    Missing,
}

impl MediaAvailability {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::CachedOffline => "cached_offline",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub id: String,
    pub source_id: String,
    pub album_id: Option<String>,
    pub artist_id: Option<String>,
    pub title: String,
    pub album: Option<String>,
    pub artist: Option<String>,
    pub genre: Option<String>,
    pub release_year: Option<i32>,
    pub duration_secs: Option<u32>,
    pub disc_number: Option<u16>,
    pub track_number: Option<u16>,
    pub file_uri: String,
    pub availability: MediaAvailability,
    pub has_embedded_lyrics: bool,
    pub cover_art_uri: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum BrowseFilter {
    All,
    Artist(String),
    Album {
        title: String,
        artist: Option<String>,
    },
    Genre(Option<String>),
    Decade(Option<i32>),
}

impl Default for BrowseFilter {
    fn default() -> Self {
        Self::All
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowseItem {
    pub label: String,
    pub count: i64,
    pub filter: BrowseFilter,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub cover_art_uri: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub track_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistItem {
    pub playlist_id: String,
    pub track_id: String,
    pub position: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtworkRecord {
    pub id: String,
    pub track_id: Option<String>,
    pub album_id: Option<String>,
    pub source_uri: String,
    pub cached_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LyricsProvenance {
    Embedded,
    LocalFile,
    Online,
    Override,
}

impl LyricsProvenance {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::LocalFile => "local_file",
            Self::Online => "online",
            Self::Override => "override",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "embedded" => Some(Self::Embedded),
            "local_file" => Some(Self::LocalFile),
            "online" => Some(Self::Online),
            "override" => Some(Self::Override),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricsRecord {
    pub track_id: String,
    pub content: String,
    pub provenance: LyricsProvenance,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub id: String,
    pub track_id: Option<String>,
    pub kind: String,
    pub local_path: String,
    pub byte_size: i64,
    pub last_accessed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum PlaybackMode {
    Sequential,
    Shuffle,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum RepeatMode {
    Off,
    Queue,
    Track,
}
