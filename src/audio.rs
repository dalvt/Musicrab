use std::{
    ffi::OsString,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    time::Duration,
};

use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};
use serde::{Deserialize, Serialize};

use crate::settings::PlaybackSession;

pub const INITIAL_VOLUME: f32 = 0.8;
pub const SUPPORTED_EXTENSIONS: [&str; 5] = ["mp3", "flac", "wav", "ogg", "oga"];
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

pub enum Command {
    Open {
        paths: Vec<PathBuf>,
        start: QueueStart,
    },
    LoadPlaylist(Vec<PathBuf>),
    SnapshotQueue(Sender<Vec<OsString>>),
    PlayTrack(i32),
    MoveTrack(i32, Direction),
    RemoveTrack(i32),
    PreviousTrack(Navigation),
    NextTrack(Navigation),
    TogglePlayback,
    ToggleShuffle,
    CycleRepeat,
    #[cfg(target_os = "linux")]
    SetShuffle(bool),
    #[cfg(target_os = "linux")]
    SetRepeat(RepeatMode),
    #[cfg(target_os = "linux")]
    Play,
    #[cfg(target_os = "linux")]
    Pause,
    #[cfg(target_os = "linux")]
    Stop,
    Seek(f32),
    SetVolume(f32),
    Shutdown,
}

pub enum QueueStart {
    Track(usize),
    InOrder,
    Shuffled,
}

pub enum Navigation {
    Play,
    PreservePlaybackState,
    Pause,
}

pub enum Direction {
    Previous,
    Next,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(i32)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

pub enum QueueChange {
    Replace(Vec<(i32, String)>),
    Swap(usize, usize),
    Remove(usize),
}

pub enum TrackChange {
    Selected(QueueEntry),
    Cleared,
}

pub struct Update {
    pub queue_change: Option<QueueChange>,
    pub shuffle_view: Option<Vec<usize>>,
    pub current_track: Option<usize>,
    pub track_change: Option<TrackChange>,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub playing: bool,
    pub stopped: bool,
    pub can_go_previous: bool,
    pub can_go_next: bool,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub seek_finished: bool,
    pub notice: Option<String>,
}

#[derive(Clone)]
pub struct QueueEntry {
    id: i32,
    pub path: PathBuf,
    pub title: String,
}

impl QueueEntry {
    fn new(id: i32, path: PathBuf) -> Self {
        let path = if path.is_relative() {
            std::path::absolute(&path).unwrap_or(path)
        } else {
            path
        };
        let title = title_from_path(&path);
        Self { id, path, title }
    }
}

pub fn title_from_path(path: &Path) -> String {
    path.file_stem()
        .or_else(|| path.file_name())
        .filter(|stem| !stem.is_empty())
        .map_or_else(
            || "Untitled track".into(),
            |stem| stem.to_string_lossy().into_owned(),
        )
}

struct Track {
    index: usize,
    duration: Option<Duration>,
    // The timestamp at which the current stream was opened, or the paused position.
    start_position: Duration,
    finished: bool,
}

type AudioDecoder = Decoder<BufReader<File>>;

struct DecodedTrack {
    index: usize,
    source: AudioDecoder,
}

struct Output {
    player: Player,
    device: MixerDeviceSink,
}

struct Playback {
    queue: Vec<QueueEntry>,
    next_id: i32,
    save_session: bool,
    shuffled: Option<Vec<usize>>,
    repeat: RepeatMode,
    track: Option<Track>,
    output: Option<Output>,
    volume: f32,
}

impl Playback {
    fn new(volume: f32) -> Self {
        Self {
            queue: Vec::new(),
            next_id: 0,
            save_session: false,
            shuffled: None,
            repeat: RepeatMode::Off,
            track: None,
            output: None,
            volume,
        }
    }

    fn replace_queue(
        &mut self,
        paths: Vec<PathBuf>,
        start: QueueStart,
        navigation: Navigation,
    ) -> (Option<QueueChange>, String) {
        let queue: Vec<_> = paths.into_iter().map(|path| self.entry(path)).collect();
        let (first, wrap_end) = match start {
            QueueStart::Track(index) => (index, 0),
            QueueStart::Shuffled if !queue.is_empty() => {
                let index = fastrand::usize(..queue.len());
                (index, index)
            }
            QueueStart::InOrder | QueueStart::Shuffled => (0, 0),
        };
        let (decoded, notice) = find_track(&queue, (first..queue.len()).chain(0..wrap_end));
        if let Some(decoded) = decoded {
            if let Err(error) = self.start_track(decoded, navigation) {
                return (None, error);
            }
        } else if matches!(navigation, Navigation::Pause) {
            self.output = None;
            self.track = None;
        } else {
            return (None, notice);
        }
        self.queue = queue;
        self.save_session = true;
        match start {
            QueueStart::InOrder => self.shuffled = None,
            QueueStart::Shuffled => self.shuffled = Some(Vec::new()),
            QueueStart::Track(_) => {}
        }
        self.rebuild_order();
        (Some(self.queue_replaced()), notice)
    }

