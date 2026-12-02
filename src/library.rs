use std::{
    any::Any,
    collections::HashSet,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use slint::{ComponentHandle, Model, ModelRc, ModelTracker, Timer, TimerMode, VecModel, Weak};

use crate::{
    LibraryRow, PlayerWindow,
    audio::{self, Command},
    dispatch, metadata, settings,
};

enum Request {
    Add(PathBuf),
    Remove(PathBuf),
    Refresh,
    Shutdown,
}

pub struct LibraryService {
    requests: Sender<Request>,
    stopping: Arc<AtomicBool>,
    worker: JoinHandle<()>,
}

impl LibraryService {
    pub fn shutdown(self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = self.requests.send(Request::Shutdown);
        let _ = self.worker.join();
    }
}

pub fn connect(window: &PlayerWindow, playback: &Sender<Command>) -> io::Result<LibraryService> {
    let (requests, receiver) = mpsc::channel();
    let stopping = Arc::new(AtomicBool::new(false));
    let worker_stopping = Arc::clone(&stopping);
    let worker_window = window.as_weak();
    window.set_library_scanning(true);
    let worker = thread::Builder::new()
        .name("musicrab-library".into())
        .spawn(move || scan_worker(receiver, &worker_window, &worker_stopping))?;
    connect_library_actions(window, playback, &requests);
    Ok(LibraryService {
        requests,
        stopping,
        worker,
    })
}

fn connect_library_actions(
    window: &PlayerWindow,
    playback: &Sender<Command>,
    requests: &Sender<Request>,
) {
    let weak = window.as_weak();
    let add_requests = requests.clone();
    window.on_add_library_folder(move || {
        let Some(window) = weak.upgrade() else { return };
        window.set_dialog_open(true);
        let dialog = rfd::AsyncFileDialog::new()
            .set_parent(&window.window().window_handle())
            .set_title("Add a music folder");
        let weak = window.as_weak();
        let requests = add_requests.clone();
        if slint::spawn_local(async move {
            let directory = dialog.pick_folder().await;
            if let Some(window) = weak.upgrade() {
                window.set_dialog_open(false);
                if let Some(directory) = directory {
                    request_scan(
                        &window,
                        &requests,
                        Request::Add(directory.path().to_path_buf()),
                    );
                }
            }
        })
        .is_err()
        {
            window.set_dialog_open(false);
            window.set_library_notice("Could not open the folder picker.".into());
        }
    });

    let weak = window.as_weak();
    let refresh_requests = requests.clone();
    window.on_refresh_library(move || {
        if let Some(window) = weak.upgrade() {
            request_scan(&window, &refresh_requests, Request::Refresh);
        }
    });

    let weak = window.as_weak();
    let remove_requests = requests.clone();
    window.on_remove_library_folder(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let model = window.get_library_tracks();
        let folder = usize::try_from(index)
            .ok()
            .and_then(|index| library_model(&model)?.catalog.folders.get(index).cloned());
        if let Some(folder) = folder {
            request_scan(&window, &remove_requests, Request::Remove(folder));
        }
    });

    let weak = window.as_weak();
    let search_timer = Timer::default();
    window.on_search_library(move || {
        let weak = weak.clone();
        search_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(100),
            move || {
                let Some(window) = weak.upgrade() else { return };
                if let Some(model) = library_model(&window.get_library_tracks()) {
                    show_results(&window, Arc::clone(&model.catalog));
                }
            },
        );
    });

    let weak = window.as_weak();
    let play = playback.clone();
    window.on_play_library_track(move |row| {
        let Some(window) = weak.upgrade() else { return };
        let model = window.get_library_tracks();
        if let (Ok(start), Some(model)) = (usize::try_from(row), library_model(&model))
            && start < model.matches.len()
        {
            let paths = model
                .matches
                .iter()
                .map(|&index| model.catalog.tracks[index].path.clone())
                .collect();
            dispatch(&window, &play, Command::Open { paths, start });
        }
    });

    let weak = window.as_weak();
    let playback = playback.clone();
    window.on_add_library_track(move |row| {
        let Some(window) = weak.upgrade() else { return };
        let model = window.get_library_tracks();
        if let (Ok(row), Some(model)) = (usize::try_from(row), library_model(&model))
            && let Some(&index) = model.matches.get(row)
        {
            let path = model.catalog.tracks[index].path.clone();
            dispatch(&window, &playback, Command::Append(path));
        }
    });
}

fn request_scan(window: &PlayerWindow, requests: &Sender<Request>, request: Request) {
    if requests.send(request).is_ok() {
        window.set_library_scanning(true);
        window.set_library_notice(Default::default());
    } else {
        window.set_library_notice("The library scanner is unavailable.".into());
    }
}

