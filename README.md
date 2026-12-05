# Musicrab

Musicrab is a Rust desktop player for local audio. Open one or more MP3, FLAC,
WAV, or Ogg Vorbis files to start a new queue.

Select a track in the queue or use **Previous** and **Next** to change tracks.
Playback advances automatically and stops at the end of the queue. If a file
cannot be opened while advancing, Musicrab shows a message and tries the next
track in that direction. **Play**, **Pause**, seek, and volume affect the current
track.

With Musicrab focused, press **Space** to play or pause, **Ctrl + Tab** for the
next track, or **Ctrl + Shift + Tab** for the previous track. Press **Ctrl + F**
to open the library search. Space enters a space when a text field has focus.

In **Queue**, use the arrow buttons to move a track or **Remove** to take it
out of the queue. Moving a track keeps the current playback position. If you
remove the current track, playback switches to a playable neighbor in the
current playback order.

With **Shuffle** on, **Queue** shows the current track first, followed by the
upcoming tracks in playback order. The arrow buttons rearrange upcoming tracks,
and **Previous** returns to earlier tracks in that order.
The repeat button cycles through **Repeat off**, **Repeat all**, and
**Repeat one**. The shuffle order and repeat setting are saved with the queue.

Musicrab shows the current track's title, artist, album, and embedded JPEG or
PNG cover when available. It reads tags as tracks become current and updates
their titles in the queue. Files without a title or cover use the filename or
the default artwork.

The dark Journal interface puts the current track in the queue and keeps
playback controls available across views. Use the sidebar button beside the
Musicrab name to collapse or expand navigation. Choose **Focus** for a larger
cover and track controls, and select **Exit focus** or press **Esc** to return.
The software renderer uses a small, pre-blurred background derived from the
current cover. Tracks without embedded art use a neutral background.

On Linux, Musicrab supports desktop media keys and MPRIS playback controls.
Musicrab saves the volume when the window closes and restores it at the next
launch. It also saves the queue, selected track, and playback position. The
session opens paused. Press **Play** to resume from the saved position, or from
the beginning of the track if it had already ended.
If the selected file is unavailable, Musicrab selects a playable neighbor.
Passing audio files on the command line starts a new queue immediately.

## Local library

Musicrab opens in **Library** and scans your system's Music and Downloads
folders and their subdirectories in the background. The library updates as files
change. **Play all** starts at the first track in library order. **Shuffle all**
starts with a random track and plays the library in shuffled order. Both buttons
use the full library, including while you search.

Open **Manage folders** beside the search field to add another location, remove
a folder from the library, or refresh the scan.

Search by title, artist, album, or filename. Selecting a result starts playback
at that track with the displayed results as the new queue. Select **Queue** in
the top bar to see the current playback list.

## Playlists

In **Playlists**, choose **Save queue as…** and enter a name to save the tracks
shown in **Queue** in that order. Select a saved playlist to preview its tracks.
**Load queue** opens it in the queue with playback paused.

To edit a playlist, load it, then move or remove tracks in **Queue**. Return to
**Playlists** and choose **Update from queue** to save the new order and
contents. Use **Rename…** to change the name.

## Run on Fedora

Install Rust stable, a C compiler, and the ALSA development headers:

```sh
sudo dnf install rustup gcc pkgconf-pkg-config alsa-lib-devel
rustup-init --default-toolchain stable --profile default
```

Run the app from a desktop session. The file picker uses the desktop's XDG portal.

```sh
cargo run --locked
cargo run --locked -- /path/to/first.flac /path/to/second.mp3
```

Use a release build when measuring startup, CPU, or memory.

```sh
cargo build --locked --release
```

The player uses [Slint](https://slint.dev/) for the interface and
[Rodio](https://github.com/RustAudio/rodio) for streamed playback.
