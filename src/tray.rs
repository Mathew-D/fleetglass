//! StatusNotifier tray icon (ksni / DBus), spawned on its own thread.
//! Menu actions that touch Wayland state go through a channel drained by
//! the main loop; Quit exits the process directly.

use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

/// Commands the tray menu can send to the overlay loop.
#[derive(Debug)]
pub enum TrayCmd {
    /// Show or hide every thumbnail (session-only, not persisted).
    ToggleVisibility,
    /// Persist current thumbnail positions to config.json.
    SaveLayout,
}

static ICON_PNG: &[u8] = include_bytes!("../assets/fleetglass.png");
static ICON: OnceLock<Vec<ksni::Icon>> = OnceLock::new();

/// Decode the bundled PNG once into ksni's ARGB32 pixmap format.
fn icon() -> Vec<ksni::Icon> {
    ICON
        .get_or_init(|| {
            let decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
            let mut reader = match decoder.read_info() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("[tray] icon decode failed: {e}");
                    return Vec::new();
                }
            };
            let mut buf = vec![0; reader.output_buffer_size()];
            let info = match reader.next_frame(&mut buf) {
                Ok(i) => i,
                Err(e) => {
                    eprintln!("[tray] icon frame failed: {e}");
                    return Vec::new();
                }
            };
            buf.truncate(info.buffer_size());
            let (w, h) = (info.width as usize, info.height as usize);
            // Normalize to RGBA8 then repack as ARGB (network byte order).
            let rgba: Vec<u8> = match info.color_type {
                png::ColorType::Rgba => buf,
                png::ColorType::Rgb => buf
                    .chunks_exact(3)
                    .flat_map(|c| [c[0], c[1], c[2], 255])
                    .collect(),
                png::ColorType::Grayscale => buf
                    .iter()
                    .flat_map(|&g| [g, g, g, 255])
                    .collect(),
                png::ColorType::GrayscaleAlpha => buf
                    .chunks_exact(2)
                    .flat_map(|c| [c[0], c[0], c[0], c[1]])
                    .collect(),
                png::ColorType::Indexed => {
                    eprintln!("[tray] unexpected indexed icon");
                    return Vec::new();
                }
            };
            let mut argb = Vec::with_capacity(w * h * 4);
            for px in rgba.chunks_exact(4) {
                argb.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
            }
            vec![ksni::Icon {
                width: info.width as i32,
                height: info.height as i32,
                data: argb,
            }]
        })
        .clone()
}

pub struct FleetglassTray {
    tx: Sender<TrayCmd>,
}

impl ksni::Tray for FleetglassTray {
    fn id(&self) -> String {
        "fleetglass".into()
    }

    fn title(&self) -> String {
        format!("Fleetglass {}", env!("CARGO_PKG_VERSION"))
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icon()
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let tx_vis = self.tx.clone();
        let tx_save = self.tx.clone();
        let exe = std::env::current_exe().unwrap_or_default();
        let settings_bin = exe.with_file_name("fleetglass-settings");
        vec![
            StandardItem {
                label: "Show/Hide Fleetglass".into(),
                activate: Box::new(move |_| {
                    let _ = tx_vis.send(TrayCmd::ToggleVisibility);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Save Layout".into(),
                activate: Box::new(move |_| {
                    let _ = tx_save.send(TrayCmd::SaveLayout);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Settings".into(),
                activate: Box::new(move |_| {
                    let _ = std::process::Command::new(&settings_bin).spawn();
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit Fleetglass".into(),
                activate: Box::new(|_| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Start the StatusNotifier service on a background thread. Returns the
/// Receiver the main loop drains for menu commands, or None if the
/// service failed to start (no DBus / no watcher — non-fatal).
pub fn spawn() -> Option<std::sync::mpsc::Receiver<TrayCmd>> {
    let (tx, rx) = std::sync::mpsc::channel::<TrayCmd>();
    let tray = FleetglassTray { tx };
    match tray.spawn() {
        Ok(_handle) => {
            eprintln!("[tray] status notifier registered");
            Some(rx)
        }
        Err(e) => {
            eprintln!("[tray] unavailable ({e}) — continuing without icon");
            None
        }
    }
}
