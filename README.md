# Musicrab

Musicrab is a Rust desktop player for local audio. Open an MP3, FLAC, WAV, or Ogg
Vorbis file to play it, pause, seek, or adjust the volume.

## Run on Fedora

Install Rust stable, a C compiler, and the ALSA development headers:

```sh
sudo dnf install rustup gcc pkgconf-pkg-config alsa-lib-devel
rustup-init --default-toolchain stable --profile default
```

Run the app from a desktop session. The file picker uses the desktop's XDG portal.

```sh
cargo run --locked
cargo run --locked -- /path/to/song.flac
```

Use a release build when measuring startup, CPU, or memory.

```sh
cargo build --locked --release
```

The player uses [Slint](https://slint.dev/) for the interface and
[Rodio](https://github.com/RustAudio/rodio) for streamed playback.
