use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::Duration,
};

use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};

use crate::settings::PlaybackSession;

pub const INITIAL_VOLUME: f32 = 0.8;
pub const SUPPORTED_EXTENSIONS: [&str; 5] = ["mp3", "flac", "wav", "ogg", "oga"];
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

pub enum Command {
    Open {
        paths: Vec<PathBuf>,
        start: usize,
    },
    PlayTrack(usize),
    PreviousTrack(Navigation),
    NextTrack(Navigation),
    TogglePlayback,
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

pub enum Navigation {
    Play,
    #[cfg(target_os = "linux")]
    PreservePlaybackState,
}

pub struct Update {
    pub queue_titles: Option<Vec<String>>,
    pub current_track: Option<usize>,
    pub track_changed: Option<QueueEntry>,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub playing: bool,
    pub stopped: bool,
    pub seek_finished: bool,
    pub notice: Option<String>,
}

#[derive(Clone)]
pub struct QueueEntry {
    pub path: PathBuf,
    pub title: String,
}

impl From<PathBuf> for QueueEntry {
    fn from(path: PathBuf) -> Self {
        let title = title_from_path(&path);
        Self { path, title }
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
    track: Option<Track>,
    output: Option<Output>,
    volume: f32,
}

impl Playback {
    fn new(volume: f32) -> Self {
        Self {
            queue: Vec::new(),
            track: None,
            output: None,
            volume,
        }
    }

    fn replace_queue(
        &mut self,
        paths: Vec<PathBuf>,
        start: usize,
    ) -> (Option<Vec<String>>, String) {
        let queue: Vec<_> = paths
            .into_iter()
            .map(|path| {
                let path = if path.is_relative() {
                    std::path::absolute(&path).unwrap_or(path)
                } else {
                    path
                };
                QueueEntry::from(path)
            })
            .collect();
        let (decoded, notice) = find_track(&queue, start..queue.len());
        let Some(decoded) = decoded else {
            return (None, notice);
        };
        if let Err(error) = self.start_track(decoded, Navigation::Play) {
            return (None, error);
        }
        self.queue = queue;
        (Some(self.queue_titles()), notice)
    }

    fn restore(&mut self, session: PlaybackSession) -> (Option<Vec<String>>, String) {
        let queue: Vec<_> = session
            .paths
            .into_iter()
            .map(PathBuf::from)
            .map(QueueEntry::from)
            .collect();
        let start = session.current_track.min(queue.len());
        let indices = (start..queue.len()).chain((0..start).rev());
        let (decoded, notice) = find_track(&queue, indices);
        let Some(decoded) = decoded else {
            return (None, notice);
        };

        let duration = decoded.source.total_duration();
        let position = if decoded.index == session.current_track {
            duration.map_or(session.position, |duration| session.position.min(duration))
        } else {
            Duration::ZERO
        };
        self.queue = queue;
        self.track = Some(Track {
            index: decoded.index,
            duration,
            start_position: position,
            finished: false,
        });
        (Some(self.queue_titles()), notice)
    }

    fn into_session(self) -> Option<PlaybackSession> {
        let current_track = self.track.as_ref()?.index;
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
        })
    }

    fn queue_titles(&self) -> Vec<String> {
        self.queue.iter().map(|entry| entry.title.clone()).collect()
    }

    fn start_track(&mut self, decoded: DecodedTrack, navigation: Navigation) -> Result<(), String> {
        let duration = decoded.source.total_duration();
        let stopped = match navigation {
            #[cfg(target_os = "linux")]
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
    ) -> String {
        let (decoded, notice) = find_track(&self.queue, indices);
        if let Some(decoded) = decoded
            && let Err(error) = self.start_track(decoded, navigation)
        {
            return error;
        }
        notice
    }

    fn next(&mut self, navigation: Navigation) -> String {
        let start = self.track.as_ref().map_or(0, |track| track.index + 1);
        self.play_candidates(start..self.queue.len(), navigation)
    }

    fn previous(&mut self, navigation: Navigation) -> String {
        let end = self.track.as_ref().map_or(0, |track| track.index);
        self.play_candidates((0..end).rev(), navigation)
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
        let previous_index = track.index;
        let end = track.duration.unwrap_or_else(|| self.position());
        let notice = self.next(Navigation::Play);
        if self.track.as_ref().map(|track| track.index) == Some(previous_index) {
            self.stop_output(end, true);
        }
        // Keep a skip message visible if the queue ends without a new track.
        (!notice.is_empty()).then_some(notice)
    }

    fn update(
        &self,
        queue_titles: Option<Vec<String>>,
        previous_track: Option<usize>,
        seek_finished: bool,
        notice: Option<String>,
    ) -> Update {
        let current_track = self.track.as_ref().map(|track| track.index);
        let track_changed = current_track
            .filter(|_| current_track != previous_track || queue_titles.is_some())
            .map(|index| self.queue[index].clone());
        Update {
            queue_titles,
            current_track,
            track_changed,
            position: self.position(),
            duration: self.track.as_ref().and_then(|track| track.duration),
            playing: self.output.is_some(),
            stopped: self.is_stopped(),
            seek_finished,
            notice,
        }
    }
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
        Some(playback.replace_queue(paths, 0))
    };
    if let Some((titles, notice)) = startup {
        publish(playback.update(titles, None, false, Some(notice)));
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

        let previous_track = playback.track.as_ref().map(|track| track.index);
        let mut queue_titles = None;
        let seek_finished = match command {
            Some(
                Command::Seek(_)
                | Command::Open { .. }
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
                let (titles, notice) = playback.replace_queue(paths, start);
                queue_titles = titles;
                Some(notice)
            }
            Some(Command::PlayTrack(index)) => {
                Some(playback.play_candidates(std::iter::once(index), Navigation::Play))
            }
            Some(Command::PreviousTrack(navigation)) => Some(playback.previous(navigation)),
            Some(Command::NextTrack(navigation)) => Some(playback.next(navigation)),
            Some(Command::TogglePlayback) => Some(playback.toggle().err().unwrap_or_default()),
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
        publish(playback.update(queue_titles, previous_track, seek_finished, notice));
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
        playback.queue.push(PathBuf::from("track.wav").into());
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
            .map(|name| QueueEntry::from(folder.join(name)))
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
        playback.queue.push(PathBuf::from("existing.wav").into());
        let (titles, notice) = playback.replace_queue(vec![PathBuf::new()], 0);

        assert!(titles.is_none());
        assert!(!notice.is_empty());
        assert_eq!(playback.queue[0].title, "existing");
    }

    #[test]
    fn restoring_a_session_selects_the_saved_track_without_audio_output() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("missing.wav");
        let second = directory.path().join("existing.wav");
        fs::write(&second, TEST_WAV).unwrap();
        let session = PlaybackSession {
            paths: vec![first.into_os_string(), second.into_os_string()],
            current_track: 1,
            position: Duration::from_micros(125),
        };
        let mut playback = Playback::new(INITIAL_VOLUME);
        let (titles, notice) = playback.restore(PlaybackSession {
            paths: session.paths.clone(),
            ..session
        });
        let update = playback.update(titles, None, false, None);
        assert_eq!(update.queue_titles.unwrap(), ["missing", "existing"]);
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
            current_track: 1,
            position: Duration::from_micros(125),
        });

        assert_eq!(titles.unwrap(), ["existing", "missing"]);
        assert!(notice.contains("missing"));
        assert!(playback.output.is_none());
        let session = playback.into_session().unwrap();
        assert_eq!(session.current_track, 0);
        assert_eq!(session.position, Duration::ZERO);
    }
}
