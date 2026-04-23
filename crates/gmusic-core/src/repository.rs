use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use rusqlite::{Connection, params};

use crate::models::{
    BrowseFilter, BrowseItem, LyricsProvenance, LyricsRecord, MediaAvailability, Playlist, Source,
    SourceCapability, SourceKind, Track,
};
use crate::service::{CatalogSummary, SourceScanResult};

#[derive(Debug, Clone)]
pub struct RepositoryPaths {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub database_path: PathBuf,
}

impl RepositoryPaths {
    pub fn from_app_id(app_id: &str) -> anyhow::Result<Self> {
        let data_root = dirs::data_dir().context("failed to resolve data directory")?;
        let cache_root = dirs::cache_dir().context("failed to resolve cache directory")?;
        let data_dir = data_root.join(app_id);
        let cache_dir = cache_root.join(app_id);
        let database_path = data_dir.join("catalog.sqlite3");

        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&cache_dir)?;

        Ok(Self {
            data_dir,
            cache_dir,
            database_path,
        })
    }
}

pub struct CatalogRepository {
    connection: Connection,
    paths: RepositoryPaths,
}

impl CatalogRepository {
    pub fn open(paths: RepositoryPaths) -> anyhow::Result<Self> {
        let connection = Connection::open(&paths.database_path)?;
        let repository = Self { connection, paths };
        repository.initialize()?;
        Ok(repository)
    }

    pub fn paths(&self) -> &RepositoryPaths {
        &self.paths
    }

    pub fn source_count(&self) -> anyhow::Result<i64> {
        Ok(self
            .connection
            .query_row("SELECT COUNT(*) FROM sources", [], |row| row.get(0))?)
    }

    pub fn track_count(&self) -> anyhow::Result<i64> {
        Ok(self
            .connection
            .query_row("SELECT COUNT(*) FROM tracks", [], |row| row.get(0))?)
    }

