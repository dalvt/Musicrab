use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::Duration,
};

use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};

pub const INITIAL_VOLUME: f32 = 0.8;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

pub enum Command {
    Open(PathBuf),
    TogglePlayback,
    Seek(f32),
    SetVolume(f32),
    Shutdown,
}

pub struct Update {
    pub title: Option<String>,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub playing: bool,
    pub seek_finished: bool,
    pub result: Option<Result<(), String>>,
}

struct Track {
    path: PathBuf,
    title: String,
    duration: Option<Duration>,
    // The timestamp at which the current stream was opened, or the paused position.
    start_position: Duration,
    finished: bool,
}

struct Output {
    player: Player,
    device: MixerDeviceSink,
}

struct Playback {
    track: Option<Track>,
    output: Option<Output>,
    volume: f32,
}

impl Playback {
    fn new() -> Self {
        Self {
            track: None,
            output: None,
            volume: INITIAL_VOLUME,
        }
    }

    fn open(&mut self, path: PathBuf) -> Result<(), String> {
        let decoder = decode_at(&path, Duration::ZERO)?;
        let duration = decoder.total_duration();
        let title = path
            .file_stem()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();

        self.start_output(decoder)?;
        self.track = Some(Track {
            path,
            title,
            duration,
            start_position: Duration::ZERO,
            finished: false,
        });
        Ok(())
    }

    fn start_output(&mut self, source: Decoder<BufReader<File>>) -> Result<(), String> {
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

    fn toggle(&mut self) -> Result<(), String> {
        let Some(track) = &self.track else {
            return Ok(());
        };

        if self.output.is_some() {
            self.stop_output(self.position(), false);
            return Ok(());
        }

        let start = if track.finished {
            Duration::ZERO
        } else {
            track.start_position
        };
        let source = decode_at(&track.path, start)?;
        self.start_output(source)?;
        if let Some(track) = &mut self.track {
            track.start_position = start;
            track.finished = false;
        }
        Ok(())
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
            let source = decode_at(&track.path, position)?;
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
        let position = track.start_position + elapsed;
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

    fn finish_if_ended(&mut self) {
        if let Some(output) = &self.output
            && output.player.empty()
        {
            let end = self
                .track
                .as_ref()
                .and_then(|track| track.duration)
                .unwrap_or_else(|| self.position());
            self.stop_output(end, true);
        }
    }

    fn update(&self, seek_finished: bool, result: Option<Result<(), String>>) -> Update {
        Update {
            title: self.track.as_ref().map(|track| track.title.clone()),
            position: self.position(),
            duration: self.track.as_ref().and_then(|track| track.duration),
            playing: self.output.is_some(),
            seek_finished,
            result,
        }
    }
}

fn decode_at(path: &Path, position: Duration) -> Result<Decoder<BufReader<File>>, String> {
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

pub fn run(commands: Receiver<Command>, mut publish: impl FnMut(Update)) {
    let mut playback = Playback::new();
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

        playback.finish_if_ended();
        let seek_finished = matches!(command, Some(Command::Seek(_) | Command::Open(_)));
        let result = match command {
            Some(Command::Open(path)) => Some(playback.open(path)),
            Some(Command::TogglePlayback) => Some(playback.toggle()),
            Some(Command::Seek(position)) => Some(playback.seek(position)),
            Some(Command::SetVolume(volume)) => {
                playback.set_volume(volume);
                None
            }
            Some(Command::Shutdown) => break,
            None => None,
        };
        publish(playback.update(seek_finished, result));
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn decodes_signed_16_bit_pcm_wav() {
        // Mono WAV at 8 kHz with two samples: silence and half amplitude.
        let wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0\0\0\0\x40";
        let samples: Vec<_> = Decoder::try_from(Cursor::new(wav)).unwrap().collect();
        assert_eq!(samples, [0.0, 0.5]);
    }

    #[test]
    fn seeking_in_a_paused_track_keeps_the_output_closed() {
        let mut playback = Playback::new();
        playback.track = Some(Track {
            path: PathBuf::from("track.wav"),
            title: "track".into(),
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
}
