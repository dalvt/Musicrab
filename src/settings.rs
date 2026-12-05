use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::audio::{INITIAL_VOLUME, RepeatMode};

const SESSION_FILE: &str = "playback-session.json";

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub struct PlaybackSession {
    pub paths: Vec<OsString>,
    pub current_track: Option<usize>,
    pub position: Duration,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shuffle_order: Option<Vec<usize>>,
    #[serde(default)]
    pub repeat: RepeatMode,
}

impl PlaybackSession {
    pub fn load() -> io::Result<Option<Self>> {
        let Some(path) = config_path(SESSION_FILE) else {
            return Ok(None);
        };
        Self::load_from(&path)
    }

    fn load_from(path: &Path) -> io::Result<Option<Self>> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        if let Some(path) = config_path(SESSION_FILE) {
            self.save_to(&path)?;
        }
        Ok(())
    }

    fn save_to(&self, path: &Path) -> io::Result<()> {
        write_config(path, &serde_json::to_vec(self)?)
    }
}

pub struct VolumeSettings {
    path: Option<PathBuf>,
    pub initial: f32,
}

impl VolumeSettings {
    pub fn load() -> Self {
        Self::from_path(config_path("volume"))
    }

    fn from_path(path: Option<PathBuf>) -> Self {
        let initial = path
            .as_ref()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| text.trim().parse::<f32>().ok())
            .filter(|volume| (0.0..=1.0).contains(volume))
            .unwrap_or(INITIAL_VOLUME);
        Self { path, initial }
    }

    pub fn save(&self, volume: f32) -> io::Result<()> {
        if !(0.0..=1.0).contains(&volume) || (volume - self.initial).abs() < f32::EPSILON {
            return Ok(());
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        write_config(path, format!("{volume}\n").as_bytes())
    }
}

pub fn config_path(filename: &str) -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .map(|path| path.join("musicrab").join(filename))
}

pub fn write_config(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}

pub fn lock_config(path: &Path) -> io::Result<fs::File> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    // Keep the lock on a separate file from the one that is atomically replaced.
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_session_round_trips_native_paths_and_precise_position() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("musicrab").join(SESSION_FILE);
        let first = directory.path().join("first.flac").into_os_string();
        #[cfg(unix)]
        let second = {
            use std::os::unix::ffi::OsStringExt;
            directory
                .path()
                .join(OsString::from_vec(b"track-\xff.wav".to_vec()))
                .into_os_string()
        };
        #[cfg(not(unix))]
        let second = directory.path().join("track.wav").into_os_string();
        let session = PlaybackSession {
            paths: vec![first.clone(), second, first],
            current_track: Some(1),
            position: Duration::from_nanos(8_123_456_789),
            shuffle: true,
            shuffle_order: Some(vec![2, 1, 0]),
            repeat: RepeatMode::All,
        };

        assert_eq!(PlaybackSession::load_from(&file).unwrap(), None);
        session.save_to(&file).unwrap();
        assert_eq!(PlaybackSession::load_from(&file).unwrap(), Some(session));
        fs::write(&file, b"{\"paths\":").unwrap();
        assert_eq!(
            PlaybackSession::load_from(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn sessions_without_playback_modes_restore_with_modes_off() {
        let bytes = br#"{"paths":[],"current_track":0,"position":{"secs":1,"nanos":0}}"#;
        let session: PlaybackSession = serde_json::from_slice(bytes).unwrap();
        assert_eq!(session.current_track, Some(0));
        assert_eq!(session.position, Duration::from_secs(1));
        assert!(!session.shuffle);
        assert_eq!(session.shuffle_order, None);
        assert_eq!(session.repeat, RepeatMode::Off);
    }

    #[test]
    fn volume_is_written_only_when_changed_and_restored() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("musicrab").join("volume");
        let settings = VolumeSettings::from_path(Some(path.clone()));
        settings.save(settings.initial).unwrap();
        assert!(!path.exists());

        settings.save(0.35).unwrap();
        assert_eq!(VolumeSettings::from_path(Some(path)).initial, 0.35);
    }

    #[test]
    fn invalid_saved_volume_uses_the_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("volume");
        for value in ["NaN", "1.5", "-0.4", "not a volume"] {
            fs::write(&path, value).unwrap();
            assert_eq!(
                VolumeSettings::from_path(Some(path.clone())).initial,
                INITIAL_VOLUME
            );
        }
    }
}
