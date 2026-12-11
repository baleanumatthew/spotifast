//! Song-specific pitch/tempo recall. Only settled, deliberate listening votes.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use librespot_playback::player::PlayerEvent;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::pitch_tempo::{Settings, Shared};

const RECENT: usize = 5;
const MAX_SONGS: usize = 5_000;
const MAX_FILE: u64 = 16 * 1024 * 1024;

pub type SharedMemory = Arc<Mutex<Memory>>;

fn key(settings: Settings) -> (i32, i32) {
    let settings = settings.clamped();
    (
        ((settings.semitones * 100.0 + settings.cents) * 10.0).round() as i32,
        (settings.speed * 10.0).round() as i32,
    )
}

fn threshold(duration_ms: u32, parameters: Settings) -> Duration {
    if duration_ms == 0 {
        return Duration::from_secs(30);
    }
    let played_ms = (f64::from(duration_ms) * 100.0 / f64::from(parameters.clamped().speed))
        .round()
        .min(f64::from(u32::MAX)) as u32;
    crate::history::counts_after(played_ms)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Song {
    preferred: Option<Settings>,
    #[serde(default)]
    established: bool,
    recent: VecDeque<Settings>,
    touched: u64,
}

impl Song {
    fn choose(&mut self) {
        let Some(mut best) = self.recent.back().copied() else {
            return;
        };
        let count = |setting| {
            self.recent
                .iter()
                .filter(|s| key(**s) == key(setting))
                .count()
        };
        for &candidate in self.recent.iter().rev() {
            if count(candidate) > count(best) {
                best = candidate;
            }
        }
        if let Some(preferred) = self.preferred {
            let previous = count(preferred);
            if key(best) == key(preferred) {
                self.preferred = Some(best);
                self.established |= previous >= 2;
                return;
            }
            if count(best) <= previous || (self.established && count(best) < 2) {
                return;
            }
        }
        self.preferred = Some(best);
        self.established = count(best) >= 2;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct File {
    version: u32,
    songs: BTreeMap<String, Song>,
}

impl Default for File {
    fn default() -> Self {
        Self {
            version: 1,
            songs: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
struct Active {
    uri: String,
    duration_ms: u32,
    threshold: Duration,
    settled: Duration,
    manual: bool,
    voted: bool,
    parameters: Settings,
}

/// When both locks are needed, acquire memory before the shared parameters.
/// The DSP releases its parameter lock before calling into memory.
pub struct Memory {
    settings: Shared,
    file: File,
    active: Option<Active>,
    generation: u64,
    source: u64,
    allocated_source: u64,
    source_sequence: u64,
    clock: u64,
    dirty: bool,
    read_only: bool,
    failed: Arc<AtomicBool>,
}

impl std::fmt::Debug for Memory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PitchMemory")
            .field("songs", &self.file.songs.len())
            .field("active", &self.active.is_some())
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

impl Memory {
    pub fn load(path: &Path, settings: Shared) -> Self {
        let mut memory = Self::new(settings);
        match std::fs::metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return memory,
            Ok(meta) if meta.len() <= MAX_FILE => {}
            _ => {
                memory.read_only = true;
                log::warn!("pitch/tempo memory cannot be read; its file will be preserved");
                return memory;
            }
        }
        match std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<File>(&bytes).ok())
        {
            Some(mut file) if file.version == 1 => {
                for song in file.songs.values_mut() {
                    song.preferred = song.preferred.map(Settings::clamped);
                    song.established |= song.preferred.is_some();
                    song.recent.iter_mut().for_each(|s| *s = s.clamped());
                    while song.recent.len() > RECENT {
                        song.recent.pop_front();
                    }
                }
                memory.clock = file.songs.values().map(|s| s.touched).max().unwrap_or(0);
                memory.file = file;
                memory.prune();
            }
            _ => {
                memory.read_only = true;
                log::warn!("unrecognized pitch/tempo memory; its file will be preserved");
            }
        }
        memory
    }

    pub fn new(settings: Shared) -> Self {
        Self {
            settings,
            file: File::default(),
            active: None,
            generation: 0,
            source: 0,
            allocated_source: 0,
            source_sequence: 0,
            clock: 0,
            dirty: false,
            read_only: false,
            failed: Arc::default(),
        }
    }

    pub fn snapshot(&self) -> (Settings, u64) {
        (
            *self.settings.lock().unwrap_or_else(PoisonError::into_inner),
            self.generation,
        )
    }

    /// During an optimistic track change, show the incoming song's stored
    /// parameters but do not edit until the decoder has actually selected it.
    pub fn view(&self, uri: Option<&str>) -> (Settings, u64, bool) {
        let (current, generation) = self.snapshot();
        if self
            .active
            .as_ref()
            .is_some_and(|active| Some(active.uri.as_str()) == uri)
        {
            return (current, generation, true);
        }
        let shown = uri
            .and_then(|uri| self.file.songs.get(uri))
            .and_then(|song| song.preferred)
            .unwrap_or_else(|| {
                if self.active.is_none() {
                    current
                } else {
                    Settings::default()
                }
            });
        (shown, generation, false)
    }

    /// Reject edits drawn for a track that has since changed on the player thread.
    pub fn edit(&mut self, generation: u64, parameters: Settings) -> Option<Settings> {
        if generation != self.generation {
            return None;
        }
        let parameters = parameters.clamped();
        let mut settings = self.settings.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = *settings;
        if parameters != previous {
            if let Some(active) = &mut self.active {
                active.parameters = parameters;
                active.threshold = threshold(active.duration_ms, parameters);
                active.settled = Duration::ZERO;
                active.manual = true;
            }
            *settings = parameters;
        }
        Some(previous)
    }

    fn establish_current(&mut self) {
        if let Some(active) = &self.active
            && let Some(song) = self.file.songs.get_mut(&active.uri)
            && song.preferred.is_some()
            && !song.established
        {
            song.established = true;
            self.dirty = true;
        }
    }

    fn reserve_source(&mut self) -> u64 {
        self.allocated_source = self.allocated_source.wrapping_add(1);
        self.allocated_source
    }

    fn select(&mut self, source: u64, sequence: u64, uri: String, duration_ms: u32) {
        if source < self.source {
            return;
        }
        if source > self.source {
            // A replacement engine takes ownership only once it actually
            // selects a track. A failed connection must leave the old player
            // and its live adjustment alone. Resuming the same song also
            // retains its one vote and any still-temporary adjustment.
            let continuing = self.active.as_ref().is_some_and(|active| active.uri == uri);
            self.source = source;
            self.source_sequence = 0;
            if continuing {
                self.source_sequence = sequence;
                self.generation = self.generation.wrapping_add(1);
                if let Some(active) = &mut self.active {
                    active.duration_ms = duration_ms;
                    active.threshold = threshold(duration_ms, active.parameters);
                }
                return;
            }
        }
        if sequence <= self.source_sequence {
            return;
        }
        self.establish_current();
        self.source_sequence = sequence;
        self.generation = self.generation.wrapping_add(1);
        self.clock = self.clock.saturating_add(1);
        let parameters = if let Some(song) = self.file.songs.get_mut(&uri) {
            song.touched = self.clock;
            self.dirty = true;
            song.preferred.unwrap_or_default()
        } else {
            Settings::default()
        };
        *self.settings.lock().unwrap_or_else(PoisonError::into_inner) = parameters;
        self.active = Some(Active {
            uri,
            parameters,
            duration_ms,
            threshold: threshold(duration_ms, parameters),
            settled: Duration::ZERO,
            manual: false,
            voted: false,
        });
    }

    fn heard(&mut self, source: u64, duration: Duration) {
        if source != self.source {
            return;
        }
        let Some(active) = &mut self.active else {
            return;
        };
        if !active.manual {
            return;
        }
        let before = active.settled;
        active.settled = active.settled.saturating_add(duration);
        if before >= active.threshold || active.settled < active.threshold {
            return;
        }
        let song = self.file.songs.entry(active.uri.clone()).or_default();
        // Editing again during one play replaces its vote instead of creating
        // more votes. Recalled settings never create a vote of their own.
        if active.voted {
            song.recent.pop_back();
        }
        song.recent.push_back(active.parameters);
        active.voted = true;
        while song.recent.len() > RECENT {
            song.recent.pop_front();
        }
        song.touched = self.clock;
        song.choose();
        self.dirty = true;
        self.prune();
    }

    fn prune(&mut self) {
        if self.file.songs.len() <= MAX_SONGS {
            return;
        }
        let mut oldest: Vec<_> = self
            .file
            .songs
            .iter()
            .map(|(uri, song)| (song.touched, uri.clone()))
            .collect();
        oldest.sort_unstable();
        for (_, uri) in oldest.into_iter().take(self.file.songs.len() - MAX_SONGS) {
            self.file.songs.remove(&uri);
        }
        self.dirty = true;
    }

    /// Clone the bounded store, then release the audio-facing lock before
    /// encoding it or handing bytes to the background file writer.
    pub fn take_save(&mut self) -> Option<Save> {
        if self.read_only {
            return None;
        }
        let failed = self.failed.swap(false, Ordering::SeqCst);
        if !std::mem::take(&mut self.dirty) && !failed {
            return None;
        }
        Some(Save {
            file: self.file.clone(),
            failed: Arc::clone(&self.failed),
        })
    }

    #[cfg(test)]
    fn save(&mut self, files: &fastframe_file::Writer, path: &Path) {
        if let Some(save) = self.take_save() {
            save.write(files, path);
        }
    }
}

pub struct Save {
    file: File,
    failed: Arc<AtomicBool>,
}

impl Save {
    pub fn write(self, files: &fastframe_file::Writer, path: &Path) {
        match serde_json::to_string(&self.file) {
            Ok(text) => {
                let failed = self.failed;
                files.write_or(path, text, fastframe_file::Access::Private, move || {
                    failed.store(true, Ordering::SeqCst);
                });
            }
            Err(error) => {
                self.failed.store(true, Ordering::SeqCst);
                log::warn!("could not encode pitch/tempo memory: {error}");
            }
        }
    }
}

/// A private event subscription polled on the decoder thread before each
/// packet. TrackChanged is therefore seen before the new song's samples,
/// rather than waiting for a UI frame or a network response.
pub struct Source {
    memory: SharedMemory,
    id: u64,
    events: Mutex<Option<UnboundedReceiver<PlayerEvent>>>,
    announced_sequence: AtomicU64,
    decoded_sequence: AtomicU64,
}

impl Source {
    pub fn new(memory: SharedMemory) -> Arc<Self> {
        let id = memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reserve_source();
        Arc::new(Self {
            memory,
            id,
            events: Mutex::new(None),
            announced_sequence: AtomicU64::new(0),
            decoded_sequence: AtomicU64::new(0),
        })
    }

    pub fn subscribe(&self, events: UnboundedReceiver<PlayerEvent>) {
        *self.events.lock().unwrap_or_else(PoisonError::into_inner) = Some(events);
    }

    pub fn tracks(&self) -> Vec<(u64, String, u32)> {
        let mut tracks = Vec::new();
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(events) = events.as_mut() {
            while let Ok(event) = events.try_recv() {
                if let PlayerEvent::TrackChanged { audio_item } = event {
                    let sequence = self.decoded_sequence.fetch_add(1, Ordering::Relaxed) + 1;
                    tracks.push((sequence, audio_item.uri, audio_item.duration_ms));
                }
            }
        }
        tracks
    }

    /// The runtime also announces paused loads, when no audio packet arrives.
    /// Its event count matches the decoder subscription; duplicate or older
    /// announcements cannot reset an edit made while the new song was paused.
    pub fn announced(&self, item: &librespot_metadata::audio::AudioItem) {
        let sequence = self.announced_sequence.fetch_add(1, Ordering::Relaxed) + 1;
        self.select(sequence, item.uri.clone(), item.duration_ms);
    }

    pub fn select(&self, sequence: u64, uri: String, duration_ms: u32) {
        self.memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .select(self.id, sequence, uri, duration_ms);
    }

    pub fn heard(&self, samples: usize) {
        let frames = samples / usize::from(librespot_playback::NUM_CHANNELS);
        let duration =
            Duration::from_secs_f64(frames as f64 / f64::from(librespot_playback::SAMPLE_RATE));
        self.memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .heard(self.id, duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir() -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "spotifast-pitch-memory-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir(&directory).unwrap();
        directory
    }

    const A: &str = "spotify:track:0000000000000000000001";
    const B: &str = "spotify:track:0000000000000000000002";

    fn setting(semitones: f32) -> Settings {
        Settings {
            semitones,
            ..Settings::default()
        }
    }

    fn memory() -> Memory {
        Memory::new(crate::pitch_tempo::shared())
    }

    fn select(memory: &mut Memory, uri: &str) {
        memory.select(
            memory.source,
            memory.source_sequence + 1,
            uri.into(),
            180_000,
        );
    }

    fn edit(memory: &mut Memory, parameters: Settings) {
        assert!(memory.edit(memory.generation, parameters).is_some());
    }

    fn heard(memory: &mut Memory, seconds: u64) {
        memory.heard(memory.source, Duration::from_secs(seconds));
    }

    fn vote(memory: &mut Memory, parameters: Settings) {
        select(memory, A);
        // A recalled value is not itself a new deliberate choice.
        if memory.snapshot().0 == parameters {
            edit(memory, setting(parameters.semitones + 0.1));
        }
        edit(memory, parameters);
        heard(memory, 30);
    }

    #[test]
    fn unseen_songs_start_unmodified_and_brief_experiments_are_not_recalled() {
        let mut memory = memory();
        select(&mut memory, A);
        edit(&mut memory, setting(2.0));
        heard(&mut memory, 29);
        select(&mut memory, B);
        assert_eq!(memory.snapshot().0, Settings::default());
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, Settings::default());
        assert!(memory.file.songs.is_empty());
    }

    #[test]
    fn settled_parameters_are_recalled_only_for_the_same_song() {
        let mut memory = memory();
        let parameters = Settings {
            semitones: -2.0,
            cents: 31.8,
            speed: 85.0,
        };
        vote(&mut memory, parameters);
        select(&mut memory, B);
        assert_eq!(memory.snapshot().0, Settings::default());
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, parameters);
    }

    #[test]
    fn one_experiment_does_not_replace_a_favorite_and_repeated_choices_can() {
        let mut memory = memory();
        for _ in 0..8 {
            vote(&mut memory, setting(2.0));
        }
        vote(&mut memory, setting(4.0));
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(2.0));
        vote(&mut memory, setting(4.0));
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(2.0));
        vote(&mut memory, setting(4.0));
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(4.0));
        assert_eq!(memory.file.songs[A].recent.len(), RECENT);
    }

    #[test]
    fn unrelated_one_off_experiments_never_displace_an_existing_favorite() {
        let mut memory = memory();
        vote(&mut memory, setting(2.0));
        for pitch in 3..10 {
            vote(&mut memory, setting(pitch as f32));
        }
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(2.0));
        vote(&mut memory, setting(9.0));
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(9.0));
    }

    #[test]
    fn recalled_listening_does_not_reinforce_itself_or_make_adaptation_impossible() {
        let mut memory = memory();
        vote(&mut memory, setting(2.0));
        for _ in 0..20 {
            select(&mut memory, A);
            heard(&mut memory, 300);
        }
        assert_eq!(memory.file.songs[A].recent.len(), 1);
        vote(&mut memory, setting(4.0));
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(2.0), "ties keep the favorite");
        vote(&mut memory, setting(4.0));
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(4.0));
    }

    #[test]
    fn many_tweaks_in_one_play_get_only_one_vote() {
        let mut memory = memory();
        select(&mut memory, A);
        for step in 1..10 {
            edit(&mut memory, setting(step as f32));
            heard(&mut memory, 30);
        }
        assert_eq!(memory.file.songs[A].recent.len(), 1);
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(9.0));
    }

    #[test]
    fn continuous_adjustment_requires_thirty_seconds_after_the_last_edit() {
        let mut memory = memory();
        select(&mut memory, A);
        for step in 1..20 {
            edit(&mut memory, setting(step as f32 / 10.0));
            heard(&mut memory, 2);
        }
        assert!(memory.file.songs.is_empty());
        heard(&mut memory, 28);
        assert!(memory.file.songs.contains_key(A));
    }

    #[test]
    fn equivalent_pitch_representations_share_evidence() {
        let mut memory = memory();
        vote(&mut memory, setting(0.32));
        let cents = Settings {
            cents: 32.0,
            ..Settings::default()
        };
        vote(&mut memory, cents);
        assert!(memory.file.songs[A].established);
        assert_eq!(key(memory.file.songs[A].preferred.unwrap()), key(cents));
    }

    #[test]
    fn resetting_can_become_the_new_song_preference() {
        let mut memory = memory();
        vote(&mut memory, setting(2.0));
        vote(&mut memory, setting(2.0));
        vote(&mut memory, Settings::default());
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, setting(2.0));
        vote(&mut memory, Settings::default());
        vote(&mut memory, Settings::default());
        select(&mut memory, A);
        assert_eq!(memory.snapshot().0, Settings::default());
    }

    #[test]
    fn late_ui_actions_and_old_engines_cannot_edit_the_new_song() {
        let mut memory = memory();
        let old_source = memory.reserve_source();
        memory.select(old_source, 1, A.into(), 180_000);
        let generation = memory.generation;
        memory.select(old_source, 2, B.into(), 180_000);
        assert!(memory.edit(generation, setting(4.0)).is_none());
        let new_source = memory.reserve_source();
        memory.select(new_source, 1, B.into(), 180_000);
        memory.select(old_source, 3, A.into(), 180_000);
        memory.heard(old_source, Duration::from_secs(300));
        assert_eq!(memory.active.as_ref().unwrap().uri, B);
        assert_eq!(memory.snapshot().0, Settings::default());
    }

    #[test]
    fn a_failed_replacement_does_not_clear_live_settings_and_recovery_keeps_one_vote() {
        let mut memory = memory();
        let old_source = memory.reserve_source();
        memory.select(old_source, 1, A.into(), 180_000);
        edit(&mut memory, setting(2.0));
        memory.heard(old_source, Duration::from_secs(30));
        edit(&mut memory, setting(4.0));
        let generation = memory.generation;
        let replacement = memory.reserve_source();
        assert_eq!(memory.generation, generation);
        assert_eq!(
            memory.snapshot().0,
            setting(4.0),
            "constructing an engine is not a handoff"
        );
        memory.select(replacement, 1, A.into(), 180_000);
        assert_eq!(
            memory.snapshot().0,
            setting(4.0),
            "same-song recovery keeps temporary edits"
        );
        memory.heard(replacement, Duration::from_secs(30));
        assert_eq!(
            memory.file.songs[A].recent.len(),
            1,
            "recovery does not give the same play two votes"
        );
        assert_eq!(memory.file.songs[A].preferred, Some(setting(4.0)));
        memory.select(old_source, 2, B.into(), 180_000);
        assert_eq!(memory.active.as_ref().unwrap().uri, A);
    }

    #[test]
    fn optimistic_ui_shows_the_incoming_song_without_editing_the_previous_song() {
        let mut memory = memory();
        vote(&mut memory, setting(2.0));
        let generation = memory.generation;
        let (parameters, shown_generation, ready) = memory.view(Some(B));
        assert_eq!(parameters, Settings::default());
        assert_eq!(shown_generation, generation);
        assert!(!ready);
        assert_eq!(
            memory.snapshot().0,
            setting(2.0),
            "old audio keeps its own parameters until handoff"
        );
        select(&mut memory, B);
        assert!(memory.view(Some(B)).2);
        assert!(memory.edit(generation, setting(4.0)).is_none());
    }

    #[test]
    fn unknown_duration_does_not_turn_a_one_second_experiment_into_a_preference() {
        let mut memory = memory();
        memory.select(memory.source, memory.source_sequence + 1, A.into(), 0);
        edit(&mut memory, setting(2.0));
        heard(&mut memory, 1);
        assert!(memory.file.songs.is_empty());
    }

    #[test]
    fn short_songs_use_half_the_duration_instead_of_thirty_seconds() {
        let mut memory = memory();
        memory.select(memory.source, memory.source_sequence + 1, A.into(), 10_000);
        edit(&mut memory, setting(2.0));
        heard(&mut memory, 4);
        assert!(memory.file.songs.is_empty());
        heard(&mut memory, 1);
        assert!(memory.file.songs.contains_key(A));
    }

    #[test]
    fn short_song_qualification_uses_its_adjusted_playback_duration() {
        for (duration_ms, speed, expected) in [(40_000, 200.0, 10), (20_000, 50.0, 20)] {
            let mut memory = memory();
            memory.select(memory.source, 1, A.into(), duration_ms);
            edit(
                &mut memory,
                Settings {
                    speed,
                    ..Settings::default()
                },
            );
            heard(&mut memory, expected - 1);
            assert!(memory.file.songs.is_empty());
            heard(&mut memory, 1);
            assert!(memory.file.songs.contains_key(A));
        }
    }

    #[test]
    fn remembered_tracks_are_bounded_and_recently_used_ones_survive() {
        let mut memory = memory();
        for song in 0..=MAX_SONGS {
            select(&mut memory, &format!("spotify:track:{song}"));
            edit(&mut memory, setting(2.0));
            heard(&mut memory, 30);
        }
        assert_eq!(memory.file.songs.len(), MAX_SONGS);
        assert!(!memory.file.songs.contains_key("spotify:track:0"));
        assert!(
            memory
                .file
                .songs
                .contains_key(&format!("spotify:track:{MAX_SONGS}"))
        );
    }

    #[test]
    fn private_background_save_and_restart_restore_parameters_and_evidence() {
        let directory = test_dir();
        let path = directory.join("pitch-tempo.json");
        let mut memory = memory();
        vote(&mut memory, setting(2.0));
        vote(&mut memory, setting(2.0));
        let writer = fastframe_file::Writer::new();
        memory.save(&writer, &path);
        assert!(writer.flush(Duration::from_secs(5)));
        drop(writer);
        let mut restored = Memory::load(&path, crate::pitch_tempo::shared());
        assert_eq!(restored.view(Some(A)).0, setting(2.0));
        assert!(!restored.view(Some(A)).2);
        select(&mut restored, A);
        assert_eq!(restored.snapshot().0, setting(2.0));
        assert_eq!(restored.file.songs[A].recent.len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn corrupt_or_future_files_are_preserved_instead_of_overwritten() {
        let directory = test_dir();
        let path = directory.join("pitch-tempo.json");
        for original in ["not json", r#"{"version":99,"songs":{}}"#] {
            std::fs::write(&path, original).unwrap();
            let mut memory = Memory::load(&path, crate::pitch_tempo::shared());
            assert!(memory.read_only);
            vote(&mut memory, setting(2.0));
            let writer = fastframe_file::Writer::new();
            memory.save(&writer, &path);
            assert!(writer.flush(Duration::from_secs(5)));
            drop(writer);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_background_writes_retry_the_current_memory() {
        let directory = test_dir();
        let path = directory.join("pitch-tempo.json");
        std::fs::create_dir(&path).unwrap();
        let mut memory = memory();
        vote(&mut memory, setting(2.0));
        let writer = fastframe_file::Writer::new();
        memory.save(&writer, &path);
        assert!(writer.flush(Duration::from_secs(5)));
        assert!(memory.failed.load(Ordering::SeqCst));
        std::fs::remove_dir(&path).unwrap();
        memory.save(&writer, &path);
        assert!(writer.flush(Duration::from_secs(5)));
        let mut restored = Memory::load(&path, crate::pitch_tempo::shared());
        select(&mut restored, A);
        assert_eq!(restored.snapshot().0, setting(2.0));
        drop(writer);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn only_successful_output_writes_count_as_used_parameters() {
        use librespot_playback::audio_backend::{Sink, SinkError, SinkResult};
        use librespot_playback::convert::Converter;
        use librespot_playback::decoder::AudioPacket;
        struct Output(bool);
        impl Sink for Output {
            fn start(&mut self) -> SinkResult<()> {
                Ok(())
            }
            fn stop(&mut self) -> SinkResult<()> {
                Ok(())
            }
            fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
                if self.0 {
                    Err(SinkError::OnWrite("test disconnected output".into()))
                } else {
                    Ok(())
                }
            }
        }
        for (fail, discarded) in [(true, false), (false, true), (false, false)] {
            let settings = crate::pitch_tempo::shared();
            let memory = Arc::new(Mutex::new(Memory::new(Arc::clone(&settings))));
            let source = Source::new(Arc::clone(&memory));
            source.select(1, A.into(), 2_000);
            {
                let mut memory = memory.lock().unwrap();
                edit(&mut memory, setting(2.0));
                edit(&mut memory, Settings::default());
            }
            let control = crate::sink::AudioControl::new(crate::sink::DEFAULT_BUFFER_MS);
            if discarded {
                control.interrupt();
            }
            let mut sink = crate::vis::Tapped::new(
                Box::new(Output(fail)),
                control,
                crate::vis::AudioTap::new(),
                Box::new(librespot_playback::mixer::NoOpVolume),
                false,
                crate::eq::shared(),
                Arc::new(AtomicU64::new(1.0f64.to_bits())),
            )
            .with_pitch_tempo(settings)
            .with_pitch_memory(Some(source));
            let packet =
                AudioPacket::Samples(vec![0.1; librespot_playback::SAMPLE_RATE as usize * 2]);
            assert_eq!(sink.write(packet, &mut Converter::new(None)).is_err(), fail);
            assert_eq!(
                memory.lock().unwrap().file.songs.contains_key(A),
                !fail && !discarded
            );
        }
    }

    fn track_event(uri: &str) -> PlayerEvent {
        use librespot_metadata::audio::{AudioItem, UniqueFields};
        PlayerEvent::TrackChanged {
            audio_item: Box::new(AudioItem {
                track_id: librespot_core::SpotifyUri::from_uri(uri).unwrap(),
                uri: uri.into(),
                files: Default::default(),
                name: "Test".into(),
                covers: vec![],
                language: vec![],
                duration_ms: 180_000,
                is_explicit: false,
                availability: Ok(()),
                alternatives: None,
                unique_fields: UniqueFields::Track {
                    artists: librespot_metadata::artist::ArtistsWithRole(vec![]),
                    album: "Album".into(),
                    album_artists: vec![],
                    popularity: 0,
                    number: 1,
                    disc_number: 1,
                },
            }),
        }
    }

    #[test]
    fn paused_song_edits_survive_the_decoder_receiving_the_same_track_event() {
        let settings = crate::pitch_tempo::shared();
        let memory = Arc::new(Mutex::new(Memory::new(Arc::clone(&settings))));
        let source = Source::new(Arc::clone(&memory));
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        source.subscribe(receive);
        let event = track_event(A);
        if let PlayerEvent::TrackChanged { audio_item } = &event {
            source.announced(audio_item);
        }
        let generation = {
            let mut memory = memory.lock().unwrap();
            assert!(memory.view(Some(A)).2);
            edit(&mut memory, setting(2.0));
            assert!(
                memory.file.songs.is_empty(),
                "paused edits are not listening evidence"
            );
            memory.generation
        };
        send.send(event).unwrap();
        let mut processor = crate::pitch_tempo::Processor::new(Arc::clone(&settings))
            .with_memory(Arc::clone(&source));
        processor.process(&mut vec![0.1; 1024]);
        assert_eq!(memory.lock().unwrap().generation, generation);
        assert_eq!(*settings.lock().unwrap(), setting(2.0));
        source.heard(librespot_playback::SAMPLE_RATE as usize * 2 * 30);
        assert_eq!(
            memory.lock().unwrap().file.songs[A].preferred,
            Some(setting(2.0))
        );
    }

    #[test]
    fn decoder_subscription_changes_settings_before_processing_the_next_song() {
        let settings = crate::pitch_tempo::shared();
        let memory = Arc::new(Mutex::new(Memory::new(Arc::clone(&settings))));
        let source = Source::new(Arc::clone(&memory));
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        source.subscribe(receive);
        let mut processor = crate::pitch_tempo::Processor::new(Arc::clone(&settings))
            .with_memory(Arc::clone(&source));
        send.send(track_event(A)).unwrap();
        assert!(!processor.process(&mut vec![0.1; 1024]));
        {
            let mut memory = memory.lock().unwrap();
            edit(&mut memory, setting(2.0));
            heard(&mut memory, 30);
        }
        processor.process(&mut vec![0.1; 1024]);
        send.send(track_event(B)).unwrap();
        let mut next = vec![0.25; 1024];
        processor.process(&mut next);
        assert_eq!(*settings.lock().unwrap(), Settings::default());
        assert!(
            next.ends_with(&[0.25; 1024]),
            "default song samples stay unprocessed"
        );
        send.send(track_event(A)).unwrap();
        processor.process(&mut vec![0.1; 1024]);
        assert_eq!(*settings.lock().unwrap(), setting(2.0));
    }
}
