# Fleetglass

Live thumbnail previews of running EVE Online clients on Linux, for
multiboxing: click to focus a client, drag to reposition, global
client-switching hotkeys, pins, snapping, saved layouts, a settings
dialog, and a tray icon.

Native Wayland rewrite in Rust, targeting the Umbriel compositor.
Based on PodSight (the original Python/GTK app). Window discovery over
Umbriel IPC, zero-copy frames via
`ext-image-copy-capture` attached directly to layer-shell surfaces
(`wp_viewporter` handles letterboxing), `wlr-layer-shell` overlays,
`umbriel_global_shortcuts_manager_v1` hotkeys, Umbriel's
`umbriel_capture_scale_v1` protocol for per-window capture resolution,
and a GTK4 settings helper. Config lives at
`~/.config/fleetglass/config.json`.

## Build, install, run

```bash
./install.sh                 # build + install to ~/.local (binaries,
                             # icon, .desktop launcher with Settings action)
./install.sh --autostart     # also launch Fleetglass at login
./install.sh --uninstall     # remove everything

cargo build --release
./target/release/fleetglass              # overlay
./target/release/fleetglass --settings   # settings dialog
cargo test --release                      # unit tests
```

Requires a Wayland session on Umbriel (or a compositor advertising the
same protocols) with EVE clients running as native Wayland windows.

## Nix

A `flake.nix` provides a package and a dev shell:

```bash
nix run .          # build and run the overlay
nix build          # build the package (binary + icon + .desktop)
nix develop        # dev shell with cargo, rustc, gtk4, libgbm, pkg-config
```

The dev shell sets `LIBRARY_PATH` so `src/gbm.rs`'s `#[link(name = "gbm")]`
finds libgbm; outside Nix, install the GTK4/libepoxy/libgbm development
packages for your distro first. Font rendering for thumbnail labels goes
through fontconfig (`fc-match`), so any fontconfig-visible DejaVu works -
no fonts need to be bundled.

## Layout

- `src/main.rs` - event loop, thumb lifecycle, settings, hotkeys
- `src/capture.rs` - ext-image-copy-capture sessions + buffer pool
  (dma-buf via GBM preferred, wl_shm fallback)
- `src/gbm.rs` - libgbm FFI for dma-buf allocation
- `src/thumb.rs` - per-client surfaces, chrome rendering, drag/snap
- `src/ipc.rs` - Umbriel IPC client (lib, shared with settings UI)
- `src/tray.rs` - StatusNotifier tray icon (ksni)
- `src/bin/fleetglass-settings.rs` - GTK4 settings dialog
- `protocols/` - vendored Wayland protocol XMLs, including Umbriel's
  capture-scale protocol
- `assets/` - icon artwork (`fleetglass.svg`, `fleetglass.png`)
- `install.sh` - user install: binaries to `~/.local/bin`, icon theme
  entries, `.desktop` launcher with a Settings action; `--autostart`
  and `--uninstall` flags

## Configuration

`~/.config/fleetglass/config.json` - thumbnail size (preset per output
resolution), refresh rate (1-30 fps), output picker, drag/snap/zoom
toggles, hotkey enable + modifiers + badges, active border color,
positions and pins. The settings dialog edits it live; the overlay
watches the file and applies changes without restart, including
output switches (full thumbnail respawn).

Saved layouts are character-agnostic: `thumbnail_positions` is an
ordered array of `[x, y]` spots and the Nth thumbnail to spawn claims
spot N, so the same layout applies no matter which clients are running.

The settings dialog's Display section also shows the active capture
backend. The overlay reports it in
`~/.config/fleetglass/capture-status.json` whenever capture buffers are
allocated: `dmabuf` (GPU, zero-copy) or `shm` (wl_shm fallback).
If a window's capture constraints change, Fleetglass reallocates its
buffers and resumes capture automatically. `PS_DEBUG=1` enables capture
diagnostics, including a note when a frame has been pending for five
seconds; a compositor may legitimately wait for the source to change.

Global hotkeys go through Umbriel's shortcut manager: approved chords
are stored in `~/.config/fleetglass/umbriel-shortcuts.json`, and the
`[global_shortcuts.fleetglass]` overrides in Umbriel's `config.toml`
track the chosen modifier set. The configured modifier combo plus h
(Ctrl+Alt+H by default) toggles all thumbnails hidden or visible.

## License

MIT - see [LICENSE](LICENSE).