fn scan_worker(requests: Receiver<Request>, window: &Weak<PlayerWindow>, stopping: &AtomicBool) {
    metadata::configure_reader();
    let config = settings::config_path("library-folders.json");
    let saved = config.as_deref().map(load_folders).transpose();
    let (mut folders, mut notice) = match saved {
        Ok(saved) => (saved.unwrap_or_default(), String::new()),
        Err(error) => (
            Vec::new(),
            format!("Could not load the library folders. {error}"),
        ),
    };

    loop {
        let Some((tracks, unreadable)) = scan(&folders, stopping) else {
            return;
        };
        if unreadable > 0 {
            let message = if unreadable == 1 {
                "One library location could not be read.".into()
            } else {
                format!("{unreadable} library locations could not be read.")
            };
            append_notice(&mut notice, &message);
        }
        let catalog = Arc::new(Catalog {
            folders: folders.clone(),
            tracks,
        });
        let scan_notice = std::mem::take(&mut notice);
        if window
            .upgrade_in_event_loop(move |window| {
                let labels: Vec<_> = catalog
                    .folders
                    .iter()
                    .map(|path| folder_label(path).into())
                    .collect();
                window.set_library_folders(ModelRc::new(VecModel::from(labels)));
                show_results(&window, catalog);
                window.set_library_notice(scan_notice.into());
                window.set_library_scanning(false);
            })
            .is_err()
        {
            return;
        }

        let Ok(request) = requests.recv() else { return };
        if stopping.load(Ordering::Relaxed) {
            return;
        }
        let result = match request {
            Request::Add(path) => match fs::canonicalize(&path) {
                Ok(path) if path.is_dir() => {
                    edit_folders(config.as_deref(), &mut folders, |saved| {
                        if saved.contains(&path) {
                            false
                        } else {
                            saved.push(path);
                            saved.sort_unstable();
                            true
                        }
                    })
                }
                _ => {
                    notice = format!("Could not add “{}”.", path.display());
                    Ok(())
                }
            },
            Request::Remove(path) => edit_folders(config.as_deref(), &mut folders, |saved| {
                let before = saved.len();
                saved.retain(|folder| folder != &path);
                saved.len() != before
            }),
            Request::Refresh => match config.as_deref().map(load_folders).transpose() {
                Ok(Some(saved)) => {
                    folders = saved;
                    Ok(())
                }
                Ok(None) => Ok(()),
                Err(error) => {
                    notice = format!("Could not reload the library folders. {error}");
                    Ok(())
                }
            },
            Request::Shutdown => return,
        };
        if let Err(error) = result {
            append_notice(
                &mut notice,
                &format!("Could not save the library folders. {error}"),
            );
        }
    }
}

fn folder_label(path: &Path) -> String {
    match (path.file_name(), path.parent()) {
        (Some(name), Some(parent)) => format!("{} · {}", name.to_string_lossy(), parent.display()),
        _ => path.display().to_string(),
    }
}

fn edit_folders(
    config: Option<&Path>,
    folders: &mut Vec<PathBuf>,
    edit: impl FnOnce(&mut Vec<PathBuf>) -> bool,
) -> io::Result<()> {
    let Some(config) = config else {
        edit(folders);
        return Err(io::Error::other("No configuration directory."));
    };
    let parent = config.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    // Lock a separate file so atomically replacing the settings does not replace the lock.
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.with_extension("lock"))?;
    lock.lock()?;
    let mut saved = match load_folders(config) {
        Ok(saved) => saved,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => folders.clone(),
        Err(error) => return Err(error),
    };
    if edit(&mut saved) {
        save_folders(config, &saved)?;
    }
    *folders = saved;
    Ok(())
}

fn append_notice(notice: &mut String, text: &str) {
    if !notice.is_empty() {
        notice.push(' ');
    }
    notice.push_str(text);
}

fn load_folders(file: &Path) -> io::Result<Vec<PathBuf>> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let paths: Vec<OsString> = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut folders: Vec<_> = paths
        .into_iter()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect();
    folders.sort_unstable();
    folders.dedup();
    Ok(folders)
}

fn save_folders(file: &Path, folders: &[PathBuf]) -> io::Result<()> {
    let paths: Vec<_> = folders.iter().map(|path| path.as_os_str()).collect();
    settings::write_config(file, &serde_json::to_vec(&paths)?)
}

struct Catalog {
    folders: Vec<PathBuf>,
    tracks: Vec<Track>,
}

struct Track {
    path: PathBuf,
    title: String,
    subtitle: String,
    search_text: String,
}

