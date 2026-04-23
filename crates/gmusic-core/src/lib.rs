pub mod models;
pub mod playback;
pub mod repository;
pub mod service;

pub use models::{
    Album, Artist, ArtworkRecord, BrowseFilter, BrowseItem, CacheEntry, LyricsProvenance,
    LyricsRecord, MediaAvailability, PlaybackMode, Playlist, PlaylistItem, RepeatMode, Source,
    SourceCapability, SourceKind, Track,
};
pub use playback::{PlaybackCommand, PlaybackController, PlaybackSnapshot, QueueEntry};
pub use repository::{CatalogRepository, RepositoryPaths, source_name_from_path};
pub use service::{CatalogSummary, MusicSource, SourceScanResult};
