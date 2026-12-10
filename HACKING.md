# Hacking on `wlgif`

Development guide for contributors.

## Development

### Using Cargo
```sh
# Build (debug)
cargo build

# Build (release)
cargo build --release

# Run with arguments
cargo run -- output.gif
cargo run -- -d 10 --fps 30

# Run tests
cargo test

# Format code
cargo fmt

# Lint
cargo clippy

# Check without building
cargo check
```

#### Environment Variables
```sh
# Enable debug logging
RUST_LOG=debug cargo run

# Backtrace on panic
RUST_BACKTRACE=1 cargo run

# GStreamer debug output (useful for xdg desktop portal backend issues)
GST_DEBUG=3 cargo run -- --backend xdg-portal output.gif
```

### Using Nix
```sh
# Enter dev shell with all dependencies
nix develop

# Or use direnv for auto dev shell
direnv allow

# Build
nix build

# Run
nix run
```

## Testing Backends

### XDG Desktop Portal Backend

The portal backend requires:
- A running D-Bus session
- `xdg-desktop-portal` and a compositor-specific implementation
- PipeWire
- GStreamer with `pipewiresrc`, `x264enc`, `filesink` elements

Verify GStreamer elements are available:

```sh
gst-inspect-1.0 pipewiresrc
gst-inspect-1.0 x264enc
gst-inspect-1.0 filesink
```

### wlroots Backend

The wlr backend requires a wlroots-based compositor and:

```sh
which slurp wf-recorder ffmpeg
```

## Nix Flake Integration

### Overlay

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    wlgif.url = "github:doprz/wlgif";
  };

  outputs = { nixpkgs, wlgif, ... }: {
    nixosConfigurations.host = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [{
        nixpkgs.overlays = [ wlgif.overlays.default ];
        environment.systemPackages = [ pkgs.wlgif ];
      }];
    };
  };
}
```

### Direct Package

```nix
{
  inputs.wlgif.url = "github:doprz/wlgif";

  # In your configuration:
  environment.systemPackages = [ inputs.wlgif.packages.${system}.default ];
}
```

## NixOS Virtual Machines

NixOS VM definitions are provided for testing `wlgif` against different Wayland compositors in isolation.
`wlgif` is pre-installed and ready to use and test. 

### VM Configuration

- 4 CPU cores, 4GB RAM, 4GB disk (`wlgif-test-vm-qcow2`)
- PipeWire enabled
- Test user: `wlgif-dev` (empty password)
- SPICE support + `remote-viewer` (auto connects)
- `qemu-guest-agent` and `spice-vdagentd` services enabled

> [!WARNING]
> The `wlgif` source directory is auto-mounted to `/tmp/shared/` and may be writable by the VM's user

### Available VMs

| Command | Compositor |
|---------|------------|
| `nix run .#sway-vm` | Sway |
| `nix run .#gnome-vm` | Gnome (Wayland) |
| `nix run .#gnome-vm-spice` | Gnome (Wayland) with SPICE + remote-viewer |

Check `nix/vm.nix` for the entire list of available VMs.

## Debugging

### Portal Backend Issues

```sh
# Check portal is running
systemctl --user status xdg-desktop-portal

# Monitor D-Bus traffic
dbus-monitor --session "interface='org.freedesktop.portal.ScreenCast'"

# GStreamer element debugging
GST_DEBUG=3 wlgif --backend portal test.gif 2>&1 | head -100
```
## Wayland Protocol Notes

Hard-won knowledge from developing `wlgif`; read this before touching
`src/screenshot.rs` or the selection overlay.

### There is no standard API for "which output is the mouse on"

Wayland deliberately keeps global input state away from clients: a client
only receives `wl_pointer` events while the pointer is inside one of its
surfaces (`enter`/`motion`/`leave`). No request in the core or unstable
protocols queries the global pointer position (contrast X11's
`XQueryPointer`). `pointer-constraints` and `relative-pointer` can confine
or inject motion, not report it. Compositor-specific IPC (`niri msg`,
`swaymsg -t get_seats`, `hyprctl cursorpos`) works but ties the tool to one
compositor.

### Pure-Wayland pointer probe (layer-shell trick)

`Capture::pointer_output_index` in `src/screenshot.rs` detects the output
under the pointer with no compositor-specific IPC:

1. Bind `wl_compositor`, `wl_seat` (→ `wl_pointer` once capabilities report
   pointer) and `zwlr_layer_shell_v1`.
2. Map one fully transparent layer-shell surface per output: Overlay layer,
   full-output input region, all-zero ARGB8888 buffer (invisible).
3. The compositor sends `wl_pointer.enter` to the topmost surface with an
   input region under the pointer. `enter` is the *only* pointer event that
   names a surface, so whichever probe receives it reveals the output.
4. Destroy the probes immediately and continue.

Verified on niri (2026-12): the probe returned the monitor the mouse was
on. Caveats:

- The probes briefly own pointer input (Overlay is topmost). Keep the
  lifetime short (~100–250 ms) and tear down as soon as `enter` arrives.
- Compositors without `zwlr_layer_shell_v1` (e.g. GNOME/Mutter) return
  `None`; callers fall back to the compositor's window placement, then to
  output 0.

### layer-shell probe lifecycle pitfalls

The layer-shell protocol is strict about ordering; violations are fatal
protocol errors that poison the whole connection:

- `get_layer_surface` takes four arguments plus queue/data in current
  wayland-protocols-wlr: `(surface, output: Option<&WlOutput>, layer,
  namespace: String, …)` — the `namespace` string is easy to miss.
- Enums are typed, not integers: `Layer::Overlay`,
  `Anchor::empty()`, `KeyboardInteractivity::None`.
- **Never attach a buffer before acking the initial configure.** Sequence:
  `get_layer_surface` → configure requests → initial `commit()` *without*
  buffer → wait for `Configure { serial }` → `ack_configure(serial)` →
  attach buffer → `commit()`. Attaching early aborts with "must ack the
  initial configure before attaching buffer".
- Seat capabilities arrive as `WEnum<Capability>`; test the pointer bit by
  value (`cap.bits() & (1 << 1) != 0`) — generated constant names are
  codegen-dependent.
- Compare surfaces by `id()` (import `wayland_client::Proxy`); proxies are
  not `PartialEq`.

### screencopy coordinate spaces

- `zwlr_screencopy` region captures take **output-local logical**
  coordinates (per the protocol spec); `resolve_region` converts our global
  logical regions to local and rejects regions spanning outputs.
- Full-output captures deliver **physical** pixels; the compositor applies
  the scale factor (mixed-DPI setups make this visible: 489 logical → 734
  physical at 150%).

### Why screenshots crop snapshots instead of re-capturing

niri was observed returning region-capture content from the *wrong output*
(eDP wallpaper pixels inside an HDMI-scaled buffer) while the overlay window
was up. Rather than chase compositor quirks, `wlgif` captures each output's
snapshot while the GUI window sits elsewhere (before the window exists for
`-s`, at Tab switch for other outputs) and crops the *displayed* snapshot
for the shot. The crop is the exact inverse of the contain-fit display
transform (`fit_image_rect` / `snapshot_crop_rect`, covered by the
`snapshot_crop_inverts_display_fit` regression test), so selection and
result always agree on any scale/aspect layout, and the GUI window can never
appear in its own shot.
