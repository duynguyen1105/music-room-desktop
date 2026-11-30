<p align="center">
  <img src="assets/icon/icon.png" alt="Music Room icon" width="96">
</p>

<h1 align="center">Music Room</h1>

<p align="center">
  A native YouTube Music app for Windows, macOS and Linux that listens together with friends:
  the same rooms as the <a href="https://music-room-duynguyen.fly.dev/">Music Room web page</a>.
</p>

## Rooms

- **Listen together.** Start a room or join one by its name, code or link. Everyone hears the same song at the same moment, on the app or on the web page, and anyone can add songs, skip, pause or seek.
- **Add to room** from any song list with the ＋ button, or paste a YouTube link into the chat.
- **Chat** with the room: avatars, reactions, @mentions with a sound, and your name changed whenever you like.

## Everything else

- **Your music feed, Explore and search**, your library (liked songs, albums, playlists, history, uploads) and playlists you can edit.
- **Playback:** queue, song radio, shuffle and Smart shuffle, repeat, gapless playback, crossfade, a sleep timer and Skip silence.
- **Sound:** volume normalization, a 10-band equalizer, playback speed that keeps the pitch, and transpose. Play on this computer or on AirPlay speakers.
- **Sound quality:** Opus at about 256 kbps with YouTube Premium, about 130 kbps without it.
- **Downloads:** any song as a tagged `.m4a` or `.opus` file with cover art and lyrics, playable offline.
- **Karaoke lyrics** word by word, with romanization and translations.
- **30 themes**, light or dark, an animated album-art background, a mini player, system-wide media keys, and 21 languages.
- **Transfer from Spotify**, Last.fm, ListenBrainz and Discord.

## Download

Get the latest version from [Releases](https://github.com/duynguyen1105/music-room-desktop/releases/latest):

| | |
|---|---|
| Windows | `music-room-setup-<version>.exe` (ARM PCs: `-arm64.exe`), or the portable `.zip` |
| macOS Apple silicon | `music-room-setup-<version>-macos-aarch64.dmg` |
| macOS Intel | `music-room-setup-<version>-macos-x86_64.dmg` |
| Linux | `.deb`, `.AppImage`, Arch package or `.tar.gz` |

The app updates itself.

- **macOS:** drag Music Room to Applications. It isn't notarized, so the first time right-click it and pick **Open**.
- **Windows:** SmartScreen may warn about an unknown app: **More info › Run anyway**.

## Building from source

```sh
cargo build --release   # target/release/music-room
cargo test
```

On macOS, `macos/bundle.sh target/release/music-room <version> out` makes `out/Music Room.app`.

## License

GPL-3.0 (see [LICENSE](LICENSE)). Music Room is a modified version of
[ytm-rs](https://github.com/grapedjuice/ytm-rs) by grapedjuice, under the same license.
