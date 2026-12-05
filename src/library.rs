use std::{
    any::Any,
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};

use notify::{
    Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind},
};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, ModelTracker, Timer, TimerMode, VecModel, Weak};

use crate::{
    LibraryRow, PlayerWindow,
    audio::{self, Command, QueueStart},
    dispatch, metadata, settings,
};

enum Request {
    Add(PathBuf),
    Remove(PathBuf),
    Refresh,
    FilesChanged,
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
    let worker_requests = requests.clone();
    window.set_library_scanning(true);
    let worker = thread::Builder::new()
        .name("musicrab-library".into())
        .spawn(move || scan_worker(receiver, &worker_requests, &worker_window, &worker_stopping))?;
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
                    window.invoke_reset_library_scroll();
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
            dispatch(
                &window,
                &play,
                Command::Open {
                    paths,
                    start: QueueStart::Track(start),
                },
            );
        }
    });

    let weak = window.as_weak();
    let play_all = playback.clone();
    window.on_play_library(move |shuffle| {
        let Some(window) = weak.upgrade() else { return };
        let model = window.get_library_tracks();
        if let Some(model) = library_model(&model)
            && !model.catalog.tracks.is_empty()
        {
            let paths = model
                .catalog
                .tracks
                .iter()
                .map(|track| track.path.clone())
                .collect();
            let start = if shuffle {
                QueueStart::Shuffled
            } else {
                QueueStart::InOrder
            };
            dispatch(&window, &play_all, Command::Open { paths, start });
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

fn scan_worker(
    requests: Receiver<Request>,
    events: &Sender<Request>,
    window: &Weak<PlayerWindow>,
    stopping: &AtomicBool,
) {
    metadata::configure_reader();
    let config = settings::config_path("library-folders.json");
    let (mut sources, mut notice) = match config.as_deref().map(load_folders).transpose() {
        Ok(saved) => (saved.unwrap_or_default(), String::new()),
        Err(error) => (
            LibraryFolders::default(),
            format!("Could not load the library folders. {error}"),
        ),
    };
    let mut automatic = default_folders();
    let mut previous: Option<Arc<Catalog>> = None;
    let mut watcher = None;
    let mut watch_incomplete = false;
    let pending = Arc::new(AtomicBool::new(false));
    let mut reset_watch = true;
    let mut reset_scroll = true;

    loop {
        let folders = sources.resolve(&automatic);
        let folders_changed = previous
            .as_ref()
            .is_none_or(|catalog| catalog.folders != folders);
        if reset_watch || folders_changed {
            drop(watcher.take());
            (watcher, watch_incomplete) = watch_folders(&folders, events, &pending);
            reset_watch = false;
        }
        if watch_incomplete {
            append_notice(
                &mut notice,
                "Use Refresh to check folders without live updates.",
            );
        }
        let cached = previous.as_ref().map_or(&[][..], |catalog| &catalog.tracks);
        let Some((tracks, unreadable)) = scan(&folders, cached, stopping) else {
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
        let catalog = Arc::new(Catalog { folders, tracks });
        previous = Some(Arc::clone(&catalog));
        let scan_notice = std::mem::take(&mut notice);
        if window
            .upgrade_in_event_loop(move |window| {
                if folders_changed {
                    let labels: Vec<_> = catalog
                        .folders
                        .iter()
                        .map(|path| folder_label(path).into())
                        .collect();
                    window.set_library_folders(ModelRc::new(VecModel::from(labels)));
                }
                show_results(&window, catalog);
                if reset_scroll {
                    window.invoke_reset_library_scroll();
                }
                window.set_library_notice(scan_notice.into());
                window.set_library_scanning(false);
            })
            .is_err()
        {
            return;
        }

        let Some(request) = next_scan(&requests, &pending) else {
            return;
        };
        if stopping.load(Ordering::Relaxed) {
            return;
        }
        reset_scroll = !matches!(request, Request::FilesChanged);
        let result = match request {
            Request::Add(path) => match fs::canonicalize(&path) {
                Ok(path) if path.is_dir() => {
                    edit_folders(config.as_deref(), &mut sources, |saved| {
                        saved.add(&path, &automatic)
                    })
                }
                _ => {
                    notice = format!("Could not add “{}”.", path.display());
                    Ok(())
                }
            },
            Request::Remove(path) => edit_folders(config.as_deref(), &mut sources, |saved| {
                saved.remove(&path, &automatic)
            }),
            Request::Refresh => {
                automatic = default_folders();
                reset_watch = true;
                match config.as_deref().map(load_folders).transpose() {
                    Ok(Some(saved)) => sources = saved,
                    Ok(None) => {}
                    Err(error) => notice = format!("Could not reload the library folders. {error}"),
                }
                Ok(())
            }
            Request::FilesChanged => Ok(()),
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

fn next_scan(requests: &Receiver<Request>, pending: &AtomicBool) -> Option<Request> {
    let request = requests.recv().ok()?;
    if !matches!(request, Request::FilesChanged) {
        return Some(request);
    }
    // Coalesce a burst of file events while allowing an explicit request to wake the worker.
    let next = requests.recv_timeout(Duration::from_millis(350));
    pending.store(false, Ordering::Release);
    match next {
        Ok(request) => Some(request),
        Err(RecvTimeoutError::Timeout) => Some(Request::FilesChanged),
        Err(RecvTimeoutError::Disconnected) => None,
    }
}

fn watch_folders(
    folders: &[PathBuf],
    requests: &Sender<Request>,
    pending: &Arc<AtomicBool>,
) -> (Option<RecommendedWatcher>, bool) {
    if folders.is_empty() {
        return (None, false);
    }
    let requests = requests.clone();
    let pending = Arc::clone(pending);
    let watcher = RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            if event.is_ok_and(|event| affects_library(&event))
                && !pending.swap(true, Ordering::AcqRel)
            {
                let _ = requests.send(Request::FilesChanged);
            }
        },
        Config::default().with_follow_symlinks(false),
    );
    let Ok(mut watcher) = watcher else {
        return (None, true);
    };
    let mut watched: Vec<&Path> = Vec::new();
    let mut incomplete = false;
    for folder in folders {
        if watched.iter().any(|parent| folder.starts_with(parent)) {
            continue;
        }
        if watcher.watch(folder, RecursiveMode::Recursive).is_ok() {
            watched.push(folder);
        } else {
            incomplete = true;
        }
    }
    (Some(watcher), incomplete)
}

fn affects_library(event: &notify::Event) -> bool {
    if event.need_rescan() {
        return true;
    }
    match event.kind {
        EventKind::Any
        | EventKind::Create(CreateKind::Folder | CreateKind::Any)
        | EventKind::Remove(RemoveKind::Folder | RemoveKind::Any)
        | EventKind::Modify(ModifyKind::Name(_)) => true,
        EventKind::Access(AccessKind::Close(AccessMode::Write))
        | EventKind::Create(_)
        | EventKind::Modify(_)
        | EventKind::Remove(_) => event.paths.iter().any(|path| is_audio(path)),
        _ => false,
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
    folders: &mut LibraryFolders,
    edit: impl FnOnce(&mut LibraryFolders) -> bool,
) -> io::Result<()> {
    let Some(config) = config else {
        edit(folders);
        return Err(io::Error::other("No configuration directory."));
    };
    let _lock = settings::lock_config(config)?;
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

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
struct LibraryFolders {
    added: Vec<OsString>,
    excluded: Vec<OsString>,
}

impl LibraryFolders {
    fn resolve(&self, automatic: &[PathBuf]) -> Vec<PathBuf> {
        let mut folders: Vec<_> = self.added.iter().map(PathBuf::from).collect();
        folders.extend(
            automatic
                .iter()
                .filter(|path| !self.excluded.iter().any(|item| item == path.as_os_str()))
                .cloned(),
        );
        folders.sort_unstable();
        folders.dedup();
        folders
    }

    fn add(&mut self, path: &Path, automatic: &[PathBuf]) -> bool {
        let unexcluded = remove_path(&mut self.excluded, path);
        if automatic.iter().any(|folder| folder == path)
            || self.added.iter().any(|item| item == path.as_os_str())
        {
            return unexcluded;
        }
        self.added.push(path.as_os_str().to_owned());
        true
    }

    fn remove(&mut self, path: &Path, automatic: &[PathBuf]) -> bool {
        let removed = remove_path(&mut self.added, path);
        if automatic.iter().any(|folder| folder == path)
            && !self.excluded.iter().any(|item| item == path.as_os_str())
        {
            self.excluded.push(path.as_os_str().to_owned());
            return true;
        }
        removed
    }
}

fn remove_path(folders: &mut Vec<OsString>, path: &Path) -> bool {
    let before = folders.len();
    folders.retain(|folder| folder != path.as_os_str());
    before != folders.len()
}

fn default_folders() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let has_desktop_config = cfg!(target_os = "linux")
        && dirs::config_dir().is_some_and(|path| path.join("user-dirs.dirs").is_file());
    let defaults = [
        (dirs::audio_dir(), "Music"),
        (dirs::download_dir(), "Downloads"),
    ];
    let canonical_home = home.as_ref().and_then(|path| fs::canonicalize(path).ok());
    defaults
        .into_iter()
        .filter_map(|(configured, name)| {
            let path = match configured {
                Some(path) => path,
                None if !has_desktop_config => home.as_ref()?.join(name),
                None => return None,
            };
            let path = fs::canonicalize(path).ok()?;
            // An XDG location can point at the home directory to disable that location.
            (path.is_dir()
                && path.parent().is_some()
                && !canonical_home
                    .as_ref()
                    .is_some_and(|home| home.starts_with(&path)))
            .then_some(path)
        })
        .collect()
}

fn load_folders(file: &Path) -> io::Result<LibraryFolders> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SavedFolders {
        WithExclusions(LibraryFolders),
        Paths(Vec<OsString>),
    }

    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(LibraryFolders::default());
        }
        Err(error) => return Err(error),
    };
    let saved = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let mut folders = match saved {
        SavedFolders::WithExclusions(folders) => folders,
        SavedFolders::Paths(added) => LibraryFolders {
            added,
            excluded: Vec::new(),
        },
    };
    for paths in [&mut folders.added, &mut folders.excluded] {
        paths.retain(|path| Path::new(path).is_absolute());
        paths.sort_unstable();
        paths.dedup();
    }
    Ok(folders)
}

fn save_folders(file: &Path, folders: &LibraryFolders) -> io::Result<()> {
    settings::write_config(file, &serde_json::to_vec(folders)?)
}

struct Catalog {
    folders: Vec<PathBuf>,
    tracks: Vec<Arc<Track>>,
}

struct Track {
    path: PathBuf,
    stamp: Option<FileStamp>,
    title: String,
    subtitle: String,
    search_text: String,
}

impl Track {
    fn read(path: PathBuf, stamp: Option<FileStamp>) -> Self {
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
            stamp,
            title,
            subtitle,
            search_text,
        }
    }
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileStamp {
    fn read(entry: &fs::DirEntry) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let meta = entry.metadata().ok()?;
        Some(Self {
            size: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

fn scan(
    folders: &[PathBuf],
    previous: &[Arc<Track>],
    stopping: &AtomicBool,
) -> Option<(Vec<Arc<Track>>, usize)> {
    let mut directories = folders.to_vec();
    let mut visited = HashSet::new();
    let cache: HashMap<_, _> = previous
        .iter()
        .map(|track| (track.path.as_path(), track))
        .collect();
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
            let kind = entry.and_then(|entry| Ok((entry.file_type()?, entry)));
            match kind {
                Ok((kind, entry)) if kind.is_dir() => directories.push(entry.path()),
                Ok((kind, entry)) if kind.is_file() => {
                    let path = entry.path();
                    if !is_audio(&path) {
                        continue;
                    }
                    let stamp = FileStamp::read(&entry);
                    match cache.get(path.as_path()) {
                        Some(track) if stamp.is_some() && track.stamp == stamp => {
                            tracks.push(Arc::clone(track))
                        }
                        _ => tracks.push(Arc::new(Track::read(path, stamp))),
                    }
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
    window.set_library_track_count(i32::try_from(catalog.tracks.len()).unwrap_or(i32::MAX));
    let model = LibraryModel::new(catalog, &window.get_library_query());
    window.set_library_tracks(ModelRc::new(model));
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
        let (tracks, unreadable) = scan(&folders, &[], &AtomicBool::new(false)).unwrap();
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
        let path = folder.path().join(name).into_os_string();
        let folders = LibraryFolders {
            added: vec![path.clone()],
            excluded: vec![path],
        };
        save_folders(&config, &folders).unwrap();
        assert_eq!(load_folders(&config).unwrap(), folders);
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
                    edit_folders(Some(config), &mut LibraryFolders::default(), |saved| {
                        saved.add(folder, &[])
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(load_folders(&config).unwrap().resolve(&[]), [first, second]);
    }

    #[test]
    fn automatic_folders_join_legacy_sources_and_can_be_removed_and_restored() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("library-folders.json");
        let music = directory.path().join("Music");
        let downloads = directory.path().join("Downloads");
        let custom = directory.path().join("Albums");
        let automatic = [music.clone(), downloads.clone()];
        let legacy = [music.as_os_str(), custom.as_os_str()];
        fs::write(&config, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut sources = load_folders(&config).unwrap();
        assert_eq!(
            sources.resolve(&automatic),
            [custom.clone(), downloads.clone(), music.clone()]
        );

        edit_folders(Some(&config), &mut sources, |saved| {
            saved.remove(&music, &automatic)
        })
        .unwrap();
        let mut sources = load_folders(&config).unwrap();
        assert_eq!(
            sources.resolve(&automatic),
            [custom.clone(), downloads.clone()]
        );
        assert!(sources.add(&music, &automatic));
        assert_eq!(sources.resolve(&automatic), [custom, downloads, music]);
    }

    #[test]
    fn rescanning_reuses_tags_for_unchanged_tracks() {
        let directory = tempfile::tempdir().unwrap();
        let folders = [directory.path().to_path_buf()];
        let changed = directory.path().join("Changed.wav");
        fs::write(&changed, []).unwrap();
        fs::write(directory.path().join("Unchanged.wav"), []).unwrap();
        let stopping = AtomicBool::new(false);
        let (previous, _) = scan(&folders, &[], &stopping).unwrap();

        fs::write(&changed, [0; 16]).unwrap();
        let (tracks, _) = scan(&folders, &previous, &stopping).unwrap();
        assert!(!Arc::ptr_eq(&tracks[0], &previous[0]));
        assert!(Arc::ptr_eq(&tracks[1], &previous[1]));
    }
}
