# mojie

Turns any video into an ASCII live wallpaper
for KDE Plasma and Hyprland.

| | |
|---|---|
| ![Golden Elden Ring symbol drawn in letters](docs/elden-ring.jpg) | ![Malenia from Elden Ring drawn in letters](docs/malenia.jpg) |
| ![Hatsune Miku drawn in letters](docs/miku.jpg) | ![Zenitsu from Demon Slayer drawn in letters](docs/zenitsu.jpg) |
| ![Malenia in green letters only](docs/malenia-green.jpg) | ![Miku in blue letters only](docs/miku-blue.jpg) |

The last row uses `--color "#00ff88"` and `--color "#89b4fa"`. Click a picture to see the
letters at full size.

- **Light.** About 20 MB of memory while running at 1080p, 16 MB of which is the picture
  itself. No video is decoded during playback: only letters that change are redrawn.
- **No dependencies.** One 0.9 MB binary and zero crates. The MP4 reader, H.264 decoder,
  font renderer and Wayland client are all in this repository.
- **Sharp.** Small, crisp letters at your monitor's real resolution, using all 95
  printable ASCII characters.
- **Convert once.** Clips are saved and reused.

## Install

You need [Rust](https://rustup.rs) 1.82 or newer, on 64-bit Linux with Wayland.

```sh
cargo install --git https://github.com/notwld/mojie
```

Make sure `~/.cargo/bin` is in your `PATH`.

## Use

```sh
mojie video.mp4                        # convert, apply, and start at every login
mojie video.mp4 --size 6               # even smaller letters
mojie video.mp4 --color "#89b4fa"      # one colour
mojie video.mp4 --chars " 01"          # choose the characters
mojie video.mp4 --start 5 --duration 10
mojie stop                             # stop it, also at login
```

`mojie --help` lists everything. Clips are saved in `~/Videos/mojie`.

## Desktops

| Desktop | How it is shown | Start at login |
|---|---|---|
| KDE Plasma | Above the desktop, below all windows. **Desktop icons are hidden**; clicks and the right-click menu still work | `~/.config/autostart/mojie.desktop` |
| Hyprland | As the background | one line in `hyprland.lua` or `hyprland.conf` (a backup is made) |
| Others with wlr-layer-shell (Sway, river, ...) | As the background | you add the printed command |

GNOME does not support the protocol this needs.

**Keeping desktop icons on KDE:** `mojie video.mp4 --keep-icons` saves the wallpaper as a
normal video and shows it with the
[Smart Video Wallpaper Reborn](https://github.com/luisbocanegra/plasma-smart-video-wallpaper-reborn)
plugin. That needs ffmpeg and the plugin, and uses more memory, because Plasma then plays
a full-size video.

## Which videos work

The built-in decoder reads 8-bit, progressive H.264 in `.mp4` files, which is what most
wallpaper sites offer. For anything else (HEVC, AV1, VP9, 10-bit, GIF, `.webm`, `.mkv`)
mojie uses `ffmpeg` for the conversion if it is installed. Playback never needs it.

## How it works

1. **Decode.** `src/h264` implements Baseline, Main and High profile. The tests compare it
   byte for byte with ffmpeg's output.
2. **Shrink.** Every frame is averaged down to one colour per letter.
3. **Pick letters.** Characters are sorted by how much ink they have. Among equally dense
   ones, each position has its own fixed preference, so the picture is varied but does not
   flicker.
4. **Store.** A `.mojie` clip keeps the letter shapes once, and then only the letters that
   change from frame to frame.
5. **Play.** `src/wayland.rs` talks to the compositor directly, redraws the changed letters
   in shared memory, and sleeps whenever the compositor does not ask for frames.

## Development

```sh
cargo test
cargo clippy --all-targets
```

## Licence

[MIT](LICENSE). The built-in font and some decoder tables come from other projects; see
[THIRD_PARTY.md](THIRD_PARTY.md).
