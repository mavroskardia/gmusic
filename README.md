# GMusic

GMusic is a GTK 4/libadwaita music player for GNOME, written in Rust. The project is structured around a persistent catalog, source adapters, and a playback controller so local files, mounted SMB/NAS shares, and DLNA libraries can share the same UI and queue model.

## Current State

This repository contains the initial application foundation:

- `crates/gmusic-app`: GNOME application shell and minimal library dashboard
- `crates/gmusic-core`: catalog models, SQLite repository, playback queue controller, source traits
- `crates/gmusic-sources`: local filesystem, mounted SMB, and DLNA source adapter skeletons

The first implementation includes demo seed data so the app opens with visible content before real source-management screens are added.

## Development

```sh
cargo fmt --all
cargo test
cargo check
cargo run -p gmusic-app
```

System packages for GTK 4, libadwaita, and GStreamer development headers are required.
