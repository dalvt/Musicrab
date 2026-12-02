use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
};

use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, VecModel, Weak};

use crate::{
    PlayerWindow, PlaylistAction,
    audio::{Command, title_from_path},
    settings,
};

type Tracks = Vec<OsString>;

#[derive(Deserialize, Serialize)]
struct Playlist {
    id: u64,
    name: String,
    tracks: Tracks,
}

enum Action {
    Refresh,
    Select,
    Create(String, Receiver<Tracks>),
    Update(Receiver<Tracks>),
    Rename(String),
    Load,
    Shutdown,
}

struct Request {
    selection: Option<usize>,
    action: Action,
}

pub struct PlaylistService {
    requests: Sender<Request>,
    worker: JoinHandle<()>,
}

impl PlaylistService {
    pub fn shutdown(self) {
        let _ = self.requests.send(Request {
            selection: None,
            action: Action::Shutdown,
        });
        let _ = self.worker.join();
    }
}

pub fn connect(window: &PlayerWindow, playback: &Sender<Command>) -> io::Result<PlaylistService> {
    let (requests, receiver) = mpsc::channel();
    let weak = window.as_weak();
    let worker_playback = playback.clone();
    let worker = thread::Builder::new()
        .name("musicrab-playlists".into())
        .spawn(move || run(receiver, weak, worker_playback))?;

    let weak = window.as_weak();
    let sender = requests.clone();
    let playback = playback.clone();
    window.on_playlist_action(move |action, name| {
        let Some(window) = weak.upgrade() else { return };
        if window.get_playlists_busy() {
            return;
        }

        let snapshot = || {
            let (reply, receiver) = mpsc::channel();
            playback
                .send(Command::SnapshotQueue(reply))
                .map_err(|_| io::Error::other("The audio engine is unavailable."))?;
            Ok(receiver)
        };
        let action = match action {
            PlaylistAction::Refresh => Ok(Action::Refresh),
            PlaylistAction::Select => Ok(Action::Select),
            PlaylistAction::Create => snapshot().map(|tracks| Action::Create(name.into(), tracks)),
            PlaylistAction::Update => snapshot().map(Action::Update),
            PlaylistAction::Rename => Ok(Action::Rename(name.into())),
            PlaylistAction::Load => Ok(Action::Load),
        };
        let sent = action.and_then(|action| {
            sender
                .send(Request {
                    selection: usize::try_from(window.get_playlist_index()).ok(),
                    action,
                })
                .map_err(|_| io::Error::other("The playlist service is unavailable."))
        });
        match sent {
            Ok(()) => {
                window.set_playlists_busy(true);
                window.set_playlist_message(Default::default());
            }
            Err(error) => {
                window.set_playlist_error(true);
                window.set_playlist_message(error.to_string().into());
            }
        }
    });
    Ok(PlaylistService { requests, worker })
}

fn run(requests: Receiver<Request>, window: Weak<PlayerWindow>, playback: Sender<Command>) {
    let file = settings::config_path("playlists.json");
    let mut playlists = Vec::new();
    for Request { selection, action } in requests {
        if matches!(action, Action::Shutdown) {
            break;
        }

        let selected = selection
            .and_then(|index| playlists.get(index))
            .map(|playlist: &Playlist| playlist.id);
        let close_form = matches!(action, Action::Create(..) | Action::Rename(_));
        let show_queue = matches!(action, Action::Load);
        let result = file
            .as_deref()
            .ok_or_else(|| io::Error::other("The configuration directory is unavailable."))
            .and_then(|file| apply(file, action, selected, &mut playlists, &playback));
        let (selected, message, error) = match result {
            Ok((selected, message)) => (selected, message.to_owned(), false),
            Err(error) => (selected, error.to_string(), true),
        };

        let index = selected
            .and_then(|id| playlists.iter().position(|playlist| playlist.id == id))
            .or_else(|| (!playlists.is_empty()).then_some(0));
        let names = playlists
            .iter()
            .map(|playlist| playlist.name.clone().into())
            .collect::<Vec<_>>();
        let tracks = index.map_or_else(Vec::new, |index| {
            playlists[index]
                .tracks
                .iter()
                .map(|path| title_from_path(Path::new(path)).into())
                .collect()
        });

        let _ = window.upgrade_in_event_loop(move |window| {
            window.set_playlist_names(ModelRc::new(VecModel::from(names)));
            window.set_playlist_index(
                index
                    .and_then(|index| i32::try_from(index).ok())
                    .unwrap_or(-1),
            );
            window.set_playlist_tracks(ModelRc::new(VecModel::from(tracks)));
            window.invoke_reset_playlist_scroll();
            window.set_playlist_error(error);
            window.set_playlist_message(message.into());
            window.set_playlists_busy(false);
            if !error && close_form {
                window.invoke_close_playlist_form();
            }
            if !error && show_queue {
                window.invoke_show_queue_tab();
            }
        });
    }
}