    fn restore(&mut self, session: PlaybackSession) -> (Option<QueueChange>, String) {
        self.queue = session
            .paths
            .into_iter()
            .map(|path| self.entry(path.into()))
            .collect();
        self.shuffled = session
            .shuffle_order
            .filter(|order| session.shuffle && valid_shuffle_order(order, self.queue.len()));
        let start = session.current_track.map_or(0, |index| {
            self.ordered_position(index.min(self.queue.len()))
        });
        let indices = (start..self.queue.len())
            .chain((0..start).rev())
            .map(|position| self.ordered_index(position));
        let (decoded, notice) = find_track(&self.queue, indices);
        if let Some(decoded) = decoded {
            let duration = decoded.source.total_duration();
            let position = if Some(decoded.index) == session.current_track {
                duration.map_or(session.position, |duration| session.position.min(duration))
            } else {
                Duration::ZERO
            };
            self.track = Some(Track {
                index: decoded.index,
                duration,
                start_position: position,
                finished: false,
            });
            self.save_session = true;
        }
        if session.shuffle && self.shuffled.is_none() {
            self.shuffled = Some(Vec::new());
            self.rebuild_order();
        }
        self.repeat = session.repeat;
        (Some(self.queue_replaced()), notice)
    }

    fn entry(&mut self, path: PathBuf) -> QueueEntry {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        QueueEntry::new(id, path)
    }

    fn into_session(self) -> Option<PlaybackSession> {
        if !self.save_session {
            return None;
        }
        let current_track = self.current_index();
        let position = self.position();
        let paths = self
            .queue
            .into_iter()
            .map(|entry| entry.path.into_os_string())
            .collect();
        Some(PlaybackSession {
            paths,
            current_track,
            position,
            shuffle: self.shuffled.is_some(),
            shuffle_order: self.shuffled,
            repeat: self.repeat,
        })
    }

    fn queue_replaced(&self) -> QueueChange {
        QueueChange::Replace(
            self.queue
                .iter()
                .map(|entry| (entry.id, entry.title.clone()))
                .collect(),
        )
    }

    fn current_index(&self) -> Option<usize> {
        self.track.as_ref().map(|track| track.index)
    }

    fn active_entry(&self) -> Option<&QueueEntry> {
        self.current_index().map(|index| &self.queue[index])
    }

    fn index_of(&self, id: i32) -> Option<usize> {
        self.queue.iter().position(|entry| entry.id == id)
    }

    fn move_track(&mut self, id: i32, direction: Direction) -> Option<QueueChange> {
        let from = self.ordered_position(self.index_of(id)?);
        let to = match direction {
            Direction::Previous => from.checked_sub(1)?,
            Direction::Next if from + 1 < self.queue.len() => from + 1,
            Direction::Next => return None,
        };
        let first_upcoming = self
            .current_index()
            .map_or(0, |index| self.ordered_position(index) + 1);
        if let Some(order) = &mut self.shuffled {
            if from >= first_upcoming && to >= first_upcoming {
                order.swap(from, to);
                self.save_session = true;
            }
            return None;
        }
        self.queue.swap(from, to);
        let swapped = |index| {
            if index == from {
                to
            } else if index == to {
                from
            } else {
                index
            }
        };
        if let Some(track) = &mut self.track {
            track.index = swapped(track.index);
        }
        self.save_session = true;
        Some(QueueChange::Swap(from, to))
    }

    fn remove_track(&mut self, id: i32) -> Option<(QueueChange, String)> {
        let index = self.index_of(id)?;
        let position = self.ordered_position(index);
        self.queue.remove(index);
        if let Some(order) = &mut self.shuffled {
            order.retain(|&entry| entry != index);
            for entry in order.iter_mut().filter(|entry| **entry > index) {
                *entry -= 1;
            }
        }
        self.save_session = true;
        let mut notice = String::new();
        if let Some(track) = &mut self.track {
            if track.index == index {
                let neighbors = (position..self.queue.len()).chain((0..position).rev());
                let (decoded, failure) = find_track(
                    &self.queue,
                    neighbors.map(|position| self.ordered_index(position)),
                );
                let (started, message) =
                    self.start_candidate(decoded, Navigation::PreservePlaybackState, failure);
                if !started {
                    self.output = None;
                    self.track = None;
                }
                notice = message;
            } else if track.index > index {
                track.index -= 1;
            }
        }
        Some((QueueChange::Remove(index), notice))
    }

