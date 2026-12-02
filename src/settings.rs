use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::audio::INITIAL_VOLUME;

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

#[cfg(test)]
mod tests {
    use super::*;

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
