use anyhow::Result;

use crate::models::{Source, Track};

#[derive(Debug, Clone, Default)]
pub struct SourceScanResult {
    pub source: Option<Source>,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone)]
pub struct CatalogSummary {
    pub source_count: i64,
    pub track_count: i64,
    pub cached_track_count: usize,
}

pub trait MusicSource {
    fn id(&self) -> &str;
    fn display_name(&self) -> &str;
    fn scan(&self) -> Result<SourceScanResult>;
    fn refresh(&self) -> Result<SourceScanResult> {
        self.scan()
    }
    fn supports_writeback(&self) -> bool;
}
