use std::{
    sync::mpsc::Sender,
    thread::{self, JoinHandle},
};

use futures_lite::future;
use mpris_server::{LoopStatus, Metadata, PlaybackStatus, Player, Time, TrackId, zbus};
use slint::{ComponentHandle, SharedString, Weak};

use crate::{
    PlayerWindow,
    audio::{Command, Navigation, RepeatMode},
};

pub struct DesktopService {
    state: async_channel::Sender<DesktopState>,
    worker: JoinHandle<()>,
}

impl DesktopService {
    pub fn shutdown(self) {
        self.state.close();
        let _ = self.worker.join();
    }
}

pub fn connect(window: &PlayerWindow, commands: &Sender<Command>) -> Option<DesktopService> {
    let (state, updates) = async_channel::bounded(1);
    let closing = state.clone();
    let volume_window = window.as_weak();
    let commands = commands.clone();
    let worker = thread::Builder::new()
        .name("musicrab-mpris".into())
        .spawn(move || {
            let result = future::block_on(future::race(
                async {
                    closing.closed().await;
                    Ok(())
                },
                run(volume_window, commands, updates),
            ));
            if let Err(error) = result {
                eprintln!("Desktop media controls unavailable: {error}");
            }
        })
        .ok()?;

    let window_handle = window.as_weak();
    let window_state = state.clone();
    window.on_desktop_state_changed(move || {
        if let Some(window) = window_handle.upgrade() {
            let _ = window_state.force_send(DesktopState::from(&window));
        }
    });
    window.invoke_desktop_state_changed();
    Some(DesktopService { state, worker })
}

async fn run(
    window: Weak<PlayerWindow>,
    commands: Sender<Command>,
    updates: async_channel::Receiver<DesktopState>,
) -> zbus::Result<()> {
    let player = Player::builder("musicrab")
        .identity("Musicrab")
        .can_control(true)
        .build()
        .await?;

    player.connect_play_pause(forward(&commands, || Command::TogglePlayback));
    player.connect_play(forward(&commands, || Command::Play));
    player.connect_pause(forward(&commands, || Command::Pause));
    player.connect_stop(forward(&commands, || Command::Stop));
    player.connect_next(forward(&commands, || {
        Command::NextTrack(Navigation::PreservePlaybackState)
    }));
    player.connect_previous(forward(&commands, || {
        Command::PreviousTrack(Navigation::PreservePlaybackState)
    }));
    let shuffle_commands = commands.clone();
    player.connect_set_shuffle(move |_, enabled| {
        let _ = shuffle_commands.send(Command::SetShuffle(enabled));
    });
    player.connect_set_loop_status(move |_, status| {
        let repeat = match status {
            LoopStatus::None => RepeatMode::Off,
            LoopStatus::Playlist => RepeatMode::All,
            LoopStatus::Track => RepeatMode::One,
        };
        let _ = commands.send(Command::SetRepeat(repeat));
    });
    player.connect_set_volume(move |_, volume| {
        if volume.is_finite() {
            let volume = volume.clamp(0.0, 1.0) as f32;
            let _ = window.upgrade_in_event_loop(move |window| {
                window.set_volume(volume * 100.0);
                window.invoke_set_playback_volume(volume);
            });
        }
    });

    future::race(
        async {
            player.run().await;
            Ok(())
        },
        publish_state(&player, updates),
    )
    .await
}

async fn publish_state(
    player: &Player,
    updates: async_channel::Receiver<DesktopState>,
) -> zbus::Result<()> {
    let mut previous_track = None;
    while let Ok(state) = updates.recv().await {
        player.set_position(state.position);
        if state.track != previous_track {
            let metadata = state
                .track
                .as_ref()
                .map_or_else(Metadata::new, Track::metadata);
            player.set_metadata(metadata).await?;
            previous_track = state.track;
        }
        player.set_can_play(previous_track.is_some()).await?;
        player.set_can_pause(previous_track.is_some()).await?;
        player.set_can_go_previous(state.can_go_previous).await?;
        player.set_can_go_next(state.can_go_next).await?;
        player.set_shuffle(state.shuffle).await?;
        player.set_loop_status(state.loop_status).await?;
        player.set_volume(state.volume).await?;
        player.set_playback_status(state.playback_status).await?;
    }
    Ok(())
}

fn forward(commands: &Sender<Command>, command: fn() -> Command) -> impl Fn(&Player) + 'static {
    let commands = commands.clone();
    move |_| {
        let _ = commands.send(command());
    }
}

struct DesktopState {
    track: Option<Track>,
    position: Time,
    playback_status: PlaybackStatus,
    can_go_previous: bool,
    can_go_next: bool,
    shuffle: bool,
    loop_status: LoopStatus,
    volume: f64,
}

impl From<&PlayerWindow> for DesktopState {
    fn from(window: &PlayerWindow) -> Self {
        let track_index = usize::try_from(window.get_current_track()).ok();
        let playback_status = if window.get_playing() {
            PlaybackStatus::Playing
        } else if window.get_playback_stopped() {
            PlaybackStatus::Stopped
        } else {
            PlaybackStatus::Paused
        };
        Self {
            track: track_index.map(|_| Track {
                revision: window.get_track_revision() as u32,
                title: window.get_track_title(),
                artist: window.get_track_artist(),
                album: window.get_track_album(),
                duration: time_from_seconds(window.get_track_duration()),
            }),
            position: time_from_seconds(window.get_playback_position()),
            playback_status,
            can_go_previous: window.get_can_go_previous(),
            can_go_next: window.get_can_go_next(),
            shuffle: window.get_shuffle(),
            loop_status: match window.get_repeat_mode() {
                mode if mode == RepeatMode::All as i32 => LoopStatus::Playlist,
                mode if mode == RepeatMode::One as i32 => LoopStatus::Track,
                _ => LoopStatus::None,
            },
            volume: f64::from(window.get_volume()) / 100.0,
        }
    }
}

#[derive(PartialEq)]
struct Track {
    revision: u32,
    title: SharedString,
    artist: SharedString,
    album: SharedString,
    duration: Time,
}

impl Track {
    fn metadata(&self) -> Metadata {
        let mut builder = Metadata::builder().title(self.title.as_str());
        if let Ok(id) =
            TrackId::try_from(format!("/org/mpris/MediaPlayer2/Track/{}", self.revision))
        {
            builder = builder.trackid(id);
        }
        if self.duration > Time::ZERO {
            builder = builder.length(self.duration);
        }
        if !self.artist.is_empty() {
            builder = builder.artist([self.artist.as_str()]);
        }
        if !self.album.is_empty() {
            builder = builder.album(self.album.as_str());
        }
        builder.build()
    }
}

fn time_from_seconds(seconds: f32) -> Time {
    Time::from_micros((f64::from(seconds) * 1_000_000.0).round() as i64)
}
