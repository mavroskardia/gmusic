use rand::rng;
use rand::seq::SliceRandom;

use crate::models::{PlaybackMode, RepeatMode, Track};

#[derive(Debug, Clone)]
pub struct QueueEntry {
    pub track: Track,
}

#[derive(Debug, Clone, Copy)]
pub enum PlaybackCommand {
    Play,
    Pause,
    Next,
    Previous,
}

#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    pub current: Option<Track>,
    pub queue_len: usize,
    pub position: usize,
    pub playback_mode: PlaybackMode,
    pub repeat_mode: RepeatMode,
    pub crossfade_seconds: u8,
    pub is_playing: bool,
}

pub struct PlaybackController {
    queue: Vec<QueueEntry>,
    current_index: Option<usize>,
    playback_mode: PlaybackMode,
    repeat_mode: RepeatMode,
    crossfade_seconds: u8,
    is_playing: bool,
}

impl Default for PlaybackController {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            current_index: None,
            playback_mode: PlaybackMode::Sequential,
            repeat_mode: RepeatMode::Off,
            crossfade_seconds: 6,
            is_playing: false,
        }
    }
}

impl PlaybackController {
    pub fn set_queue(&mut self, tracks: Vec<Track>) {
        self.queue = tracks
            .into_iter()
            .map(|track| QueueEntry { track })
            .collect();
        self.current_index = (!self.queue.is_empty()).then_some(0);
    }

    pub fn queue(&self) -> &[QueueEntry] {
        &self.queue
    }

    pub fn set_shuffle(&mut self, enabled: bool) {
        self.playback_mode = if enabled {
            self.queue.shuffle(&mut rng());
            PlaybackMode::Shuffle
        } else {
            PlaybackMode::Sequential
        };
        self.current_index = (!self.queue.is_empty()).then_some(0);
    }

    pub fn set_repeat(&mut self, repeat_mode: RepeatMode) {
        self.repeat_mode = repeat_mode;
    }

    pub fn set_crossfade_seconds(&mut self, seconds: u8) {
        self.crossfade_seconds = seconds.min(12);
    }

    pub fn execute(&mut self, command: PlaybackCommand) {
        match command {
            PlaybackCommand::Play => self.is_playing = self.current_track().is_some(),
            PlaybackCommand::Pause => self.is_playing = false,
            PlaybackCommand::Next => self.advance(1),
            PlaybackCommand::Previous => self.rewind(),
        }
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.current_index
            .and_then(|index| self.queue.get(index))
            .map(|entry| &entry.track)
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        PlaybackSnapshot {
            current: self.current_track().cloned(),
            queue_len: self.queue.len(),
            position: self.current_index.unwrap_or_default(),
            playback_mode: self.playback_mode,
            repeat_mode: self.repeat_mode,
            crossfade_seconds: self.crossfade_seconds,
            is_playing: self.is_playing,
        }
    }

    fn advance(&mut self, step: usize) {
        if self.queue.is_empty() {
            self.current_index = None;
            self.is_playing = false;
            return;
        }

        let Some(index) = self.current_index else {
            self.current_index = Some(0);
            return;
        };

        let next = index + step;
        self.current_index = if next < self.queue.len() {
            Some(next)
        } else {
            match self.repeat_mode {
                RepeatMode::Off => Some(self.queue.len().saturating_sub(1)),
                RepeatMode::Queue | RepeatMode::Track => Some(0),
            }
        };
    }

    fn rewind(&mut self) {
        self.current_index = match self.current_index {
            Some(0) if self.repeat_mode == RepeatMode::Queue => {
                Some(self.queue.len().saturating_sub(1))
            }
            Some(0) => Some(0),
            Some(index) => Some(index - 1),
            None => (!self.queue.is_empty()).then_some(0),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::PlaybackController;
    use crate::models::{MediaAvailability, RepeatMode, Track};

    fn track(id: &str) -> Track {
        Track {
            id: id.to_string(),
            source_id: "source".to_string(),
            album_id: None,
            artist_id: None,
            title: id.to_string(),
            album: None,
            artist: None,
            genre: None,
            release_year: None,
            duration_secs: None,
            disc_number: None,
            track_number: None,
            file_uri: format!("file:///{}", id),
            availability: MediaAvailability::Available,
            has_embedded_lyrics: false,
            cover_art_uri: None,
        }
    }

    #[test]
    fn shuffle_keeps_queue_items() {
        let mut controller = PlaybackController::default();
        controller.set_queue(vec![track("a"), track("b"), track("c")]);
        controller.set_shuffle(true);

        let mut ids: Vec<_> = controller
            .queue()
            .iter()
            .map(|entry| entry.track.id.clone())
            .collect();
        ids.sort();

        assert_eq!(ids, vec!["a", "b", "c"]);
        assert!(controller.current_track().is_some());
    }

    #[test]
    fn repeat_queue_wraps_previous() {
        let mut controller = PlaybackController::default();
        controller.set_queue(vec![track("a"), track("b")]);
        controller.set_repeat(RepeatMode::Queue);
        controller.execute(super::PlaybackCommand::Previous);

        assert_eq!(
            controller.current_track().map(|track| track.id.as_str()),
            Some("b")
        );
    }
}
