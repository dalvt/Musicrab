mod audio;
#[cfg(target_os = "linux")]
mod desktop;
mod library;
mod metadata;
mod settings;

use std::{
    error::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use audio::{Command, Navigation, Update};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel, Weak,
};

slint::include_modules!();

struct MetadataRequest {
    revision: usize,
    path: PathBuf,
}

fn main() -> Result<(), Box<dyn Error>> {
    let volume_settings = settings::VolumeSettings::load();
    let initial_volume = volume_settings.initial;
    let paths = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let window = PlayerWindow::new()?;
    window.set_volume(initial_volume * 100.0);

    let (commands, receiver) = mpsc::channel();
    let (metadata_requests, metadata_receiver) = mpsc::channel();
    let revision = Arc::new(AtomicUsize::new(0));
    let metadata_revision = Arc::clone(&revision);
    let metadata_window = window.as_weak();
    let metadata_worker = thread::Builder::new()
        .name("musicrab-metadata".into())
        .spawn(move || read_metadata(metadata_receiver, metadata_window, metadata_revision))?;
    let weak_window = window.as_weak();
    let worker = thread::Builder::new()
        .name("musicrab-audio".into())
        .spawn(move || {
            audio::run(receiver, initial_volume, paths, |update| {
                let request = update.track_changed.as_ref().map(|entry| MetadataRequest {
                    revision: revision.fetch_add(1, Ordering::Relaxed).wrapping_add(1),
                    path: entry.path.clone(),
                });
                if weak_window
                    .upgrade_in_event_loop(move |window| update_window(window, update))
                    .is_ok()
                    && let Some(request) = request
                {
                    let _ = metadata_requests.send(request);
                }
            })
        })?;

    connect_controls(&window, &commands);
    let library = library::connect(&window, &commands)?;
    #[cfg(target_os = "linux")]
    let desktop = desktop::connect(&window, &commands);

    let result = window.run();
    let _ = commands.send(Command::Shutdown);
    #[cfg(target_os = "linux")]
    if let Some(desktop) = desktop {
        desktop.shutdown();
    }
    library.shutdown();
    if result.is_ok()
        && let Err(error) = volume_settings.save(window.get_volume() / 100.0)
    {
        eprintln!("Could not save the volume: {error}");
    }
    let session = worker
        .join()
        .map_err(|_| "audio thread stopped unexpectedly")?;
    let _ = metadata_worker.join();
    result?;
    if let Some(session) = session
        && let Err(error) = session.save()
    {
        eprintln!("Could not save the playback session. {error}");
    }
    Ok(())
}

fn read_metadata(
    requests: Receiver<MetadataRequest>,
    window: Weak<PlayerWindow>,
    revision: Arc<AtomicUsize>,
) {
    metadata::configure_reader();
    while let Ok(mut request) = requests.recv() {
        for pending in requests.try_iter() {
            request = pending;
        }
        if revision.load(Ordering::Relaxed) != request.revision {
            continue;
        }
        let tags = metadata::read(&request.path);
        if revision.load(Ordering::Relaxed) != request.revision {
            continue;
        }
        let revision = Arc::clone(&revision);
        let _ = window.upgrade_in_event_loop(move |window| {
            if revision.load(Ordering::Relaxed) == request.revision {
                show_metadata(window, tags);
            }
        });
    }
}

fn show_metadata(window: PlayerWindow, tags: metadata::TrackMetadata) {
    if let Some(title) = tags.title {
        window.set_track_title(title.into());
    }
    if let Ok(index) = usize::try_from(window.get_current_track()) {
        window
            .get_queue_titles()
            .set_row_data(index, window.get_track_title());
    }
    window.set_track_artist(tags.artist.into());
    window.set_track_album(tags.album.into());
    if let Some(cover) = tags.cover {
        let (width, height) = cover.dimensions();
        let pixels =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(cover.as_raw(), width, height);
        window.set_track_cover(Image::from_rgba8(pixels));
    }
    window.invoke_desktop_state_changed();
}

