# wlgif

[![crates.io](https://img.shields.io/crates/v/wlgif)](https://crates.io/crates/wlgif)

Lightweight screen recorder for Wayland that captures regions as GIFs

## About

Screen-to-GIF on Wayland has historically been painful. `wlgif` solves this with a simple, seamless workflow: select a region, record, and get a GIF. No configuration, no complexity.

### Backends

`wlgif` supports three recording backends:

| Backend | Compositors | How it works | Needs |
|---------|-------------|--------------|-------|
| **native** (`--backend wlroots`) | wlroots-based (Sway, Hyprland, niri, dwl, ...) | in-process `zwlr_screencopy` frames piped to ffmpeg | ffmpeg |
| **wf-recorder** (`--backend wf-recorder`) | wlroots-based | wf-recorder + ffmpeg | wf-recorder, ffmpeg |
| **portal** (`--backend xdg-desktop-portal`) | Any (GNOME, KDE, ...) | XDG Desktop Portal + PipeWire + GStreamer | portal, pipewire, gstreamer |

The backend is auto-detected, preferring the native screencopy backend on
wlroots compositors (no external capture tools required) and falling back to
`wf-recorder`, then `portal`. Use `--backend` to override.

## Unix Philosophy

`wlgif` follows core Unix principles:

- **Do one thing well** - Screen region to GIF
- **Compose, don't reinvent** - Leverages battle-tested tools instead of reimplementing capture/encoding

**What this means for features:** We welcome additions that make screen-to-GIF better. What we won't become: an image editor, video editor, or general-purpose media tool.

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines and [HACKING.md](HACKING.md) for development.


## Installation

### Cargo

```sh
cargo install wlgif
```

### Nix

`wlgif` is available as a nix flake via GitHub

```sh
# From GitHub
nix run github:doprz/wlgif
```

### From Source

To build and install from source, first checkout the tag or branch you want to install, then run

```sh
cargo install --path .
```

This will build and install `wlgif` in your `~/.cargo/bin`. Make sure that `~/.cargo/bin` is in your `$PATH` variable.

### GUI (optional)

An optional graphical frontend is available behind the `gui` feature:

```sh
cargo install --path . --features gui
```

Run it with `wlgif --gui`. It provides a drag-to-select region overlay,
sliders for fps/duration/scale, backend selection, a recording progress bar,
and an animated preview of the resulting GIF. It reuses the same
backend/converter modules as the CLI. CJK system fonts are picked up
automatically so Chinese text renders.

- **Modes by extension**: `wlgif --gui -o capture.mp4` records a video
  (re-encoded to h264), `wlgif --gui -o shot.png` takes a single screenshot,
  anything else (or no `-o`) records a GIF.
- **Multi-monitor selection**: the overlay is a fullscreen window on one
  monitor at a time. While selecting, press `Tab` / `→` to move it to the
  next monitor and `←` to the previous one (the current output's name and
  index are shown); the selection lands in global screen coordinates, so a
  region picked on the second monitor records correctly.
- **Native selection, no slurp/grim**: selection and screenshots are pure
  wayland-client (layer-shell overlay + screencopy), in CLI and GUI alike —
  no `slurp`, no `grim`.

### Dependencies

`ffmpeg` is required by every backend (GIF encoding, and as the video sink
for the native and wf-recorder backends).

#### Native Screencopy Backend

For wlroots-based compositors (Sway, Hyprland, Niri, dwl, ...). No external
capture tools — region capture happens in-process via the
`zwlr_screencopy_manager_v1` protocol.

| Dependency | Purpose |
|------------|---------|
| ffmpeg | Video sink + GIF encoding |

Note: *interactive* region selection is built in for both CLI and GUI: a
layer-shell overlay drawn with pure wayland-client (dimmed screen, live
selection box). Pass `-g WxH+X+Y` to skip it entirely. Compositors without
layer-shell (GNOME, KDE) need `-g`, the portal backend, or `--gui`.

#### wf-recorder Backend

For wlroots-based compositors (Sway, Hyprland, Niri, dwl, etc.)

| Dependency | Purpose |
|------------|---------|
| wf-recorder | Screen capture |
| ffmpeg | GIF encoding |

#### XDG Desktop Portal Backend

Works on **any** Wayland compositor with portal support.

| Dependency | Purpose |
|------------|---------|
| xdg-desktop-portal | Screen capture API |
| pipewire | Media streaming |
| gstreamer | Video encoding |
| ffmpeg | GIF encoding |

**GStreamer Requirements:** Requires GStreamer >= 1.14 with base plugins and additional plugin packages.

See https://crates.io/crates/gstreamer for more info.

On Debian/Ubuntu:
```sh
apt-get install libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
      gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
      gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly \
      gstreamer1.0-libav libgstrtspserver-1.0-dev libges-1.0-dev
```

On Fedora:
```sh
dnf install gstreamer1-devel gstreamer1-plugins-base-devel \
      gstreamer1-plugins-good gstreamer1-plugins-bad-free \
      gstreamer1-plugin-libav gstreamer1-rtsp-server-devel \
      gst-editing-services-devel

```

Additional Fedora packages (RPMFusion):
```sh
dnf install gstreamer1-plugins-bad-freeworld gstreamer1-plugins-ugly
```

### Configuration

`wlgif` reads an optional TOML config from
`$XDG_CONFIG_HOME/wlgif/config.toml` (default `~/.config/wlgif/config.toml`).
A missing file is fine; a malformed one prints a warning and falls back to
the defaults instead of aborting.

```toml
# ~/.config/wlgif/config.toml

# Directory captures are written to when -o is not given.
#   "~/Videos/demos" → expanded against $HOME
#   "captures"       → resolved against $HOME
#   "/abs/path"      → used as-is
output_dir = "~/Pictures"
```

The output directory is resolved as: `output_dir` in the config, else
`$XDG_PICTURES_DIR`, else `~/Pictures`. Each capture writes a fresh
`output_<YYYYmmdd_HHMMSS>.<ext>` there — the timestamp is generated per
capture, so consecutive recordings never overwrite each other — and missing
parent directories are created on demand. An explicit `-o` always wins over
the generated default.

### Usage

```
Usage: wlgif [OPTIONS]

Options:
  -b, --backend <NAME>      Recording backend (auto-detected if not specified)
  -o, --output <OUTPUT>     Output file path (default: ~/Pictures/output_<timestamp>.gif)
  -d, --duration <SECS>     Recording duration in seconds (0 = manual stop with Ctrl+C) [default: 5]
  -f, --fps <FPS>           Frames per second (10-30 recommended) [default: 15]
  -g, --geometry <WxH+X+Y>  Region geometry, skip interactive selection (WxH+X+Y)
  -w, --width <PX>          Scale output width in pixels (height auto-calculated)
      --fast                Skip palette optimization (faster, larger file)
      --keep-video          Keep intermediate video file
  -q, --quiet               Suppress status output
      --gui                 Launch the graphical interface
  -h, --help                Print help
  -V, --version             Print version

Examples:
  wlgif                     Select region, record for 5s (default behavior)
  wlgif -d 10               Record for 10 seconds
  wlgif -d 0                Manual stop with Ctrl+C
  wlgif -g 800x600+100+100  Skip selection, use geometry
  wlgif --fps 30 -w 640     30fps, scaled to 640px wide
  wlgif --backend xdg-desktop-portal    Use XDG portal backend (cross-compositor)
  wlgif --backend wlroots               Use native screencopy backend (wlroots)
  wlgif --backend wf-recorder           Use the wf-recorder-based backend

Dependencies:
  native (wlroots):  ffmpeg only (Sway, Hyprland, niri, ...)
  wf-recorder:       wf-recorder, ffmpeg
  portal:            xdg-desktop-portal, pipewire, gstreamer
```

### Tips

| Goal | Command |
|------|---------|
| Smaller files | `wlgif -w 480 --fps 10` |
| Higher quality | `wlgif --fps 30` |
| Quick capture | `wlgif --fast` |
| Scripting | `wlgif -q -g 800x600+0+0` |

## How It Works

### XDG Desktop Portal Backend

1. **Portal request**: Asks the compositor for screen access via D-Bus
2. **Source selection**: Compositor shows its native picker (window/monitor)
3. **PipeWire capture**: Receives video stream from compositor
4. **GStreamer encoding**: Encodes stream to MP4

### Native Screencopy Backend

1. **Region selection**: the built-in layer-shell overlay (CLI and GUI,
   multi-monitor capable, pure wayland-client)
2. **Capture**: the compositor's `zwlr_screencopy_manager_v1` delivers
   frames of the selected region in-process
3. **Encode**: frames are piped to `ffmpeg`

### wf-recorder Backend

1. **Region selection**: the built-in layer-shell overlay
2. **Capture**: `wf-recorder` records via the wlroots screencopy protocol

### Backend Abstraction Layer to Gif

1. **Palette generation**: ffmpeg analyzes video for optimal 256-color palette
2. **Encoding**: ffmpeg applies Floyd-Steinberg dithering -> GIF

The two-pass encoding is why `wlgif` produces smaller, better-looking GIFs than naive single-pass conversion.

## Limitations

- **One output per recording.** A region that spills past the edge of the
  monitor it starts on is rejected with a message naming the outputs — not
  silently clipped. Pick a region inside a single monitor (the GUI's
  `Tab`/`←`/`→` switching lets you start the selection on any monitor).
- **ffmpeg needs a video encoder.** The native backend prefers `libx264rgb`
  (exact pixels, best GIF palette) and falls back to `libx264`, then `mpeg4`.
  If none exist you get an error before recording starts, not after it.
- **Kept videos are re-encoded.** The raw recording is planar RGB (`gbrp`),
  which browsers and hardware decoders reject. `--keep-video` and the GUI's
  video mode re-encode to `h264`/`yuv420p`; the GIF path is unaffected.

## Acknowledgements

- [Ghostty](https://github.com/ghostty-org/ghostty/blob/main/HACKING.md#nix-virtual-machines) for inspiration on NixOS VM testing infrastructure
- [nix.dev](https://nix.dev/tutorials/nixos/nixos-configuration-on-vm.html) for the NixOS VM configuration tutorial

## License

SPDX-License-Identifier: MIT

Licensed under the MIT License. See [LICENSE](LICENSE) for full details.