    fn rebuild_order(&mut self) {
        let current = self.current_index();
        if let Some(order) = &mut self.shuffled {
            order.clear();
            order.extend(0..self.queue.len());
            fastrand::shuffle(order);
            if let Some(position) = order.iter().position(|&index| Some(index) == current) {
                order.swap(0, position);
            }
        }
    }

    fn set_shuffle(&mut self, shuffle: bool) {
        if self.shuffled.is_some() != shuffle {
            self.shuffled = shuffle.then(Vec::new);
            self.rebuild_order();
            self.save_session = true;
        }
    }

    fn set_repeat(&mut self, repeat: RepeatMode) {
        if self.repeat != repeat {
            self.repeat = repeat;
            self.save_session = true;
        }
    }

    fn cycle_repeat(&mut self) {
        self.set_repeat(match self.repeat {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        });
    }

    fn start_track(&mut self, decoded: DecodedTrack, navigation: Navigation) -> Result<(), String> {
        let duration = decoded.source.total_duration();
        let stopped = match navigation {
            Navigation::Pause => {
                self.output = None;
                false
            }
            Navigation::PreservePlaybackState if self.output.is_none() => self.is_stopped(),
            _ => {
                self.start_output(decoded.source)?;
                false
            }
        };
        self.track = Some(Track {
            index: decoded.index,
            duration,
            start_position: Duration::ZERO,
            finished: stopped,
        });
        self.save_session = true;
        Ok(())
    }

    fn start_output(&mut self, source: AudioDecoder) -> Result<(), String> {
        let device = match self.output.take() {
            Some(Output { player, device }) => {
                drop(player);
                device
            }
            None => {
                let mut device = DeviceSinkBuilder::open_default_sink()
                    .map_err(|error| format!("Could not open the audio output. {error}"))?;
                device.log_on_drop(false);
                device
            }
        };
        let player = Player::connect_new(device.mixer());
        player.set_volume(self.volume);
        player.append(source);
        self.output = Some(Output { player, device });
        Ok(())
    }

    fn play_candidates(
        &mut self,
        indices: impl Iterator<Item = usize>,
        navigation: Navigation,
    ) -> (bool, String) {
        let (decoded, notice) = find_track(&self.queue, indices);
        self.start_candidate(decoded, navigation, notice)
    }

    fn start_candidate(
        &mut self,
        decoded: Option<DecodedTrack>,
        navigation: Navigation,
        notice: String,
    ) -> (bool, String) {
        match decoded {
            Some(decoded) => match self.start_track(decoded, navigation) {
                Ok(()) => (true, notice),
                Err(error) => (false, error),
            },
            None => (false, notice),
        }
    }

    fn play_track(&mut self, id: i32) -> Option<String> {
        let index = self.index_of(id)?;
        let (_, notice) = self.play_candidates(std::iter::once(index), Navigation::Play);
        Some(notice)
    }

    fn shuffle_view(&self) -> Option<&[usize]> {
        let order = self.shuffled.as_deref()?;
        let first = self
            .current_index()
            .map_or(0, |index| self.ordered_position(index));
        Some(&order[first..])
    }

    fn snapshot_queue(&self) -> Vec<OsString> {
        let path = |entry: &QueueEntry| entry.path.clone().into_os_string();
        match self.shuffle_view() {
            Some(order) => order
                .iter()
                .map(|&index| path(&self.queue[index]))
                .collect(),
            None => self.queue.iter().map(path).collect(),
        }
    }

    fn ordered_index(&self, position: usize) -> usize {
        self.shuffled
            .as_ref()
            .map_or(position, |order| order[position])
    }

    fn ordered_position(&self, index: usize) -> usize {
        self.shuffled
            .as_ref()
            .and_then(|order| order.iter().position(|&entry| entry == index))
            .unwrap_or(index)
    }

    fn navigate(&mut self, direction: Direction, navigation: Navigation) -> (bool, String) {
        let len = self.queue.len();
        let wrap = self.repeat == RepeatMode::All;
        let cursor = self
            .current_index()
            .map(|index| self.ordered_position(index));
        let (decoded, notice) = match (direction, cursor) {
            (Direction::Next, cursor) => {
                let start = cursor.map_or(0, |position| position + 1);
                let wrap_end = if wrap { start } else { 0 };
                let indices = (start..len).chain(0..wrap_end);
                find_track(
                    &self.queue,
                    indices.map(|position| self.ordered_index(position)),
                )
            }
            (Direction::Previous, Some(end)) => {
                let wrap_start = if wrap { end } else { len };
                let indices = (0..end).rev().chain((wrap_start..len).rev());
                find_track(
                    &self.queue,
                    indices.map(|position| self.ordered_index(position)),
                )
            }
            (Direction::Previous, None) => (None, String::new()),
        };
        self.start_candidate(decoded, navigation, notice)
    }

