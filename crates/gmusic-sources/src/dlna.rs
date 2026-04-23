use anyhow::Result;
use chrono::Utc;
use gmusic_core::{MusicSource, Source, SourceCapability, SourceKind, SourceScanResult};

pub struct DlnaSource {
    id: String,
    name: String,
    endpoint: String,
}

impl DlnaSource {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        endpoint: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            endpoint: endpoint.into(),
        }
    }
}

impl MusicSource for DlnaSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn scan(&self) -> Result<SourceScanResult> {
        Ok(SourceScanResult {
            source: Some(Source {
                id: self.id.clone(),
                name: self.name.clone(),
                kind: SourceKind::Dlna,
                uri: self.endpoint.clone(),
                capabilities: SourceCapability {
                    writable_metadata: false,
                    offline_cache: true,
                    browseable: true,
                },
                last_scan_at: Some(Utc::now()),
            }),
            tracks: Vec::new(),
        })
    }

    fn supports_writeback(&self) -> bool {
        false
    }
}
