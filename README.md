# GMusic

GMusic is a GTK 4/libadwaita music player for GNOME, written in Rust. It focuses on a persistent local catalog, smooth GNOME integration, and a modern playback UI for large music libraries across local folders and mounted network shares.

## Features

- Persistent SQLite-backed music catalog
- Library scanning for local folders and mounted SMB/NAS shares
- Global track search plus browsing by artists, albums, genres, decades, and playlists
- Click-to-play library view with now playing state, seek bar, shuffle, repeat, and crossfade controls
- Real playback with GStreamer, including automatic queue progression and end-of-track crossfade
- Cover art lookup and caching
- Lyrics lookup with local/online fallback, synced lyric parsing, and karaoke-style highlighting when timestamps are available
- Manual playlist creation, rename, delete, add/remove track actions, and playlist playback
- GNOME-aware GTK4/libadwaita UI with system/light/dark appearance support
- MPRIS integration and GNOME media-key support for desktop playback controls
- Built-in audio visualizer and now playing media toggle

## Project Layout

- `crates/gmusic-app`: GTK/libadwaita application, playback worker, GNOME integration, and UI
- `crates/gmusic-core`: catalog models, repository, browsing/search, lyrics persistence, and playlist storage
- `crates/gmusic-sources`: source adapters for filesystem and mounted network sources

## Running

```sh
cargo run -p gmusic-app
```

On first launch, open `Settings`, add one or more music folders, then rescan to build the library catalog.

## Development

```sh
cargo fmt --all
cargo check
cargo test
```

You will need system development packages for:

- GTK 4
- libadwaita
- GStreamer and common playback plugins
- SQLite build support

On GNOME, GMusic exposes itself as `io.github.chryso.gmusic` and integrates with desktop media controls through MPRIS and GNOME media keys.