fn connect_controls(window: &PlayerWindow, commands: &Sender<Command>) {
    let weak_window = window.as_weak();
    let open_commands = commands.clone();
    window.on_open_files(move || {
        let Some(window) = weak_window.upgrade() else {
            return;
        };
        window.set_dialog_open(true);
        let dialog = rfd::AsyncFileDialog::new()
            .set_parent(&window.window().window_handle())
            .set_title("Open audio files")
            .add_filter("Audio files", &audio::SUPPORTED_EXTENSIONS);
        let commands = open_commands.clone();
        let weak_window = window.as_weak();
        if slint::spawn_local(async move {
            let files = dialog.pick_files().await;
            if let Some(window) = weak_window.upgrade() {
                window.set_dialog_open(false);
                if let Some(files) = files {
                    let paths = files.into_iter().map(|file| file.path().to_path_buf());
                    dispatch(
                        &window,
                        &commands,
                        Command::Open {
                            paths: paths.collect(),
                            start: 0,
                        },
                    );
                }
            }
        })
        .is_err()
        {
            window.set_dialog_open(false);
            window.set_error_message("Could not open the file picker.".into());
        }
    });

    let weak_window = window.as_weak();
    let playback_commands = commands.clone();
    window.on_toggle_playback(move || {
        if let Some(window) = weak_window.upgrade() {
            dispatch(&window, &playback_commands, Command::TogglePlayback);
        }
    });

    let weak_window = window.as_weak();
    let track_commands = commands.clone();
    window.on_play_track(move |index| {
        if let Some(window) = weak_window.upgrade()
            && let Ok(index) = usize::try_from(index)
        {
            dispatch(&window, &track_commands, Command::PlayTrack(index));
        }
    });

    let weak_window = window.as_weak();
    let previous_commands = commands.clone();
    window.on_previous_track(move || {
        if let Some(window) = weak_window.upgrade() {
            dispatch(
                &window,
                &previous_commands,
                Command::PreviousTrack(Navigation::Play),
            );
        }
    });

    let weak_window = window.as_weak();
    let next_commands = commands.clone();
    window.on_next_track(move || {
        if let Some(window) = weak_window.upgrade() {
            dispatch(
                &window,
                &next_commands,
                Command::NextTrack(Navigation::Play),
            );
        }
    });

    let weak_window = window.as_weak();
    let seek_commands = commands.clone();
    window.on_seek(move |position| {
        if let Some(window) = weak_window.upgrade() {
            dispatch(&window, &seek_commands, Command::Seek(position));
        }
    });

    let weak_window = window.as_weak();
    let volume_commands = commands.clone();
    window.on_set_playback_volume(move |volume| {
        if let Some(window) = weak_window.upgrade() {
            dispatch(&window, &volume_commands, Command::SetVolume(volume));
            window.invoke_desktop_state_changed();
        }
    });
}

fn dispatch(window: &PlayerWindow, commands: &Sender<Command>, command: Command) {
    if commands.send(command).is_err() {
        window.invoke_finish_seek();
        window.set_error_message("The audio engine is unavailable.".into());
    }
}

fn update_window(window: PlayerWindow, update: Update) {
    let current_track = update
        .current_track
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1);
    let track_changed = update.track_changed.is_some();
    if let Some(titles) = update.queue_titles {
        let titles = titles.into_iter().map(Into::into).collect::<Vec<_>>();
        window.set_queue_titles(ModelRc::new(VecModel::from(titles)));
    }
    window.set_current_track(current_track);
    if let Some(track) = update.track_changed {
        window.set_track_revision(window.get_track_revision().wrapping_add(1));
        window.set_track_title(track.title.into());
        window.set_track_artist(Default::default());
        window.set_track_album(Default::default());
        window.set_track_cover(Image::default());
    }
    window.set_track_duration(
        update
            .duration
            .map_or(0.0, |duration| duration.as_secs_f32()),
    );
    window.set_playback_position(update.position.as_secs_f32());
    window.set_playing(update.playing);
    window.set_playback_stopped(update.stopped);
    if update.seek_finished || track_changed {
        window.invoke_finish_seek();
    }
    if track_changed {
        window.invoke_reveal_current_track();
    }
    if let Some(notice) = update.notice {
        window.set_error_message(notice.into());
    }
    window.invoke_desktop_state_changed();
}
