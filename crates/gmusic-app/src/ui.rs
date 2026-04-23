use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use adw::prelude::*;
use chrono::Utc;
use gmusic_core::{
    BrowseFilter, BrowseItem, CatalogRepository, LyricsProvenance, LyricsRecord, MusicSource,
    Playlist, RepositoryPaths, SourceKind, Track, source_name_from_path,
};
use gmusic_sources::{LocalSource, MountedSmbSource};
use gstreamer::prelude::{ElementExt, ElementExtManual};
use gtk::{Align, Orientation, gio, glib};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_RENDERED_TRACK_ROWS: usize = 500;
const MAX_COVER_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LYRICS_BYTES: u64 = 512 * 1024;
const MAX_DISPLAY_LYRICS_CHARS: usize = 16_000;
const VISUALIZER_BANDS: usize = 24;
const RAW_SPECTRUM_BANDS: usize = 128;
const VISUALIZER_MIN_HZ: f32 = 20.0;
const VISUALIZER_MAX_HZ: f32 = 20_000.0;
const DEFAULT_NYQUIST_HZ: f32 = 22_050.0;
const PLAYBACK_POLL_INTERVAL: Duration = Duration::from_millis(120);
const UI_PREFERENCES_FILE: &str = "ui-preferences.json";

pub fn build(app: &adw::Application) -> anyhow::Result<adw::ApplicationWindow> {
    install_app_css();

    let paths = RepositoryPaths::from_app_id("gmusic")?;
    let repository = Rc::new(RefCell::new(CatalogRepository::open(paths)?));
    repository.borrow().purge_legacy_demo_data()?;
    let ui_preferences = Rc::new(RefCell::new(load_ui_preferences(
        repository
            .borrow()
            .paths()
            .data_dir
            .join(UI_PREFERENCES_FILE),
    )));
    apply_theme_preference(None, ui_preferences.borrow().theme_preference);

    let (player, player_events) = GstPlayer::new()?;
    let player = Rc::new(player);

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .default_width(1180)
        .default_height(780)
        .title("GMusic")
        .build();

    let empty_catalog = repository.borrow().track_count()? == 0;
    window.set_content(Some(&build_content(
        &window,
        Rc::clone(&repository),
        Rc::clone(&player),
        player_events,
        ui_preferences,
        empty_catalog,
    )?));

    Ok(window)
}

struct GstPlayer {
    sender: mpsc::Sender<PlayerCommand>,
}

enum PlayerCommand {
    Play(String),
    Pause,
    Resume,
    Seek(Duration),
}

#[derive(Debug, Clone)]
struct PlaybackSnapshot {
    position: Duration,
    duration: Option<Duration>,
    is_playing: bool,
    levels: Vec<f32>,
}

#[derive(Debug, Clone)]
enum PlaybackEvent {
    Snapshot(PlaybackSnapshot),
    Ended,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ThemePreference {
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UiPreferences {
    #[serde(default)]
    theme_preference: ThemePreference,
}

impl Default for ThemePreference {
    fn default() -> Self {
        Self::System
    }
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            theme_preference: ThemePreference::System,
        }
    }
}