    pub fn summary(&self) -> anyhow::Result<CatalogSummary> {
        let cached_track_count = self.connection.query_row(
            "SELECT COUNT(*) FROM tracks WHERE availability = 'cached_offline'",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize;

        Ok(CatalogSummary {
            source_count: self.source_count()?,
            track_count: self.track_count()?,
            cached_track_count,
        })
    }

    pub fn save_source(&self, source: &Source) -> anyhow::Result<()> {
        self.connection.execute(
            "INSERT INTO sources (id, name, kind, uri, writable_metadata, offline_cache, browseable, last_scan_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                 name = excluded.name,
                 kind = excluded.kind,
                 uri = excluded.uri,
                 writable_metadata = excluded.writable_metadata,
                 offline_cache = excluded.offline_cache,
                 browseable = excluded.browseable,
                 last_scan_at = excluded.last_scan_at",
            params![
                source.id,
                source.name,
                source.kind.as_str(),
                source.uri,
                source.capabilities.writable_metadata,
                source.capabilities.offline_cache,
                source.capabilities.browseable,
                source.last_scan_at.map(|value| value.to_rfc3339()),
            ],
        )?;
        Ok(())
    }

    pub fn list_sources(&self) -> anyhow::Result<Vec<Source>> {
        let mut statement = self.connection.prepare(
            "SELECT id, name, kind, uri, writable_metadata, offline_cache, browseable, last_scan_at
             FROM sources
             ORDER BY name COLLATE NOCASE",
        )?;

        let rows = statement.query_map([], |row| {
            let kind: String = row.get(2)?;
            let last_scan_at: Option<String> = row.get(7)?;
            Ok(Source {
                id: row.get(0)?,
                name: row.get(1)?,
                kind: SourceKind::from_str(&kind),
                uri: row.get(3)?,
                capabilities: SourceCapability {
                    writable_metadata: row.get(4)?,
                    offline_cache: row.get(5)?,
                    browseable: row.get(6)?,
                },
                last_scan_at: last_scan_at
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(&value).ok())
                    .map(|value| value.with_timezone(&chrono::Utc)),
            })
        })?;

        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn import_scan(&mut self, scan: SourceScanResult) -> anyhow::Result<usize> {
        if let Some(source) = &scan.source {
            self.save_source(source)?;
            self.delete_tracks_for_source(&source.id)?;
        }

        let imported = scan.tracks.len();
        self.save_tracks(&scan.tracks)?;
        Ok(imported)
    }

    pub fn delete_tracks_for_source(&self, source_id: &str) -> anyhow::Result<()> {
        self.connection.execute(
            "DELETE FROM tracks_fts
             WHERE track_id IN (SELECT id FROM tracks WHERE source_id = ?1)",
            params![source_id],
        )?;
        self.connection.execute(
            "DELETE FROM tracks WHERE source_id = ?1",
            params![source_id],
        )?;
        Ok(())
    }

    pub fn purge_legacy_demo_data(&self) -> anyhow::Result<()> {
        self.connection
            .execute("DELETE FROM sources WHERE id = 'demo-local'", [])?;
        self.connection.execute(
            "DELETE FROM tracks_fts
             WHERE track_id IN (
                SELECT id FROM tracks
                WHERE file_uri LIKE 'https://media.example.test/%'
                   OR file_uri LIKE 'file:///home/user/Music/%'
             )",
            [],
        )?;
        self.connection.execute(
            "DELETE FROM tracks
             WHERE file_uri LIKE 'https://media.example.test/%'
                OR file_uri LIKE 'file:///home/user/Music/%'",
            [],
        )?;
        Ok(())
    }

    pub fn save_tracks(&mut self, tracks: &[Track]) -> anyhow::Result<()> {
        let transaction = self.connection.transaction()?;
        {
            let mut statement = transaction.prepare(
                "INSERT INTO tracks
                 (id, source_id, album_id, artist_id, title, album, artist, genre, release_year, duration_secs,
                  disc_number, track_number, file_uri, availability, has_embedded_lyrics, cover_art_uri)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                 ON CONFLICT(id) DO UPDATE SET
                    source_id = excluded.source_id,
                    album_id = excluded.album_id,
                    artist_id = excluded.artist_id,
                    title = excluded.title,
                    album = excluded.album,
                    artist = excluded.artist,
                    genre = excluded.genre,
                    release_year = excluded.release_year,
                    duration_secs = excluded.duration_secs,
                    disc_number = excluded.disc_number,
                    track_number = excluded.track_number,
                    file_uri = excluded.file_uri,
                    availability = excluded.availability,
                    has_embedded_lyrics = excluded.has_embedded_lyrics,
                    cover_art_uri = excluded.cover_art_uri",
            )?;
            let mut fts_statement = transaction.prepare(
                "INSERT INTO tracks_fts (track_id, title, artist, album, genre, file_uri)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut delete_fts_statement =
                transaction.prepare("DELETE FROM tracks_fts WHERE track_id = ?1")?;

            for track in tracks {
                statement.execute(params![
                    track.id,
                    track.source_id,
                    track.album_id,
                    track.artist_id,
                    track.title,
                    track.album,
                    track.artist,
                    track.genre,
                    track.release_year,
                    track.duration_secs,
                    track.disc_number,
                    track.track_number,
                    track.file_uri,
                    track.availability.as_str(),
                    track.has_embedded_lyrics,
                    track.cover_art_uri,
                ])?;
                delete_fts_statement.execute(params![track.id])?;
                fts_statement.execute(params![
                    track.id,
                    track.title,
                    track.artist.as_deref().unwrap_or_default(),
                    track.album.as_deref().unwrap_or_default(),
                    track.genre.as_deref().unwrap_or_default(),
                    track.file_uri,
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn list_tracks(&self) -> anyhow::Result<Vec<Track>> {
        let mut statement = self.connection.prepare(
            "SELECT id, source_id, album_id, artist_id, title, album, artist, genre, release_year, duration_secs,
                    disc_number, track_number, file_uri, availability, has_embedded_lyrics, cover_art_uri
             FROM tracks
             ORDER BY artist COLLATE NOCASE, album COLLATE NOCASE, track_number, title COLLATE NOCASE",
        )?;

        let rows = statement.query_map([], |row| {
            let availability: String = row.get(13)?;
            Ok(Track {
                id: row.get(0)?,
                source_id: row.get(1)?,
                album_id: row.get(2)?,
                artist_id: row.get(3)?,
                title: row.get(4)?,
                album: row.get(5)?,
                artist: row.get(6)?,
                genre: row.get(7)?,
                release_year: row.get(8)?,
                duration_secs: row.get(9)?,
                disc_number: row.get(10)?,
                track_number: row.get(11)?,
                file_uri: row.get(12)?,
                availability: match availability.as_str() {
                    "cached_offline" => MediaAvailability::CachedOffline,
                    "missing" => MediaAvailability::Missing,
                    _ => MediaAvailability::Available,
                },
                has_embedded_lyrics: row.get(14)?,
                cover_art_uri: row.get(15)?,
            })
        })?;

        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn search_tracks(&self, query: &str) -> anyhow::Result<Vec<Track>> {
        let query = query.trim();
        if query.is_empty() {
            return self.list_tracks();
        }

        let Some(match_query) = fts_match_query(query) else {
            return Ok(Vec::new());
        };

        let mut statement = self.connection.prepare(
            "SELECT t.id, t.source_id, t.album_id, t.artist_id, t.title, t.album, t.artist,
                    t.genre, t.release_year, t.duration_secs, t.disc_number, t.track_number, t.file_uri, t.availability,
                    t.has_embedded_lyrics, t.cover_art_uri
             FROM tracks_fts f
             JOIN tracks t ON t.id = f.track_id
             WHERE tracks_fts MATCH ?1
             ORDER BY bm25(tracks_fts), t.artist COLLATE NOCASE, t.album COLLATE NOCASE,
                      t.track_number, t.title COLLATE NOCASE",
        )?;

        let rows = statement.query_map(params![match_query], |row| {
            let availability: String = row.get(13)?;
            Ok(Track {
                id: row.get(0)?,
                source_id: row.get(1)?,
                album_id: row.get(2)?,
                artist_id: row.get(3)?,
                title: row.get(4)?,
                album: row.get(5)?,
                artist: row.get(6)?,
                genre: row.get(7)?,
                release_year: row.get(8)?,
                duration_secs: row.get(9)?,
                disc_number: row.get(10)?,
                track_number: row.get(11)?,
                file_uri: row.get(12)?,
                availability: match availability.as_str() {
                    "cached_offline" => MediaAvailability::CachedOffline,
                    "missing" => MediaAvailability::Missing,
                    _ => MediaAvailability::Available,
                },
                has_embedded_lyrics: row.get(14)?,
                cover_art_uri: row.get(15)?,
            })
        })?;

        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_tracks_filtered(
        &self,
        query: &str,
        filter: &BrowseFilter,
    ) -> anyhow::Result<Vec<Track>> {
        let mut tracks = if query.trim().is_empty() {
            self.list_tracks()?
        } else {
            self.search_tracks(query)?
        };

        tracks.retain(|track| match filter {
            BrowseFilter::All => true,
            BrowseFilter::Artist(artist) if artist == "Unknown Artist" => {
                track.artist.as_deref().is_none_or(str::is_empty)
            }
            BrowseFilter::Artist(artist) => track.artist.as_deref() == Some(artist.as_str()),
            BrowseFilter::Album { title, artist } => {
                (track.album.as_deref() == Some(title.as_str())
                    || (title == "Unknown Album"
                        && track.album.as_deref().is_none_or(str::is_empty)))
                    && artist
                        .as_deref()
                        .is_none_or(|artist| track.artist.as_deref() == Some(artist))
            }
            BrowseFilter::Genre(genre) => match genre {
                Some(genre) => track.genre.as_deref() == Some(genre.as_str()),
                None => track.genre.as_deref().is_none_or(str::is_empty),
            },
            BrowseFilter::Decade(decade) => match decade {
                Some(decade) => track.release_year.map(decade_for_year) == Some(*decade),
                None => track.release_year.is_none(),
            },
        });

        Ok(tracks)
    }

    pub fn browse_artists(&self) -> anyhow::Result<Vec<BrowseItem>> {
        let mut statement = self.connection.prepare(
            "SELECT COALESCE(NULLIF(TRIM(artist), ''), 'Unknown Artist') AS label,
                    COUNT(*) AS count
             FROM tracks
             GROUP BY label
             ORDER BY label COLLATE NOCASE",
        )?;
        let rows = statement.query_map([], |row| {
            let label: String = row.get(0)?;
            Ok(BrowseItem {
                filter: BrowseFilter::Artist(label.clone()),
                label,
                count: row.get(1)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn browse_albums(&self) -> anyhow::Result<Vec<BrowseItem>> {
        let mut statement = self.connection.prepare(
            "SELECT COALESCE(NULLIF(TRIM(album), ''), 'Unknown Album') AS album_label,
                    NULLIF(TRIM(artist), '') AS artist,
                    COUNT(*) AS count
             FROM tracks
             GROUP BY album_label, artist
             ORDER BY album_label COLLATE NOCASE, artist COLLATE NOCASE",
        )?;
        let rows = statement.query_map([], |row| {
            let title: String = row.get(0)?;
            let artist: Option<String> = row.get(1)?;
            let label = artist
                .as_ref()
                .map(|artist| format!("{title} - {artist}"))
                .unwrap_or_else(|| title.clone());
            Ok(BrowseItem {
                label,
                count: row.get(2)?,
                filter: BrowseFilter::Album { title, artist },
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn browse_genres(&self) -> anyhow::Result<Vec<BrowseItem>> {
        let mut statement = self.connection.prepare(
            "SELECT COALESCE(NULLIF(TRIM(genre), ''), 'Unknown Genre') AS label,
                    COUNT(*) AS count
             FROM tracks
             GROUP BY label
             ORDER BY label COLLATE NOCASE",
        )?;
        let rows = statement.query_map([], |row| {
            let label: String = row.get(0)?;
            let filter = if label == "Unknown Genre" {
                BrowseFilter::Genre(None)
            } else {
                BrowseFilter::Genre(Some(label.clone()))
            };
            Ok(BrowseItem {
                label,
                count: row.get(1)?,
                filter,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn browse_decades(&self) -> anyhow::Result<Vec<BrowseItem>> {
        let mut statement = self.connection.prepare(
            "SELECT CASE
                        WHEN release_year IS NULL THEN NULL
                        ELSE (release_year / 10) * 10
                    END AS decade,
                    COUNT(*) AS count
             FROM tracks
             GROUP BY decade
             ORDER BY decade",
        )?;
        let rows = statement.query_map([], |row| {
            let decade: Option<i32> = row.get(0)?;
            Ok(BrowseItem {
                label: decade
                    .map(|decade| format!("{decade}s"))
                    .unwrap_or_else(|| "Unknown Decade".to_string()),
                count: row.get(1)?,
                filter: BrowseFilter::Decade(decade),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_playlists(&self) -> anyhow::Result<Vec<Playlist>> {
        let mut statement = self.connection.prepare(
            "SELECT p.id, p.name, COUNT(pi.track_id) AS track_count
             FROM playlists p
             LEFT JOIN playlist_items pi ON pi.playlist_id = p.id
             GROUP BY p.id, p.name
             ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                track_count: row.get::<_, i64>(2)? as usize,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn create_playlist(&self, name: &str) -> anyhow::Result<Playlist> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "playlist name cannot be empty");
        let id = format!("playlist-{:016x}", rand::random::<u64>());
        self.connection.execute(
            "INSERT INTO playlists (id, name) VALUES (?1, ?2)",
            params![id, name],
        )?;
        Ok(Playlist {
            id,
            name: name.to_string(),
            track_count: 0,
        })
    }

    pub fn rename_playlist(&self, playlist_id: &str, name: &str) -> anyhow::Result<()> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "playlist name cannot be empty");
        self.connection.execute(
            "UPDATE playlists SET name = ?1 WHERE id = ?2",
            params![name, playlist_id],
        )?;
        Ok(())
    }

    pub fn delete_playlist(&self, playlist_id: &str) -> anyhow::Result<()> {
        self.connection
            .execute("DELETE FROM playlists WHERE id = ?1", params![playlist_id])?;
        Ok(())
    }

    pub fn playlist_tracks(&self, playlist_id: &str) -> anyhow::Result<Vec<Track>> {
        let mut statement = self.connection.prepare(
            "SELECT t.id, t.source_id, t.album_id, t.artist_id, t.title, t.album, t.artist,
                    t.genre, t.release_year, t.duration_secs, t.disc_number, t.track_number,
                    t.file_uri, t.availability, t.has_embedded_lyrics, t.cover_art_uri
             FROM playlist_items pi
             JOIN tracks t ON t.id = pi.track_id
             WHERE pi.playlist_id = ?1
             ORDER BY pi.position",
        )?;

        let rows = statement.query_map(params![playlist_id], |row| {
            let availability: String = row.get(13)?;
            Ok(Track {
                id: row.get(0)?,
                source_id: row.get(1)?,
                album_id: row.get(2)?,
                artist_id: row.get(3)?,
                title: row.get(4)?,
                album: row.get(5)?,
                artist: row.get(6)?,
                genre: row.get(7)?,
                release_year: row.get(8)?,
                duration_secs: row.get(9)?,
                disc_number: row.get(10)?,
                track_number: row.get(11)?,
                file_uri: row.get(12)?,
                availability: match availability.as_str() {
                    "cached_offline" => MediaAvailability::CachedOffline,
                    "missing" => MediaAvailability::Missing,
                    _ => MediaAvailability::Available,
                },
                has_embedded_lyrics: row.get(14)?,
                cover_art_uri: row.get(15)?,
            })
        })?;

        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn playlist_tracks_filtered(
        &self,
        playlist_id: &str,
        query: &str,
    ) -> anyhow::Result<Vec<Track>> {
        let query = query.trim();
        if query.is_empty() {
            return self.playlist_tracks(playlist_id);
        }

        let Some(match_query) = fts_match_query(query) else {
            return Ok(Vec::new());
        };

        let mut statement = self.connection.prepare(
            "SELECT t.id, t.source_id, t.album_id, t.artist_id, t.title, t.album, t.artist,
                    t.genre, t.release_year, t.duration_secs, t.disc_number, t.track_number,
                    t.file_uri, t.availability, t.has_embedded_lyrics, t.cover_art_uri
             FROM playlist_items pi
             JOIN tracks t ON t.id = pi.track_id
             JOIN tracks_fts f ON f.track_id = t.id
             WHERE pi.playlist_id = ?1
               AND tracks_fts MATCH ?2
             ORDER BY pi.position",
        )?;

        let rows = statement.query_map(params![playlist_id, match_query], |row| {
            let availability: String = row.get(13)?;
            Ok(Track {
                id: row.get(0)?,
                source_id: row.get(1)?,
                album_id: row.get(2)?,
                artist_id: row.get(3)?,
                title: row.get(4)?,
                album: row.get(5)?,
                artist: row.get(6)?,
                genre: row.get(7)?,
                release_year: row.get(8)?,
                duration_secs: row.get(9)?,
                disc_number: row.get(10)?,
                track_number: row.get(11)?,
                file_uri: row.get(12)?,
                availability: match availability.as_str() {
                    "cached_offline" => MediaAvailability::CachedOffline,
                    "missing" => MediaAvailability::Missing,
                    _ => MediaAvailability::Available,
                },
                has_embedded_lyrics: row.get(14)?,
                cover_art_uri: row.get(15)?,
            })
        })?;

        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> anyhow::Result<()> {
        let already_present: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM playlist_items WHERE playlist_id = ?1 AND track_id = ?2",
            params![playlist_id, track_id],
            |row| row.get(0),
        )?;
        if already_present > 0 {
            return Ok(());
        }

        let next_position: i64 = self.connection.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_items WHERE playlist_id = ?1",
            params![playlist_id],
            |row| row.get(0),
        )?;
        self.connection.execute(
            "INSERT INTO playlist_items (playlist_id, track_id, position)
             VALUES (?1, ?2, ?3)",
            params![playlist_id, track_id, next_position],
        )?;
        Ok(())
    }

    pub fn remove_track_from_playlist(
        &self,
        playlist_id: &str,
        track_id: &str,
    ) -> anyhow::Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1 AND track_id = ?2",
            params![playlist_id, track_id],
        )?;

        let track_ids = {
            let mut statement = transaction.prepare(
                "SELECT track_id FROM playlist_items
                 WHERE playlist_id = ?1
                 ORDER BY position",
            )?;
            statement
                .query_map(params![playlist_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };

        transaction.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1",
            params![playlist_id],
        )?;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO playlist_items (playlist_id, track_id, position)
                 VALUES (?1, ?2, ?3)",
            )?;
            for (position, remaining_track_id) in track_ids.into_iter().enumerate() {
                insert.execute(params![playlist_id, remaining_track_id, position as i64])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn update_track_cover_art(
        &self,
        track_id: &str,
        cover_art_uri: &str,
    ) -> anyhow::Result<()> {
        self.connection.execute(
            "UPDATE tracks SET cover_art_uri = ?1 WHERE id = ?2",
            params![cover_art_uri, track_id],
        )?;
        Ok(())
    }

    pub fn save_lyrics(&self, lyrics: &LyricsRecord) -> anyhow::Result<()> {
        self.connection.execute(
            "INSERT INTO lyrics (track_id, content, provenance, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(track_id) DO UPDATE SET
                 content = excluded.content,
                 provenance = excluded.provenance,
                 updated_at = excluded.updated_at",
            params![
                lyrics.track_id,
                lyrics.content,
                lyrics.provenance.as_str(),
                lyrics.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn lyrics_for_track(&self, track_id: &str) -> anyhow::Result<Option<LyricsRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT track_id, content, provenance, updated_at
             FROM lyrics
             WHERE track_id = ?1",
        )?;
        let mut rows = statement.query(params![track_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };

        let provenance: String = row.get(2)?;
        let updated_at: String = row.get(3)?;
        Ok(Some(LyricsRecord {
            track_id: row.get(0)?,
            content: row.get(1)?,
            provenance: LyricsProvenance::from_str(&provenance)
                .ok_or_else(|| anyhow::anyhow!("unknown lyrics provenance: {provenance}"))?,
            updated_at: chrono::DateTime::parse_from_rfc3339(&updated_at)?
                .with_timezone(&chrono::Utc),
        }))
    }

    fn initialize(&self) -> anyhow::Result<()> {
        self.connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS sources (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                uri TEXT NOT NULL,
                writable_metadata INTEGER NOT NULL DEFAULT 0,
                offline_cache INTEGER NOT NULL DEFAULT 0,
                browseable INTEGER NOT NULL DEFAULT 1,
                last_scan_at TEXT
             );
             CREATE TABLE IF NOT EXISTS tracks (
                id TEXT PRIMARY KEY,
                source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                album_id TEXT,
                artist_id TEXT,
                title TEXT NOT NULL,
                album TEXT,
                artist TEXT,
                genre TEXT,
                release_year INTEGER,
                duration_secs INTEGER,
                disc_number INTEGER,
                track_number INTEGER,
                file_uri TEXT NOT NULL,
                availability TEXT NOT NULL,
                has_embedded_lyrics INTEGER NOT NULL DEFAULT 0,
                cover_art_uri TEXT
             );
             CREATE TABLE IF NOT EXISTS lyrics (
                track_id TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                content TEXT NOT NULL,
                provenance TEXT NOT NULL,
                updated_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS playlists (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS playlist_items (
                playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                track_id TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                position INTEGER NOT NULL,
                PRIMARY KEY (playlist_id, position)
             );
             CREATE TABLE IF NOT EXISTS cache_entries (
                id TEXT PRIMARY KEY,
                track_id TEXT REFERENCES tracks(id) ON DELETE CASCADE,
                kind TEXT NOT NULL,
                local_path TEXT NOT NULL,
                byte_size INTEGER NOT NULL DEFAULT 0,
                last_accessed_at TEXT NOT NULL
             );",
        )?;
        self.ensure_schema()?;
        self.rebuild_fts_if_needed()?;
        Ok(())
    }

    fn ensure_schema(&self) -> anyhow::Result<()> {
        self.ensure_track_column("genre", "TEXT")?;
        self.ensure_track_column("release_year", "INTEGER")?;
        self.ensure_tracks_fts()?;
        Ok(())
    }

    fn ensure_track_column(&self, name: &str, declaration: &str) -> anyhow::Result<()> {
        let mut statement = self.connection.prepare("PRAGMA table_info(tracks)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        for column in columns {
            if column? == name {
                return Ok(());
            }
        }
        self.connection.execute(
            &format!("ALTER TABLE tracks ADD COLUMN {name} {declaration}"),
            [],
        )?;
        Ok(())
    }

    fn ensure_tracks_fts(&self) -> anyhow::Result<()> {
        let exists: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'tracks_fts'",
            [],
            |row| row.get(0),
        )?;
        if exists > 0 {
            let mut statement = self.connection.prepare("PRAGMA table_info(tracks_fts)")?;
            let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
            let has_genre = columns
                .filter_map(Result::ok)
                .any(|column| column == "genre");
            if has_genre {
                return Ok(());
            }
            self.connection.execute("DROP TABLE tracks_fts", [])?;
        }

        self.connection.execute(
            "CREATE VIRTUAL TABLE tracks_fts
             USING fts5(
                track_id UNINDEXED,
                title,
                artist,
                album,
                genre,
                file_uri
             )",
            [],
        )?;
        Ok(())
    }

    fn rebuild_fts_if_needed(&self) -> anyhow::Result<()> {
        let fts_count: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM tracks_fts", [], |row| row.get(0))?;
        let track_count = self.track_count()?;
        if fts_count == track_count {
            return Ok(());
        }

        self.connection.execute("DELETE FROM tracks_fts", [])?;
        self.connection.execute(
            "INSERT INTO tracks_fts (track_id, title, artist, album, genre, file_uri)
             SELECT id, title, COALESCE(artist, ''), COALESCE(album, ''), COALESCE(genre, ''), file_uri
             FROM tracks",
            [],
        )?;
        Ok(())
    }
}

fn fts_match_query(query: &str) -> Option<String> {
    let terms: Vec<_> = query
        .split_whitespace()
        .map(|term| {
            term.chars()
                .filter(|ch| ch.is_alphanumeric())
                .collect::<String>()
        })
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{term}\"*"))
        .collect();

    (!terms.is_empty()).then(|| terms.join(" "))
}

fn decade_for_year(year: i32) -> i32 {
    (year / 10) * 10
}

pub fn infer_source_kind(uri: &str) -> SourceKind {
    if uri.starts_with("smb://") {
        SourceKind::Smb
    } else if uri.starts_with("http://") || uri.starts_with("https://") {
        SourceKind::Dlna
    } else {
        SourceKind::Local
    }
}

pub fn source_name_from_path(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Music")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{CatalogRepository, RepositoryPaths};
    use crate::models::{
        BrowseFilter, LyricsProvenance, LyricsRecord, MediaAvailability, Source, SourceCapability,
        SourceKind, Track,
    };
    use crate::service::SourceScanResult;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_repository() -> CatalogRepository {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos()
            .to_string();
        let base = std::env::temp_dir().join(format!("gmusic-test-{unique}"));
        std::fs::create_dir_all(&base).expect("create test dir");

        let paths = RepositoryPaths {
            data_dir: base.clone(),
            cache_dir: base.join("cache"),
            database_path: base.join("catalog.sqlite3"),
        };
        std::fs::create_dir_all(&paths.cache_dir).expect("create cache dir");

        CatalogRepository::open(paths).expect("open repository")
    }

    fn test_source() -> Source {
        Source {
            id: "source".to_string(),
            name: "Source".to_string(),
            kind: SourceKind::Local,
            uri: "file:///music".to_string(),
            capabilities: SourceCapability {
                writable_metadata: true,
                offline_cache: true,
                browseable: true,
            },
            last_scan_at: None,
        }
    }

    fn test_track(id: &str, title: &str, artist: &str, album: &str) -> Track {
        Track {
            id: id.to_string(),
            source_id: "source".to_string(),
            album_id: None,
            artist_id: None,
            title: title.to_string(),
            album: Some(album.to_string()),
            artist: Some(artist.to_string()),
            genre: Some("Ambient".to_string()),
            release_year: Some(1994),
            duration_secs: None,
            disc_number: None,
            track_number: None,
            file_uri: format!("file:///music/{id}.flac"),
            availability: MediaAvailability::Available,
            has_embedded_lyrics: false,
            cover_art_uri: None,
        }
    }

    fn import_browse_fixture(repository: &mut CatalogRepository) {
        repository
            .import_scan(SourceScanResult {
                source: Some(test_source()),
                tracks: vec![
                    test_track("a", "Quiet Harbor", "GMusic Ensemble", "Northbound"),
                    Track {
                        genre: Some("Rock".to_string()),
                        release_year: Some(1987),
                        ..test_track("b", "Signal Bloom", "Night Cartographer", "Southbound")
                    },
                    Track {
                        genre: None,
                        release_year: None,
                        ..test_track("c", "No Date", "Unknown", "Loose Tracks")
                    },
                ],
            })
            .expect("import browse fixture");
    }

    #[test]
    fn initializes_schema() {
        let repository = test_repository();
        assert_eq!(repository.source_count().expect("source count"), 0);
        assert_eq!(repository.track_count().expect("track count"), 0);
    }

    #[test]
    fn searches_tracks_across_title_artist_and_album() {
        let mut repository = test_repository();
        repository
            .import_scan(SourceScanResult {
                source: Some(test_source()),
                tracks: vec![
                    test_track("a", "Quiet Harbor", "GMusic Ensemble", "Northbound"),
                    test_track("b", "Signal Bloom", "Night Cartographer", "Southbound"),
                ],
            })
            .expect("import scan");

        assert_eq!(
            repository
                .search_tracks("quiet")
                .expect("title search")
                .first()
                .map(|track| track.id.as_str()),
            Some("a")
        );
        assert_eq!(
            repository
                .search_tracks("cartographer")
                .expect("artist search")
                .first()
                .map(|track| track.id.as_str()),
            Some("b")
        );
        assert_eq!(
            repository
                .search_tracks("north")
                .expect("album search")
                .first()
                .map(|track| track.id.as_str()),
            Some("a")
        );
    }

    #[test]
    fn rescan_replaces_stale_search_entries() {
        let mut repository = test_repository();
        repository
            .import_scan(SourceScanResult {
                source: Some(test_source()),
                tracks: vec![test_track("a", "Old Song", "Artist", "Album")],
            })
            .expect("initial import");
        repository
            .import_scan(SourceScanResult {
                source: Some(test_source()),
                tracks: vec![test_track("b", "New Song", "Artist", "Album")],
            })
            .expect("rescan import");

        assert!(
            repository
                .search_tracks("old")
                .expect("old search")
                .is_empty()
        );
        assert_eq!(
            repository
                .search_tracks("new")
                .expect("new search")
                .first()
                .map(|track| track.id.as_str()),
            Some("b")
        );
    }

    #[test]
    fn browses_and_filters_tracks() {
        let mut repository = test_repository();
        import_browse_fixture(&mut repository);

        assert!(
            repository
                .browse_artists()
                .expect("artists")
                .iter()
                .any(|item| item.label == "GMusic Ensemble")
        );
        assert!(
            repository
                .browse_genres()
                .expect("genres")
                .iter()
                .any(|item| item.label == "Unknown Genre")
        );
        assert!(
            repository
                .browse_decades()
                .expect("decades")
                .iter()
                .any(|item| item.label == "1980s")
        );

        let filtered = repository
            .list_tracks_filtered("signal", &BrowseFilter::Genre(Some("Rock".to_string())))
            .expect("filtered search");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "b");
    }

    #[test]
    fn updates_track_cover_art() {
        let mut repository = test_repository();
        import_browse_fixture(&mut repository);

        repository
            .update_track_cover_art("a", "file:///tmp/cover.jpg")
            .expect("cover update");
        let track = repository
            .search_tracks("quiet")
            .expect("search after cover update")
            .remove(0);
        assert_eq!(
            track.cover_art_uri.as_deref(),
            Some("file:///tmp/cover.jpg")
        );
    }

    #[test]
    fn saves_and_reads_lyrics() {
        let mut repository = test_repository();
        import_browse_fixture(&mut repository);

        repository
            .save_lyrics(&LyricsRecord {
                track_id: "a".to_string(),
                content: "First line\nSecond line".to_string(),
                provenance: LyricsProvenance::Online,
                updated_at: chrono::Utc::now(),
            })
            .expect("save lyrics");

        let lyrics = repository
            .lyrics_for_track("a")
            .expect("read lyrics")
            .expect("lyrics row");
        assert_eq!(lyrics.content, "First line\nSecond line");
        assert_eq!(lyrics.provenance, LyricsProvenance::Online);
        assert!(
            repository
                .lyrics_for_track("missing")
                .expect("missing lyrics")
                .is_none()
        );
    }

    #[test]
    fn manages_playlists() {
        let mut repository = test_repository();
        repository
            .import_scan(SourceScanResult {
                source: Some(test_source()),
                tracks: vec![
                    test_track("a", "Quiet Harbor", "GMusic Ensemble", "Northbound"),
                    test_track("b", "Signal Bloom", "Night Cartographer", "Southbound"),
                ],
            })
            .expect("import scan");

        let playlist = repository.create_playlist("Favorites").expect("create");
        repository
            .add_track_to_playlist(&playlist.id, "a")
            .expect("add first track");
        repository
            .add_track_to_playlist(&playlist.id, "b")
            .expect("add second track");
        repository
            .add_track_to_playlist(&playlist.id, "a")
            .expect("ignore duplicate track");

        let playlists = repository.list_playlists().expect("list playlists");
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].track_count, 2);

        let tracks = repository
            .playlist_tracks(&playlist.id)
            .expect("playlist tracks");
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );

        repository
            .rename_playlist(&playlist.id, "Road Trip")
            .expect("rename playlist");
        assert_eq!(
            repository.list_playlists().expect("list renamed")[0].name,
            "Road Trip"
        );

        repository
            .remove_track_from_playlist(&playlist.id, "a")
            .expect("remove track");
        let tracks = repository
            .playlist_tracks(&playlist.id)
            .expect("playlist tracks after remove");
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );

        repository
            .delete_playlist(&playlist.id)
            .expect("delete playlist");
        assert!(
            repository
                .list_playlists()
                .expect("list after delete")
                .is_empty()
        );
    }
}