fn apply(
    file: &Path,
    action: Action,
    selected: Option<u64>,
    playlists: &mut Vec<Playlist>,
    playback: &Sender<Command>,
) -> io::Result<(Option<u64>, &'static str)> {
    let selected_id = || selected.ok_or_else(unavailable);
    let snapshot = |tracks: Receiver<Tracks>| {
        tracks
            .recv()
            .map_err(|_| io::Error::other("Could not read the playback queue."))
    };
    match action {
        Action::Refresh => {
            *playlists = read(file)?;
            Ok((selected, ""))
        }
        Action::Select => Ok((selected, "")),
        Action::Create(name, tracks) => {
            let tracks = snapshot(tracks)?;
            let (saved, id) = edit(file, |items| create(items, &name, tracks))?;
            *playlists = saved;
            Ok((Some(id), "Playlist saved."))
        }
        Action::Update(tracks) => {
            let id = selected_id()?;
            let tracks = snapshot(tracks)?;
            let (saved, ()) = edit(file, |items| replace_tracks(items, id, tracks))?;
            *playlists = saved;
            Ok((selected, "Playlist updated."))
        }
        Action::Rename(name) => {
            let id = selected_id()?;
            let (saved, ()) = edit(file, |items| rename(items, id, &name))?;
            *playlists = saved;
            Ok((selected, "Playlist renamed."))
        }
        Action::Load => {
            let id = selected_id()?;
            *playlists = read(file)?;
            let playlist = playlists
                .iter()
                .find(|playlist| playlist.id == id)
                .ok_or_else(unavailable)?;
            let paths = playlist.tracks.iter().map(PathBuf::from).collect();
            playback
                .send(Command::LoadPlaylist(paths))
                .map_err(|_| io::Error::other("The audio engine is unavailable."))?;
            Ok((selected, ""))
        }
        Action::Shutdown => unreachable!("the worker handles shutdown before dispatch"),
    }
}

fn read(path: &Path) -> io::Result<Vec<Playlist>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Could not read the saved playlists. {error}"),
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn edit<T>(
    path: &Path,
    change: impl FnOnce(&mut Vec<Playlist>) -> io::Result<T>,
) -> io::Result<(Vec<Playlist>, T)> {
    let _lock = settings::lock_config(path)?;
    let mut playlists = read(path)?;
    let result = change(&mut playlists)?;
    settings::write_config(path, &serde_json::to_vec(&playlists)?)?;
    Ok((playlists, result))
}

fn available_name<'a>(
    playlists: &[Playlist],
    name: &'a str,
    except: Option<u64>,
) -> io::Result<&'a str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Enter a playlist name.",
        ));
    }
    let lower = name.to_lowercase();
    if playlists
        .iter()
        .any(|playlist| Some(playlist.id) != except && playlist.name.to_lowercase() == lower)
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "A playlist with that name already exists.",
        ));
    }
    Ok(name)
}

fn unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "That playlist is unavailable.")
}

fn create(playlists: &mut Vec<Playlist>, name: &str, tracks: Tracks) -> io::Result<u64> {
    let name = available_name(playlists, name, None)?.to_owned();
    if tracks.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Add tracks to the queue first.",
        ));
    }
    let next = playlists
        .iter()
        .map(|playlist| playlist.id)
        .max()
        .unwrap_or(0);
    let id = next
        .checked_add(1)
        .ok_or_else(|| io::Error::other("Could not create another playlist."))?;
    playlists.push(Playlist { id, name, tracks });
    Ok(id)
}

fn rename(playlists: &mut [Playlist], id: u64, name: &str) -> io::Result<()> {
    let name = available_name(playlists, name, Some(id))?.to_owned();
    let playlist = playlists
        .iter_mut()
        .find(|playlist| playlist.id == id)
        .ok_or_else(unavailable)?;
    playlist.name = name;
    Ok(())
}

fn replace_tracks(playlists: &mut [Playlist], id: u64, tracks: Tracks) -> io::Result<()> {
    let playlist = playlists
        .iter_mut()
        .find(|playlist| playlist.id == id)
        .ok_or_else(unavailable)?;
    playlist.tracks = tracks;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_playlist_preserves_native_paths_order_and_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("playlists.json");
        let first = dir.path().join("first.wav").into_os_string();
        #[cfg(unix)]
        let second = {
            use std::os::unix::ffi::OsStringExt;
            dir.path()
                .join(OsString::from_vec(b"second-\xff.flac".to_vec()))
                .into_os_string()
        };
        #[cfg(not(unix))]
        let second = dir.path().join("second.flac").into_os_string();
        let tracks = vec![first.clone(), second.clone(), first.clone()];
        let (_, id) = edit(&file, |items| {
            create(items, "  Morning Mix  ", tracks.clone())
        })
        .unwrap();

        let saved = read(&file).unwrap();
        assert_eq!(saved[0].name, "Morning Mix");
        assert_eq!(saved[0].tracks, tracks);

        let duplicates = edit(&file, |items| {
            create(items, "morning mix", vec![first.clone()])
        });
        assert!(matches!(duplicates, Err(error) if error.kind() == io::ErrorKind::AlreadyExists));
        edit(&file, |items| rename(items, id, "Afternoon Mix")).unwrap();
        edit(&file, |items| {
            replace_tracks(items, id, vec![second.clone(), first])
        })
        .unwrap();

        let saved = read(&file).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, id);
        assert_eq!(saved[0].name, "Afternoon Mix");
        assert_eq!(saved[0].tracks[0], second);
        assert_eq!(saved[0].tracks.len(), 2);
    }

    #[test]
    fn edits_keep_the_results_of_concurrent_writers() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("playlists.json");
        thread::scope(|scope| {
            for name in ["One", "Two"] {
                let file = &file;
                scope.spawn(move || {
                    edit(file, |items| create(items, name, vec!["track.wav".into()])).unwrap();
                });
            }
        });

        let saved = read(&file).unwrap();
        assert_eq!(saved.len(), 2);
        assert_ne!(saved[0].id, saved[1].id);
        assert_ne!(saved[0].name, saved[1].name);
    }

    #[test]
    fn saving_keeps_an_unreadable_catalog_intact() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("playlists.json");
        fs::write(&file, b"broken json").unwrap();
        let result = edit(&file, |items| {
            create(items, "New", vec!["track.wav".into()])
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
        assert_eq!(fs::read(&file).unwrap(), b"broken json");
    }
}
