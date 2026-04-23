use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::Utc;
use gmusic_core::{
    MediaAvailability, MusicSource, Source, SourceCapability, SourceKind, SourceScanResult, Track,
};
use lofty::prelude::*;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

const AUDIO_EXTENSIONS: &[&str] = &["flac", "mp3", "ogg", "opus", "m4a", "wav"];

pub struct LocalSource {
    id: String,
    name: String,
    root: PathBuf,
}

impl LocalSource {
    pub fn new(id: impl Into<String>, name: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            root: root.into(),
        }
    }
}

impl MusicSource for LocalSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn scan(&self) -> Result<SourceScanResult> {
        scan_path(&self.id, &self.name, SourceKind::Local, &self.root, true)
    }

    fn supports_writeback(&self) -> bool {
        true
    }
}

pub struct MountedSmbSource {
    id: String,
    name: String,
    mount_path: PathBuf,
}

impl MountedSmbSource {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        mount_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            mount_path: mount_path.into(),
        }
    }
}

impl MusicSource for MountedSmbSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn scan(&self) -> Result<SourceScanResult> {
        scan_path(
            &self.id,
            &self.name,
            SourceKind::Smb,
            &self.mount_path,
            true,
        )
    }

    fn supports_writeback(&self) -> bool {
        true
    }
}

fn scan_path(
    source_id: &str,
    source_name: &str,
    kind: SourceKind,
    root: &Path,
    writable: bool,
) -> Result<SourceScanResult> {
    let source = Source {
        id: source_id.to_string(),
        name: source_name.to_string(),
        kind,
        uri: format!("file://{}", root.display()),
        capabilities: SourceCapability {
            writable_metadata: writable,
            offline_cache: true,
            browseable: true,
        },
        last_scan_at: Some(Utc::now()),
    };

    if !root.exists() {
        return Ok(SourceScanResult {
            source: Some(source),
            tracks: Vec::new(),
        });
    }

    let tracks = WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
                .unwrap_or(false)
        })
        .map(|entry| {
            let file_uri = format!("file://{}", entry.path().display());
            let id = stable_track_id(source_id, &file_uri);
            let metadata = read_metadata(entry.path(), &id);
            let fallback_title = entry
                .path()
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("Unknown Track")
                .replace('_', " ");
            let fallback_album = entry
                .path()
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .map(str::to_string);
            let fallback_artist = entry
                .path()
                .parent()
                .and_then(|parent| parent.parent())
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .map(str::to_string);
            let cover_art_uri = metadata
                .cover_art_uri
                .or_else(|| sibling_cover_art_uri(entry.path()));

            Track {
                id,
                source_id: source_id.to_string(),
                album_id: None,
                artist_id: None,
                title: metadata.title.unwrap_or(fallback_title),
                album: metadata.album.or(fallback_album),
                artist: metadata.artist.or(fallback_artist),
                genre: metadata.genre,
                release_year: metadata.release_year,
                duration_secs: metadata.duration_secs,
                disc_number: metadata.disc_number,
                track_number: metadata.track_number,
                file_uri,
                availability: MediaAvailability::Available,
                has_embedded_lyrics: false,
                cover_art_uri,
            }
        })
        .collect();

    Ok(SourceScanResult {
        source: Some(source),
        tracks,
    })
}

#[derive(Default)]
struct FileMetadata {
    title: Option<String>,
    album: Option<String>,
    artist: Option<String>,
    genre: Option<String>,
    release_year: Option<i32>,
    duration_secs: Option<u32>,
    disc_number: Option<u16>,
    track_number: Option<u16>,
    cover_art_uri: Option<String>,
}

fn read_metadata(path: &Path, track_id: &str) -> FileMetadata {
    let Ok(tagged_file) = lofty::read_from_path(path) else {
        return FileMetadata::default();
    };
    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    let mut metadata = FileMetadata {
        duration_secs: u32::try_from(tagged_file.properties().duration().as_secs()).ok(),
        ..FileMetadata::default()
    };

    if let Some(tag) = tag {
        metadata.title = tag
            .title()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        metadata.album = tag
            .album()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        metadata.artist = tag
            .artist()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        metadata.genre = tag
            .genre()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        metadata.release_year = tag.year().and_then(|year| i32::try_from(year).ok());
        metadata.disc_number = tag.disk().and_then(|disc| u16::try_from(disc).ok());
        metadata.track_number = tag.track().and_then(|track| u16::try_from(track).ok());
        metadata.cover_art_uri = cache_embedded_picture(track_id, tag.pictures().first());
    }

    metadata
}

fn cache_embedded_picture(
    track_id: &str,
    picture: Option<&lofty::picture::Picture>,
) -> Option<String> {
    let picture = picture?;
    let extension = picture
        .mime_type()
        .map(|mime| mime.as_str())
        .and_then(extension_for_mime)
        .unwrap_or("jpg");
    let mut hasher = Sha256::new();
    hasher.update(track_id.as_bytes());
    hasher.update(picture.data());
    let filename = format!("{:x}.{extension}", hasher.finalize());
    let dir = dirs::cache_dir()?.join("gmusic").join("covers");
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(filename);
    if !path.exists() {
        fs::write(&path, picture.data()).ok()?;
    }
    Some(format!("file://{}", path.display()))
}

fn extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/bmp" => Some("bmp"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn stable_track_id(source_id: &str, file_uri: &str) -> String {
    let mut hasher = DefaultHasher::new();
    source_id.hash(&mut hasher);
    file_uri.hash(&mut hasher);
    format!("{source_id}-{:016x}", hasher.finish())
}

fn sibling_cover_art_uri(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    ["cover.jpg", "cover.png", "folder.jpg", "folder.png"]
        .iter()
        .map(|name| parent.join(name))
        .find(|candidate| candidate.exists())
        .map(|path| format!("file://{}", path.display()))
}