impl Track {
    fn read(path: PathBuf) -> Self {
        let tags = metadata::read_text(&path);
        let filename = audio::title_from_path(&path);
        let title = tags.title.unwrap_or_else(|| filename.clone());
        let subtitle = match (tags.artist.is_empty(), tags.album.is_empty()) {
            (false, false) => format!("{} · {}", tags.artist, tags.album),
            _ => tags.artist + &tags.album,
        };
        let search_text = format!("{title}\n{subtitle}\n{filename}").to_lowercase();
        Self {
            path,
            title,
            subtitle,
            search_text,
        }
    }
}

fn scan(folders: &[PathBuf], stopping: &AtomicBool) -> Option<(Vec<Track>, usize)> {
    let mut directories = folders.to_vec();
    let mut visited = HashSet::new();
    let mut tracks = Vec::new();
    let mut unreadable = 0;
    while let Some(directory) = directories.pop() {
        if stopping.load(Ordering::Relaxed) {
            return None;
        }
        if !visited.insert(directory.clone()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            unreadable += 1;
            continue;
        };
        for entry in entries {
            if stopping.load(Ordering::Relaxed) {
                return None;
            }
            let kind = entry.and_then(|entry| Ok((entry.path(), entry.file_type()?)));
            match kind {
                Ok((path, kind)) if kind.is_dir() => directories.push(path),
                Ok((path, kind)) if kind.is_file() && is_audio(&path) => {
                    tracks.push(Track::read(path))
                }
                Ok(_) => {}
                Err(_) => unreadable += 1,
            }
        }
    }
    tracks.sort_unstable_by(|a, b| a.search_text.cmp(&b.search_text).then(a.path.cmp(&b.path)));
    Some((tracks, unreadable))
}

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            audio::SUPPORTED_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

struct LibraryModel {
    catalog: Arc<Catalog>,
    matches: Vec<usize>,
}

impl LibraryModel {
    fn new(catalog: Arc<Catalog>, query: &str) -> Self {
        let query = query.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let matches = catalog
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(index, track)| {
                terms
                    .iter()
                    .all(|term| track.search_text.contains(term))
                    .then_some(index)
            })
            .collect();
        Self { catalog, matches }
    }
}

impl Model for LibraryModel {
    type Data = LibraryRow;

    fn row_count(&self) -> usize {
        self.matches.len()
    }

    fn row_data(&self, row: usize) -> Option<LibraryRow> {
        let track = &self.catalog.tracks[*self.matches.get(row)?];
        Some(LibraryRow {
            title: track.title.as_str().into(),
            subtitle: track.subtitle.as_str().into(),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn library_model(model: &ModelRc<LibraryRow>) -> Option<&LibraryModel> {
    model.as_any().downcast_ref()
}

fn show_results(window: &PlayerWindow, catalog: Arc<Catalog>) {
    let model = LibraryModel::new(catalog, &window.get_library_query());
    window.set_library_tracks(ModelRc::new(model));
    window.invoke_reset_library_scroll();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_folders_only_scan_supported_files_once() {
        let folder = tempfile::tempdir().unwrap();
        let child = folder.path().join("child");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("Evening Song.WAV"), []).unwrap();
        fs::write(child.join("cover.jpg"), []).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.path(), child.join("loop")).unwrap();
        let folders = vec![folder.path().to_path_buf(), child];
        let (tracks, unreadable) = scan(&folders, &AtomicBool::new(false)).unwrap();
        let model = LibraryModel::new(Arc::new(Catalog { folders, tracks }), "SONG evening");
        assert_eq!(unreadable, 0);
        assert_eq!(model.catalog.tracks.len(), 1);
        assert_eq!(model.row_data(0).unwrap().title.as_str(), "Evening Song");
    }

    #[test]
    fn library_folders_round_trip_without_losing_native_path_bytes() {
        let folder = tempfile::tempdir().unwrap();
        let config = folder.path().join("library-folders.json");
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(b"A folder\n\xff".to_vec())
        };
        #[cfg(not(unix))]
        let name = OsString::from("A folder");
        let paths = [folder.path().join(name)];
        save_folders(&config, &paths).unwrap();
        assert_eq!(load_folders(&config).unwrap(), paths);
    }

    #[test]
    fn concurrent_folder_edits_merge_without_overwriting_each_other() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("library-folders.json");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        thread::scope(|scope| {
            for folder in [&first, &second] {
                let config = &config;
                scope.spawn(move || {
                    edit_folders(Some(config), &mut Vec::new(), |saved| {
                        saved.push(folder.clone());
                        true
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(load_folders(&config).unwrap(), [first, second]);
    }
}
