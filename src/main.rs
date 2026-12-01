mod audio;

use std::{
    error::Error,
    sync::mpsc::{self, Sender},
    thread,
};

use audio::{Command, Update};
use slint::ComponentHandle;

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
    if let Some(path) = std::env::args_os().nth(1) {
        commands.send(Command::Open(path.into()))?;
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
    window.on_open_file(move || {
        let Some(window) = weak_window.upgrade() else {
            return;
        };
        window.set_dialog_open(true);
        let dialog = rfd::AsyncFileDialog::new()
            .set_parent(&window.window().window_handle())
            .set_title("Open an audio file")
            .add_filter("Audio files", &["mp3", "flac", "wav", "ogg", "oga"]);
        let commands = open_commands.clone();
        let weak_window = window.as_weak();
        if slint::spawn_local(async move {
            let file = dialog.pick_file().await;
            if let Some(window) = weak_window.upgrade() {
                window.set_dialog_open(false);
                if let Some(file) = file {
                    dispatch(&window, &commands, Command::Open(file.path().to_path_buf()));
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
    window.set_track_title(update.title.unwrap_or_default().into());
    window.set_track_duration(
        update
            .duration
            .map_or(0.0, |duration| duration.as_secs_f32()),
    );
    window.set_playback_position(update.position.as_secs_f32());
    window.set_playing(update.playing);
    if update.seek_finished {
        window.invoke_finish_seek();
    }
    if let Some(result) = update.result {
        window.set_error_message(result.err().unwrap_or_default().into());
    }
}