impl GstPlayer {
    fn new() -> anyhow::Result<(Self, mpsc::Receiver<PlaybackEvent>)> {
        let (sender, receiver) = mpsc::channel();
        let (event_sender, event_receiver) = mpsc::channel();
        thread::spawn(move || {
            let Ok(playbin) = gstreamer::ElementFactory::make("playbin").build() else {
                eprintln!("failed to create GStreamer playbin");
                return;
            };

            let spectrum = gstreamer::ElementFactory::make("spectrum").build().ok();
            if let Some(spectrum) = &spectrum {
                spectrum.set_property("bands", RAW_SPECTRUM_BANDS as u32);
                spectrum.set_property("interval", gstreamer::ClockTime::from_mseconds(120));
                spectrum.set_property("threshold", -80_i32);
                spectrum.set_property("post-messages", true);
                spectrum.set_property("message-magnitude", true);
                spectrum.set_property("message-phase", false);
                spectrum.set_property("multi-channel", false);
                playbin.set_property("audio-filter", spectrum);
            }

            let bus = playbin.bus();
            let mut latest_levels = vec![0.0; VISUALIZER_BANDS];

            loop {
                let command = match receiver.recv_timeout(PLAYBACK_POLL_INTERVAL) {
                    Ok(command) => Some(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };

                if let Some(command) = command {
                    handle_player_command(&playbin, command, &event_sender);
                    while let Ok(command) = receiver.try_recv() {
                        handle_player_command(&playbin, command, &event_sender);
                    }
                }

                if let Some(bus) = &bus {
                    while let Some(message) = bus.pop() {
                        match message.view() {
                            gstreamer::MessageView::Eos(..) => {
                                let _ = event_sender.send(PlaybackEvent::Ended);
                            }
                            gstreamer::MessageView::Error(error) => {
                                let _ = event_sender
                                    .send(PlaybackEvent::Error(format!("{}", error.error())));
                            }
                            gstreamer::MessageView::Element(element) => {
                                if let Some(structure) = element.structure() {
                                    if structure.name().as_str() == "spectrum" {
                                        if let Some(raw_levels) = extract_spectrum_levels(
                                            structure,
                                            VISUALIZER_BANDS,
                                            DEFAULT_NYQUIST_HZ,
                                        ) {
                                            latest_levels = smooth_visualizer_levels(
                                                &latest_levels,
                                                &raw_levels,
                                            );
                                            if latest_levels.is_empty() {
                                                latest_levels = vec![0.0; VISUALIZER_BANDS];
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                let position = playbin
                    .query_position::<gstreamer::ClockTime>()
                    .map(clock_time_to_duration)
                    .unwrap_or(Duration::ZERO);
                let duration = playbin
                    .query_duration::<gstreamer::ClockTime>()
                    .map(clock_time_to_duration)
                    .filter(|duration: &Duration| !duration.is_zero());
                let (_, current_state, _) = playbin.state(None);
                let _ = event_sender.send(PlaybackEvent::Snapshot(PlaybackSnapshot {
                    position,
                    duration,
                    is_playing: current_state == gstreamer::State::Playing,
                    levels: latest_levels.clone(),
                }));
            }

            let _ = playbin.set_state(gstreamer::State::Null);
        });

        Ok((Self { sender }, event_receiver))
    }

    fn play_uri(&self, uri: &str) -> anyhow::Result<()> {
        self.sender.send(PlayerCommand::Play(uri.to_string()))?;
        Ok(())
    }

    fn pause(&self) -> anyhow::Result<()> {
        self.sender.send(PlayerCommand::Pause)?;
        Ok(())
    }

    fn resume(&self) -> anyhow::Result<()> {
        self.sender.send(PlayerCommand::Resume)?;
        Ok(())
    }

    fn seek(&self, position: Duration) -> anyhow::Result<()> {
        self.sender.send(PlayerCommand::Seek(position))?;
        Ok(())
    }
}

struct PlaybackUiState {
    queue: Rc<Vec<Track>>,
    current_index: Option<usize>,
    current_track_id: Option<String>,
    is_playing: bool,
    play_pause_button: Option<gtk::Button>,
    track_store: Option<gio::ListStore>,
    position: Duration,
    duration: Option<Duration>,
    current_time_label: Option<gtk::Label>,
    duration_label: Option<gtk::Label>,
    seek_scale: Option<gtk::Scale>,
    is_seeking: bool,
}

impl Default for PlaybackUiState {
    fn default() -> Self {
        Self {
            queue: Rc::new(Vec::new()),
            current_index: None,
            current_track_id: None,
            is_playing: false,
            play_pause_button: None,
            track_store: None,
            position: Duration::ZERO,
            duration: None,
            current_time_label: None,
            duration_label: None,
            seek_scale: None,
            is_seeking: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncedLyricLine {
    at: Duration,
    text: String,
}

#[derive(Clone)]
struct TrackListView {
    store: gio::ListStore,
    stack: gtk::Stack,
    empty_label: gtk::Label,
}

type UiCallback = Rc<RefCell<Option<Box<dyn Fn()>>>>;

#[derive(Clone)]
struct TrackRowData {
    track: Track,
    is_current: bool,
}

#[derive(Clone)]
enum TrackCollection {
    Catalog(BrowseFilter),
    Playlist { id: String, name: String },
}

#[derive(Clone)]
struct LibraryWidgets {
    root: gtk::Box,
    reset_button: gtk::Button,
}

#[derive(Clone)]
struct BrowsePageWidgets {
    root: gtk::Box,
    stack: gtk::Stack,
    list: gtk::ListBox,
    empty: adw::StatusPage,
    search_entry: gtk::SearchEntry,
    items: Rc<RefCell<Vec<BrowseItem>>>,
    empty_message: Rc<String>,
}

#[derive(Clone)]
struct PlaylistsPageWidgets {
    root: gtk::Box,
    stack: gtk::Stack,
    list: gtk::ListBox,
    empty: adw::StatusPage,
    new_button: gtk::Button,
}

#[derive(Clone)]
struct SettingsWidgets {
    root: gtk::Box,
    sources_group: adw::PreferencesGroup,
    source_rows: Rc<RefCell<Vec<gtk::Widget>>>,
    add_button: gtk::Button,
    rescan_button: gtk::Button,
    scan_progress: gtk::ProgressBar,
    scan_status: gtk::Label,
    appearance_row: adw::ComboRow,
}

#[derive(Clone)]
struct NavigationWidgets {
    stack: adw::ViewStack,
    library: LibraryWidgets,
    artists: BrowsePageWidgets,
    albums: BrowsePageWidgets,
    genres: BrowsePageWidgets,
    decades: BrowsePageWidgets,
    playlists: PlaylistsPageWidgets,
    settings: SettingsWidgets,
}

#[derive(Clone, Copy)]
enum TrackColumn {
    Playing,
    Title,
    Artist,
    Album,
    Action,
}

#[derive(Clone)]
struct PlaybackEnrichment {
    sender: mpsc::Sender<EnrichmentRequest>,
    generation: Rc<Cell<u64>>,
    current_track_id: Rc<RefCell<Option<String>>>,
}

#[derive(Clone)]
struct EnrichmentRequest {
    generation: u64,
    track: Track,
}

enum EnrichmentResult {
    CoverReady {
        generation: u64,
        track_id: String,
        uri: String,
    },
    LyricsReady {
        generation: u64,
        track_id: String,
        lyrics: LyricsRecord,
    },
    Status {
        generation: u64,
        track_id: String,
        message: String,
    },
}

fn spawn_playback_enrichment_worker() -> (PlaybackEnrichment, mpsc::Receiver<EnrichmentResult>) {
    let (request_sender, request_receiver) = mpsc::channel::<EnrichmentRequest>();
    let (result_sender, result_receiver) = mpsc::channel::<EnrichmentResult>();

    thread::spawn(move || {
        while let Ok(mut request) = request_receiver.recv() {
            while let Ok(newer_request) = request_receiver.try_recv() {
                request = newer_request;
            }
            process_enrichment_request(request, &result_sender);
        }
    });

    (
        PlaybackEnrichment {
            sender: request_sender,
            generation: Rc::new(Cell::new(0)),
            current_track_id: Rc::new(RefCell::new(None)),
        },
        result_receiver,
    )
}

fn process_enrichment_request(request: EnrichmentRequest, sender: &mpsc::Sender<EnrichmentResult>) {
    let generation = request.generation;
    let track = request.track;
    let track_id = track.id.clone();

    match resolve_cover_art(&track) {
        Ok(Some(uri)) => {
            let _ = sender.send(EnrichmentResult::CoverReady {
                generation,
                track_id: track_id.clone(),
                uri,
            });
        }
        Ok(None) => {
            let _ = sender.send(EnrichmentResult::Status {
                generation,
                track_id: track_id.clone(),
                message: "No cover art found yet.".to_string(),
            });
        }
        Err(error) => {
            let _ = sender.send(EnrichmentResult::Status {
                generation,
                track_id: track_id.clone(),
                message: format!("Cover lookup failed: {error}"),
            });
        }
    }

    match resolve_lyrics(&track) {
        Ok(Some(lyrics)) => {
            let _ = sender.send(EnrichmentResult::LyricsReady {
                generation,
                track_id,
                lyrics,
            });
        }
        Ok(None) => {
            let _ = sender.send(EnrichmentResult::Status {
                generation,
                track_id,
                message: "No lyrics found.".to_string(),
            });
        }
        Err(error) => {
            let _ = sender.send(EnrichmentResult::Status {
                generation,
                track_id,
                message: format!("Lyrics lookup failed: {error}"),
            });
        }
    }
}

fn install_app_css() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        "
        .gmusic-app {
            transition: background 180ms ease-out, color 180ms ease-out;
        }

        .gmusic-content {
            background: var(--window-bg-color);
        }

        .gmusic-now-playing {
            border-radius: 20px;
            border: 1px solid color-mix(in srgb, var(--accent-color) 24%, transparent);
            background: linear-gradient(135deg, color-mix(in srgb, var(--accent-bg-color) 14%, var(--card-bg-color)), var(--card-bg-color) 62%);
        }

        .gmusic-cover {
            border-radius: 16px;
            background: color-mix(in srgb, var(--accent-bg-color) 14%, transparent);
            color: var(--accent-color);
        }

        .gmusic-visualizer {
            min-width: 224px;
            min-height: 224px;
            padding: 20px;
        }

        .gmusic-bottom-bar {
            border-top: 1px solid var(--border-color);
            background: var(--window-bg-color);
        }

        .gmusic-toolbar {
            background: var(--window-bg-color);
        }

        .gmusic-summary {
            padding: 2px 4px;
            color: var(--dim-label-color);
        }

        .gmusic-track-cell {
            padding: 9px 12px;
        }

        .gmusic-track-list {
            background: var(--card-bg-color);
            border: 1px solid color-mix(in srgb, var(--border-color) 72%, transparent);
            border-radius: 18px;
        }

        .gmusic-track-list columnview header {
            background: color-mix(in srgb, var(--card-bg-color) 82%, var(--window-bg-color));
            color: var(--dim-label-color);
            font-weight: 500;
        }

        .gmusic-track-list columnview header label {
            color: inherit;
        }

        .gmusic-track-list listview row {
            border-bottom: 1px solid color-mix(in srgb, var(--border-color) 34%, transparent);
            transition: background 160ms ease-out;
        }

        .gmusic-track-list listview row:hover {
            background: color-mix(in srgb, var(--accent-bg-color) 6%, transparent);
        }

        .gmusic-track-cell.playing {
            color: var(--accent-color);
            font-weight: 600;
        }

        .gmusic-playing-dot {
            color: var(--accent-color);
        }

        .gmusic-transport {
            min-width: 42px;
            min-height: 36px;
        }

        .gmusic-transport-secondary {
            min-width: 34px;
            min-height: 32px;
        }

        .gmusic-seek-scale {
            min-width: 280px;
        }

        .gmusic-karaoke-line {
            font-weight: 700;
            font-size: 1.16em;
            color: var(--accent-color);
            transition: opacity 220ms ease-out, color 220ms ease-out;
        }

        .gmusic-theme-light {
            background: #f4f1eb;
            color: #241f18;
        }

        .gmusic-theme-light .gmusic-content {
            background:
                linear-gradient(180deg, rgba(255, 255, 255, 0.82), rgba(247, 243, 236, 0.92)),
                var(--window-bg-color);
        }

        .gmusic-theme-light .gmusic-now-playing {
            border: 1px solid rgba(186, 165, 138, 0.34);
            box-shadow: 0 18px 40px rgba(110, 89, 64, 0.08);
            background:
                linear-gradient(135deg, rgba(255, 255, 255, 0.96), rgba(245, 239, 231, 0.98) 68%),
                var(--card-bg-color);
        }

        .gmusic-theme-light .gmusic-cover,
        .gmusic-theme-light .gmusic-visualizer {
            background: linear-gradient(180deg, rgba(255, 255, 255, 0.88), rgba(236, 228, 216, 0.9));
            box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.75);
        }

        .gmusic-theme-light .gmusic-track-list {
            background: rgba(255, 251, 246, 0.94);
            border: 1px solid rgba(181, 165, 146, 0.26);
            box-shadow: 0 12px 28px rgba(110, 89, 64, 0.05);
        }

        .gmusic-theme-light .gmusic-track-list columnview header {
            background: rgba(244, 237, 228, 0.9);
            color: rgba(97, 84, 69, 0.88);
        }

        .gmusic-theme-light .gmusic-track-list listview row {
            border-bottom: 1px solid rgba(178, 161, 143, 0.2);
        }

        .gmusic-theme-light .gmusic-track-list listview row:hover {
            background: rgba(222, 210, 196, 0.22);
        }

        .gmusic-theme-light .gmusic-bottom-bar {
            border-top: 1px solid rgba(174, 156, 136, 0.24);
            background: rgba(251, 247, 241, 0.94);
        }

        .gmusic-theme-dark {
            background: #15171b;
            color: #f3f4f6;
        }

        .gmusic-theme-dark .gmusic-content {
            background:
                radial-gradient(circle at top, rgba(43, 52, 67, 0.34), transparent 48%),
                linear-gradient(180deg, rgba(21, 23, 27, 0.96), rgba(17, 19, 22, 0.98)),
                var(--window-bg-color);
        }

        .gmusic-theme-dark .gmusic-now-playing {
            border: 1px solid rgba(92, 118, 162, 0.34);
            box-shadow: 0 22px 54px rgba(0, 0, 0, 0.36);
            background:
                linear-gradient(145deg, rgba(39, 47, 62, 0.96), rgba(22, 25, 31, 0.98) 62%),
                var(--card-bg-color);
        }

        .gmusic-theme-dark .gmusic-now-playing label {
            color: #eff3f8;
        }

        .gmusic-theme-dark .gmusic-now-playing .dim-label,
        .gmusic-theme-dark .gmusic-now-playing .title-4 {
            color: rgba(201, 210, 223, 0.82);
        }

        .gmusic-theme-dark .gmusic-now-playing togglebutton {
            color: rgba(225, 232, 242, 0.92);
            background: rgba(53, 62, 78, 0.52);
            border: 1px solid rgba(105, 120, 145, 0.28);
        }

        .gmusic-theme-dark .gmusic-now-playing togglebutton:checked {
            background: color-mix(in srgb, var(--accent-bg-color) 80%, rgba(37, 44, 55, 0.92));
            color: #ffffff;
        }

        .gmusic-theme-dark .gmusic-cover,
        .gmusic-theme-dark .gmusic-visualizer {
            background: linear-gradient(180deg, rgba(34, 40, 49, 0.98), rgba(20, 23, 29, 0.98));
            box-shadow: inset 0 1px 0 rgba(114, 142, 182, 0.18);
        }

        .gmusic-theme-dark .gmusic-track-list {
            background: rgba(25, 28, 33, 0.96);
            border: 1px solid rgba(92, 104, 121, 0.38);
            box-shadow: 0 18px 42px rgba(0, 0, 0, 0.32);
        }

        .gmusic-theme-dark .gmusic-track-list scrolledwindow,
        .gmusic-theme-dark .gmusic-track-list viewport,
        .gmusic-theme-dark .gmusic-track-list columnview,
        .gmusic-theme-dark .gmusic-track-list listview {
            background: rgba(25, 28, 33, 0.96);
            color: #eef2f7;
        }

        .gmusic-theme-dark .gmusic-track-list .gmusic-track-cell {
            color: rgba(231, 237, 245, 0.94);
        }

        .gmusic-theme-dark .gmusic-track-list .gmusic-track-cell.dim-label {
            color: rgba(188, 198, 212, 0.82);
        }

        .gmusic-theme-dark .gmusic-track-list .gmusic-track-cell.playing,
        .gmusic-theme-dark .gmusic-track-list .gmusic-playing-dot {
            color: #82b1ff;
        }

        .gmusic-theme-dark .gmusic-track-list columnview header {
            background: rgba(34, 38, 45, 0.96);
            color: rgba(205, 212, 221, 0.88);
        }

        .gmusic-theme-dark .gmusic-track-list columnview header label {
            color: rgba(205, 212, 221, 0.88);
        }

        .gmusic-theme-dark .gmusic-track-list listview row {
            border-bottom: 1px solid rgba(103, 114, 129, 0.28);
        }

        .gmusic-theme-dark .gmusic-track-list listview row:hover {
            background: rgba(70, 88, 118, 0.2);
        }

        .gmusic-theme-dark .gmusic-track-list scrollbar {
            background: transparent;
        }

        .gmusic-theme-dark .gmusic-track-list scrollbar slider {
            background: rgba(105, 118, 136, 0.72);
            min-width: 10px;
            min-height: 10px;
            border-radius: 999px;
        }

        .gmusic-theme-dark entry,
        .gmusic-theme-dark searchentry,
        .gmusic-theme-dark searchbar entry,
        .gmusic-theme-dark .gmusic-content entry,
        .gmusic-theme-dark .gmusic-content searchentry {
            color: rgba(232, 237, 245, 0.96);
            caret-color: rgba(232, 237, 245, 0.96);
            background: rgba(28, 32, 38, 0.96);
            border: 1px solid rgba(89, 101, 119, 0.4);
        }

        .gmusic-theme-dark entry image,
        .gmusic-theme-dark searchentry image {
            color: rgba(187, 197, 212, 0.82);
        }

        .gmusic-theme-dark .boxed-list,
        .gmusic-theme-dark .boxed-list box,
        .gmusic-theme-dark .boxed-list row,
        .gmusic-theme-dark .boxed-list listbox,
        .gmusic-theme-dark .boxed-list listboxrow,
        .gmusic-theme-dark .boxed-list .card {
            background: rgba(25, 28, 33, 0.96);
            color: rgba(231, 237, 245, 0.94);
        }

        .gmusic-theme-dark .boxed-list row label,
        .gmusic-theme-dark .boxed-list row .dim-label,
        .gmusic-theme-dark .boxed-list row .title,
        .gmusic-theme-dark .boxed-list row .subtitle {
            color: rgba(231, 237, 245, 0.94);
        }

        .gmusic-theme-dark .boxed-list row .dim-label,
        .gmusic-theme-dark .boxed-list row label.dim-label {
            color: rgba(188, 198, 212, 0.82);
        }

        .gmusic-theme-dark .boxed-list row {
            border-color: rgba(103, 114, 129, 0.28);
        }

        .gmusic-theme-dark .gmusic-bottom-bar {
            border-top: 1px solid rgba(97, 111, 133, 0.36);
            background: rgba(16, 18, 22, 0.98);
        }

        .gmusic-theme-dark .gmusic-toolbar,
        .gmusic-theme-dark toolbarview,
        .gmusic-theme-dark toolbarview > * {
            background: rgba(16, 18, 22, 0.98);
        }

        .gmusic-theme-dark .gmusic-bottom-bar,
        .gmusic-theme-dark .gmusic-bottom-bar box,
        .gmusic-theme-dark .gmusic-bottom-bar centerbox {
            color: rgba(219, 226, 236, 0.92);
            background: rgba(16, 18, 22, 0.98);
        }

        .gmusic-theme-dark .gmusic-bottom-bar button {
            color: rgba(232, 238, 246, 0.96);
            background: rgba(39, 45, 54, 0.88);
            border: 1px solid rgba(94, 106, 123, 0.32);
        }

        .gmusic-theme-dark .gmusic-bottom-bar button.suggested-action {
            background: color-mix(in srgb, var(--accent-bg-color) 82%, rgba(41, 49, 62, 0.96));
            color: #ffffff;
        }

        .gmusic-theme-dark .gmusic-bottom-bar scale {
            color: rgba(219, 226, 236, 0.92);
            background: transparent;
        }

        .gmusic-theme-dark .gmusic-bottom-bar scale trough {
            background: rgba(61, 71, 86, 0.78);
            min-height: 6px;
            border-radius: 999px;
        }

        .gmusic-theme-dark .gmusic-bottom-bar scale highlight {
            background: color-mix(in srgb, var(--accent-bg-color) 78%, rgba(96, 142, 218, 0.92));
            border-radius: 999px;
        }

        .gmusic-theme-dark .gmusic-bottom-bar scale slider {
            background: rgba(229, 235, 243, 0.96);
            border: 2px solid rgba(20, 22, 26, 0.82);
        }

        .gmusic-theme-dark .gmusic-bottom-bar .dim-label,
        .gmusic-theme-dark .gmusic-bottom-bar .numeric {
            color: rgba(187, 197, 212, 0.8);
        }

        .gmusic-theme-dark .gmusic-bottom-bar label {
            color: rgba(219, 226, 236, 0.92);
        }
        ",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

impl TrackListView {
    fn new(
        repository: Rc<RefCell<CatalogRepository>>,
        player: Rc<GstPlayer>,
        playback_state: Rc<RefCell<PlaybackUiState>>,
        track_collection: Rc<RefCell<TrackCollection>>,
        now_playing: NowPlayingWidgets,
        status: gtk::Label,
        refresh_views: UiCallback,
        reload_tracks: UiCallback,
    ) -> Self {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::SingleSelection::new(Some(store.clone()));
        selection.set_autoselect(false);
        selection.set_can_unselect(true);
        let view = gtk::ColumnView::new(Some(selection));
        view.set_vexpand(true);
        view.set_hexpand(true);
        view.set_show_row_separators(true);
        view.set_show_column_separators(false);
        view.set_single_click_activate(true);
        view.add_css_class("gmusic-track-list-view");

        append_track_column(&view, "", TrackColumn::Playing, 44, false, None);
        append_track_column(&view, "Title", TrackColumn::Title, 320, true, None);
        append_track_column(&view, "Artist", TrackColumn::Artist, 220, true, None);
        append_track_column(&view, "Album", TrackColumn::Album, 250, true, None);
        append_track_column(
            &view,
            "",
            TrackColumn::Action,
            72,
            false,
            Some(TrackActionContext {
                status: status.clone(),
                repository: Rc::clone(&repository),
                track_collection: Rc::clone(&track_collection),
                refresh_views: refresh_views.clone(),
                reload_tracks: reload_tracks.clone(),
            }),
        );
        {
            let player = Rc::clone(&player);
            let playback_state = Rc::clone(&playback_state);
            let now_playing = now_playing.clone();
            let status = status.clone();
            view.connect_activate(move |_, position| {
                let queue = Rc::clone(&playback_state.borrow().queue);
                play_track_at(
                    queue,
                    position as usize,
                    Rc::clone(&player),
                    Rc::clone(&playback_state),
                    now_playing.clone(),
                    status.clone(),
                );
            });
        }

        let empty_label = gtk::Label::builder()
            .label("Loading catalog...")
            .wrap(true)
            .xalign(0.0)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .css_classes(["dim-label"])
            .build();
        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        let scroll = gtk::ScrolledWindow::builder()
            .child(&view)
            .hexpand(true)
            .vexpand(true)
            .min_content_height(320)
            .build();
        let frame = gtk::Frame::builder()
            .css_classes(["gmusic-track-list"])
            .child(&scroll)
            .build();
        stack.add_named(&empty_label, Some("empty"));
        stack.add_named(&frame, Some("tracks"));
        stack.set_visible_child_name("empty");

        playback_state.borrow_mut().track_store = Some(store.clone());

        Self {
            store,
            stack,
            empty_label,
        }
    }

    fn set_empty_message(&self, message: &str) {
        self.store.remove_all();
        self.empty_label.set_label(message);
        self.stack.set_visible_child_name("empty");
    }

    fn set_tracks(&self, rows: Vec<TrackRowData>) {
        self.store.remove_all();
        for row in rows {
            self.store.append(&glib::BoxedAnyObject::new(row));
        }
        self.stack.set_visible_child_name("tracks");
    }
}

#[derive(Clone)]
struct TrackActionContext {
    status: gtk::Label,
    repository: Rc<RefCell<CatalogRepository>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    refresh_views: UiCallback,
    reload_tracks: UiCallback,
}

fn append_track_column(
    view: &gtk::ColumnView,
    title: &str,
    column: TrackColumn,
    fixed_width: i32,
    expand: bool,
    action_context: Option<TrackActionContext>,
) {
    let factory = track_column_factory(column, action_context);
    let view_column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    view_column.set_resizable(true);
    view_column.set_fixed_width(fixed_width);
    view_column.set_expand(expand);
    view.append_column(&view_column);
}

fn track_column_factory(
    column: TrackColumn,
    action_context: Option<TrackActionContext>,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_bind(move |_, item| {
        let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = list_item.item().and_then(track_row_data_from_object) else {
            return;
        };

        match column {
            TrackColumn::Playing => {
                let label = gtk::Label::builder()
                    .label(if row.is_current { "●" } else { "" })
                    .halign(Align::Center)
                    .css_classes(["gmusic-track-cell", "gmusic-playing-dot"])
                    .build();
                apply_playing_class(&label, row.is_current);
                list_item.set_child(Some(&label));
            }
            TrackColumn::Title => {
                let label = gtk::Label::builder()
                    .label(&row.track.title)
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .css_classes(["gmusic-track-cell"])
                    .build();
                if row.is_current {
                    label.add_css_class("heading");
                }
                apply_playing_class(&label, row.is_current);
                list_item.set_child(Some(&label));
            }
            TrackColumn::Artist => {
                let label = metadata_cell(
                    row.track.artist.as_deref().unwrap_or("Unknown Artist"),
                    row.is_current,
                );
                list_item.set_child(Some(&label));
            }
            TrackColumn::Album => {
                let label = metadata_cell(
                    row.track.album.as_deref().unwrap_or("Unknown Album"),
                    row.is_current,
                );
                list_item.set_child(Some(&label));
            }
            TrackColumn::Action => {
                let Some(context) = action_context.clone() else {
                    return;
                };
                let menu_button = gtk::MenuButton::builder()
                    .icon_name("view-more-symbolic")
                    .tooltip_text("Track actions")
                    .css_classes(["flat", "circular"])
                    .build();
                menu_button.set_popover(Some(&build_track_actions_popover(
                    row.clone(),
                    context.clone(),
                )));
                let holder = gtk::Box::builder()
                    .halign(Align::Center)
                    .margin_end(10)
                    .css_classes(["gmusic-track-cell"])
                    .build();
                apply_playing_class(&holder, row.is_current);
                holder.append(&menu_button);
                list_item.set_child(Some(&holder));
            }
        }
    });
    factory
}

fn metadata_cell(text: &str, is_current: bool) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["gmusic-track-cell", "dim-label"])
        .build();
    apply_playing_class(&label, is_current);
    label
}

fn apply_playing_class(widget: &impl IsA<gtk::Widget>, is_current: bool) {
    if is_current {
        widget.add_css_class("playing");
    } else {
        widget.remove_css_class("playing");
    }
}

fn track_row_data_from_object(object: glib::Object) -> Option<TrackRowData> {
    object
        .downcast::<glib::BoxedAnyObject>()
        .ok()
        .map(|boxed| boxed.borrow::<TrackRowData>().clone())
}

fn invoke_callback(callback: &UiCallback) {
    if let Some(callback) = callback.borrow().as_ref() {
        callback();
    }
}

fn build_track_actions_popover(row: TrackRowData, context: TrackActionContext) -> gtk::Popover {
    let popover = gtk::Popover::new();
    let container = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(6)
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(8)
        .margin_end(8)
        .build();

    let playlists = context
        .repository
        .borrow()
        .list_playlists()
        .unwrap_or_default();
    if playlists.is_empty() {
        container.append(
            &gtk::Label::builder()
                .label("Create a playlist to save tracks.")
                .wrap(true)
                .xalign(0.0)
                .css_classes(["dim-label"])
                .build(),
        );
    } else {
        for playlist in playlists {
            let button = gtk::Button::builder()
                .label(&format!("Add to {}", playlist.name))
                .halign(Align::Fill)
                .css_classes(["flat"])
                .build();
            let repository = Rc::clone(&context.repository);
            let refresh_views = context.refresh_views.clone();
            let status = context.status.clone();
            let playlist_id = playlist.id.clone();
            let playlist_name = playlist.name.clone();
            let track_id = row.track.id.clone();
            button.connect_clicked(move |_| {
                match repository
                    .borrow()
                    .add_track_to_playlist(&playlist_id, &track_id)
                {
                    Ok(()) => {
                        status.set_label(&format!("Added track to playlist \"{playlist_name}\"."));
                        invoke_callback(&refresh_views);
                    }
                    Err(error) => {
                        status.set_label(&format!("Could not update playlist: {error}"));
                    }
                }
            });
            container.append(&button);
        }
    }

    if let TrackCollection::Playlist { id, name } = &*context.track_collection.borrow() {
        let remove = gtk::Button::builder()
            .label("Remove from playlist")
            .halign(Align::Fill)
            .css_classes(["flat"])
            .build();
        let repository = Rc::clone(&context.repository);
        let reload_tracks = context.reload_tracks.clone();
        let refresh_views = context.refresh_views.clone();
        let status = context.status.clone();
        let playlist_id = id.clone();
        let playlist_name = name.clone();
        let track_id = row.track.id.clone();
        remove.connect_clicked(move |_| {
            match repository
                .borrow()
                .remove_track_from_playlist(&playlist_id, &track_id)
            {
                Ok(()) => {
                    status.set_label(&format!("Removed track from playlist \"{playlist_name}\"."));
                    invoke_callback(&reload_tracks);
                    invoke_callback(&refresh_views);
                }
                Err(error) => {
                    status.set_label(&format!("Could not update playlist: {error}"));
                }
            }
        });
        container.append(
            &gtk::Separator::builder()
                .orientation(Orientation::Horizontal)
                .build(),
        );
        container.append(&remove);
    }

    popover.set_child(Some(&container));
    popover
}

fn build_content(
    window: &adw::ApplicationWindow,
    repository: Rc<RefCell<CatalogRepository>>,
    player: Rc<GstPlayer>,
    player_events: mpsc::Receiver<PlaybackEvent>,
    ui_preferences: Rc<RefCell<UiPreferences>>,
    empty_catalog: bool,
) -> anyhow::Result<gtk::Box> {
    let root = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(0)
        .css_classes(["gmusic-app"])
        .build();
    apply_theme_preference(
        Some(root.upcast_ref()),
        ui_preferences.borrow().theme_preference,
    );
    connect_system_theme_updates(root.upcast_ref(), Rc::clone(&ui_preferences));

    let status = gtk::Label::builder().label("").visible(false).build();

    let render_generation = Rc::new(Cell::new(0_u64));
    let search_text = Rc::new(RefCell::new(String::new()));
    let track_collection = Rc::new(RefCell::new(TrackCollection::Catalog(BrowseFilter::All)));
    let playback_state = Rc::new(RefCell::new(PlaybackUiState::default()));
    let (enrichment, enrichment_receiver) = spawn_playback_enrichment_worker();
    let refresh_views: UiCallback = Rc::new(RefCell::new(None));
    let reload_tracks: UiCallback = Rc::new(RefCell::new(None));

    let now_playing = NowPlayingWidgets::new(enrichment);
    start_enrichment_result_poller(enrichment_receiver, now_playing.clone());
    start_player_event_poller(
        player_events,
        Rc::clone(&player),
        Rc::clone(&playback_state),
        now_playing.clone(),
        status.clone(),
    );
    let track_list = TrackListView::new(
        Rc::clone(&repository),
        Rc::clone(&player),
        Rc::clone(&playback_state),
        Rc::clone(&track_collection),
        now_playing.clone(),
        status.clone(),
        refresh_views.clone(),
        reload_tracks.clone(),
    );

    let navigation = build_navigation_widgets(
        window,
        Rc::clone(&repository),
        Rc::clone(&player),
        now_playing.clone(),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
        Rc::clone(&ui_preferences),
    );
    {
        let page = navigation.artists.clone();
        let search_entry = page.search_entry.clone();
        let navigation_stack = navigation.stack.clone();
        let repository = Rc::clone(&repository);
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        search_entry.connect_search_changed(move |_| {
            render_browse_page(
                &navigation_stack,
                &page,
                Rc::clone(&repository),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
                "library",
            );
        });
    }
    {
        let page = navigation.albums.clone();
        let search_entry = page.search_entry.clone();
        let navigation_stack = navigation.stack.clone();
        let repository = Rc::clone(&repository);
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        search_entry.connect_search_changed(move |_| {
            render_browse_page(
                &navigation_stack,
                &page,
                Rc::clone(&repository),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
                "library",
            );
        });
    }
    let header = build_header(
        navigation.stack.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&repository),
        track_list.clone(),
        Rc::clone(&playback_state),
        status.clone(),
    );
    {
        let repository = Rc::clone(&repository);
        let navigation_stack = navigation.stack.clone();
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        let header_search = header.search_entry.clone();
        let reset_button = navigation.library.reset_button.clone();
        reset_button.connect_clicked(move |_| {
            *track_collection.borrow_mut() = TrackCollection::Catalog(BrowseFilter::All);
            search_text.borrow_mut().clear();
            header_search.set_text("");
            navigation_stack.set_visible_child_name("library");
            status.set_label("Showing all tracks.");
            load_tracks_async(
                Rc::clone(&repository),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
            );
        });
    }

    let toolbar = adw::ToolbarView::new();
    toolbar.set_hexpand(true);
    toolbar.set_vexpand(true);
    toolbar.add_css_class("gmusic-toolbar");
    toolbar.add_top_bar(&header.header);
    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&navigation.stack));
    {
        let toast_overlay = toast_overlay.clone();
        status.connect_label_notify(move |label| {
            let text = label.text();
            if text.is_empty() {
                return;
            }
            let toast = adw::Toast::new(text.as_str());
            toast.set_timeout(3);
            toast_overlay.add_toast(toast);
        });
    }
    toolbar.set_content(Some(&toast_overlay));
    toolbar.add_bottom_bar(&mini_player_bar(
        Rc::clone(&player),
        Rc::clone(&playback_state),
        now_playing.clone(),
        status.clone(),
    ));

    root.append(&toolbar);

    {
        let window = window.clone();
        let repository = Rc::clone(&repository);
        let navigation = navigation.clone();
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        let ui_preferences = Rc::clone(&ui_preferences);
        let refresh_views_handle = refresh_views.clone();
        *refresh_views.borrow_mut() = Some(Box::new(move || {
            refresh_navigation_views(
                &window,
                Rc::clone(&repository),
                navigation.clone(),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
                Rc::clone(&ui_preferences),
                refresh_views_handle.clone(),
            );
        }));
    }

    {
        let repository = Rc::clone(&repository);
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        let navigation_stack = navigation.stack.clone();
        *reload_tracks.borrow_mut() = Some(Box::new(move || {
            navigation_stack.set_visible_child_name("library");
            load_tracks_async(
                Rc::clone(&repository),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
            );
        }));
    }

    refresh_navigation_views(
        window,
        Rc::clone(&repository),
        navigation.clone(),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
        Rc::clone(&ui_preferences),
        refresh_views.clone(),
    );

    {
        let window = window.clone();
        let repository = Rc::clone(&repository);
        let player = Rc::clone(&player);
        let navigation = navigation.clone();
        let add_button = navigation.settings.add_button.clone();
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        add_button.connect_clicked(move |_| {
            choose_and_scan_folder(
                &window,
                Rc::clone(&repository),
                Rc::clone(&player),
                navigation.clone(),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
            );
        });
    }

    {
        let repository = Rc::clone(&repository);
        let player = Rc::clone(&player);
        let navigation = navigation.clone();
        let rescan_button = navigation.settings.rescan_button.clone();
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        rescan_button.connect_clicked(move |_| {
            start_rescan_job(
                Rc::clone(&repository),
                Rc::clone(&player),
                navigation.clone(),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
            );
        });
    }

    {
        let repository = Rc::clone(&repository);
        let appearance_row = navigation.settings.appearance_row.clone();
        let ui_preferences = Rc::clone(&ui_preferences);
        let root = root.clone();
        appearance_row.connect_selected_notify(move |row| {
            let theme_preference = theme_preference_from_index(row.selected());
            apply_theme_preference(Some(root.upcast_ref()), theme_preference);
            ui_preferences.borrow_mut().theme_preference = theme_preference;
            if let Err(error) = save_ui_preferences(
                repository
                    .borrow()
                    .paths()
                    .data_dir
                    .join(UI_PREFERENCES_FILE),
                &ui_preferences.borrow(),
            ) {
                eprintln!("failed to save UI preferences: {error}");
            }
        });
    }

    {
        let window = window.clone();
        let repository = Rc::clone(&repository);
        let status = status.clone();
        let refresh_views = refresh_views.clone();
        navigation.playlists.new_button.connect_clicked(move |_| {
            prompt_for_playlist_name(&window, "New Playlist", "Create", None, {
                let repository = Rc::clone(&repository);
                let status = status.clone();
                let refresh_views = refresh_views.clone();
                move |name| match repository.borrow().create_playlist(&name) {
                    Ok(_) => {
                        status.set_label("Playlist created.");
                        invoke_callback(&refresh_views);
                    }
                    Err(error) => status.set_label(&format!("Could not create playlist: {error}")),
                }
            });
        });
    }

    load_tracks_async(
        Rc::clone(&repository),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
    );

    if empty_catalog {
        auto_import_music_dir(
            &repository,
            &navigation,
            &track_list,
            &render_generation,
            &search_text,
            &track_collection,
            &playback_state,
            &player,
            &status,
            Some(now_playing),
        );
    }

    Ok(root)
}

struct HeaderControls {
    header: adw::HeaderBar,
    search_entry: gtk::SearchEntry,
}

fn build_header(
    view_stack: adw::ViewStack,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    repository: Rc<RefCell<CatalogRepository>>,
    track_list: TrackListView,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
) -> HeaderControls {
    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text("Search tracks")
        .width_request(260)
        .build();

    {
        let repository = Rc::clone(&repository);
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        let view_stack = view_stack.clone();
        let debounce_generation = Rc::new(Cell::new(0_u64));
        search_entry.connect_search_changed(move |entry| {
            let query = entry.text().to_string();
            *search_text.borrow_mut() = query;
            let debounce = debounce_generation.get().wrapping_add(1);
            debounce_generation.set(debounce);
            status.set_label("Searching...");
            view_stack.set_visible_child_name("library");

            let repository = Rc::clone(&repository);
            let track_list = track_list.clone();
            let render_generation = Rc::clone(&render_generation);
            let search_text = Rc::clone(&search_text);
            let track_collection = Rc::clone(&track_collection);
            let playback_state = Rc::clone(&playback_state);
            let status = status.clone();
            let debounce_generation = Rc::clone(&debounce_generation);
            glib::timeout_add_local(Duration::from_millis(250), move || {
                if debounce_generation.get() != debounce {
                    return glib::ControlFlow::Break;
                }

                load_tracks_async(
                    Rc::clone(&repository),
                    track_list.clone(),
                    Rc::clone(&render_generation),
                    Rc::clone(&search_text),
                    Rc::clone(&track_collection),
                    Rc::clone(&playback_state),
                    status.clone(),
                );
                glib::ControlFlow::Break
            });
        });
    }

    let title = adw::ViewSwitcherTitle::builder().stack(&view_stack).build();
    let header = adw::HeaderBar::builder().title_widget(&title).build();
    header.pack_start(&search_entry);
    HeaderControls {
        header,
        search_entry,
    }
}

fn build_navigation_widgets(
    _window: &adw::ApplicationWindow,
    _repository: Rc<RefCell<CatalogRepository>>,
    _player: Rc<GstPlayer>,
    now_playing: NowPlayingWidgets,
    track_list: TrackListView,
    _render_generation: Rc<Cell<u64>>,
    _search_text: Rc<RefCell<String>>,
    _track_collection: Rc<RefCell<TrackCollection>>,
    _playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    _ui_preferences: Rc<RefCell<UiPreferences>>,
) -> NavigationWidgets {
    let stack = adw::ViewStack::builder()
        .vexpand(true)
        .hexpand(true)
        .build();
    let library = build_library_page(now_playing, track_list, status);
    let artists = build_browse_page("No artists indexed yet.", Some("Search artists"));
    let albums = build_browse_page("No albums indexed yet.", Some("Search albums"));
    let genres = build_browse_page("No genres indexed yet.", None);
    let decades = build_browse_page("No release years indexed yet.", None);
    let playlists = build_playlists_page();
    let settings = build_settings_page();

    stack.add_titled_with_icon(
        &library.root,
        Some("library"),
        "Library",
        "music-note-single-symbolic",
    );
    stack.add_titled_with_icon(
        &artists.root,
        Some("artists"),
        "Artists",
        "avatar-default-symbolic",
    );
    stack.add_titled_with_icon(
        &albums.root,
        Some("albums"),
        "Albums",
        "media-optical-symbolic",
    );
    stack.add_titled_with_icon(&genres.root, Some("genres"), "Genres", "tag-symbolic");
    stack.add_titled_with_icon(
        &decades.root,
        Some("decades"),
        "Decades",
        "x-office-calendar-symbolic",
    );
    stack.add_titled_with_icon(
        &playlists.root,
        Some("playlists"),
        "Playlists",
        "view-list-symbolic",
    );
    stack.add_titled_with_icon(
        &settings.root,
        Some("settings"),
        "Settings",
        "emblem-system-symbolic",
    );

    NavigationWidgets {
        stack,
        library,
        artists,
        albums,
        genres,
        decades,
        playlists,
        settings,
    }
}

fn build_library_page(
    now_playing: NowPlayingWidgets,
    track_list: TrackListView,
    _status: gtk::Label,
) -> LibraryWidgets {
    let root = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(16)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(20)
        .margin_end(20)
        .hexpand(true)
        .vexpand(true)
        .css_classes(["gmusic-content"])
        .build();
    let reset_button = gtk::Button::builder()
        .label("All Tracks")
        .halign(Align::Start)
        .css_classes(["flat"])
        .tooltip_text("Return to the full library")
        .visible(false)
        .build();

    root.append(&now_playing_card(&now_playing));
    root.append(&reset_button);
    root.append(&track_list.stack);

    LibraryWidgets { root, reset_button }
}

fn build_browse_page(description: &str, search_placeholder: Option<&str>) -> BrowsePageWidgets {
    let root = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(20)
        .margin_end(20)
        .hexpand(true)
        .vexpand(true)
        .css_classes(["gmusic-content"])
        .build();
    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text(search_placeholder.unwrap_or(""))
        .visible(search_placeholder.is_some())
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .vexpand(true)
        .build();
    let scroll = gtk::ScrolledWindow::builder()
        .child(&list)
        .hexpand(true)
        .vexpand(true)
        .min_content_height(320)
        .build();
    let empty = adw::StatusPage::builder()
        .title("Nothing to browse yet")
        .description(description)
        .icon_name("music-note-single-symbolic")
        .build();
    let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
    stack.add_named(&scroll, Some("list"));
    stack.add_named(&empty, Some("empty"));
    stack.set_visible_child_name("empty");
    root.append(&search_entry);
    root.append(&stack);
    let items = Rc::new(RefCell::new(Vec::new()));
    BrowsePageWidgets {
        root,
        stack,
        list,
        empty,
        search_entry,
        items,
        empty_message: Rc::new(description.to_string()),
    }
}

fn build_playlists_page() -> PlaylistsPageWidgets {
    let root = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(20)
        .margin_end(20)
        .hexpand(true)
        .vexpand(true)
        .css_classes(["gmusic-content"])
        .build();
    let toolbar = gtk::Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(8)
        .build();
    let title = gtk::Label::builder()
        .label("Playlists")
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["title-2"])
        .build();
    let new_button = gtk::Button::builder()
        .label("New Playlist")
        .css_classes(["suggested-action"])
        .build();
    toolbar.append(&title);
    toolbar.append(&new_button);
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .vexpand(true)
        .build();
    let scroll = gtk::ScrolledWindow::builder()
        .child(&list)
        .hexpand(true)
        .vexpand(true)
        .min_content_height(320)
        .build();
    let empty = adw::StatusPage::builder()
        .title("No playlists yet")
        .description("Create a playlist to start organizing your library.")
        .icon_name("view-list-symbolic")
        .build();
    let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
    stack.add_named(&scroll, Some("list"));
    stack.add_named(&empty, Some("empty"));
    stack.set_visible_child_name("empty");
    root.append(&toolbar);
    root.append(&stack);
    PlaylistsPageWidgets {
        root,
        stack,
        list,
        empty,
        new_button,
    }
}

fn build_settings_page() -> SettingsWidgets {
    let root = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(16)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(20)
        .margin_end(20)
        .hexpand(true)
        .vexpand(true)
        .css_classes(["gmusic-content"])
        .build();
    let controls = gtk::Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(8)
        .build();
    let add_button = gtk::Button::builder()
        .label("Add Folder")
        .tooltip_text("Add a local music folder or mounted SMB/NAS share")
        .build();
    let rescan_button = gtk::Button::builder()
        .label("Rescan")
        .tooltip_text("Rescan all persisted folder sources")
        .build();
    controls.append(&add_button);
    controls.append(&rescan_button);

    let scan_status = gtk::Label::builder()
        .label("Manage local folders and mounted network shares here.")
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build();
    let scan_progress = gtk::ProgressBar::builder()
        .show_text(true)
        .text("Scanning library...")
        .visible(false)
        .build();
    let page = adw::PreferencesPage::new();
    let sources_group = adw::PreferencesGroup::builder()
        .title("Sources")
        .description("Music folders and mounted network shares in the persistent catalog.")
        .build();
    let system_group = adw::PreferencesGroup::builder().title("Playback").build();
    let engine_row = adw::ActionRow::builder()
        .title("Playback engine")
        .subtitle("GStreamer")
        .build();
    system_group.add(&engine_row);
    let appearance_model = gtk::StringList::new(&["System", "Light", "Dark"]);
    let appearance_row = adw::ComboRow::builder()
        .title("Appearance")
        .subtitle("Follow GNOME by default, or force a light or dark theme.")
        .model(&appearance_model)
        .build();
    system_group.add(&appearance_row);
    let source_rows = Rc::new(RefCell::new(Vec::new()));
    page.add(&sources_group);
    page.add(&system_group);

    root.append(&controls);
    root.append(&scan_status);
    root.append(&scan_progress);
    root.append(&page);

    SettingsWidgets {
        root,
        sources_group,
        source_rows,
        add_button,
        rescan_button,
        scan_progress,
        scan_status,
        appearance_row,
    }
}

fn refresh_navigation_views(
    window: &adw::ApplicationWindow,
    repository: Rc<RefCell<CatalogRepository>>,
    navigation: NavigationWidgets,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    ui_preferences: Rc<RefCell<UiPreferences>>,
    refresh_views: UiCallback,
) {
    navigation.library.reset_button.set_visible(matches!(
        &*track_collection.borrow(),
        TrackCollection::Catalog(filter) if *filter != BrowseFilter::All
    ));
    refresh_browse_page(
        &navigation.stack,
        &navigation.artists,
        repository.borrow().browse_artists().unwrap_or_default(),
        Rc::clone(&repository),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
        "library",
    );
    refresh_browse_page(
        &navigation.stack,
        &navigation.albums,
        repository.borrow().browse_albums().unwrap_or_default(),
        Rc::clone(&repository),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
        "library",
    );
    refresh_browse_page(
        &navigation.stack,
        &navigation.genres,
        repository.borrow().browse_genres().unwrap_or_default(),
        Rc::clone(&repository),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
        "library",
    );
    refresh_browse_page(
        &navigation.stack,
        &navigation.decades,
        repository.borrow().browse_decades().unwrap_or_default(),
        Rc::clone(&repository),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
        "library",
    );

    refresh_playlists_page(
        window,
        Rc::clone(&repository),
        navigation.clone(),
        track_list.clone(),
        Rc::clone(&render_generation),
        Rc::clone(&search_text),
        Rc::clone(&track_collection),
        Rc::clone(&playback_state),
        status.clone(),
        refresh_views,
    );
    refresh_settings_page(
        Rc::clone(&repository),
        navigation.clone(),
        status,
        ui_preferences.borrow().theme_preference,
    );
}

fn refresh_browse_page(
    navigation_stack: &adw::ViewStack,
    page: &BrowsePageWidgets,
    items: Vec<BrowseItem>,
    repository: Rc<RefCell<CatalogRepository>>,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    destination: &str,
) {
    *page.items.borrow_mut() = items;
    render_browse_page(
        navigation_stack,
        page,
        Rc::clone(&repository),
        track_list,
        render_generation,
        search_text,
        track_collection,
        playback_state,
        status,
        destination,
    );
}

fn render_browse_page(
    navigation_stack: &adw::ViewStack,
    page: &BrowsePageWidgets,
    repository: Rc<RefCell<CatalogRepository>>,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    destination: &str,
) {
    clear_list_box(&page.list);
    let empty_message = page.empty_message.as_str();
    page.empty.set_title("Nothing to browse yet");
    page.empty.set_description(Some(empty_message));
    let destination = destination.to_string();
    let query = page.search_entry.text().to_string().to_lowercase();
    let items = page.items.borrow();
    let filtered_items = items
        .iter()
        .filter(|item| query.is_empty() || item.label.to_lowercase().contains(query.as_str()))
        .cloned()
        .collect::<Vec<_>>();

    if filtered_items.is_empty() {
        if query.is_empty() {
            page.empty.set_title("Nothing to browse yet");
            page.empty.set_description(Some(empty_message));
        } else {
            page.empty.set_title("No matches");
            page.empty.set_description(Some("Try a different search."));
        }
        page.stack.set_visible_child_name("empty");
        return;
    }

    for item in filtered_items {
        let row = adw::ActionRow::builder()
            .title(&item.label)
            .subtitle(format!("{} tracks", item.count))
            .activatable(true)
            .build();
        let suffix = gtk::Label::builder()
            .label(item.count.to_string())
            .css_classes(["dim-label"])
            .build();
        row.add_suffix(&suffix);

        let navigation_stack = navigation_stack.clone();
        let repository = Rc::clone(&repository);
        let track_list = track_list.clone();
        let render_generation = Rc::clone(&render_generation);
        let search_text = Rc::clone(&search_text);
        let track_collection = Rc::clone(&track_collection);
        let playback_state = Rc::clone(&playback_state);
        let status = status.clone();
        let filter = item.filter.clone();
        let label = item.label.clone();
        let destination = destination.clone();
        row.connect_activated(move |_| {
            select_catalog_filter(
                &navigation_stack,
                &destination,
                Rc::clone(&repository),
                track_list.clone(),
                Rc::clone(&render_generation),
                Rc::clone(&search_text),
                Rc::clone(&track_collection),
                Rc::clone(&playback_state),
                status.clone(),
                filter.clone(),
                &label,
            );
        });
        page.list.append(&row);
    }
    page.stack.set_visible_child_name("list");
}

fn refresh_playlists_page(
    window: &adw::ApplicationWindow,
    repository: Rc<RefCell<CatalogRepository>>,
    navigation: NavigationWidgets,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    refresh_views: UiCallback,
) {
    clear_list_box(&navigation.playlists.list);
    let playlists = repository.borrow().list_playlists().unwrap_or_default();
    navigation
        .playlists
        .empty
        .set_description(Some("Create a playlist to start organizing your library."));
    if playlists.is_empty() {
        navigation.playlists.stack.set_visible_child_name("empty");
    } else {
        navigation.playlists.stack.set_visible_child_name("list");
    }

    for playlist in playlists {
        let row = adw::ActionRow::builder()
            .title(&playlist.name)
            .subtitle(format!("{} tracks", playlist.track_count))
            .activatable(true)
            .build();
        let open_button = gtk::Button::builder()
            .icon_name("go-next-symbolic")
            .tooltip_text("Open playlist")
            .css_classes(["flat", "circular"])
            .build();
        {
            let navigation_stack = navigation.stack.clone();
            let repository = Rc::clone(&repository);
            let track_list = track_list.clone();
            let render_generation = Rc::clone(&render_generation);
            let search_text = Rc::clone(&search_text);
            let track_collection = Rc::clone(&track_collection);
            let playback_state = Rc::clone(&playback_state);
            let status = status.clone();
            let playlist = playlist.clone();
            let open = move || {
                select_playlist(
                    &navigation_stack,
                    Rc::clone(&repository),
                    track_list.clone(),
                    Rc::clone(&render_generation),
                    Rc::clone(&search_text),
                    Rc::clone(&track_collection),
                    Rc::clone(&playback_state),
                    status.clone(),
                    &playlist,
                );
            };
            row.connect_activated(move |_| open());
        }

        {
            let navigation_stack = navigation.stack.clone();
            let repository = Rc::clone(&repository);
            let track_list = track_list.clone();
            let render_generation = Rc::clone(&render_generation);
            let search_text = Rc::clone(&search_text);
            let track_collection = Rc::clone(&track_collection);
            let playback_state = Rc::clone(&playback_state);
            let status = status.clone();
            let playlist = playlist.clone();
            open_button.connect_clicked(move |_| {
                select_playlist(
                    &navigation_stack,
                    Rc::clone(&repository),
                    track_list.clone(),
                    Rc::clone(&render_generation),
                    Rc::clone(&search_text),
                    Rc::clone(&track_collection),
                    Rc::clone(&playback_state),
                    status.clone(),
                    &playlist,
                );
            });
        }
        row.add_suffix(&open_button);

        let rename_button = gtk::Button::builder()
            .icon_name("document-edit-symbolic")
            .tooltip_text("Rename playlist")
            .css_classes(["flat", "circular"])
            .build();
        {
            let window = window.clone();
            let repository = Rc::clone(&repository);
            let track_list = track_list.clone();
            let render_generation = Rc::clone(&render_generation);
            let search_text = Rc::clone(&search_text);
            let track_collection = Rc::clone(&track_collection);
            let playback_state = Rc::clone(&playback_state);
            let status = status.clone();
            let refresh_views = refresh_views.clone();
            let playlist = playlist.clone();
            rename_button.connect_clicked(move |_| {
                prompt_for_playlist_name(
                    &window,
                    "Rename Playlist",
                    "Save",
                    Some(&playlist.name),
                    {
                        let repository = Rc::clone(&repository);
                        let track_list = track_list.clone();
                        let render_generation = Rc::clone(&render_generation);
                        let search_text = Rc::clone(&search_text);
                        let track_collection = Rc::clone(&track_collection);
                        let playback_state = Rc::clone(&playback_state);
                        let status = status.clone();
                        let refresh_views = refresh_views.clone();
                        let playlist_id = playlist.id.clone();
                        move |name| match repository.borrow().rename_playlist(&playlist_id, &name) {
                            Ok(()) => {
                                status.set_label("Playlist renamed.");
                                invoke_callback(&refresh_views);
                                if matches!(
                                    &*track_collection.borrow(),
                                    TrackCollection::Playlist { id, .. } if id == &playlist_id
                                ) {
                                    load_tracks_async(
                                        Rc::clone(&repository),
                                        track_list.clone(),
                                        Rc::clone(&render_generation),
                                        Rc::clone(&search_text),
                                        Rc::clone(&track_collection),
                                        Rc::clone(&playback_state),
                                        status.clone(),
                                    );
                                }
                            }
                            Err(error) => {
                                status.set_label(&format!("Could not rename playlist: {error}"));
                            }
                        }
                    },
                );
            });
        }
        row.add_suffix(&rename_button);

        let delete_button = gtk::Button::builder()
            .icon_name("user-trash-symbolic")
            .tooltip_text("Delete playlist")
            .css_classes(["flat", "circular"])
            .build();
        {
            let window = window.clone();
            let repository = Rc::clone(&repository);
            let track_list = track_list.clone();
            let render_generation = Rc::clone(&render_generation);
            let search_text = Rc::clone(&search_text);
            let track_collection = Rc::clone(&track_collection);
            let playback_state = Rc::clone(&playback_state);
            let status = status.clone();
            let refresh_views = refresh_views.clone();
            let playlist = playlist.clone();
            delete_button.connect_clicked(move |_| {
                confirm_playlist_delete(&window, &playlist.name, {
                    let repository = Rc::clone(&repository);
                    let track_list = track_list.clone();
                    let render_generation = Rc::clone(&render_generation);
                    let search_text = Rc::clone(&search_text);
                    let track_collection = Rc::clone(&track_collection);
                    let playback_state = Rc::clone(&playback_state);
                    let status = status.clone();
                    let refresh_views = refresh_views.clone();
                    let playlist_id = playlist.id.clone();
                    move || match repository.borrow().delete_playlist(&playlist_id) {
                        Ok(()) => {
                            if matches!(
                                &*track_collection.borrow(),
                                TrackCollection::Playlist { id, .. } if id == &playlist_id
                            ) {
                                *track_collection.borrow_mut() =
                                    TrackCollection::Catalog(BrowseFilter::All);
                                load_tracks_async(
                                    Rc::clone(&repository),
                                    track_list.clone(),
                                    Rc::clone(&render_generation),
                                    Rc::clone(&search_text),
                                    Rc::clone(&track_collection),
                                    Rc::clone(&playback_state),
                                    status.clone(),
                                );
                            }
                            status.set_label("Playlist deleted.");
                            invoke_callback(&refresh_views);
                        }
                        Err(error) => {
                            status.set_label(&format!("Could not delete playlist: {error}"));
                        }
                    }
                });
            });
        }
        row.add_suffix(&delete_button);
        navigation.playlists.list.append(&row);
    }
}

fn refresh_settings_page(
    repository: Rc<RefCell<CatalogRepository>>,
    navigation: NavigationWidgets,
    status: gtk::Label,
    theme_preference: ThemePreference,
) {
    for row in navigation.settings.source_rows.borrow_mut().drain(..) {
        navigation.settings.sources_group.remove(&row);
    }

    let sources = repository.borrow().list_sources().unwrap_or_default();
    if sources.is_empty() {
        let row = adw::ActionRow::builder()
            .title("No sources configured")
            .subtitle("Add a local folder or mounted network share to build the library.")
            .build();
        navigation.settings.sources_group.add(&row);
        navigation
            .settings
            .source_rows
            .borrow_mut()
            .push(row.clone().upcast::<gtk::Widget>());
    } else {
        for source in sources {
            let subtitle = format!(
                "{}\nLast scan: {}",
                source.uri,
                source
                    .last_scan_at
                    .map(|value| value.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "Never".to_string())
            );
            let row = adw::ActionRow::builder()
                .title(&source.name)
                .subtitle(&subtitle)
                .build();
            let badge = gtk::Label::builder()
                .label(match source.kind {
                    SourceKind::Local => "Local",
                    SourceKind::Smb => "SMB/NAS",
                    SourceKind::Dlna => "DLNA",
                })
                .css_classes(["caption", "dim-label"])
                .build();
            row.add_suffix(&badge);
            navigation.settings.sources_group.add(&row);
            navigation
                .settings
                .source_rows
                .borrow_mut()
                .push(row.clone().upcast::<gtk::Widget>());
        }
    }
    navigation
        .settings
        .scan_status
        .set_label(status.text().as_str());
    navigation
        .settings
        .appearance_row
        .set_selected(theme_preference_to_index(theme_preference));
}

fn select_catalog_filter(
    navigation_stack: &adw::ViewStack,
    destination: &str,
    repository: Rc<RefCell<CatalogRepository>>,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    filter: BrowseFilter,
    label: &str,
) {
    *track_collection.borrow_mut() = TrackCollection::Catalog(filter);
    navigation_stack.set_visible_child_name(destination);
    status.set_label(&format!("Browsing {label}."));
    load_tracks_async(
        repository,
        track_list,
        render_generation,
        search_text,
        track_collection,
        playback_state,
        status,
    );
}

fn select_playlist(
    navigation_stack: &adw::ViewStack,
    repository: Rc<RefCell<CatalogRepository>>,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    playlist: &Playlist,
) {
    *track_collection.borrow_mut() = TrackCollection::Playlist {
        id: playlist.id.clone(),
        name: playlist.name.clone(),
    };
    navigation_stack.set_visible_child_name("library");
    status.set_label(&format!("Opened playlist \"{}\".", playlist.name));
    load_tracks_async(
        repository,
        track_list,
        render_generation,
        search_text,
        track_collection,
        playback_state,
        status,
    );
}

fn clear_list_box(list: &gtk::ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

fn prompt_for_playlist_name<F>(
    window: &adw::ApplicationWindow,
    title: &str,
    accept_label: &str,
    initial_value: Option<&str>,
    on_submit: F,
) where
    F: Fn(String) + 'static,
{
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title(title)
        .build();
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button(accept_label, gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let content = dialog.content_area();
    let entry = gtk::Entry::builder()
        .placeholder_text("Playlist name")
        .text(initial_value.unwrap_or_default())
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .activates_default(true)
        .build();
    content.append(&entry);
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            let name = entry.text().trim().to_string();
            if !name.is_empty() {
                on_submit(name);
            }
        }
        dialog.close();
    });
    dialog.present();
}

fn confirm_playlist_delete<F>(window: &adw::ApplicationWindow, name: &str, on_confirm: F)
where
    F: Fn() + 'static,
{
    let dialog = adw::AlertDialog::new(
        Some("Delete playlist?"),
        Some(&format!("\"{name}\" will be removed from the library.")),
    );
    dialog.add_responses(&[("cancel", "Cancel"), ("delete", "Delete")]);
    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.choose(Some(window), None::<&gio::Cancellable>, move |response| {
        if response == "delete" {
            on_confirm();
        }
    });
}

#[derive(Clone)]
struct NowPlayingWidgets {
    media_stack: gtk::Stack,
    cover: gtk::Image,
    visualizer: gtk::DrawingArea,
    visualizer_levels: Rc<RefCell<Vec<f32>>>,
    cover_toggle: gtk::ToggleButton,
    visualizer_toggle: gtk::ToggleButton,
    title: gtk::Label,
    subtitle: gtk::Label,
    meta: gtk::Label,
    enrichment_status: gtk::Label,
    karaoke_line: gtk::Label,
    lyrics: gtk::Label,
    lyrics_expander: gtk::Expander,
    synced_lyrics: Rc<RefCell<Vec<SyncedLyricLine>>>,
    active_lyric_index: Rc<Cell<Option<usize>>>,
    enrichment: PlaybackEnrichment,
}

impl NowPlayingWidgets {
    fn new(enrichment: PlaybackEnrichment) -> Self {
        let lyrics = gtk::Label::builder()
            .label("Lyrics will appear here when available.")
            .wrap(true)
            .selectable(true)
            .xalign(0.0)
            .yalign(0.0)
            .css_classes(["dim-label"])
            .build();
        let lyrics_scroll = gtk::ScrolledWindow::builder()
            .child(&lyrics)
            .min_content_height(96)
            .max_content_height(220)
            .vexpand(false)
            .build();
        let lyrics_expander = gtk::Expander::builder()
            .label("Lyrics")
            .child(&lyrics_scroll)
            .visible(false)
            .build();
        let karaoke_line = gtk::Label::builder()
            .label("")
            .wrap(true)
            .xalign(0.0)
            .visible(false)
            .css_classes(["gmusic-karaoke-line"])
            .build();
        let visualizer_levels = Rc::new(RefCell::new(vec![0.0; VISUALIZER_BANDS]));
        let visualizer = gtk::DrawingArea::builder()
            .content_width(224)
            .content_height(224)
            .hexpand(false)
            .vexpand(false)
            .css_classes(["gmusic-cover", "gmusic-visualizer"])
            .build();
        {
            let visualizer_levels = Rc::clone(&visualizer_levels);
            visualizer.set_draw_func(move |_, cr, width, height| {
                let width = width as f64;
                let height = height as f64;
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
                let _ = cr.paint();

                let levels = visualizer_levels.borrow();
                if levels.is_empty() {
                    return;
                }

                let bar_count = levels.len() as f64;
                let gap = 4.0;
                let bar_width = ((width - gap * (bar_count - 1.0)).max(1.0)) / bar_count;
                for (index, level) in levels.iter().enumerate() {
                    let clamped = (*level as f32).clamp(0.04_f32, 1.0_f32) as f64;
                    let bar_height = (height * clamped).max(8.0);
                    let x = index as f64 * (bar_width + gap);
                    let y = height - bar_height;
                    cr.set_source_rgba(0.16, 0.47, 0.96, 0.16 + clamped * 0.72);
                    rounded_rectangle(cr, x, y, bar_width.max(6.0), bar_height, 8.0);
                    let _ = cr.fill();
                }
            });
        }
        let media_stack = gtk::Stack::builder()
            .hexpand(false)
            .vexpand(false)
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(180)
            .build();
        let cover = gtk::Image::builder()
            .icon_name("audio-x-generic-symbolic")
            .pixel_size(224)
            .css_classes(["gmusic-cover"])
            .build();
        media_stack.add_named(&cover, Some("cover"));
        media_stack.add_named(&visualizer, Some("visualizer"));
        media_stack.set_visible_child_name("cover");

        let cover_toggle = gtk::ToggleButton::builder()
            .label("Cover")
            .css_classes(["pill"])
            .active(true)
            .build();
        let visualizer_toggle = gtk::ToggleButton::builder()
            .label("Visualizer")
            .css_classes(["pill"])
            .build();
        visualizer_toggle.set_group(Some(&cover_toggle));
        {
            let media_stack = media_stack.clone();
            cover_toggle.connect_toggled(move |button| {
                if button.is_active() {
                    media_stack.set_visible_child_name("cover");
                }
            });
        }
        {
            let media_stack = media_stack.clone();
            visualizer_toggle.connect_toggled(move |button| {
                if button.is_active() {
                    media_stack.set_visible_child_name("visualizer");
                }
            });
        }

        Self {
            media_stack,
            cover,
            visualizer,
            visualizer_levels,
            cover_toggle,
            visualizer_toggle,
            title: gtk::Label::builder()
                .label("Nothing playing")
                .xalign(0.0)
                .css_classes(["title-1"])
                .build(),
            subtitle: gtk::Label::builder()
                .label("Select a track")
                .xalign(0.0)
                .css_classes(["dim-label"])
                .build(),
            meta: gtk::Label::builder()
                .label("Ready")
                .xalign(0.0)
                .css_classes(["dim-label"])
                .build(),
            enrichment_status: gtk::Label::builder()
                .label("Idle")
                .xalign(0.0)
                .css_classes(["dim-label"])
                .build(),
            karaoke_line,
            lyrics,
            lyrics_expander,
            synced_lyrics: Rc::new(RefCell::new(Vec::new())),
            active_lyric_index: Rc::new(Cell::new(None)),
            enrichment,
        }
    }

    fn start_track(&self, track: &Track) {
        let generation = self.enrichment.generation.get().wrapping_add(1);
        self.enrichment.generation.set(generation);
        *self.enrichment.current_track_id.borrow_mut() = Some(track.id.clone());

        self.title.set_label(&track.title);
        self.subtitle.set_label(&format!(
            "{} - {}",
            track.artist.as_deref().unwrap_or("Unknown Artist"),
            track.album.as_deref().unwrap_or("Unknown Album")
        ));
        self.meta.set_label(&format!(
            "{}{}",
            track.genre.as_deref().unwrap_or("Unknown Genre"),
            track
                .release_year
                .map(|year| format!(" - {year}"))
                .unwrap_or_default()
        ));
        self.cover.set_icon_name(Some("audio-x-generic-symbolic"));
        self.media_stack.set_visible_child_name("cover");
        self.cover_toggle.set_active(true);
        self.enrichment_status
            .set_label("Looking up cover art and lyrics...");
        self.karaoke_line.set_label("");
        self.karaoke_line.set_visible(false);
        self.lyrics.set_label("Searching for lyrics...");
        self.lyrics_expander.set_visible(true);
        self.lyrics_expander.set_expanded(false);
        self.synced_lyrics.borrow_mut().clear();
        self.active_lyric_index.set(None);

        if let Err(error) = self.enrichment.sender.send(EnrichmentRequest {
            generation,
            track: track.clone(),
        }) {
            self.enrichment_status
                .set_label(&format!("Could not start enrichment: {error}"));
        }
    }

    fn is_current_result(&self, generation: u64, track_id: &str) -> bool {
        self.enrichment.generation.get() == generation
            && self
                .enrichment
                .current_track_id
                .borrow()
                .as_deref()
                .is_some_and(|current| current == track_id)
    }

    fn set_lyrics(&self, lyrics: &LyricsRecord) {
        let synced = parse_synced_lyrics(&lyrics.content);
        if synced.is_empty() {
            self.karaoke_line.set_label("");
            self.karaoke_line.set_visible(false);
            self.lyrics.set_label(&lyrics_for_display(
                &lyrics.content,
                MAX_DISPLAY_LYRICS_CHARS,
            ));
        } else {
            self.lyrics.set_label(&lyrics_for_display(
                &synced
                    .iter()
                    .map(|line| line.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                MAX_DISPLAY_LYRICS_CHARS,
            ));
            self.karaoke_line
                .set_label(synced.first().map(|line| line.text.as_str()).unwrap_or(""));
            self.karaoke_line.set_opacity(1.0);
            self.karaoke_line.set_visible(true);
            *self.synced_lyrics.borrow_mut() = synced;
            self.active_lyric_index.set(Some(0));
        }
        self.lyrics_expander.set_visible(true);
        self.lyrics_expander.set_expanded(true);
        self.enrichment_status.set_label(match lyrics.provenance {
            LyricsProvenance::Embedded => "Loaded embedded lyrics.",
            LyricsProvenance::LocalFile => "Loaded local lyrics.",
            LyricsProvenance::Online => "Cached lyrics from LRCLIB.",
            LyricsProvenance::Override => "Loaded edited lyrics.",
        });
    }
}

fn start_enrichment_result_poller(
    receiver: mpsc::Receiver<EnrichmentResult>,
    now_playing: NowPlayingWidgets,
) {
    glib::timeout_add_local(Duration::from_millis(120), move || {
        loop {
            match receiver.try_recv() {
                Ok(EnrichmentResult::CoverReady {
                    generation,
                    track_id,
                    uri,
                }) => {
                    if now_playing.is_current_result(generation, &track_id) {
                        set_cover_image(&now_playing.cover, Some(&uri));
                        now_playing
                            .enrichment_status
                            .set_label("Cover art ready. Looking up lyrics...");
                    }
                }
                Ok(EnrichmentResult::LyricsReady {
                    generation,
                    track_id,
                    lyrics,
                }) => {
                    if now_playing.is_current_result(generation, &track_id) {
                        now_playing.set_lyrics(&lyrics);
                    }
                }
                Ok(EnrichmentResult::Status {
                    generation,
                    track_id,
                    message,
                }) => {
                    if now_playing.is_current_result(generation, &track_id) {
                        now_playing.enrichment_status.set_label(&message);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return glib::ControlFlow::Break,
            }
        }

        glib::ControlFlow::Continue
    });
}

fn start_player_event_poller(
    receiver: mpsc::Receiver<PlaybackEvent>,
    player: Rc<GstPlayer>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    now_playing: NowPlayingWidgets,
    status: gtk::Label,
) {
    glib::timeout_add_local(PLAYBACK_POLL_INTERVAL, move || {
        loop {
            match receiver.try_recv() {
                Ok(PlaybackEvent::Snapshot(snapshot)) => {
                    {
                        let mut state = playback_state.borrow_mut();
                        state.is_playing = snapshot.is_playing;
                        if !state.is_seeking {
                            state.position = snapshot.position;
                            update_seek_widgets(&mut state);
                        }
                        state.duration = snapshot.duration;
                        update_seek_widgets(&mut state);
                        update_play_pause_button(&state);
                    }
                    *now_playing.visualizer_levels.borrow_mut() = snapshot.levels;
                    now_playing.visualizer.queue_draw();
                    update_karaoke_line(&now_playing, snapshot.position);
                }
                Ok(PlaybackEvent::Ended) => {
                    play_relative_track(
                        1,
                        Rc::clone(&player),
                        Rc::clone(&playback_state),
                        now_playing.clone(),
                        status.clone(),
                    );
                }
                Ok(PlaybackEvent::Error(message)) => {
                    status.set_label(&format!("Playback error: {message}"));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return glib::ControlFlow::Break,
            }
        }
        glib::ControlFlow::Continue
    });
}

fn update_karaoke_line(now_playing: &NowPlayingWidgets, elapsed: Duration) {
    let synced = now_playing.synced_lyrics.borrow();
    if synced.is_empty() {
        return;
    }
    let index = synced
        .partition_point(|line| line.at <= elapsed)
        .saturating_sub(1);
    if now_playing.active_lyric_index.get() == Some(index) {
        return;
    }

    now_playing.active_lyric_index.set(Some(index));
    now_playing.karaoke_line.set_opacity(0.35);
    now_playing.karaoke_line.set_label(&synced[index].text);
    let label = now_playing.karaoke_line.clone();
    glib::timeout_add_local_once(Duration::from_millis(70), move || {
        label.set_opacity(1.0);
    });
}

fn now_playing_card(now_playing: &NowPlayingWidgets) -> gtk::Frame {
    let frame = gtk::Frame::builder()
        .css_classes(["card", "gmusic-now-playing"])
        .build();
    let row = gtk::Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(20)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(20)
        .margin_end(20)
        .build();
    let text = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(6)
        .hexpand(true)
        .build();
    let media = gtk::Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(10)
        .build();
    let media_toggle = gtk::Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(6)
        .halign(Align::Center)
        .build();
    media_toggle.append(&now_playing.cover_toggle);
    media_toggle.append(&now_playing.visualizer_toggle);
    media.append(&now_playing.media_stack);
    media.append(&media_toggle);
    text.append(
        &gtk::Label::builder()
            .label("Now Playing")
            .xalign(0.0)
            .css_classes(["title-4"])
            .build(),
    );
    text.append(&now_playing.title);
    text.append(&now_playing.subtitle);
    text.append(&now_playing.meta);
    text.append(&now_playing.enrichment_status);
    text.append(&now_playing.karaoke_line);
    text.append(&now_playing.lyrics_expander);
    row.append(&media);
    row.append(&text);
    frame.set_child(Some(&row));
    frame
}

fn set_cover_image(image: &gtk::Image, uri: Option<&str>) {
    let Some(path) = uri.and_then(file_uri_to_path) else {
        image.set_icon_name(Some("audio-x-generic-symbolic"));
        return;
    };
    image.set_from_file(Some(path));
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    uri.strip_prefix("file://").map(PathBuf::from)
}

fn handle_player_command(
    playbin: &gstreamer::Element,
    command: PlayerCommand,
    event_sender: &mpsc::Sender<PlaybackEvent>,
) {
    match command {
        PlayerCommand::Play(uri) => {
            if let Err(error) = playbin.set_state(gstreamer::State::Null) {
                let _ = event_sender.send(PlaybackEvent::Error(format!(
                    "failed to reset playback pipeline: {error}"
                )));
            }
            playbin.set_property("uri", &uri);
            if let Err(error) = playbin.set_state(gstreamer::State::Playing) {
                let _ = event_sender.send(PlaybackEvent::Error(format!(
                    "failed to start playback: {error}"
                )));
            }
        }
        PlayerCommand::Pause => {
            if let Err(error) = playbin.set_state(gstreamer::State::Paused) {
                let _ = event_sender.send(PlaybackEvent::Error(format!(
                    "failed to pause playback: {error}"
                )));
            }
        }
        PlayerCommand::Resume => {
            if let Err(error) = playbin.set_state(gstreamer::State::Playing) {
                let _ = event_sender.send(PlaybackEvent::Error(format!(
                    "failed to resume playback: {error}"
                )));
            }
        }
        PlayerCommand::Seek(position) => {
            if let Err(error) = playbin.seek_simple(
                gstreamer::SeekFlags::FLUSH | gstreamer::SeekFlags::KEY_UNIT,
                gstreamer::ClockTime::from_nseconds(position.as_nanos() as u64),
            ) {
                let _ = event_sender.send(PlaybackEvent::Error(format!(
                    "failed to seek playback: {error}"
                )));
            }
        }
    }
}

fn clock_time_to_duration(time: gstreamer::ClockTime) -> Duration {
    Duration::from_nanos(time.nseconds())
}

fn magnitude_db_to_ratio(db: f32) -> f32 {
    if !db.is_finite() {
        return 0.0;
    }
    let normalized = ((db + 78.0) / 54.0).clamp(0.0, 1.0);
    normalized.powf(1.25)
}

fn smooth_visualizer_levels(previous: &[f32], current: &[f32]) -> Vec<f32> {
    let size = previous.len().max(current.len()).max(VISUALIZER_BANDS);
    (0..size)
        .map(|index| {
            let current_level = current.get(index).copied().unwrap_or(0.0);
            let previous_level = previous.get(index).copied().unwrap_or(0.0);
            if current_level >= previous_level {
                previous_level * 0.28 + current_level * 0.72
            } else {
                previous_level * 0.82 + current_level * 0.18
            }
        })
        .collect()
}

fn extract_spectrum_levels(
    structure: &gstreamer::StructureRef,
    display_bands: usize,
    nyquist_hz: f32,
) -> Option<Vec<f32>> {
    if let Ok(magnitude) = structure.get::<gstreamer::List>("magnitude") {
        return Some(remap_raw_spectrum_to_visualizer(
            &collect_spectrum_send_values(magnitude.as_slice()),
            display_bands,
            nyquist_hz,
        ));
    }

    if let Ok(magnitude) = structure.get::<gstreamer::Array>("magnitude") {
        return Some(remap_raw_spectrum_to_visualizer(
            &collect_spectrum_send_values(magnitude.as_slice()),
            display_bands,
            nyquist_hz,
        ));
    }

    if let Ok(magnitude) = structure.get::<glib::ValueArray>("magnitude") {
        return Some(remap_raw_spectrum_to_visualizer(
            &collect_spectrum_glib_values(magnitude.iter()),
            display_bands,
            nyquist_hz,
        ));
    }

    None
}

fn collect_spectrum_send_values(values: &[glib::SendValue]) -> Vec<f32> {
    values
        .iter()
        .filter_map(|value| {
            value
                .get::<f32>()
                .ok()
                .or_else(|| value.get::<f64>().ok().map(|v| v as f32))
        })
        .collect()
}

fn collect_spectrum_glib_values<'a>(values: impl IntoIterator<Item = &'a glib::Value>) -> Vec<f32> {
    values
        .into_iter()
        .filter_map(|value| {
            value
                .get::<f32>()
                .ok()
                .or_else(|| value.get::<f64>().ok().map(|v| v as f32))
        })
        .collect()
}

fn remap_raw_spectrum_to_visualizer(
    raw: &[f32],
    display_bands: usize,
    nyquist_hz: f32,
) -> Vec<f32> {
    if raw.is_empty() || display_bands == 0 {
        return vec![0.0; display_bands.max(VISUALIZER_BANDS)];
    }

    let upper_hz = VISUALIZER_MAX_HZ.min(nyquist_hz.max(VISUALIZER_MIN_HZ + 1.0));
    let hz_span = upper_hz / VISUALIZER_MIN_HZ;

    (0..display_bands)
        .map(|index| {
            let start_ratio = index as f32 / display_bands as f32;
            let end_ratio = (index + 1) as f32 / display_bands as f32;
            let start_hz = VISUALIZER_MIN_HZ * hz_span.powf(start_ratio);
            let end_hz = VISUALIZER_MIN_HZ * hz_span.powf(end_ratio);

            let start_idx = frequency_to_spectrum_index(start_hz, nyquist_hz, raw.len());
            let mut end_idx = frequency_to_spectrum_index(end_hz, nyquist_hz, raw.len());
            if end_idx <= start_idx {
                end_idx = (start_idx + 1).min(raw.len());
            }

            let slice = &raw[start_idx.min(raw.len() - 1)..end_idx.min(raw.len())];
            if slice.is_empty() {
                return 0.0;
            }

            let avg = slice
                .iter()
                .map(|db| magnitude_db_to_ratio(*db))
                .sum::<f32>()
                / slice.len() as f32;
            let peak = slice
                .iter()
                .map(|db| magnitude_db_to_ratio(*db))
                .fold(0.0_f32, f32::max);
            let emphasis = visualizer_band_emphasis(index, display_bands);
            ((peak * 0.68 + avg * 0.32) * emphasis).clamp(0.0, 1.0)
        })
        .collect()
}

fn frequency_to_spectrum_index(frequency_hz: f32, nyquist_hz: f32, raw_len: usize) -> usize {
    let normalized = (frequency_hz / nyquist_hz).clamp(0.0, 0.999_999);
    (normalized * raw_len as f32).floor() as usize
}

fn visualizer_band_emphasis(index: usize, total: usize) -> f32 {
    let position = index as f32 / total.max(1) as f32;
    let low_boost = 1.18 - (position * 0.22);
    let presence_lift = 1.0 + (0.16 * (1.0 - ((position - 0.38).abs() / 0.38).clamp(0.0, 1.0)));
    (low_boost * presence_lift).clamp(0.92, 1.24)
}

fn rounded_rectangle(cr: &gtk::cairo::Context, x: f64, y: f64, width: f64, height: f64, r: f64) {
    let radius = r.min(width / 2.0).min(height / 2.0);
    cr.new_sub_path();
    cr.arc(
        x + width - radius,
        y + radius,
        radius,
        (-90.0_f64).to_radians(),
        0.0_f64.to_radians(),
    );
    cr.arc(
        x + width - radius,
        y + height - radius,
        radius,
        0.0_f64.to_radians(),
        90.0_f64.to_radians(),
    );
    cr.arc(
        x + radius,
        y + height - radius,
        radius,
        90.0_f64.to_radians(),
        180.0_f64.to_radians(),
    );
    cr.arc(
        x + radius,
        y + radius,
        radius,
        180.0_f64.to_radians(),
        270.0_f64.to_radians(),
    );
    cr.close_path();
}

fn update_seek_widgets(state: &mut PlaybackUiState) {
    if let Some(label) = &state.current_time_label {
        label.set_label(&format_duration(state.position));
    }
    if let Some(label) = &state.duration_label {
        label.set_label(
            &state
                .duration
                .map(format_duration)
                .unwrap_or_else(|| "0:00".to_string()),
        );
    }
    if let Some(scale) = &state.seek_scale {
        let max = state
            .duration
            .unwrap_or_else(|| Duration::from_secs(1))
            .as_secs_f64()
            .max(1.0);
        scale.set_range(0.0, max);
        if !state.is_seeking {
            scale.set_value(state.position.as_secs_f64().min(max));
        }
        scale.set_sensitive(state.duration.is_some());
    }
}

fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn load_ui_preferences(path: PathBuf) -> UiPreferences {
    fs::read_to_string(path)
        .ok()
        .and_then(|contents| serde_json::from_str::<UiPreferences>(&contents).ok())
        .unwrap_or_default()
}

fn save_ui_preferences(path: PathBuf, preferences: &UiPreferences) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(preferences)?)?;
    Ok(())
}

fn apply_theme_preference(root: Option<&gtk::Widget>, preference: ThemePreference) {
    let manager = adw::StyleManager::default();
    manager.set_color_scheme(match preference {
        ThemePreference::System => adw::ColorScheme::Default,
        ThemePreference::Light => adw::ColorScheme::ForceLight,
        ThemePreference::Dark => adw::ColorScheme::ForceDark,
    });
    if let Some(root) = root {
        apply_theme_classes(root, preference, manager.is_dark());
    }
}

fn connect_system_theme_updates(root: &gtk::Widget, ui_preferences: Rc<RefCell<UiPreferences>>) {
    let root = root.clone();
    adw::StyleManager::default().connect_dark_notify(move |manager| {
        if ui_preferences.borrow().theme_preference == ThemePreference::System {
            apply_theme_classes(&root, ThemePreference::System, manager.is_dark());
        }
    });
}

fn apply_theme_classes(root: &gtk::Widget, preference: ThemePreference, is_dark: bool) {
    for class_name in [
        "gmusic-theme-system",
        "gmusic-theme-light",
        "gmusic-theme-dark",
    ] {
        root.remove_css_class(class_name);
    }
    root.add_css_class("gmusic-theme-system");
    root.add_css_class(match preference {
        ThemePreference::Light => "gmusic-theme-light",
        ThemePreference::Dark => "gmusic-theme-dark",
        ThemePreference::System if is_dark => "gmusic-theme-dark",
        ThemePreference::System => "gmusic-theme-light",
    });
}

fn theme_preference_to_index(preference: ThemePreference) -> u32 {
    match preference {
        ThemePreference::System => 0,
        ThemePreference::Light => 1,
        ThemePreference::Dark => 2,
    }
}

fn theme_preference_from_index(index: u32) -> ThemePreference {
    match index {
        1 => ThemePreference::Light,
        2 => ThemePreference::Dark,
        _ => ThemePreference::System,
    }
}

#[derive(Debug, Deserialize)]
struct MusicBrainzReleaseSearch {
    releases: Vec<MusicBrainzRelease>,
}

#[derive(Debug, Deserialize)]
struct MusicBrainzRelease {
    id: String,
}

#[derive(Debug, Deserialize)]
struct LrclibLyrics {
    #[serde(rename = "plainLyrics")]
    plain_lyrics: Option<String>,
    #[serde(rename = "syncedLyrics")]
    synced_lyrics: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LyricsSearchCandidate {
    title: String,
    artist: Option<String>,
    album: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CoverSearchCandidate {
    album: String,
    artist: Option<String>,
}

fn resolve_cover_art(track: &Track) -> anyhow::Result<Option<String>> {
    if let Some(uri) = track
        .cover_art_uri
        .as_deref()
        .and_then(safe_existing_cover_uri)
    {
        return Ok(Some(uri));
    }

    let Some(uri) = lookup_cover_art_with_fallbacks(track)? else {
        return Ok(None);
    };
    let paths = RepositoryPaths::from_app_id("gmusic")?;
    let repository = CatalogRepository::open(paths)?;
    repository.update_track_cover_art(&track.id, &uri)?;
    Ok(Some(uri))
}

fn safe_existing_cover_uri(uri: &str) -> Option<String> {
    let path = file_uri_to_path(uri)?;
    let metadata = path.metadata().ok()?;
    if metadata.is_file() && metadata.len() <= MAX_COVER_BYTES {
        Some(format!("file://{}", path.display()))
    } else {
        None
    }
}

fn lookup_cover_art_with_fallbacks(track: &Track) -> anyhow::Result<Option<String>> {
    let mut last_error = None;
    for candidate in cover_search_candidates(track) {
        match lookup_and_cache_cover(
            candidate.artist.as_deref().unwrap_or_default(),
            &candidate.album,
        ) {
            Ok(uri) => return Ok(Some(uri)),
            Err(error) => last_error = Some(error),
        }
    }

    if let Some(error) = last_error {
        Err(error)
    } else {
        Ok(None)
    }
}

fn cover_search_candidates(track: &Track) -> Vec<CoverSearchCandidate> {
    let mut candidates = Vec::new();
    push_cover_candidate(
        &mut candidates,
        track.album.as_deref().and_then(clean_metadata_value),
        track.artist.as_deref().and_then(clean_metadata_value),
    );

    if let Some(path) = file_uri_to_path(&track.file_uri) {
        let parent_names: Vec<String> = path
            .ancestors()
            .skip(1)
            .take(4)
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .map(clean_filename_value)
            .collect();
        let parent_album = parent_names
            .first()
            .and_then(|value| clean_album_folder(value));
        let parent_artist = parent_names
            .get(1)
            .and_then(|value| clean_metadata_value(value));
        push_cover_candidate(
            &mut candidates,
            parent_album,
            track
                .artist
                .as_deref()
                .and_then(clean_metadata_value)
                .or(parent_artist),
        );

        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
            let cleaned_stem = clean_filename_value(stem);
            let (filename_artist, filename_title) = split_artist_title(&cleaned_stem);
            let title = filename_title.or_else(|| clean_metadata_value(&cleaned_stem));
            let artist =
                filename_artist.or_else(|| track.artist.as_deref().and_then(clean_metadata_value));
            if let Some(title) = title {
                push_cover_candidate(&mut candidates, Some(title), artist);
            }
        }
    }

    candidates
}

fn push_cover_candidate(
    candidates: &mut Vec<CoverSearchCandidate>,
    album: Option<String>,
    artist: Option<String>,
) {
    let Some(album) = album else {
        return;
    };
    let candidate = CoverSearchCandidate { album, artist };
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

fn resolve_lyrics(track: &Track) -> anyhow::Result<Option<LyricsRecord>> {
    let paths = RepositoryPaths::from_app_id("gmusic")?;
    let repository = CatalogRepository::open(paths)?;
    if let Some(lyrics) = repository.lyrics_for_track(&track.id)? {
        return Ok(Some(lyrics));
    }

    if let Some(lyrics) = lookup_local_lyrics(track)? {
        repository.save_lyrics(&lyrics)?;
        return Ok(Some(lyrics));
    }

    if let Some(lyrics) = lookup_lrclib_lyrics(track)? {
        repository.save_lyrics(&lyrics)?;
        return Ok(Some(lyrics));
    }

    Ok(None)
}

fn lookup_local_lyrics(track: &Track) -> anyhow::Result<Option<LyricsRecord>> {
    let Some(audio_path) = file_uri_to_path(&track.file_uri) else {
        return Ok(None);
    };
    let mut candidates = Vec::new();
    if let Some(stem) = audio_path.file_stem().and_then(|stem| stem.to_str()) {
        if let Some(parent) = audio_path.parent() {
            candidates.push(parent.join(format!("{stem}.lrc")));
            candidates.push(parent.join(format!("{stem}.txt")));
            candidates.push(parent.join("lyrics.lrc"));
            candidates.push(parent.join("lyrics.txt"));
        }
    }

    for candidate in candidates {
        if !candidate.exists() {
            continue;
        }
        let metadata = candidate.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_LYRICS_BYTES {
            continue;
        }
        let content = fs::read_to_string(candidate)?;
        if content.trim().is_empty() {
            continue;
        }
        return Ok(Some(LyricsRecord {
            track_id: track.id.clone(),
            content,
            provenance: LyricsProvenance::LocalFile,
            updated_at: Utc::now(),
        }));
    }

    Ok(None)
}

fn lookup_lrclib_lyrics(track: &Track) -> anyhow::Result<Option<LyricsRecord>> {
    let candidates = lyrics_search_candidates(track);
    if candidates.is_empty() {
        return Ok(None);
    }

    let client = reqwest::blocking::Client::builder()
        .user_agent("GMusic/0.1 (local development; lyrics lookup)")
        .timeout(Duration::from_secs(10))
        .build()?;

    for candidate in candidates {
        for include_album in [true, false] {
            let mut query = vec![("track_name", candidate.title.clone())];
            if let Some(artist) = &candidate.artist {
                query.push(("artist_name", artist.clone()));
            }
            if include_album {
                if let Some(album) = &candidate.album {
                    query.push(("album_name", album.clone()));
                }
                if let Some(duration) = track.duration_secs {
                    query.push(("duration", duration.to_string()));
                }
            }

            let matches: Vec<LrclibLyrics> = client
                .get("https://lrclib.net/api/search")
                .query(&query)
                .send()?
                .error_for_status()?
                .json()?;

            if let Some(content) = best_lyrics_content(matches) {
                return Ok(Some(LyricsRecord {
                    track_id: track.id.clone(),
                    content,
                    provenance: LyricsProvenance::Online,
                    updated_at: Utc::now(),
                }));
            }
        }
    }

    Ok(None)
}

fn best_lyrics_content(matches: Vec<LrclibLyrics>) -> Option<String> {
    matches.into_iter().find_map(|lyrics| {
        lyrics
            .synced_lyrics
            .filter(|value| !value.trim().is_empty())
            .or_else(|| lyrics.plain_lyrics.filter(|value| !value.trim().is_empty()))
    })
}

fn lyrics_search_candidates(track: &Track) -> Vec<LyricsSearchCandidate> {
    let mut candidates = Vec::new();
    push_lyrics_candidate(
        &mut candidates,
        clean_metadata_value(&track.title),
        track.artist.as_deref().and_then(clean_metadata_value),
        track.album.as_deref().and_then(clean_metadata_value),
    );

    if let Some(path) = file_uri_to_path(&track.file_uri) {
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
            let cleaned_stem = clean_filename_value(stem);
            let (filename_artist, filename_title) = split_artist_title(&cleaned_stem);
            push_lyrics_candidate(
                &mut candidates,
                filename_title.or_else(|| clean_metadata_value(&cleaned_stem)),
                filename_artist.or_else(|| track.artist.as_deref().and_then(clean_metadata_value)),
                track.album.as_deref().and_then(clean_metadata_value),
            );
        }

        let parent_names: Vec<String> = path
            .ancestors()
            .skip(1)
            .take(3)
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .map(clean_filename_value)
            .collect();
        let parent_artist = parent_names
            .get(1)
            .and_then(|value| clean_metadata_value(value));
        let parent_album = parent_names
            .first()
            .and_then(|value| clean_metadata_value(value));
        push_lyrics_candidate(
            &mut candidates,
            clean_metadata_value(&track.title),
            track
                .artist
                .as_deref()
                .and_then(clean_metadata_value)
                .or(parent_artist),
            track
                .album
                .as_deref()
                .and_then(clean_metadata_value)
                .or(parent_album),
        );
    }

    candidates
}

fn push_lyrics_candidate(
    candidates: &mut Vec<LyricsSearchCandidate>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
) {
    let Some(title) = title else {
        return;
    };
    let candidate = LyricsSearchCandidate {
        title,
        artist,
        album,
    };
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

fn split_artist_title(value: &str) -> (Option<String>, Option<String>) {
    for separator in [" - ", " -- ", " – ", " — "] {
        if let Some((artist, title)) = value.split_once(separator) {
            return (clean_metadata_value(artist), clean_metadata_value(title));
        }
    }
    (None, clean_metadata_value(value))
}

fn clean_metadata_value(value: &str) -> Option<String> {
    let cleaned = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .trim_matches('-')
        .trim()
        .to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn clean_album_folder(value: &str) -> Option<String> {
    let without_brackets = strip_bracketed_suffixes(value);
    let cleaned = without_brackets
        .trim()
        .trim_start_matches('(')
        .split_once(") ")
        .map(|(_, rest)| rest)
        .unwrap_or(&without_brackets)
        .split_once(" - ")
        .map(|(_, rest)| rest)
        .unwrap_or(&without_brackets);
    clean_metadata_value(cleaned)
}

fn clean_filename_value(value: &str) -> String {
    let without_track_number = value
        .trim()
        .trim_start_matches(|character: char| character.is_ascii_digit())
        .trim_start_matches(['.', '-', '_', ' '])
        .trim();
    let without_brackets = strip_bracketed_suffixes(without_track_number);
    without_brackets
        .replace(['_', '.'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_bracketed_suffixes(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut depth = 0_u8;
    for character in value.chars() {
        match character {
            '(' | '[' | '{' => depth = depth.saturating_add(1),
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => output.push(character),
            _ => {}
        }
    }
    output.trim().to_string()
}

fn lyrics_for_display(content: &str, max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    let mut truncated = content.chars().take(max_chars).collect::<String>();
    truncated.push_str("\n\n...");
    truncated
}

fn parse_synced_lyrics(content: &str) -> Vec<SyncedLyricLine> {
    let mut lines = Vec::new();
    for raw_line in content.lines() {
        let mut rest = raw_line.trim();
        let mut timestamps = Vec::new();
        while let Some(after_open) = rest.strip_prefix('[') {
            let Some((timestamp, after_close)) = after_open.split_once(']') else {
                break;
            };
            let Some(duration) = parse_lrc_timestamp(timestamp) else {
                break;
            };
            timestamps.push(duration);
            rest = after_close.trim_start();
        }

        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        for at in timestamps {
            lines.push(SyncedLyricLine {
                at,
                text: text.to_string(),
            });
        }
    }
    lines.sort_by_key(|line| line.at);
    lines
}

fn parse_lrc_timestamp(timestamp: &str) -> Option<Duration> {
    let (minutes, seconds) = timestamp.split_once(':')?;
    let minutes = minutes.parse::<u64>().ok()?;
    let (seconds, fraction) = seconds
        .split_once('.')
        .or_else(|| seconds.split_once(','))
        .map(|(seconds, fraction)| (seconds, Some(fraction)))
        .unwrap_or((seconds, None));
    let seconds = seconds.parse::<u64>().ok()?;
    if seconds >= 60 {
        return None;
    }

    let millis = fraction.map(parse_lrc_fraction_millis).unwrap_or(Some(0))?;
    Some(Duration::from_millis(
        minutes * 60_000 + seconds * 1_000 + millis,
    ))
}

fn parse_lrc_fraction_millis(fraction: &str) -> Option<u64> {
    if fraction.is_empty() || !fraction.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    let mut digits = fraction.chars().take(3).collect::<String>();
    while digits.len() < 3 {
        digits.push('0');
    }
    digits.parse().ok()
}

fn lookup_and_cache_cover(artist: &str, album: &str) -> anyhow::Result<String> {
    let cache_key = format!("{artist}::{album}");
    let mut hasher = Sha256::new();
    hasher.update(cache_key.as_bytes());
    let filename = format!("{:x}.jpg", hasher.finalize());
    let cache_dir = dirs::cache_dir()
        .ok_or_else(|| anyhow::anyhow!("failed to resolve cache directory"))?
        .join("gmusic")
        .join("covers");
    fs::create_dir_all(&cache_dir)?;
    let cached_path = cache_dir.join(filename);
    if cached_path.exists() {
        return Ok(format!("file://{}", cached_path.display()));
    }

    let client = reqwest::blocking::Client::builder()
        .user_agent("GMusic/0.1 (local development; cover art lookup)")
        .timeout(Duration::from_secs(12))
        .build()?;
    let query = if artist.trim().is_empty() {
        format!("release:\"{album}\"")
    } else {
        format!("release:\"{album}\" AND artist:\"{artist}\"")
    };
    let search: MusicBrainzReleaseSearch = client
        .get("https://musicbrainz.org/ws/2/release")
        .query(&[("query", query.as_str()), ("fmt", "json"), ("limit", "1")])
        .send()?
        .error_for_status()?
        .json()?;
    let release_id = search
        .releases
        .first()
        .ok_or_else(|| anyhow::anyhow!("no MusicBrainz release found"))?
        .id
        .clone();
    let bytes = client
        .get(format!(
            "https://coverartarchive.org/release/{release_id}/front-500"
        ))
        .send()?
        .error_for_status()?
        .bytes()?;
    if bytes.len() as u64 > MAX_COVER_BYTES {
        return Err(anyhow::anyhow!("cover art response is too large"));
    }
    fs::write(&cached_path, bytes)?;
    Ok(format!("file://{}", cached_path.display()))
}

fn load_tracks_async(
    repository: Rc<RefCell<CatalogRepository>>,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
) {
    let paths = repository.borrow().paths().clone();
    let query = search_text.borrow().trim().to_string();
    let collection = track_collection.borrow().clone();
    let generation = render_generation.get().wrapping_add(1);
    render_generation.set(generation);
    if query.is_empty() {
        track_list.set_empty_message("Loading catalog...");
    } else {
        track_list.set_empty_message(&format!("Searching for \"{query}\"..."));
    }

    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = CatalogRepository::open(paths).and_then(|repository| {
            let tracks = match &collection {
                TrackCollection::Catalog(filter) => {
                    repository.list_tracks_filtered(&query, filter)?
                }
                TrackCollection::Playlist { id, .. } => {
                    repository.playlist_tracks_filtered(id, &query)?
                }
            };
            Ok((tracks, query))
        });
        let _ = sender.send(result);
    });

    glib::timeout_add_local(Duration::from_millis(80), move || {
        match receiver.try_recv() {
            Ok(Ok((tracks, query))) => {
                render_track_list(
                    track_list.clone(),
                    tracks,
                    Rc::clone(&render_generation),
                    Rc::clone(&playback_state),
                    generation,
                    status.clone(),
                    (!query.is_empty()).then_some(query),
                );
                glib::ControlFlow::Break
            }
            Ok(Err(error)) => {
                track_list.set_empty_message(&format!("Could not load catalog: {error}"));
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                track_list.set_empty_message("Could not load catalog: worker disconnected.");
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        }
    });
}

fn render_track_list(
    track_list: TrackListView,
    tracks: Vec<Track>,
    render_generation: Rc<Cell<u64>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    generation: u64,
    status: gtk::Label,
    query: Option<String>,
) {
    if render_generation.get() != generation {
        return;
    }

    let total_tracks = tracks.len();
    if tracks.is_empty() {
        let message = query
            .as_ref()
            .map(|query| format!("No matches for \"{query}\"."))
            .unwrap_or_else(|| {
                "No tracks indexed yet. Add a folder to scan FLAC, MP3, OGG, Opus, M4A, or WAV files."
                    .to_string()
            });
        track_list.set_empty_message(&message);
        if let Some(query) = query {
            status.set_label(&format!("No matches for \"{query}\"."));
        }
        return;
    }

    let tracks = Rc::new(tracks);
    {
        let previous_track_id = playback_state.borrow().current_track_id.clone();
        let current_index = previous_track_id
            .as_deref()
            .and_then(|track_id| tracks.iter().position(|track| track.id == track_id));
        let mut playback_state = playback_state.borrow_mut();
        playback_state.queue = Rc::clone(&tracks);
        playback_state.current_index = current_index;
        if let Some(index) = current_index {
            playback_state.current_track_id = tracks.get(index).map(|track| track.id.clone());
        }
        update_play_pause_button(&playback_state);
    }

    let render_limit = tracks.len().min(MAX_RENDERED_TRACK_ROWS);
    let current_track_id = {
        let state = playback_state.borrow();
        state.current_track_id.clone()
    };
    let rows = tracks
        .iter()
        .take(render_limit)
        .enumerate()
        .map(|(index, track)| {
            let is_current = current_track_id
                .as_deref()
                .is_some_and(|track_id| track_id == track.id);
            let _ = index;
            TrackRowData {
                track: track.clone(),
                is_current,
            }
        })
        .collect();
    track_list.set_tracks(rows);

    if render_generation.get() == generation {
        if let Some(query) = &query {
            status.set_label(&format!(
                "Found {total_tracks} tracks for \"{query}\". Showing first {render_limit}; refine search to narrow results."
            ));
        } else {
            status.set_label(&format!("{total_tracks} tracks loaded."));
        }
    }
}

fn play_track_at(
    queue: Rc<Vec<Track>>,
    index: usize,
    player: Rc<GstPlayer>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    now_playing: NowPlayingWidgets,
    status: gtk::Label,
) {
    let Some(track) = queue.get(index).cloned() else {
        status.set_label("No track selected.");
        return;
    };

    match player.play_uri(&track.file_uri) {
        Ok(()) => {
            let mut state = playback_state.borrow_mut();
            state.queue = queue;
            state.current_index = Some(index);
            state.current_track_id = Some(track.id.clone());
            state.is_playing = true;
            state.position = Duration::ZERO;
            state.duration = track
                .duration_secs
                .map(|duration| Duration::from_secs(duration as u64));
            state.is_seeking = false;
            update_seek_widgets(&mut state);
            update_play_pause_button(&state);
            refresh_track_store_current_state(&state);
            drop(state);

            now_playing.start_track(&track);
            status.set_label("");
        }
        Err(error) => status.set_label(&format!("Could not play track: {error}")),
    }
}

fn play_relative_track(
    step: isize,
    player: Rc<GstPlayer>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    now_playing: NowPlayingWidgets,
    status: gtk::Label,
) {
    let (queue, target_index) = {
        let state = playback_state.borrow();
        if state.queue.is_empty() {
            status.set_label("No tracks loaded.");
            return;
        }

        let target_index = if let Some(current_index) = state.current_index {
            if step.is_negative() {
                current_index.saturating_sub(step.unsigned_abs())
            } else {
                (current_index + step as usize).min(state.queue.len().saturating_sub(1))
            }
        } else if step.is_negative() {
            0
        } else {
            0
        };
        (Rc::clone(&state.queue), target_index)
    };

    play_track_at(
        queue,
        target_index,
        player,
        playback_state,
        now_playing,
        status,
    );
}

fn toggle_play_pause(
    player: Rc<GstPlayer>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    now_playing: NowPlayingWidgets,
    status: gtk::Label,
) {
    let (is_playing, current_index, current_track_id, queue) = {
        let state = playback_state.borrow();
        (
            state.is_playing,
            state.current_index,
            state.current_track_id.clone(),
            Rc::clone(&state.queue),
        )
    };

    if is_playing {
        match player.pause() {
            Ok(()) => {
                let mut state = playback_state.borrow_mut();
                state.is_playing = false;
                update_play_pause_button(&state);
                refresh_track_store_current_state(&state);
                status.set_label("Paused.");
            }
            Err(error) => status.set_label(&format!("Could not pause: {error}")),
        }
        return;
    }

    if current_index.is_some() || current_track_id.is_some() {
        match player.resume() {
            Ok(()) => {
                let mut state = playback_state.borrow_mut();
                state.is_playing = true;
                update_play_pause_button(&state);
                refresh_track_store_current_state(&state);
                if let Some(index) = current_index.and_then(|index| queue.get(index).map(|_| index))
                {
                    let _track = &queue[index];
                    status.set_label("");
                } else {
                    status.set_label("");
                }
            }
            Err(error) => status.set_label(&format!("Could not resume: {error}")),
        }
    } else {
        play_track_at(queue, 0, player, playback_state, now_playing, status);
    }
}

fn update_play_pause_button(state: &PlaybackUiState) {
    let Some(button) = &state.play_pause_button else {
        return;
    };
    if state.is_playing {
        button.set_icon_name("media-playback-pause-symbolic");
        button.set_tooltip_text(Some("Pause"));
    } else {
        button.set_icon_name("media-playback-start-symbolic");
        button.set_tooltip_text(Some("Play"));
    }
}

fn refresh_track_store_current_state(state: &PlaybackUiState) {
    let Some(store) = &state.track_store else {
        return;
    };
    let current_track_id = state.current_track_id.as_deref();
    for position in 0..store.n_items() {
        let Some(row) = store.item(position).and_then(track_row_data_from_object) else {
            continue;
        };
        let is_current = current_track_id.is_some_and(|track_id| track_id == row.track.id);
        let refreshed = TrackRowData { is_current, ..row };
        let object = glib::BoxedAnyObject::new(refreshed);
        store.splice(position, 1, &[object]);
    }
}

fn mini_player_bar(
    player: Rc<GstPlayer>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    now_playing: NowPlayingWidgets,
    status: gtk::Label,
) -> gtk::CenterBox {
    let bar = gtk::CenterBox::builder()
        .margin_top(12)
        .margin_bottom(16)
        .margin_start(18)
        .margin_end(18)
        .css_classes(["gmusic-bottom-bar"])
        .build();

    let controls = gtk::Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(8)
        .build();

    let previous = gtk::Button::builder()
        .icon_name("media-skip-backward-symbolic")
        .tooltip_text("Previous")
        .css_classes([
            "flat",
            "circular",
            "gmusic-transport",
            "gmusic-transport-secondary",
        ])
        .build();
    {
        let player = Rc::clone(&player);
        let playback_state = Rc::clone(&playback_state);
        let now_playing = now_playing.clone();
        let status = status.clone();
        previous.connect_clicked(move |_| {
            play_relative_track(
                -1,
                Rc::clone(&player),
                Rc::clone(&playback_state),
                now_playing.clone(),
                status.clone(),
            );
        });
    }

    let play_pause = gtk::Button::builder()
        .icon_name("media-playback-start-symbolic")
        .tooltip_text("Play")
        .css_classes(["suggested-action", "circular", "gmusic-transport"])
        .build();
    playback_state.borrow_mut().play_pause_button = Some(play_pause.clone());
    {
        let player = Rc::clone(&player);
        let playback_state = Rc::clone(&playback_state);
        let now_playing = now_playing.clone();
        let status = status.clone();
        play_pause.connect_clicked(move |_| {
            toggle_play_pause(
                Rc::clone(&player),
                Rc::clone(&playback_state),
                now_playing.clone(),
                status.clone(),
            );
        });
    }

    let next = gtk::Button::builder()
        .icon_name("media-skip-forward-symbolic")
        .tooltip_text("Next")
        .css_classes([
            "flat",
            "circular",
            "gmusic-transport",
            "gmusic-transport-secondary",
        ])
        .build();
    {
        let player = Rc::clone(&player);
        let playback_state = Rc::clone(&playback_state);
        let now_playing = now_playing.clone();
        let status = status.clone();
        next.connect_clicked(move |_| {
            play_relative_track(
                1,
                Rc::clone(&player),
                Rc::clone(&playback_state),
                now_playing.clone(),
                status.clone(),
            );
        });
    }

    let current_time = gtk::Label::builder()
        .label("0:00")
        .css_classes(["numeric", "dim-label"])
        .build();
    let duration = gtk::Label::builder()
        .label("0:00")
        .css_classes(["numeric", "dim-label"])
        .build();
    let seek_scale = gtk::Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 1.0);
    seek_scale.set_draw_value(false);
    seek_scale.set_hexpand(true);
    seek_scale.add_css_class("gmusic-seek-scale");
    {
        let mut state = playback_state.borrow_mut();
        state.current_time_label = Some(current_time.clone());
        state.duration_label = Some(duration.clone());
        state.seek_scale = Some(seek_scale.clone());
        update_seek_widgets(&mut state);
    }
    {
        let playback_state = Rc::clone(&playback_state);
        seek_scale.connect_change_value(move |_, _, value| {
            let mut state = playback_state.borrow_mut();
            state.is_seeking = true;
            state.position = Duration::from_secs_f64(value.max(0.0));
            update_seek_widgets(&mut state);
            glib::Propagation::Proceed
        });
    }
    {
        let player = Rc::clone(&player);
        let playback_state = Rc::clone(&playback_state);
        let gesture = gtk::GestureClick::new();
        gesture.connect_released(move |_, _, _, _| {
            let mut state = playback_state.borrow_mut();
            let target = state.position;
            state.is_seeking = false;
            let _ = player.seek(target);
        });
        seek_scale.add_controller(gesture);
    }

    let transport = gtk::Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(10)
        .valign(Align::Center)
        .hexpand(true)
        .margin_top(4)
        .margin_bottom(4)
        .build();
    controls.append(&previous);
    controls.append(&play_pause);
    controls.append(&next);
    transport.append(&controls);
    transport.append(&current_time);
    transport.append(&seek_scale);
    transport.append(&duration);
    bar.set_center_widget(Some(&transport));
    bar
}

fn choose_and_scan_folder(
    window: &adw::ApplicationWindow,
    repository: Rc<RefCell<CatalogRepository>>,
    player: Rc<GstPlayer>,
    navigation: NavigationWidgets,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
) {
    let dialog = gtk::FileDialog::builder()
        .title("Add Music Folder")
        .accept_label("Scan")
        .modal(true)
        .build();

    dialog.select_folder(Some(window), None::<&gio::Cancellable>, move |result| {
        let Ok(file) = result else {
            return;
        };

        let Some(path) = file.path() else {
            status.set_label("Could not read selected folder path.");
            return;
        };

        start_folder_scan_job(
            Rc::clone(&repository),
            Rc::clone(&player),
            navigation.clone(),
            track_list.clone(),
            Rc::clone(&render_generation),
            Rc::clone(&search_text),
            Rc::clone(&track_collection),
            Rc::clone(&playback_state),
            status.clone(),
            path,
        );
    });
}

fn start_folder_scan_job(
    repository: Rc<RefCell<CatalogRepository>>,
    player: Rc<GstPlayer>,
    navigation: NavigationWidgets,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    path: PathBuf,
) {
    let paths = repository.borrow().paths().clone();
    let description = path.display().to_string();
    start_scan_job(
        repository,
        player,
        navigation,
        track_list,
        render_generation,
        search_text,
        track_collection,
        playback_state,
        status,
        format!("Scanning {description}..."),
        move || scan_folder_with_paths(paths, &path),
    );
}

fn start_rescan_job(
    repository: Rc<RefCell<CatalogRepository>>,
    player: Rc<GstPlayer>,
    navigation: NavigationWidgets,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
) {
    let paths = repository.borrow().paths().clone();
    start_scan_job(
        repository,
        player,
        navigation,
        track_list,
        render_generation,
        search_text,
        track_collection,
        playback_state,
        status,
        "Rescanning all sources...".to_string(),
        move || rescan_sources_with_paths(paths),
    );
}

fn start_scan_job<F>(
    repository: Rc<RefCell<CatalogRepository>>,
    _player: Rc<GstPlayer>,
    navigation: NavigationWidgets,
    track_list: TrackListView,
    render_generation: Rc<Cell<u64>>,
    search_text: Rc<RefCell<String>>,
    track_collection: Rc<RefCell<TrackCollection>>,
    playback_state: Rc<RefCell<PlaybackUiState>>,
    status: gtk::Label,
    message: String,
    work: F,
) where
    F: FnOnce() -> anyhow::Result<usize> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    navigation.settings.add_button.set_sensitive(false);
    navigation.settings.rescan_button.set_sensitive(false);
    navigation.settings.scan_progress.set_fraction(0.0);
    navigation.settings.scan_progress.set_visible(true);
    navigation.settings.scan_status.set_label(&message);
    status.set_label(&message);

    thread::spawn(move || {
        let result = work();
        let _ = sender.send(result);
    });

    glib::timeout_add_local(Duration::from_millis(120), move || {
        match receiver.try_recv() {
            Ok(Ok(imported)) => {
                navigation.settings.scan_progress.set_visible(false);
                navigation.settings.add_button.set_sensitive(true);
                navigation.settings.rescan_button.set_sensitive(true);
                navigation
                    .settings
                    .scan_status
                    .set_label(&format!("Scan complete. Imported {imported} tracks."));
                status.set_label(&format!("Scan complete. Imported {imported} tracks."));
                load_tracks_async(
                    Rc::clone(&repository),
                    track_list.clone(),
                    Rc::clone(&render_generation),
                    Rc::clone(&search_text),
                    Rc::clone(&track_collection),
                    Rc::clone(&playback_state),
                    status.clone(),
                );
                refresh_settings_page(
                    Rc::clone(&repository),
                    navigation.clone(),
                    status.clone(),
                    theme_preference_from_index(navigation.settings.appearance_row.selected()),
                );
                glib::ControlFlow::Break
            }
            Ok(Err(error)) => {
                navigation.settings.scan_progress.set_visible(false);
                navigation.settings.add_button.set_sensitive(true);
                navigation.settings.rescan_button.set_sensitive(true);
                navigation
                    .settings
                    .scan_status
                    .set_label(&format!("Scan failed: {error}"));
                status.set_label(&format!("Scan failed: {error}"));
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                navigation.settings.scan_progress.set_visible(false);
                navigation.settings.add_button.set_sensitive(true);
                navigation.settings.rescan_button.set_sensitive(true);
                navigation
                    .settings
                    .scan_status
                    .set_label("Scan failed: worker disconnected.");
                status.set_label("Scan failed: worker disconnected.");
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => {
                navigation.settings.scan_progress.pulse();
                glib::ControlFlow::Continue
            }
        }
    });
}

fn scan_folder_with_paths(paths: RepositoryPaths, path: &Path) -> anyhow::Result<usize> {
    let mut repository = CatalogRepository::open(paths)?;
    import_folder(&mut repository, path)
}

fn import_folder(repository: &mut CatalogRepository, path: &Path) -> anyhow::Result<usize> {
    let source_id = format!("folder-{}", stable_path_key(path));
    let source_name = source_name_from_path(path);

    if is_probable_network_mount(path) {
        let source = MountedSmbSource::new(source_id, source_name, path);
        repository.import_scan(source.scan()?)
    } else {
        let source = LocalSource::new(source_id, source_name, path);
        repository.import_scan(source.scan()?)
    }
}

fn rescan_sources_with_paths(paths: RepositoryPaths) -> anyhow::Result<usize> {
    let mut repository = CatalogRepository::open(paths)?;
    let sources = repository.list_sources()?;
    let mut imported = 0;

    for source in sources {
        match source.kind {
            SourceKind::Local | SourceKind::Smb => {
                let Some(path) = path_from_file_uri(&source.uri) else {
                    continue;
                };
                imported += import_folder(&mut repository, &path)?;
            }
            SourceKind::Dlna => {}
        }
    }

    Ok(imported)
}

fn auto_import_music_dir(
    repository: &Rc<RefCell<CatalogRepository>>,
    navigation: &NavigationWidgets,
    track_list: &TrackListView,
    render_generation: &Rc<Cell<u64>>,
    search_text: &Rc<RefCell<String>>,
    track_collection: &Rc<RefCell<TrackCollection>>,
    playback_state: &Rc<RefCell<PlaybackUiState>>,
    player: &Rc<GstPlayer>,
    status: &gtk::Label,
    now_playing: Option<NowPlayingWidgets>,
) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let music_dir = PathBuf::from(home).join("Music");
    if !music_dir.exists() {
        return;
    }

    let Some(_now_playing) = now_playing else {
        return;
    };

    start_folder_scan_job(
        Rc::clone(repository),
        Rc::clone(player),
        navigation.clone(),
        track_list.clone(),
        Rc::clone(render_generation),
        Rc::clone(search_text),
        Rc::clone(track_collection),
        Rc::clone(playback_state),
        status.clone(),
        music_dir,
    );
}

fn is_probable_network_mount(path: &Path) -> bool {
    let value = path.to_string_lossy();
    value.starts_with("/run/user/")
        || value.starts_with("/mnt/")
        || value.starts_with("/media/")
        || value.contains("/smb-share:")
}

fn path_from_file_uri(uri: &str) -> Option<PathBuf> {
    uri.strip_prefix("file://").map(PathBuf::from)
}

fn stable_path_key(path: &Path) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    path.to_string_lossy().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::{
        CoverSearchCandidate, LyricsSearchCandidate, clean_album_folder, clean_filename_value,
        cover_search_candidates, lyrics_search_candidates, parse_lrc_timestamp,
        parse_synced_lyrics, split_artist_title,
    };
    use gmusic_core::{MediaAvailability, Track};
    use std::time::Duration;

    fn track_with_path(file_uri: &str) -> Track {
        Track {
            id: "track".to_string(),
            source_id: "source".to_string(),
            album_id: None,
            artist_id: None,
            title: "Unknown Track".to_string(),
            album: None,
            artist: None,
            genre: None,
            release_year: None,
            duration_secs: None,
            disc_number: None,
            track_number: None,
            file_uri: file_uri.to_string(),
            availability: MediaAvailability::Available,
            has_embedded_lyrics: false,
            cover_art_uri: None,
        }
    }

    #[test]
    fn cleans_common_filename_noise_for_lyrics_search() {
        assert_eq!(
            clean_filename_value("01 - The_Artist - The.Song (Remastered 2011)"),
            "The Artist - The Song"
        );
        assert_eq!(clean_filename_value("07_song-name [Explicit]"), "song-name");
    }

    #[test]
    fn splits_artist_and_title_from_filename() {
        assert_eq!(
            split_artist_title("The Artist - The Song"),
            (Some("The Artist".to_string()), Some("The Song".to_string()))
        );
    }

    #[test]
    fn adds_filename_derived_lyrics_candidates() {
        let mut track =
            track_with_path("file:///music/The Artist/The Album/01 - The Artist - The Song.flac");
        track.title = "Unknown Track".to_string();

        let candidates = lyrics_search_candidates(&track);
        assert!(candidates.contains(&LyricsSearchCandidate {
            title: "The Song".to_string(),
            artist: Some("The Artist".to_string()),
            album: None,
        }));
    }

    #[test]
    fn cleans_album_folder_noise_for_cover_search() {
        assert_eq!(
            clean_album_folder("(1999) The Artist - The Album [Deluxe]").as_deref(),
            Some("The Album")
        );
    }

    #[test]
    fn adds_path_derived_cover_candidates() {
        let track = track_with_path(
            "file:///music/The Artist/(1999) The Artist - The Album/01 - First Song.flac",
        );

        let candidates = cover_search_candidates(&track);
        assert!(candidates.contains(&CoverSearchCandidate {
            album: "The Album".to_string(),
            artist: Some("The Artist".to_string()),
        }));
    }

    #[test]
    fn parses_lrc_timestamps() {
        assert_eq!(
            parse_lrc_timestamp("01:02.34"),
            Some(Duration::from_millis(62_340))
        );
        assert_eq!(
            parse_lrc_timestamp("00:03.456"),
            Some(Duration::from_millis(3_456))
        );
        assert_eq!(parse_lrc_timestamp("00:61.00"), None);
    }

    #[test]
    fn parses_synced_lyrics_lines() {
        let lines = parse_synced_lyrics("[00:01.00][00:02.50]Hello\n[00:05.00]World");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "Hello");
        assert_eq!(lines[1].at, Duration::from_millis(2_500));
        assert_eq!(lines[2].text, "World");
    }
}
