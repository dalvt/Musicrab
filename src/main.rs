mod audio;

use std::{
    error::Error,
    sync::mpsc::{self, Sender},
    thread,
};

use audio::{Command, Update};
use slint::{ComponentHandle, ModelRc, VecModel};

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    let window = PlayerWindow::new()?;
    window.set_volume(audio::INITIAL_VOLUME * 100.0);

    let (commands, receiver) = mpsc::channel();
    let weak_window = window.as_weak();
    let worker = thread::Builder::new()
        .name("musicrab-audio".into())
        .spawn(move || {
            audio::run(receiver, |update| {
                let _ =
                    weak_window.upgrade_in_event_loop(move |window| update_window(window, update));
            });
        })?;

    connect_controls(&window, &commands);
    let paths: Vec<_> = std::env::args_os().skip(1).map(Into::into).collect();
    if !paths.is_empty() {
        commands.send(Command::Open(paths))?;
    }

    let result = window.run();
    let _ = commands.send(Command::Shutdown);
    worker
        .join()
        .map_err(|_| "audio thread stopped unexpectedly")?;
    result?;
    Ok(())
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
            .add_filter("Audio files", &["mp3", "flac", "wav", "ogg", "oga"]);
        let commands = open_commands.clone();
        let weak_window = window.as_weak();
        if slint::spawn_local(async move {
            let files = dialog.pick_files().await;
            if let Some(window) = weak_window.upgrade() {
                window.set_dialog_open(false);
                if let Some(files) = files {
                    let paths = files.into_iter().map(|file| file.path().to_path_buf());
                    dispatch(&window, &commands, Command::Open(paths.collect()));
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
            dispatch(&window, &previous_commands, Command::PreviousTrack);
        }
    });

    let weak_window = window.as_weak();
    let next_commands = commands.clone();
    window.on_next_track(move || {
        if let Some(window) = weak_window.upgrade() {
            dispatch(&window, &next_commands, Command::NextTrack);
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
    let track_changed =
        window.get_current_track() != current_track || update.queue_titles.is_some();
    if let Some(titles) = update.queue_titles {
        let titles = titles.into_iter().map(Into::into).collect::<Vec<_>>();
        window.set_queue_titles(ModelRc::new(VecModel::from(titles)));
    }
    window.set_current_track(current_track);
    window.set_track_title(update.title.unwrap_or_default().into());
    window.set_track_duration(
        update
            .duration
            .map_or(0.0, |duration| duration.as_secs_f32()),
    );
    window.set_playback_position(update.position.as_secs_f32());
    window.set_playing(update.playing);
    if update.seek_finished || track_changed {
        window.invoke_finish_seek();
    }
    if track_changed {
        window.invoke_reveal_current_track();
    }
    if let Some(notice) = update.notice {
        window.set_error_message(notice.into());
    }
}