    fn toggle(&mut self) -> Result<(), String> {
        if self.output.is_some() {
            self.pause();
            return Ok(());
        }
        self.play()
    }

    fn play(&mut self) -> Result<(), String> {
        if self.output.is_some() {
            return Ok(());
        }
        let Some(track) = &self.track else {
            return Ok(());
        };
        let start = if track.finished || track.duration == Some(track.start_position) {
            Duration::ZERO
        } else {
            track.start_position
        };
        let source = decode_at(&self.queue[track.index].path, start)?;
        self.start_output(source)?;
        if let Some(track) = &mut self.track {
            track.start_position = start;
            track.finished = false;
        }
        Ok(())
    }

    fn pause(&mut self) {
        if self.output.is_some() {
            self.stop_output(self.position(), false);
        }
    }

    #[cfg(target_os = "linux")]
    fn stop(&mut self) {
        if self.track.as_ref().is_some_and(|track| !track.finished) {
            self.stop_output(Duration::ZERO, true);
        }
    }

    fn seek(&mut self, seconds: f32) -> Result<(), String> {
        let Some(track) = &self.track else {
            return Ok(());
        };
        let Some(duration) = track.duration else {
            return Ok(());
        };
        let Ok(position) = Duration::try_from_secs_f32(seconds) else {
            return Ok(());
        };
        let position = position.min(duration);
        // The last slider value is represented as f32 and may round down.
        if seconds >= duration.as_secs_f32() {
            self.stop_output(duration, true);
            return Ok(());
        }
        if self.output.is_some() {
            let source = decode_at(&self.queue[track.index].path, position)?;
            self.start_output(source)?;
        }
        if let Some(track) = &mut self.track {
            track.start_position = position;
            track.finished = false;
        }
        Ok(())
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        if let Some(output) = &self.output {
            output.player.set_volume(self.volume);
        }
    }

    fn position(&self) -> Duration {
        let Some(track) = &self.track else {
            return Duration::ZERO;
        };
        let elapsed = self
            .output
            .as_ref()
            .map_or(Duration::ZERO, |output| output.player.get_pos());
        let position = track.start_position.saturating_add(elapsed);
        track
            .duration
            .map_or(position, |duration| position.min(duration))
    }

    fn stop_output(&mut self, position: Duration, finished: bool) {
        self.output = None;
        if let Some(track) = &mut self.track {
            track.start_position = position;
            track.finished = finished;
        }
    }

    fn is_stopped(&self) -> bool {
        self.track.as_ref().is_none_or(|track| track.finished)
    }

    fn finish_if_ended(&mut self) -> Option<String> {
        self.output
            .as_ref()
            .filter(|output| output.player.empty())?;
        let track = self.track.as_ref()?;
        let index = track.index;
        let end = track.duration.unwrap_or_else(|| self.position());
        let (started, notice) = if self.repeat == RepeatMode::One {
            self.play_candidates(std::iter::once(index), Navigation::Play)
        } else {
            self.navigate(Direction::Next, Navigation::Play)
        };
        if !started {
            self.stop_output(end, true);
        }
        // Keep a skip message visible if the queue ends without a new track.
        (!notice.is_empty()).then_some(notice)
    }

    fn update(
        &self,
        queue_change: Option<QueueChange>,
        previous_id: Option<i32>,
        seek_finished: bool,
        notice: Option<String>,
        refresh_shuffle: bool,
    ) -> Update {
        let current_track = self.current_index();
        let active = self.active_entry();
        let track_change = (active.map(|entry| entry.id) != previous_id).then(|| match active {
            Some(entry) => TrackChange::Selected(entry.clone()),
            None => TrackChange::Cleared,
        });
        let len = self.queue.len();
        let wrap = self.repeat == RepeatMode::All;
        let shuffle_view = if refresh_shuffle || queue_change.is_some() || track_change.is_some() {
            self.shuffle_view().map(<[usize]>::to_vec)
        } else {
            None
        };
        Update {
            queue_change,
            shuffle_view,
            current_track,
            track_change,
            position: self.position(),
            duration: self.track.as_ref().and_then(|track| track.duration),
            playing: self.output.is_some(),
            stopped: self.is_stopped(),
            can_go_previous: current_track
                .is_some_and(|index| wrap || index != self.ordered_index(0)),
            can_go_next: len > 0 && (wrap || current_track != Some(self.ordered_index(len - 1))),
            shuffle: self.shuffled.is_some(),
            repeat: self.repeat,
            seek_finished,
            notice,
        }
    }
}

fn valid_shuffle_order(order: &[usize], len: usize) -> bool {
    if order.len() != len {
        return false;
    }
    let mut seen = vec![false; len];
    order.iter().all(|&index| {
        seen.get_mut(index)
            .is_some_and(|entry| !std::mem::replace(entry, true))
    })
}

fn find_track(
    queue: &[QueueEntry],
    indices: impl Iterator<Item = usize>,
) -> (Option<DecodedTrack>, String) {
    let mut first_failure = None;
    let mut failures = 0;
    let mut decoded = None;
    for index in indices {
        let Some(entry) = queue.get(index) else {
            continue;
        };
        match decode_at(&entry.path, Duration::ZERO) {
            Ok(source) => {
                decoded = Some(DecodedTrack { index, source });
                break;
            }
            Err(error) => {
                failures += 1;
                first_failure
                    .get_or_insert_with(|| format!("Could not play “{}”. {error}", entry.title));
            }
        }
    }
    let mut notice = first_failure.unwrap_or_default();
    if failures > 1 {
        notice.push_str(&format!(" {failures} files could not be played."));
    }
    (decoded, notice)
}

fn decode_at(path: &Path, position: Duration) -> Result<AudioDecoder, String> {
    let file = File::open(path).map_err(|error| format!("Could not open the file. {error}"))?;
    let mut decoder =
        Decoder::try_from(file).map_err(|error| format!("Could not read the audio. {error}"))?;
    if !position.is_zero() {
        decoder
            .try_seek(position)
            .map_err(|error| format!("Could not seek to that position. {error}"))?;
    }
    Ok(decoder)
}

pub fn run(
    commands: Receiver<Command>,
    initial_volume: f32,
    paths: Vec<PathBuf>,
    mut publish: impl FnMut(Update),
) -> Option<PlaybackSession> {
    let mut playback = Playback::new(initial_volume);
    let startup = if paths.is_empty() {
        match PlaybackSession::load() {
            Ok(session) => session.map(|session| playback.restore(session)),
            Err(error) => Some((
                None,
                format!("Could not restore the playback session. {error}"),
            )),
        }
    } else {
        Some(playback.replace_queue(paths, QueueStart::Track(0), Navigation::Play))
    };
    if let Some((change, notice)) = startup {
        publish(playback.update(change, None, false, Some(notice), false));
    }

    loop {
        let command = if playback.output.is_some() {
            match commands.recv_timeout(PROGRESS_INTERVAL) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            }
        };

        let previous_id = playback.active_entry().map(|entry| entry.id);
        let previous_shuffle = playback.shuffled.is_some();
        let moved_track = matches!(command, Some(Command::MoveTrack(..)));
        let mut queue_change = None;
        let seek_finished = match command {
            Some(
                Command::Seek(_)
                | Command::Open { .. }
                | Command::LoadPlaylist(_)
                | Command::PlayTrack(_)
                | Command::PreviousTrack(_)
                | Command::NextTrack(_),
            ) => true,
            #[cfg(target_os = "linux")]
            Some(Command::Stop) => true,
            _ => false,
        };
        let notice = match command {
            Some(Command::Open { paths, start }) => {
                let (change, notice) = playback.replace_queue(paths, start, Navigation::Play);
                queue_change = change;
                Some(notice)
            }
            Some(Command::LoadPlaylist(paths)) => {
                let (change, notice) =
                    playback.replace_queue(paths, QueueStart::Track(0), Navigation::Pause);
                queue_change = change;
                Some(notice)
            }
            Some(Command::SnapshotQueue(reply)) => {
                let _ = reply.send(playback.snapshot_queue());
                continue;
            }
            Some(Command::PlayTrack(id)) => playback.play_track(id),
            Some(Command::MoveTrack(id, direction)) => {
                queue_change = playback.move_track(id, direction);
                None
            }
            Some(Command::RemoveTrack(id)) => playback.remove_track(id).map(|(change, notice)| {
                queue_change = Some(change);
                notice
            }),
            Some(Command::PreviousTrack(navigation)) => {
                Some(playback.navigate(Direction::Previous, navigation).1)
            }
            Some(Command::NextTrack(navigation)) => {
                Some(playback.navigate(Direction::Next, navigation).1)
            }
            Some(Command::TogglePlayback) => Some(playback.toggle().err().unwrap_or_default()),
            Some(Command::ToggleShuffle) => {
                playback.set_shuffle(playback.shuffled.is_none());
                None
            }
            Some(Command::CycleRepeat) => {
                playback.cycle_repeat();
                None
            }
            #[cfg(target_os = "linux")]
            Some(Command::SetShuffle(shuffle)) => {
                playback.set_shuffle(shuffle);
                None
            }
            #[cfg(target_os = "linux")]
            Some(Command::SetRepeat(repeat)) => {
                playback.set_repeat(repeat);
                None
            }
            #[cfg(target_os = "linux")]
            Some(Command::Play) => Some(playback.play().err().unwrap_or_default()),
            #[cfg(target_os = "linux")]
            Some(Command::Pause) => {
                playback.pause();
                None
            }
            #[cfg(target_os = "linux")]
            Some(Command::Stop) => {
                playback.stop();
                None
            }
            Some(Command::Seek(position)) => {
                Some(playback.seek(position).err().unwrap_or_default())
            }
            Some(Command::SetVolume(volume)) => {
                playback.set_volume(volume);
                None
            }
            Some(Command::Shutdown) => break,
            None => playback.finish_if_ended(),
        };
        let refresh_shuffle = moved_track || previous_shuffle != playback.shuffled.is_some();
        publish(playback.update(
            queue_change,
            previous_id,
            seek_finished,
            notice,
            refresh_shuffle,
        ));
    }
    playback.into_session()
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Cursor, time::SystemTime};

    use super::*;

    // Mono WAV at 8 kHz with two samples: silence and half amplitude.
    const TEST_WAV: &[u8] = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0\0\0\0\x40";

    #[test]
    fn decodes_signed_16_bit_pcm_wav() {
        let samples: Vec<_> = Decoder::try_from(Cursor::new(TEST_WAV)).unwrap().collect();
        assert_eq!(samples, [0.0, 0.5]);
    }

    #[test]
    fn seeking_in_a_paused_track_keeps_the_output_closed() {
        let mut playback = Playback::new(INITIAL_VOLUME);
        playback.queue.push(QueueEntry::new(0, "track.wav".into()));
        playback.track = Some(Track {
            index: 0,
            duration: Some(Duration::from_secs(20)),
            start_position: Duration::ZERO,
            finished: false,
        });

        playback.seek(20.0).unwrap();
        assert!(playback.track.as_ref().unwrap().finished);
        playback.seek(10.0).unwrap();
        assert_eq!(playback.position(), Duration::from_secs(10));
        assert!(!playback.track.as_ref().unwrap().finished);
        assert!(playback.output.is_none());
    }

    #[test]
    fn queue_scan_uses_the_requested_order_and_skips_unreadable_files() {
        let nanos = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let folder = std::env::temp_dir().join(format!("musicrab-{}-{nanos}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let paths = ["first.wav", "unreadable.wav", "last.wav"];
        let queue: Vec<_> = paths
            .into_iter()
            .enumerate()
            .map(|(index, name)| QueueEntry::new(index as i32, folder.join(name)))
            .collect();
        fs::write(&queue[0].path, TEST_WAV).unwrap();
        fs::write(&queue[1].path, b"not audio").unwrap();
        fs::write(&queue[2].path, TEST_WAV).unwrap();

        let (next, notice) = find_track(&queue, 1..3);
        let next_index = next.map(|track| track.index);
        let (previous, previous_notice) = find_track(&queue, (0..2).rev());
        let previous_index = previous.map(|track| track.index);
        fs::remove_dir_all(folder).unwrap();

        assert_eq!(next_index, Some(2));
        assert_eq!(previous_index, Some(0));
        assert!(notice.contains("unreadable"));
        assert!(previous_notice.contains("unreadable"));
    }

    #[test]
    fn an_unreadable_replacement_preserves_the_current_queue() {
        let mut playback = Playback::new(INITIAL_VOLUME);
        playback
            .queue
            .push(QueueEntry::new(0, "existing.wav".into()));
        playback.set_shuffle(true);
        let (titles, notice) =
            playback.replace_queue(vec![PathBuf::new()], QueueStart::InOrder, Navigation::Play);

        assert!(titles.is_none());
        assert!(!notice.is_empty());
        assert_eq!(playback.queue[0].title, "existing");
        assert!(playback.shuffled.is_some());
    }

    #[test]
    fn loading_a_playlist_can_replace_the_queue_with_missing_or_no_tracks() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("missing.wav");
        let second = directory.path().join("existing.wav");
        fs::write(&second, TEST_WAV).unwrap();
        let mut playback = Playback::new(INITIAL_VOLUME);

        let (change, notice) = playback.replace_queue(
            vec![first.clone(), second],
            QueueStart::Track(0),
            Navigation::Pause,
        );
        assert!(matches!(change, Some(QueueChange::Replace(rows)) if rows.len() == 2));
        assert!(notice.contains("missing"));
        assert_eq!(playback.current_index(), Some(1));
        assert!(!playback.is_stopped());
        assert!(playback.output.is_none());

        let (change, notice) =
            playback.replace_queue(vec![first], QueueStart::Track(0), Navigation::Pause);
        assert!(matches!(change, Some(QueueChange::Replace(rows)) if rows.len() == 1));
        assert!(notice.contains("missing"));
        assert_eq!(playback.current_index(), None);
        assert!(playback.is_stopped());

        let (change, notice) =
            playback.replace_queue(Vec::new(), QueueStart::Track(0), Navigation::Pause);
        assert!(matches!(change, Some(QueueChange::Replace(rows)) if rows.is_empty()));
        assert!(notice.is_empty());
        assert!(playback.into_session().unwrap().paths.is_empty());
    }

    #[test]
    fn restoring_a_session_selects_the_saved_track_without_audio_output() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("missing.wav");
        let second = directory.path().join("existing.wav");
        fs::write(&second, TEST_WAV).unwrap();
        let session = PlaybackSession {
            paths: vec![first.into_os_string(), second.into_os_string()],
            current_track: Some(1),
            position: Duration::from_micros(125),
            shuffle: false,
            shuffle_order: None,
            repeat: RepeatMode::Off,
        };
        let mut playback = Playback::new(INITIAL_VOLUME);
        let (titles, notice) = playback.restore(PlaybackSession {
            paths: session.paths.clone(),
            shuffle_order: session.shuffle_order.clone(),
            ..session
        });
        let update = playback.update(titles, None, false, None, false);
        let Some(QueueChange::Replace(rows)) = update.queue_change else {
            panic!("restoring should publish the queue");
        };
        assert_eq!(rows, [(0, "missing".into()), (1, "existing".into())]);
        assert_eq!(update.current_track, Some(1));
        assert_eq!(update.position, session.position);
        assert!(!update.playing);
        assert!(!update.stopped);
        assert!(notice.is_empty());
        assert_eq!(playback.into_session(), Some(session));
    }

    #[test]
    fn an_unreadable_saved_track_falls_back_to_a_playable_neighbor() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("existing.wav");
        let second = directory.path().join("missing.wav");
        fs::write(&first, TEST_WAV).unwrap();
        let mut playback = Playback::new(INITIAL_VOLUME);
        let (titles, notice) = playback.restore(PlaybackSession {
            paths: vec![first.into_os_string(), second.into_os_string()],
            current_track: Some(1),
            position: Duration::from_micros(125),
            shuffle: false,
            shuffle_order: None,
            repeat: RepeatMode::Off,
        });

        let Some(QueueChange::Replace(rows)) = titles else {
            panic!("restoring should publish the queue");
        };
        assert_eq!(rows, [(0, "existing".into()), (1, "missing".into())]);
        assert!(notice.contains("missing"));
        assert!(playback.output.is_none());
        let session = playback.into_session().unwrap();
        assert_eq!(session.current_track, Some(0));
        assert_eq!(session.position, Duration::ZERO);
    }

    #[test]
    fn editing_uses_track_identity_and_saves_an_empty_queue() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("same.wav");
        fs::write(&path, TEST_WAV).unwrap();
        let mut playback = Playback::new(INITIAL_VOLUME);
        playback.replace_queue(
            vec![path.clone(), path],
            QueueStart::Track(0),
            Navigation::Pause,
        );
        let first = playback.queue[0].id;
        let second = playback.queue[1].id;
        playback.seek(0.000125).unwrap();
        assert!(matches!(
            playback.move_track(first, Direction::Next),
            Some(QueueChange::Swap(0, 1))
        ));
        assert_eq!(playback.active_entry().unwrap().id, first);
        assert_eq!(playback.position(), Duration::from_micros(125));
        assert!(
            playback
                .update(None, Some(first), false, None, false)
                .track_change
                .is_none()
        );
        assert!(playback.remove_track(first).is_some());
        assert!(playback.remove_track(first).is_none());
        assert_eq!(playback.active_entry().unwrap().id, second);
        assert!(!playback.is_stopped());
        playback.remove_track(second).unwrap();
        assert!(playback.output.is_none());
        assert!(matches!(
            playback
                .update(None, Some(second), false, None, false)
                .track_change,
            Some(TrackChange::Cleared)
        ));
        let empty = playback.into_session().unwrap();
        assert!(empty.paths.is_empty());
        assert_eq!(empty.current_track, None);
    }

    #[test]
    fn playing_the_library_applies_the_requested_order_to_every_track() {
        let directory = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..4)
            .map(|index| {
                let path = directory.path().join(format!("{index}.wav"));
                fs::write(&path, TEST_WAV).unwrap();
                path
            })
            .collect();
        let mut playback = Playback::new(INITIAL_VOLUME);

        let (change, notice) =
            playback.replace_queue(paths.clone(), QueueStart::Shuffled, Navigation::Pause);
        assert!(matches!(change, Some(QueueChange::Replace(rows)) if rows.len() == paths.len()));
        assert!(notice.is_empty());
        assert!(playback.shuffled.is_some());
        let mut visited = vec![playback.current_index().unwrap()];
        while playback.navigate(Direction::Next, Navigation::Pause).0 {
            visited.push(playback.current_index().unwrap());
        }
        visited.sort_unstable();
        assert_eq!(visited, [0, 1, 2, 3]);

        let (change, notice) =
            playback.replace_queue(paths, QueueStart::InOrder, Navigation::Pause);
        assert!(change.is_some());
        assert!(notice.is_empty());
        assert!(playback.shuffled.is_none());
        assert_eq!(playback.current_index(), Some(0));
        assert!(playback.navigate(Direction::Next, Navigation::Pause).0);
        assert_eq!(playback.current_index(), Some(1));
    }

    #[test]
    fn shuffled_queue_shows_current_and_upcoming_tracks_in_persisted_playback_order() {
        let directory = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..4)
            .map(|index| {
                let path = directory.path().join(format!("{index}.wav"));
                fs::write(&path, TEST_WAV).unwrap();
                path
            })
            .collect();
        let mut playback = Playback::new(INITIAL_VOLUME);
        playback.replace_queue(paths.clone(), QueueStart::Track(2), Navigation::Pause);
        playback.shuffled = Some(vec![2, 0, 3, 1]);
        let active = playback.active_entry().unwrap().id;
        let update = playback.update(None, Some(active), false, None, true);
        assert_eq!(update.shuffle_view, Some(vec![2, 0, 3, 1]));
        let tick = playback.update(None, Some(active), false, None, false);
        assert!(tick.shuffle_view.is_none());

        playback.move_track(active, Direction::Next);
        playback.move_track(playback.queue[0].id, Direction::Previous);
        assert_eq!(playback.shuffle_view(), Some(&[2, 0, 3, 1][..]));
        playback.move_track(playback.queue[1].id, Direction::Previous);
        assert!(playback.navigate(Direction::Next, Navigation::Pause).0);
        let update = playback.update(None, Some(active), false, None, false);
        assert_eq!(update.shuffle_view, Some(vec![0, 1, 3]));
        assert_eq!(
            playback.snapshot_queue(),
            [0, 1, 3].map(|index| paths[index].clone().into_os_string())
        );

        let session = playback.into_session().unwrap();
        let mut playback = Playback::new(INITIAL_VOLUME);
        let (change, notice) = playback.restore(session);
        assert!(notice.is_empty());
        assert_eq!(
            playback
                .update(change, None, false, None, false)
                .shuffle_view,
            Some(vec![0, 1, 3])
        );
        assert!(playback.navigate(Direction::Previous, Navigation::Pause).0);
        assert_eq!(playback.shuffle_view(), Some(&[2, 0, 1, 3][..]));
    }

    #[test]
    fn shuffled_navigation_visits_each_track_and_repeat_all_wraps() {
        let directory = tempfile::tempdir().unwrap();
        let mut playback = Playback::new(INITIAL_VOLUME);
        let paths = (0..4)
            .map(|index| {
                let path = directory.path().join(format!("{index}.wav"));
                fs::write(&path, TEST_WAV).unwrap();
                path
            })
            .collect();
        playback.replace_queue(paths, QueueStart::Track(0), Navigation::Pause);
        playback.set_shuffle(true);
        let first_upcoming = playback.ordered_index(1);
        playback.move_track(playback.queue[first_upcoming].id, Direction::Next);
        assert_eq!(playback.ordered_index(2), first_upcoming);
        playback.remove_track(1).unwrap();
        let mut visited = vec![playback.active_entry().unwrap().id];
        while playback.navigate(Direction::Next, Navigation::Pause).0 {
            visited.push(playback.active_entry().unwrap().id);
        }
        let mut ids = visited.clone();
        ids.sort_unstable();
        assert_eq!(ids, [0, 2, 3]);
        let update = playback.update(None, None, false, None, false);
        assert!(!update.can_go_next);
        assert!(update.can_go_previous);
        playback.set_repeat(RepeatMode::All);
        assert!(playback.navigate(Direction::Next, Navigation::Pause).0);
        assert_eq!(playback.active_entry().unwrap().id, visited[0]);
        assert!(playback.navigate(Direction::Previous, Navigation::Pause).0);
        assert_eq!(
            playback.active_entry().unwrap().id,
            *visited.last().unwrap()
        );
    }
}
