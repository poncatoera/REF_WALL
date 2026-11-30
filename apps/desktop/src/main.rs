//! Wall desktop shell (macOS, Windows). Opens a window with an OpenGL context,
//! hands input to `wall-app`, and draws with `wall-render`.
//!
//! Graphics: ANGLE (EGL + OpenGL ES 3.0 on Direct3D 11 / Metal) when
//! libEGL and libGLESv2 sit next to the executable, else desktop OpenGL 3.3
//! core. `WALL_GL=angle|gl` forces one. ANGLE runs the same GLSL ES 3.00 as
//! the web build.
//! Test hooks:
//! - `WALL_SCREENSHOT=path.png` renders a few frames, saves the window and exits.
//! - `WALL_CAMERA="x,y,zoom"` sets the start view.
//! - `WALL_BENCH=1` redraws continuously and prints fps (vsync off).
//! - `WALL_IMPORT="a.png;b.mp4"` imports files at start, as if dropped.
//! - `WALL_SCREENSHOT_FRAME=n` takes the screenshot at frame n (default 3).
//! - `WALL_EXPORT=board.png` also exports the whole board with the screenshot.
//! - `WALL_DEMO=n` opens a generated demo board with n notes instead of a library.
//! - `WALL_BOARD=<id>` opens that board of the library at start.
//! - `WALL_GPU_DECODE=1` decodes videos on the GPU (same as the
//!   `"gpu_video_decode": true` setting; off by default).
//!
//! Usage: `wall [path/to/Library.wall]`. Without a path it opens (or creates)
//! `Wall/Library.wall` in the home folder. Boards save automatically.

// Release builds on Windows have no console window; see console.rs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod backup;
mod console;
mod collect;
mod lock;
mod video;

use std::num::NonZeroU32;
use std::time::Instant;

use glutin::config::{Config, ConfigTemplateBuilder, GlConfig};
use glutin::context::{ContextApi, ContextAttributesBuilder, GlProfile, NotCurrentGlContext, PossiblyCurrentContext, Version};
use glutin::display::{GetGlDisplay, GlDisplay};
use glutin::surface::{GlSurface, Surface, SwapInterval, WindowSurface};
use glutin_winit::{DisplayBuilder, GlWindow};
use raw_window_handle::HasWindowHandle;
use wall_app::{App, Button, Key, Mods, Wheel};
use wall_render::{GlslTarget, Renderer};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::keyboard::{Key as WKey, ModifiersState, NamedKey};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowAttributes, WindowId};

struct Gfx {
    window: Window,
    surface: Surface<WindowSurface>,
    context: PossiblyCurrentContext,
    renderer: Renderer,
}

struct Shell {
    app: App,
    gfx: Option<Gfx>,
    frames: u32,
    fps_clock: Instant,
    /// Time spent this fps period in video upkeep, posters and drawing (WALL_BENCH).
    spent: [f32; 3],
    /// Longest time between two frames this period, and when the last one was.
    worst_gap: f32,
    last_frame: Option<Instant>,
    screenshot: Option<String>,
    bench: bool,
    mods: ModifiersState,
    cursor: [f32; 2],
    videos: video::Videos,
    /// Frame WALL_SCREENSHOT is taken at (WALL_SCREENSHOT_FRAME, default 3).
    screenshot_frame: u32,
    /// Video preview frames for the library drawer, decoded off the UI thread.
    posters: LibraryPosters,
    /// Window title: the library's name.
    title: String,
    /// An old-Wall import running in the background.
    old_import: Option<std::sync::mpsc::Receiver<Result<wall_import::old_wall::Report, String>>>,
    backups: backup::Backups,
    /// Keeps the library and its cloud copy the same, when it has one.
    cloud: Option<Cloud>,
    /// The library [`Self::cloud`] was last tried for.
    cloud_for: Option<std::path::PathBuf>,
    /// Answers from the share card's requests, running in the background.
    cloud_asks: Vec<std::sync::mpsc::Receiver<wall_app::CloudAnswer>>,
    /// The pictures of the drop in progress (one undo step).
    batch: Option<ImportBatch>,
    /// Files that couldn't be added, to be said once for the whole drop.
    failed: Vec<String>,
    /// Light mode and grid as last saved to settings.
    saved_look: (bool, bool),
    /// Tool rail place and left panel, as last saved.
    saved_ui: String,
    /// `App::seen_stamp` as last saved.
    saved_seen: u64,
    /// Pictures and videos sent from the browser extension.
    collector: Option<collect::Collector>,
}

/// (hash, RGBA frame and its size, or None if ffmpeg couldn't read it).
type PosterResult = (wall_app::ContentHash, Option<(Vec<u8>, u32, u32)>);

/// Grabs one frame per video the library drawer asks for, on worker threads.
struct LibraryPosters {
    tx: std::sync::mpsc::Sender<PosterResult>,
    rx: std::sync::mpsc::Receiver<PosterResult>,
}

impl Default for LibraryPosters {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self { tx, rx }
    }
}

impl LibraryPosters {
    /// Starts decodes for frames the drawer wants and hands back finished ones.
    fn pump(&self, app: &mut App) {
        for (hash, path, w, h, at) in app.library_posters_wanted() {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let frame = video::poster(&path, w, h, at).map(|px| (px, w, h));
                let _ = tx.send((hash, frame));
            });
        }
        while let Ok((hash, frame)) = self.rx.try_recv() {
            app.set_library_poster(hash, frame);
        }
    }
}

impl Shell {
    fn mods(&self) -> Mods {
        Mods { shift: self.mods.shift_key(), command: self.mods.control_key() || self.mods.super_key(), alt: self.mods.alt_key() }
    }
}

fn button(b: MouseButton) -> Option<Button> {
    match b {
        MouseButton::Left => Some(Button::Primary),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Right => Some(Button::Secondary),
        _ => None,
    }
}

/// Ctrl/Cmd+V: an image on the clipboard is imported like a dropped file;
/// text is typed into the note being edited, or becomes a new note.
fn paste(app: &mut App) {
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wall: clipboard unavailable: {e}");
            return;
        }
    };
    if !app.is_editing() {
        if let Ok(img) = clipboard.get_image() {
            let (w, h) = (img.width as u32, img.height as u32);
            let mut png = Vec::new();
            let encoded = image::RgbaImage::from_raw(w, h, img.bytes.into_owned())
                .ok_or_else(|| "clipboard image has the wrong size".to_owned())
                .and_then(|rgba| {
                    rgba.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| e.to_string())
                })
                .and_then(|()| app.import_image_bytes(&png, Some("Pasted image"), now_ms()).map_err(|e| e.to_string()));
            if let Err(e) = encoded {
                eprintln!("wall: could not paste image: {e}");
            }
            return;
        }
    }
    if let Ok(text) = clipboard.get_text() {
        app.paste_text(&text);
    }
}

/// Copies the selection to the clipboard; `cut` then deletes it.
fn copy(app: &mut App, cut: bool) {
    let Some(text) = app.copy_selection() else { return };
    match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
        Ok(()) if cut => app.key(Key::Delete),
        Ok(()) => {}
        Err(e) => eprintln!("wall: could not copy: {e}"),
    }
}

/// Imports a picture or video file, as if it was dropped on the window.
/// Returns the new picture's item (videos arrive later, once converted).
fn import_file(app: &mut App, videos: &mut video::Videos, path: std::path::PathBuf, failed: &mut Vec<String>) -> Option<uuid::Uuid> {
    if video::is_video(&path) {
        videos.import(path);
        return None;
    }
    let name = path.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let result = std::fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| app.import_image_bytes(&bytes, name.as_deref(), now_ms()).map_err(|e| e.to_string()));
    // Kinds Wall doesn't keep itself come in as a still PNG.
    let result = result.or_else(|e| {
        let png = video::to_png(&path).ok_or(e)?;
        app.import_image_bytes(&png, name.as_deref(), now_ms()).map_err(|e| e.to_string())
    });
    match result {
        Ok(id) => Some(id),
        Err(e) => {
            eprintln!("wall: could not import {}: {e}", path.display());
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
            let why = match ext.as_str() {
                "heic" | "heif" => "HEIC photos aren't supported; save it as JPG first".to_owned(),
                _ => e,
            };
            failed.push(format!("{}: {why}", name.unwrap_or_else(|| path.display().to_string())));
            None
        }
    }
}

/// Pictures imported together: one undo step, laid out in a grid.
struct ImportBatch {
    undo_from: usize,
    ids: Vec<uuid::Uuid>,
    at: Instant,
    /// Where the first picture landed; the grid stays centred there.
    centre: Option<(f64, f64)>,
}

/// Files dropped within this long of each other are one batch (the window
/// gets one event per dropped file).
const BATCH_MS: u128 = 1500;

/// Imports files as one batch with any batch still open: one undo step,
/// the pictures in rows from where the first one landed, all selected.
fn import_files(app: &mut App, videos: &mut video::Videos, batch: &mut Option<ImportBatch>, paths: Vec<std::path::PathBuf>, failed: &mut Vec<String>) {
    let open = batch.take().filter(|b| b.at.elapsed().as_millis() < BATCH_MS && app.doc.undo_depth() >= b.undo_from);
    let mut b = open.unwrap_or_else(|| ImportBatch { undo_from: app.doc.undo_depth(), ids: Vec::new(), at: Instant::now(), centre: None });
    for path in paths {
        if let Some(id) = import_file(app, videos, path, failed) {
            b.ids.push(id);
        }
    }
    b.centre = app.arrange_imported(&b.ids, b.undo_from, b.centre);
    b.at = Instant::now();
    *batch = Some(b);
}


/// File > Import: the system's file picker.
#[cfg(any(windows, target_os = "macos"))]
fn pick_files() -> Vec<std::path::PathBuf> {
    rfd::FileDialog::new()
        .set_title("Import into Wall")
        .add_filter("Pictures and videos", &["jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff", "avif", "mp4", "mov", "webm", "m4v", "mkv", "avi"])
        .pick_files()
        .unwrap_or_default()
}

/// No file picker on Linux yet: WALL_IMPORT or drag and drop.
#[cfg(not(any(windows, target_os = "macos")))]
fn pick_files() -> Vec<std::path::PathBuf> {
    eprintln!("wall: no file picker on this system; drop files on the window instead");
    Vec::new()
}

/// File > Open library / New library: the system's folder picker. A new
/// library is a folder whose name ends in `.wall`.
#[cfg(any(windows, target_os = "macos"))]
fn pick_library(new: bool) -> Option<std::path::PathBuf> {
    if new {
        let path = rfd::FileDialog::new().set_title("New Wall library").set_file_name("References.wall").save_file()?;
        Some(if path.extension().is_some_and(|e| e == "wall") { path } else { path.with_extension("wall") })
    } else {
        let path = rfd::FileDialog::new().set_title("Open a Wall library (a folder ending in .wall)").pick_folder()?;
        if path.join("wall.json").is_file() {
            Some(path)
        } else {
            show_error(&format!("{} is not a Wall library: it has no wall.json.", path.display()));
            None
        }
    }
}

/// File > Back up to folder: an empty folder, or an earlier backup of this
/// library. Somewhere else than the library's own drive is best.
#[cfg(any(windows, target_os = "macos"))]
fn pick_backup_folder(_root: &std::path::Path) -> Option<std::path::PathBuf> {
    rfd::FileDialog::new().set_title("Back up the library to… (an empty folder, ideally on another drive or a synced folder)").pick_folder()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_backup_folder(_root: &std::path::Path) -> Option<std::path::PathBuf> {
    std::env::var_os("WALL_PICK_BACKUP").map(Into::into)
}

/// File > Export library as .zip: where to save it.
#[cfg(any(windows, target_os = "macos"))]
fn pick_zip(name: &str) -> Option<std::path::PathBuf> {
    let p = rfd::FileDialog::new().set_title("Export the library as one .zip file").set_file_name(name).add_filter("Zip file", &["zip"]).save_file()?;
    Some(if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) { p } else { p.with_extension("zip") })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_zip(_name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("WALL_EXPORT_LIBRARY").map(Into::into)
}

/// File > Download all pictures and videos: where to save the .zip.
#[cfg(any(windows, target_os = "macos"))]
fn pick_media_zip(name: &str, count: usize) -> Option<std::path::PathBuf> {
    let title = format!("Save {count} pictures and videos as one .zip file");
    let p = rfd::FileDialog::new().set_title(title.as_str()).set_file_name(name).add_filter("Zip file", &["zip"]).save_file()?;
    Some(if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) { p } else { p.with_extension("zip") })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_media_zip(_name: &str, _count: usize) -> Option<std::path::PathBuf> {
    std::env::var_os("WALL_DOWNLOAD_MEDIA").map(Into::into)
}

/// File > Import old Wall library: the old library's folder (with library.json).
#[cfg(any(windows, target_os = "macos"))]
fn pick_old_wall() -> Option<std::path::PathBuf> {
    let path = rfd::FileDialog::new().set_title("Import an old Wall library (the folder with library.json)").pick_folder()?;
    if path.join("library.json").is_file() {
        Some(path)
    } else {
        show_error(&format!("{} has no library.json, so it isn't an old Wall library.", path.display()));
        None
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_old_wall() -> Option<std::path::PathBuf> {
    std::env::var_os("WALL_PICK_OLD").map(Into::into)
}

#[cfg(any(windows, target_os = "macos"))]
fn show_info(text: &str) {
    println!("wall: {text}");
    rfd::MessageDialog::new().set_title("Wall").set_description(text).set_level(rfd::MessageLevel::Info).show();
}

#[cfg(not(any(windows, target_os = "macos")))]
fn show_info(text: &str) {
    println!("wall: {text}");
}

/// No folder picker on Linux yet: WALL_PICK_LIBRARY names the folder (tests).
#[cfg(not(any(windows, target_os = "macos")))]
fn pick_library(_new: bool) -> Option<std::path::PathBuf> {
    std::env::var_os("WALL_PICK_LIBRARY").map(Into::into)
}

/// File > Export board as picture / PDF: where to save it.
#[cfg(any(windows, target_os = "macos"))]
fn pick_export(name: &str) -> Option<std::path::PathBuf> {
    let d = rfd::FileDialog::new().set_file_name(name);
    let d = if name.ends_with(".pdf") { d.set_title("Export board as PDF").add_filter("PDF document", &["pdf"]) } else { d.set_title("Export board as picture").add_filter("PNG picture", &["png"]) };
    d.save_file()
}

/// No save dialog on Linux yet: WALL_EXPORT / WALL_EXPORT_PDF name the file (tests).
#[cfg(not(any(windows, target_os = "macos")))]
fn pick_export(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(if name.ends_with(".pdf") { "WALL_EXPORT_PDF" } else { "WALL_EXPORT" }).map(Into::into)
}

fn export_pdf(app: &mut App, renderer: &mut Renderer, path: &std::path::Path) {
    let result = app.export_pdf(renderer, EXPORT_MAX).map_err(|e| e.to_string()).and_then(|pdf| std::fs::write(path, &pdf).map(|_| pdf.len()).map_err(|e| e.to_string()));
    match result {
        Ok(n) => println!("wall: exported {} ({} KB)", path.display(), n / 1024),
        Err(e) => show_error(&format!("Could not export the board: {e}")),
    }
}

/// Longest side of an exported board picture, in pixels.
const EXPORT_MAX: u32 = 8192;

fn export_png(app: &mut App, renderer: &mut Renderer, path: &std::path::Path) {
    let result = app.export_board(renderer, EXPORT_MAX).map_err(|e| e.to_string()).and_then(|(rgba, [w, h])| {
        let img = image::RgbaImage::from_raw(w, h, rgba).ok_or("bad picture size")?;
        img.save(path).map_err(|e| e.to_string())?;
        Ok((w, h))
    });
    match result {
        Ok((w, h)) => println!("wall: exported {} ({w}×{h})", path.display()),
        Err(e) => show_error(&format!("Could not export the board: {e}")),
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn show_error(text: &str) {
    eprintln!("wall: {text}");
    rfd::MessageDialog::new().set_title("Wall").set_description(text).set_level(rfd::MessageLevel::Warning).show();
}

#[cfg(not(any(windows, target_os = "macos")))]
fn show_error(text: &str) {
    eprintln!("wall: {text}");
}

/// Opens (or creates) a library for the desktop and remembers it as the
/// one to open next time.
fn open_library(path: &std::path::Path) -> Result<App, Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    println!("wall: library {}", path.display());
    // Locked before reading, so another Wall can't save it in between.
    let lock = lock::take(path)?;
    let mut app = App::open_library(path, &device_name(), now_ms())?;
    lock::keep(lock);
    app.desktop = true;
    app.set_utc_offset(local_offset_min());
    // Which comments were seen here (new ones get red dots).
    app.set_seen_setting(settings::get_str("seen").as_deref(), now_ms());
    settings::remember_library(path);
    Ok(app)
}

fn window_title(library: &std::path::Path) -> String {
    let name = library.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if name.is_empty() { "Wall".into() } else { format!("{name} — Wall") }
}

/// Small per-user settings: the last library opened. Kept in
/// `%APPDATA%\Wall\settings.json`, `~/Library/Application Support/Wall`
/// or `~/.config/wall`; `WALL_SETTINGS` overrides the file (tests).
mod settings {
    use std::path::{Path, PathBuf};

    fn file() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("WALL_SETTINGS") {
            return Some(p.into());
        }
        let dir = if cfg!(windows) {
            PathBuf::from(std::env::var_os("APPDATA")?).join("Wall")
        } else if cfg!(target_os = "macos") {
            PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/Wall")
        } else {
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?.join("wall")
        };
        Some(dir.join("settings.json"))
    }

    fn read() -> serde_json::Map<String, serde_json::Value> {
        file()
            .and_then(|f| std::fs::read(f).ok())
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    /// Decode videos on the GPU (`"gpu_video_decode": true`, or
    /// `WALL_GPU_DECODE=1`). Off by default: it frees most of the CPU while
    /// many videos play but ffmpeg then keeps GPU frame pools, about 4x the
    /// memory (16 1080p clips: 7.0 -> 2.6 cores, 0.7 -> 3.3 GB).
    pub fn gpu_video_decode() -> bool {
        match std::env::var("WALL_GPU_DECODE").ok().as_deref() {
            Some("1" | "true" | "on") => true,
            Some("0" | "false" | "off") => false,
            _ => read().get("gpu_video_decode").and_then(serde_json::Value::as_bool).unwrap_or(false),
        }
    }

    /// The library opened last, if it still exists.
    pub fn last_library() -> Option<PathBuf> {
        let p = PathBuf::from(read().get("last_library")?.as_str()?);
        p.join("wall.json").is_file().then_some(p)
    }

    pub fn get_bool(key: &str) -> Option<bool> {
        read().get(key).and_then(|v| v.as_bool())
    }

    pub fn get_str(key: &str) -> Option<String> {
        read().get(key).and_then(|v| v.as_str()).map(str::to_owned)
    }

    pub fn set_str(key: &str, val: &str) {
        save(key, val.into());
    }

    pub fn set_bool(key: &str, val: bool) {
        save(key, val.into());
    }

    pub fn remember_library(path: &Path) {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        // canonicalize gives \\?\C:\… on Windows; keep the plain form.
        let abs = abs.to_string_lossy().trim_start_matches(r"\\?\").to_owned();
        save("last_library", abs.into());
    }

    /// Sets one key, keeping the others.
    fn save(key: &str, val: serde_json::Value) {
        let Some(f) = file() else { return };
        let mut s = read();
        s.insert(key.into(), val);
        let write = || -> std::io::Result<()> {
            if let Some(d) = f.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&f, serde_json::to_vec_pretty(&s).unwrap_or_default())
        };
        if let Err(e) = write() {
            eprintln!("wall: could not save settings {}: {e}", f.display());
        }
    }
}

/// Minutes to add to UTC for local time, for the dates Wall shows.
#[cfg(windows)]
fn local_offset_min() -> i32 {
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: [u16; 8],
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: [u16; 8],
        daylight_bias: i32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTimeZoneInformation(tz: *mut TimeZoneInformation) -> u32;
    }
    // SAFETY: a plain struct of numbers that the call fills in.
    let mut tz: TimeZoneInformation = unsafe { std::mem::zeroed() };
    let kind = unsafe { GetTimeZoneInformation(&mut tz) };
    // UTC = local + bias; 1 is standard time, 2 daylight saving time.
    let bias = tz.bias + match kind {
        1 => tz.standard_bias,
        2 => tz.daylight_bias,
        _ => 0,
    };
    -bias
}

#[cfg(not(windows))]
fn local_offset_min() -> i32 {
    // `date +%z` prints "+0800".
    let out = std::process::Command::new("date").arg("+%z").output().ok();
    let s = out.and_then(|o| String::from_utf8(o.stdout).ok()).unwrap_or_default();
    let s = s.trim();
    let (sign, digits) = match s.strip_prefix('-') {
        Some(d) => (-1, d),
        None => (1, s.trim_start_matches('+')),
    };
    if digits.len() != 4 {
        return 0;
    }
    let h: i32 = digits[..2].parse().unwrap_or(0);
    let m: i32 = digits[2..].parse().unwrap_or(0);
    sign * (h * 60 + m)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn default_library() -> std::path::PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_else(|| ".".into());
    std::path::PathBuf::from(home).join("Wall").join("Library.wall")
}

fn device_name() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "desktop".into())
}

/// Does what the share card asked, with this library's owner key.
fn cloud_ask(root: Option<&std::path::Path>, ask: wall_app::CloudAsk) -> wall_app::CloudAnswer {
    use wall_app::{CloudAnswer, CloudAsk};
    let account = root
        .and_then(|r| wall_format::Library::open(r).ok())
        .and_then(|lib| Some(wall_cloud::Accounts::load(&wall_cloud::settings_dir()?).find(&lib)?))
        .filter(|a| !a.server.is_empty());
    let Some(account) = account else { return CloudAnswer::NotConnected };
    let client = match wall_cloud::Client::new(account) {
        Ok(c) => c,
        Err(e) => return CloudAnswer::Failed(e.to_string()),
    };
    let r = match ask {
        CloudAsk::Links => client.links().map(|links| {
            let me = client.me().ok();
            CloudAnswer::Links {
                links: links.into_iter().map(|k| wall_app::ShareLink { id: k.id, edit: k.role == "edit", board: k.board, label: k.label, person: k.person, expires_ms: k.expires }).collect(),
                used: me.as_ref().and_then(|m| m.media_bytes),
                max: me.as_ref().and_then(|m| m.max_media_bytes),
            }
        }),
        CloudAsk::Make { board, edit, label, person, days } => client.make_link(board, edit, &label, &person, days).map_err(|e| match e {
            wall_cloud::CloudError::Missing => wall_cloud::CloudError::Other("this board isn't in the cloud yet; try again in a moment".into()),
            e => e,
        }).and_then(|k| {
            let secret = k.secret.ok_or_else(|| wall_cloud::CloudError::Other("the server gave no link".into()))?;
            Ok(CloudAnswer::Made { url: client.link_address(&secret), edit })
        }),
        CloudAsk::Revoke(id) => client.revoke_link(id).map(|_| CloudAnswer::Revoked(id)),
    };
    r.unwrap_or_else(|e| CloudAnswer::Failed(e.to_string()))
}

/// Cloud sync of the open library (see `wall_cloud`).
struct Cloud {
    worker: wall_cloud::Worker,
    stamp: u64,
    root: std::path::PathBuf,
    /// Who else is on the board, and changes as they happen.
    live: Option<wall_cloud::live::Live>,
    live_board: Option<uuid::Uuid>,
    live_cursor: Option<[f32; 2]>,
    /// What we last told it about following and leading.
    live_view: Option<[f32; 4]>,
    live_follow: Option<String>,
    live_spot: bool,
}

/// How often the window looks for news while others are on the board
/// (their pointers move smoothly).
const LIVE_LOOK: std::time::Duration = std::time::Duration::from_millis(33);

/// How often the window looks whether the cloud brought something.
const CLOUD_LOOK: std::time::Duration = std::time::Duration::from_millis(300);

impl Cloud {
    /// Starts syncing if this library is connected.
    fn start(app: &mut App) -> Option<Self> {
        let root = app.library_root()?.to_owned();
        let dir = wall_cloud::settings_dir()?;
        let lib = wall_format::Library::open(&root).ok()?;
        let account = wall_cloud::Accounts::load(&dir).find(&lib)?;
        let name = account.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "Owner".into());
        let live = wall_cloud::live::Live::start(&account.server, &account.key, &name, account.color);
        app.set_my_name(Some(name));
        app.set_my_color(account.color);
        match wall_cloud::Worker::start(&root, account, &dir, app.sync_boards()?) {
            Ok(worker) => Some(Cloud { worker, stamp: app.sync_stamp(), root, live: Some(live), live_board: None, live_cursor: None, live_view: None, live_follow: None, live_spot: false }),
            Err(e) => {
                eprintln!("wall: cloud: {e}");
                None
            }
        }
    }

    fn pump(&mut self, app: &mut App, window_title: &str, window: &Window) {
        use wall_cloud::{Event, Status};
        self.live_tick(app);
        if app.busy_editing() {
            return; // merged when the drag or typing is over
        }
        while let Some(e) = self.worker.try_event() {
            match e {
                Event::Incoming(x) => {
                    let Some(kept) = app.sync_apply(&x.0, &x.1) else { return };
                    if let Err(e) = app.save_if_dirty() {
                        eprintln!("wall: could not save: {e}");
                    }
                    self.stamp = app.sync_stamp();
                    self.worker.applied(kept, app.sync_boards().unwrap_or_default());
                }
                Event::Media(s) => app.sync_media_arrived(*s),
                Event::Status(s) => {
                    let note = match &s {
                        Status::UpToDate => "",
                        Status::Working => "  —  syncing…",
                        Status::Offline(_) => "  —  cloud: offline, trying again",
                        Status::Full => "  —  cloud: full, new files stay on this computer",
                        Status::Stopped(_) => "  —  cloud: stopped, the key or link doesn't work",
                    };
                    if let Status::Offline(e) | Status::Stopped(e) = &s {
                        eprintln!("wall: cloud: {e}");
                    }
                    window.set_title(&format!("{window_title}{note}"));
                }
            }
        }
        let stamp = app.sync_stamp();
        if stamp != self.stamp {
            if let Some(b) = app.sync_boards() {
                self.stamp = stamp;
                self.worker.boards(b);
            }
        }
    }
}

impl Cloud {
    /// Tells the others which board and where the pointer is, and shows who
    /// else is here.
    fn live_tick(&mut self, app: &mut App) {
        use wall_cloud::live::LiveEvent;
        let Some(live) = &self.live else { return };
        let board = app.board_id();
        if self.live_board != Some(board) {
            live.board(board);
            self.live_board = Some(board);
            self.live_cursor = None;
        }
        let at = app.pointer_on_board();
        // Less than a pixel on screen isn't worth a message.
        let moved = match (at, self.live_cursor) {
            (Some(a), Some(b)) => (a[0] - b[0]).abs().max((a[1] - b[1]).abs()) * app.camera.zoom >= 1.0,
            (a, b) => a.is_some() != b.is_some(),
        };
        if moved {
            live.cursor(at);
            self.live_cursor = at;
        }
        // Following and leading.
        let follow = app.follow_target();
        if follow != self.live_follow {
            live.follow(follow.clone());
            self.live_follow = follow;
        }
        if app.spotlight_on() != self.live_spot {
            self.live_spot = app.spotlight_on();
            live.spot(self.live_spot);
        }
        let view = app.shared_view();
        if wall_app::together::view_moved(view, self.live_view, app.camera.zoom) {
            live.view(view);
            self.live_view = view;
        }
        let mut stop = false;
        while let Some(e) = live.try_event() {
            match e {
                LiveEvent::Peers(p) => app.set_peers(p.into_iter().map(|p| wall_app::Peer { id: p.id, name: p.name, at: p.at, color: p.color, view: p.view, follow: p.follow, spot: p.spot }).collect()),
                LiveEvent::Me(id) => app.set_live_id(Some(id)),
                LiveEvent::Goto { id, board } => app.peer_went(&id, board),
                LiveEvent::Changed => self.worker.poke(),
                LiveEvent::Stopped(why) => {
                    eprintln!("wall: live: {why}");
                    stop = true;
                }
            }
        }
        if stop {
            app.set_peers(Vec::new());
            app.set_live_id(None);
            app.set_my_name(None);
            self.live = None;
        }
    }
}

/// Keeps the name (or colour) others see in `cloud.json`, with the library's account.
fn save_me(root: &std::path::Path, change: impl FnOnce(&mut wall_cloud::Account)) -> Result<(), String> {
    let dir = wall_cloud::settings_dir().ok_or("no settings folder")?;
    let lib = wall_format::Library::open(root).map_err(|e| e.to_string())?;
    let mut all = wall_cloud::Accounts::load(&dir);
    let a = all.libraries.get_mut(&lib.manifest().id).ok_or("this library isn't connected")?;
    change(a);
    all.save(&dir).map_err(|e| e.to_string())
}

/// Saves the open board and opens another library in its place.
fn switch_library(app: &mut App, videos: &mut video::Videos, posters: &mut LibraryPosters, window: &Window, path: &std::path::Path) {
    match open_library(path) {
        Ok(new) => {
            if let Err(e) = app.save_if_dirty() {
                eprintln!("wall: could not save: {e}");
            }
            *app = new;
            *videos = video::Videos::default();
            *posters = LibraryPosters::default();
            let size = window.inner_size();
            app.resize([size.width as f32, size.height as f32]);
            window.set_title(&window_title(path));
            window.request_redraw();
        }
        Err(e) => show_error(&format!("Could not open {}: {e}", path.display())),
    }
}

/// Pictures and videos directly inside a folder, by name.
fn media_in(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    const EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff", "avif", "mp4", "mov", "webm", "m4v", "mkv", "avi"];
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    files.retain(|p: &std::path::PathBuf| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTS.contains(&e.to_ascii_lowercase().as_str())));
    files.sort();
    files
}

impl ApplicationHandler for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        match create_gfx(event_loop, &self.title) {
            Ok(gfx) => {
                let gl = gfx.renderer.gl();
                use glow::HasContext;
                let version = unsafe { gl.get_parameter_string(glow::VERSION) };
                let gpu = unsafe { gl.get_parameter_string(glow::RENDERER) };
                // Desktop GL reports "3.3.0 ...", GLES (ANGLE) "OpenGL ES 3.0.0 ...".
                let api = if version.starts_with("OpenGL") { "" } else { "OpenGL " };
                println!("wall: {api}{version} on {gpu}; {} items", self.app.item_count());
                if video::gpu_decode() {
                    println!("wall: videos decode on the GPU (gpu_video_decode)");
                }
                if self.bench {
                    let _ = gfx.surface.set_swap_interval(&gfx.context, SwapInterval::DontWait);
                }
                gfx.window.request_redraw();
                let size = gfx.window.inner_size();
                self.app.resize([size.width as f32, size.height as f32]);
                self.gfx = Some(gfx);
                // WALL_IMPORT="a.png;b.mp4" imports files at start, like a drop (for tests).
                let paths = std::env::var("WALL_IMPORT").unwrap_or_default().split(';').filter(|p| !p.is_empty()).map(std::path::PathBuf::from).collect();
                import_files(&mut self.app, &mut self.videos, &mut self.batch, paths, &mut self.failed);
            }
            Err(e) => {
                eprintln!("wall: could not start graphics: {e}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.app.set_time(now_ms());
        let mods = self.mods();
        let Some(gfx) = self.gfx.as_mut() else { return };
        let size = gfx.window.inner_size();
        match event {
            WindowEvent::CloseRequested => {
                if let Err(e) = self.app.save_if_dirty() {
                    eprintln!("wall: could not save: {e}");
                }
                self.backups.on_close(self.app.library_root());
                event_loop.exit();
            }
            WindowEvent::Resized(s) => {
                if let (Some(w), Some(h)) = (NonZeroU32::new(s.width), NonZeroU32::new(s.height)) {
                    gfx.surface.resize(&gfx.context, w, h);
                }
                self.app.resize([s.width as f32, s.height as f32]);
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::MouseInput { state, button: b, .. } => {
                if let Some(b) = button(b) {
                    let pos = self.cursor;
                    match state {
                        ElementState::Pressed => self.app.pointer_down(b, pos, mods),
                        ElementState::Released => self.app.pointer_up(b, pos),
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = [position.x as f32, position.y as f32];
                self.app.pointer_move(self.cursor);
            }
            WindowEvent::CursorLeft { .. } => self.app.pointer_left(),
            WindowEvent::MouseWheel { delta, .. } => {
                let w = match delta {
                    MouseScrollDelta::LineDelta(_, y) => Wheel::Lines(y),
                    MouseScrollDelta::PixelDelta(p) => Wheel::Pixels(p.y as f32),
                };
                self.app.wheel(w);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let m = mods;
                let pressed = event.state == ElementState::Pressed;
                let editing = self.app.is_editing();
                let key = match event.logical_key.as_ref() {
                    WKey::Named(NamedKey::Space) if !editing => Some(Key::Space { pressed }),
                    _ if !pressed => None,
                    WKey::Named(NamedKey::Delete) => Some(Key::Delete),
                    WKey::Named(NamedKey::Backspace) => Some(Key::Backspace),
                    WKey::Named(NamedKey::Enter) => Some(Key::Enter),
                    WKey::Named(NamedKey::Escape) => Some(Key::Escape),
                    WKey::Named(NamedKey::ArrowLeft) => Some(Key::Left),
                    WKey::Named(NamedKey::ArrowRight | NamedKey::PageDown) => Some(Key::Right),
                    WKey::Named(NamedKey::PageUp) => Some(Key::Left),
                    WKey::Named(NamedKey::Home) => Some(Key::Home),
                    WKey::Named(NamedKey::End) => Some(Key::End),
                    WKey::Character(c) if m.command && c.eq_ignore_ascii_case("z") => Some(if m.shift { Key::Redo } else { Key::Undo }),
                    WKey::Character(c) if m.command && c.eq_ignore_ascii_case("y") => Some(Key::Redo),
                    WKey::Character(c) if m.command && c.eq_ignore_ascii_case("a") => Some(Key::SelectAll),
                    WKey::Character(c) if m.command && c.eq_ignore_ascii_case("d") => Some(Key::Duplicate),
                    WKey::Character(c) if m.command && c.eq_ignore_ascii_case("f") => Some(Key::Find),
                    WKey::Character(c) if m.command && c.eq_ignore_ascii_case("s") => {
                        self.app.run_command(wall_app::menu::Command::BackUpNow);
                        gfx.window.request_redraw();
                        None
                    }
                    WKey::Character("]") if m.command => Some(Key::BringToFront),
                    WKey::Character("[") if m.command => Some(Key::SendToBack),
                    WKey::Character(c) if m.command && !editing && (c.eq_ignore_ascii_case("c") || c.eq_ignore_ascii_case("x")) => {
                        copy(&mut self.app, c.eq_ignore_ascii_case("x"));
                        None
                    }
                    WKey::Character(c) if m.command && c.eq_ignore_ascii_case("v") => {
                        paste(&mut self.app);
                        None
                    }
                    _ => None,
                };
                if let Some(k) = key {
                    self.app.key(k);
                } else if pressed && editing && !m.command {
                    if let Some(text) = event.text.as_deref() {
                        self.app.text_input(text);
                    }
                } else if pressed && !m.command {
                    let mut chars = event.text.as_deref().unwrap_or("").chars();
                    if let (Some(c), None) = (chars.next(), chars.next()) {
                        self.app.key(Key::Char(c));
                    }
                }
            }
            WindowEvent::DroppedFile(path) => {
                if path.join("wall.json").is_file() {
                    // A library folder: open it.
                    switch_library(&mut self.app, &mut self.videos, &mut self.posters, &gfx.window, &path);
                } else if path.is_dir() {
                    // Any other folder: import the pictures and videos in it.
                    let files = media_in(&path);
                    if files.is_empty() {
                        self.failed.push(format!("{}: no pictures or videos in this folder", path.display()));
                    }
                    import_files(&mut self.app, &mut self.videos, &mut self.batch, files, &mut self.failed);
                } else {
                    import_files(&mut self.app, &mut self.videos, &mut self.batch, vec![path], &mut self.failed);
                }
            }
            WindowEvent::RedrawRequested => {
                for cmd in self.app.take_shell_commands() {
                    match cmd {
                        wall_app::ShellCommand::Copy { cut } => copy(&mut self.app, cut),
                        wall_app::ShellCommand::Paste => paste(&mut self.app),
                        wall_app::ShellCommand::OpenUrl(url) => open_url(&url),
                        wall_app::ShellCommand::CopyText(text) => {
                            if let Err(e) = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
                                eprintln!("wall: could not copy: {e}");
                            }
                        }
                        wall_app::ShellCommand::Import => {
                            let paths = pick_files();
                            self.batch = None;
                            import_files(&mut self.app, &mut self.videos, &mut self.batch, paths, &mut self.failed);
                        }
                        wall_app::ShellCommand::OpenLibrary { new } => {
                            if let Some(path) = pick_library(new) {
                                switch_library(&mut self.app, &mut self.videos, &mut self.posters, &gfx.window, &path);
                            }
                        }
                        wall_app::ShellCommand::InstallExtension => match collect::extension_dir() {
                            Some(dir) => {
                                let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(dir.display().to_string()));
                                open_url(&dir.display().to_string());
                                show_info(&collect::install_steps(&dir));
                            }
                            None => show_error("The browser extension's folder is missing from this copy of Wall. Reinstall Wall to get it."),
                        },
                        wall_app::ShellCommand::ImportOldWall => {
                            let root = self.app.library_root().map(|p| p.to_owned());
                            match (root, &self.old_import) {
                                (_, Some(_)) => show_error("An import is already running."),
                                (None, _) => show_error("Open a library first; the old boards are added to it."),
                                (Some(root), None) => {
                                    if let Some(old) = pick_old_wall() {
                                        println!("wall: importing the old Wall library {}", old.display());
                                        let (tx, rx) = std::sync::mpsc::channel();
                                        std::thread::spawn(move || {
                                            let _ = tx.send(wall_import::old_wall::import_into(&old, &root, Some("Old Wall"), now_ms()));
                                        });
                                        self.old_import = Some(rx);
                                        gfx.window.set_title(&format!("{} (importing old Wall…)", self.title));
                                    }
                                }
                            }
                        }
                        wall_app::ShellCommand::BackUp { choose } => match self.app.library_root().map(|p| p.to_owned()) {
                            None => show_error("Open a library first."),
                            Some(_) if self.backups.busy() => show_info("A backup is already running."),
                            Some(root) => {
                                if let Err(e) = self.app.save_if_dirty() {
                                    eprintln!("wall: could not save: {e}");
                                }
                                let dest = if choose { None } else { backup::folder(&root) }.or_else(|| pick_backup_folder(&root));
                                if let Some(dest) = dest {
                                    backup::set_folder(&root, &dest);
                                    self.backups.back_up(&root, &dest, true);
                                    gfx.window.set_title(&format!("{} (backing up…)", self.title));
                                }
                            }
                        },
                        wall_app::ShellCommand::ExportLibrary => match self.app.library_root().map(|p| p.to_owned()) {
                            None => show_error("Open a library first."),
                            Some(_) if self.backups.busy() => show_info("A backup is already running."),
                            Some(root) => {
                                if let Err(e) = self.app.save_if_dirty() {
                                    eprintln!("wall: could not save: {e}");
                                }
                                let stem = root.file_stem().and_then(|s| s.to_str()).unwrap_or("Library");
                                let day = backup::today();
                                if let Some(to) = pick_zip(&format!("{stem} {day}.zip")) {
                                    self.backups.export(&root, &to);
                                    gfx.window.set_title(&format!("{} (exporting…)", self.title));
                                }
                            }
                        },
                        wall_app::ShellCommand::DownloadMedia { name, files } => match self.app.library_root().map(|p| p.to_owned()) {
                            None => show_error("Open a library first."),
                            Some(_) if self.backups.busy() => show_info("A backup is already running; try again when it's done."),
                            Some(root) => {
                                if let Some(to) = pick_media_zip(&format!("{name}.zip"), files.len()) {
                                    self.backups.save_media(&root, files, &to);
                                    gfx.window.set_title(&format!("{} (saving pictures and videos…)", self.title));
                                }
                            }
                        },
                        wall_app::ShellCommand::Notice(text) => show_info(&text),
                        wall_app::ShellCommand::ExportImage => {
                            let name = format!("{}.png", self.app.board_name());
                            if let Some(path) = pick_export(&name) {
                                export_png(&mut self.app, &mut gfx.renderer, &path);
                            }
                        }
                        wall_app::ShellCommand::ExportPdf => {
                            let name = format!("{}.pdf", self.app.board_name());
                            if let Some(path) = pick_export(&name) {
                                export_pdf(&mut self.app, &mut gfx.renderer, &path);
                            }
                        }
                        wall_app::ShellCommand::SetName(name) => {
                            if let Some(c) = &self.cloud {
                                if let Some(live) = &c.live {
                                    live.name(&name);
                                }
                            }
                            if let Some(root) = self.app.library_root() {
                                if let Err(e) = save_me(root, |a| a.name = Some(name)) {
                                    eprintln!("wall: could not keep the name: {e}");
                                }
                            }
                        }
                        // The library answers history questions itself.
                        wall_app::ShellCommand::History(_) => {}
                        wall_app::ShellCommand::Fullscreen(on) => {
                            gfx.window.set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None)));
                        }
                        wall_app::ShellCommand::SetColor(c) => {
                            if let Some(live) = self.cloud.as_ref().and_then(|c| c.live.as_ref()) {
                                live.color(Some(c));
                            }
                            if let Some(root) = self.app.library_root() {
                                if let Err(e) = save_me(root, |a| a.color = Some(c)) {
                                    eprintln!("wall: could not keep the colour: {e}");
                                }
                            }
                        }
                        wall_app::ShellCommand::Cloud(ask) => {
                            let root = self.app.library_root().map(|p| p.to_owned());
                            let (tx, rx) = std::sync::mpsc::channel();
                            std::thread::spawn(move || {
                                let _ = tx.send(cloud_ask(root.as_deref(), ask));
                            });
                            self.cloud_asks.push(rx);
                        }
                    }
                }
                let mut answers = Vec::new();
                self.cloud_asks.retain(|rx| match rx.try_recv() {
                    Ok(a) => {
                        answers.push(a);
                        false
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => true,
                    Err(_) => false,
                });
                for a in answers {
                    self.app.cloud_answer(a);
                }
                if let Some(result) = self.old_import.as_ref().and_then(|rx| rx.try_recv().ok()) {
                    self.old_import = None;
                    gfx.window.set_title(&self.title);
                    match result {
                        Ok(report) => {
                            if let Some(id) = report.container {
                                self.app.add_board_card(id, "Old Wall");
                            }
                            show_info(&format!("The old Wall library is in the \"Old Wall\" board.\n\n{}", report.text()));
                        }
                        Err(e) => show_error(&format!("Could not import the old Wall library: {e}")),
                    }
                }
                let t0 = Instant::now();
                if let Some(l) = self.last_frame.replace(t0) {
                    self.worst_gap = self.worst_gap.max((t0 - l).as_secs_f32() * 1000.0);
                }
                self.videos.pump(&mut self.app, &mut gfx.renderer);
                let t1 = Instant::now();
                self.posters.pump(&mut self.app);
                let t2 = Instant::now();
                self.app.render(&mut gfx.renderer, [size.width, size.height]);
                let t3 = Instant::now();
                for (s, d) in self.spent.iter_mut().zip([t1 - t0, t2 - t1, t3 - t2]) {
                    *s += d.as_secs_f32() * 1000.0;
                }
                // Remember a changed theme or grid (View menu, G key).
                let look = (self.app.light_mode(), self.app.grid());
                if look != self.saved_look {
                    if look.0 != self.saved_look.0 {
                        settings::set_bool("light_mode", look.0);
                    }
                    if look.1 != self.saved_look.1 {
                        settings::set_bool("grid", look.1);
                    }
                    self.saved_look = look;
                }
                // Remember where the tool rail is and whether the left panel
                // is open (saved when a drag is over, not on every move).
                let ui = self.app.ui_setting();
                if ui != self.saved_ui && !self.app.busy_dragging() {
                    settings::set_str("ui", &ui);
                    self.saved_ui = ui;
                }
                if self.app.seen_stamp() != self.saved_seen {
                    settings::set_str("seen", &self.app.seen_setting());
                    self.saved_seen = self.app.seen_stamp();
                }
                let settled = self.videos.settled(1500) && !self.app.library_waiting() && !self.app.pictures_loading();
                if let Some(path) = self.screenshot.as_deref().filter(|_| self.frames >= self.screenshot_frame && settled) {
                    // WALL_EXPORT=board.png also exports the board (tests).
                    if let Some(export) = std::env::var_os("WALL_EXPORT") {
                        export_png(&mut self.app, &mut gfx.renderer, std::path::Path::new(&export));
                        self.app.render(&mut gfx.renderer, [size.width, size.height]);
                    }
                    if let Some(export) = std::env::var_os("WALL_EXPORT_PDF") {
                        export_pdf(&mut self.app, &mut gfx.renderer, std::path::Path::new(&export));
                        self.app.render(&mut gfx.renderer, [size.width, size.height]);
                    }
                    match save_screenshot(&gfx.renderer, size.width, size.height, path) {
                        Ok(()) => println!("wall: saved {path}"),
                        Err(e) => eprintln!("wall: screenshot failed: {e}"),
                    }
                    event_loop.exit();
                }
                if let Err(e) = gfx.surface.swap_buffers(&gfx.context) {
                    eprintln!("wall: swap failed: {e}");
                }
                self.frames += 1;
                let elapsed = self.fps_clock.elapsed().as_secs_f32();
                if elapsed >= 2.0 && self.screenshot.is_none() {
                    let n = self.frames.max(1) as f32;
                    if self.bench {
                        let [v, p, r] = self.spent.map(|s| s / n);
                        println!("wall: {:.0} fps (per frame: videos {v:.1} ms, posters {p:.1} ms, draw {r:.1} ms; worst gap {:.0} ms)", self.frames as f32 / elapsed, self.worst_gap);
                    } else {
                        println!("wall: {:.0} fps", self.frames as f32 / elapsed);
                    }
                    self.spent = [0.0; 3];
                    self.worst_gap = 0.0;
                    self.frames = 0;
                    self.fps_clock = Instant::now();
                }
                if self.screenshot.is_some() || self.bench {
                    gfx.window.request_redraw();
                }
            }
            _ => {}
        }
        if self.app.needs_redraw || self.videos.busy() || self.app.library_waiting() || self.old_import.is_some() || !self.cloud_asks.is_empty() {
            gfx.window.request_redraw();
        }
        if let Err(e) = self.app.save_if_dirty() {
            eprintln!("wall: could not save: {e}");
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(done) = self.backups.tick(self.app.library_root()) {
            if let Some(gfx) = &self.gfx {
                gfx.window.set_title(&self.title);
            }
            let text = backup::describe(&done);
            match done {
                backup::Done::Failed { asked: true, .. } => show_error(&text),
                backup::Done::Failed { asked: false, .. } => eprintln!("wall: {text}"),
                backup::Done::BackedUp { asked: false, .. } => println!("wall: {text}"),
                _ => show_info(&text),
            }
        }
        if let Some(c) = &mut self.collector {
            let changed = c.pump(&mut self.app, &mut self.videos, &mut self.failed);
            if changed || self.app.needs_redraw || self.videos.busy() {
                if let Some(gfx) = &self.gfx {
                    gfx.window.request_redraw();
                }
            }
        }
        self.failed.append(&mut self.videos.failed);
        // Each dropped file is an event of its own: wait for the last one.
        let dropping = self.batch.as_ref().is_some_and(|b| b.at.elapsed().as_millis() < 500);
        if !self.failed.is_empty() && self.screenshot.is_none() && !dropping {
            let all = std::mem::take(&mut self.failed);
            let mut text = format!("Couldn't add:\n\n{}", all.iter().take(10).cloned().collect::<Vec<_>>().join("\n"));
            if all.len() > 10 {
                text.push_str(&format!("\nand {} more", all.len() - 10));
            }
            show_error(&text);
        }
        let Some(gfx) = &self.gfx else { return };
        // Another library was opened: its own sync, or none.
        if self.cloud.as_ref().is_some_and(|c| Some(c.root.as_path()) != self.app.library_root()) || (self.cloud.is_none() && self.cloud_for.as_deref() != self.app.library_root()) {
            self.app.set_my_name(None);
            self.cloud = Cloud::start(&mut self.app);
            self.cloud_for = self.app.library_root().map(|p| p.to_owned());
        }
        let Some(cloud) = &mut self.cloud else {
            // Look again for failures to show, a backup to finish or the
            // next half-hourly backup.
            let wait = if !self.failed.is_empty() || self.backups.busy() { Some(CLOUD_LOOK) } else { self.app.library_root().map(|_| std::time::Duration::from_secs(60)) };
            event_loop.set_control_flow(match wait {
                Some(w) => winit::event_loop::ControlFlow::WaitUntil(Instant::now() + w),
                None => winit::event_loop::ControlFlow::Wait,
            });
            return;
        };
        self.app.set_time(now_ms());
        cloud.pump(&mut self.app, &self.title, &gfx.window);
        if self.app.needs_redraw {
            gfx.window.request_redraw();
        }
        let look = if self.app.peers().is_empty() { CLOUD_LOOK } else { LIVE_LOOK };
        event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(Instant::now() + look));
    }
}

/// Use ANGLE (EGL + OpenGL ES 3.0 on Direct3D / Metal) when its libraries
/// sit next to the executable, else native desktop OpenGL 3.3.
/// `WALL_GL=angle` or `WALL_GL=gl` forces one.
fn want_angle() -> bool {
    match std::env::var("WALL_GL").ok().as_deref() {
        Some("angle") => true,
        Some("gl") => false,
        _ => {
            let (egl, gles) = if cfg!(windows) {
                ("libEGL.dll", "libGLESv2.dll")
            } else {
                return false;
            };
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|d| d.join(egl).is_file() && d.join(gles).is_file()))
                .unwrap_or(false)
        }
    }
}

/// The app icon for the title bar and taskbar (wall.exe carries the same
/// picture as wall.ico, see build.rs). Made by tools/make-icon.py.
fn window_icon() -> Option<winit::window::Icon> {
    let img = image::load_from_memory(include_bytes!("../assets/icon.png")).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    winit::window::Icon::from_rgba(img.into_raw(), w, h).ok()
}

/// wall.exe's icon at `size` pixels on a 100% screen, drawn for that size
/// (a 256 px picture shrunk by Windows looks jagged). 1 is the id build.rs
/// gives it; without it, the picture does.
#[cfg(windows)]
fn sized_icon(event_loop: &ActiveEventLoop, size: f64) -> Option<winit::window::Icon> {
    use winit::platform::windows::IconExtWindows;
    let scale = event_loop.primary_monitor().map_or(1.0, |m| m.scale_factor());
    let size = (size * scale).round() as u32;
    winit::window::Icon::from_resource(1, Some(winit::dpi::PhysicalSize::new(size, size))).ok().or_else(window_icon)
}

fn create_gfx(event_loop: &ActiveEventLoop, title: &str) -> Result<Gfx, Box<dyn std::error::Error>> {
    let attrs = WindowAttributes::default()
        .with_title(title)
        .with_window_icon(window_icon())
        .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 800.0));
    // Windows takes the big taskbar and Alt-Tab icon separately.
    #[cfg(windows)]
    let attrs = winit::platform::windows::WindowAttributesExtWindows::with_taskbar_icon(
        attrs.with_window_icon(sized_icon(event_loop, 16.0)),
        sized_icon(event_loop, 32.0),
    );
    let angle = want_angle();
    let api = if angle { glutin::config::Api::GLES3 } else { glutin::config::Api::OPENGL };
    let template = ConfigTemplateBuilder::new().with_alpha_size(8).with_stencil_size(8).with_transparency(false).with_api(api);
    let preference = if angle { glutin_winit::ApiPreference::PreferEgl } else { glutin_winit::ApiPreference::FallbackEgl };
    let (window, config) = DisplayBuilder::new()
        .with_preference(preference)
        .with_window_attributes(Some(attrs))
        .build(event_loop, template, pick_config)?;
    let window = window.ok_or("no window")?;
    let raw = window.window_handle()?.as_raw();
    let display = config.display();
    // ANGLE is only in use if EGL actually loaded; otherwise glutin fell back.
    let gles = angle && is_egl(&display);
    if angle && !gles {
        eprintln!("wall: ANGLE requested but EGL did not load; using desktop OpenGL");
    }

    let ctx_attrs = if gles {
        ContextAttributesBuilder::new().with_context_api(ContextApi::Gles(Some(Version::new(3, 0)))).build(Some(raw))
    } else {
        ContextAttributesBuilder::new()
            .with_profile(GlProfile::Core)
            .with_context_api(ContextApi::OpenGl(Some(Version::new(3, 3))))
            .build(Some(raw))
    };
    let not_current = unsafe { display.create_context(&config, &ctx_attrs)? };

    let surface_attrs = window.build_surface_attributes(Default::default())?;
    let surface = unsafe { display.create_window_surface(&config, &surface_attrs)? };
    let context = not_current.make_current(&surface)?;
    let _ = surface.set_swap_interval(&context, SwapInterval::Wait(NonZeroU32::MIN));

    let gl = unsafe {
        glow::Context::from_loader_function_cstr(|s| display.get_proc_address(s) as *const _)
    };
    let target = if gles { GlslTarget::Es300 } else { GlslTarget::Core330 };
    let mut renderer = unsafe { Renderer::new(gl, target)? };
    renderer.set_stencil(config.stencil_size() > 0);
    Ok(Gfx { window, surface, context, renderer })
}

/// glutin has no EGL on macOS, so there ANGLE can't load through it yet and
/// Wall uses Apple's OpenGL 3.3 (which runs on Metal underneath).
#[cfg(not(target_os = "macos"))]
fn is_egl(display: &glutin::display::Display) -> bool {
    #[allow(irrefutable_let_patterns)]
    let egl = matches!(display, glutin::display::Display::Egl(_));
    egl
}

#[cfg(target_os = "macos")]
fn is_egl(_display: &glutin::display::Display) -> bool {
    false
}

fn pick_config(configs: Box<dyn Iterator<Item = Config> + '_>) -> Config {
    configs
        // A stencil buffer first (see-through pen strokes), then up to 4x MSAA.
        .reduce(|best, c| {
            let score = |c: &Config| (c.stencil_size() > 0, if c.num_samples() <= 4 { c.num_samples() } else { 0 });
            if score(&c) > score(&best) { c } else { best }
        })
        .expect("no OpenGL config available")
}

fn save_screenshot(renderer: &Renderer, w: u32, h: u32, path: &str) -> Result<(), Box<dyn std::error::Error>> {
    use glow::HasContext;
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    unsafe {
        renderer.gl().read_pixels(0, 0, w as i32, h as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut pixels)));
    }
    // GL rows start at the bottom.
    let row = (w * 4) as usize;
    let flipped: Vec<u8> = pixels.chunks_exact(row).rev().flatten().copied().collect();
    image::save_buffer(path, &flipped, w, h, image::ColorType::Rgba8)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    console::attach();
    let event_loop = EventLoop::new()?;
    let mut title = "Wall".to_owned();
    let mut app = match std::env::var("WALL_DEMO").ok() {
        Some(n) => App::demo(n.parse().unwrap_or(2000)),
        None => {
            // Older macOS passes `-psn_…` when Finder opens the app; that isn't a path.
            let path = std::env::args_os()
                .skip(1)
                .find(|a| !a.to_string_lossy().starts_with("-psn"))
                .map(std::path::PathBuf::from)
                .or_else(settings::last_library)
                .unwrap_or_else(default_library);
            title = window_title(&path);
            // Installed Wall has no console: say why it can't start.
            match open_library(&path) {
                Ok(app) => app,
                Err(e) => {
                    show_error(&format!("Could not open {}: {e}", path.display()));
                    return Ok(());
                }
            }
        }
    };
    app.desktop = true;
    app.set_utc_offset(local_offset_min());
    // Theme and grid from settings; WALL_THEME=light|dark overrides (tests).
    let light = match std::env::var("WALL_THEME").ok().as_deref() {
        Some("light") => true,
        Some("dark") => false,
        _ => settings::get_bool("light_mode").unwrap_or(false),
    };
    app.set_light_mode(light);
    let grid = settings::get_bool("grid").unwrap_or(true);
    app.set_grid(grid);
    // Tool rail and left panel as left.
    if let Some(ui) = settings::get_str("ui") {
        app.set_ui_setting(&ui);
    }
    // First run: the welcome walkthrough (not in screenshot runs).
    // WALL_WELCOME=slide:N or tip:N shows one step (screenshots).
    match std::env::var("WALL_WELCOME").ok().as_deref().and_then(|v| v.split_once(':')) {
        Some(("guest", n)) => app.start_welcome(wall_app::welcome::Kind::Guest { view: n == "view" }),
        Some((kind, n)) => app.welcome_show(n.parse().unwrap_or(0), kind == "tip"),
        None if std::env::var_os("WALL_SCREENSHOT").is_none() => app.welcome_if_new(),
        None => {}
    }
    // WALL_BOARD=<board id> opens that board of the library at start (tests).
    if let Some(id) = std::env::var("WALL_BOARD").ok().and_then(|s| s.trim().parse::<uuid::Uuid>().ok()) {
        app.open_board(id, true);
    }
    // WALL_OPEN_LIBRARY=1 starts with the library tab open (screenshots).
    if std::env::var_os("WALL_OPEN_LIBRARY").is_some() && !app.library_is_open() {
        app.toggle_sidebar(wall_app::sidebar::Tab::Library);
    }
    // WALL_OPEN_SHARE=1 starts with the share card open (screenshots).
    if std::env::var_os("WALL_OPEN_SHARE").is_some() {
        app.open_share();
    }
    // WALL_OPEN_HISTORY=1 starts with File > Version history open, =2 also
    // shows the newest version, =deleted the deleted boards (screenshots).
    match std::env::var("WALL_OPEN_HISTORY").ok().as_deref() {
        Some("deleted") => app.run_command(wall_app::menu::Command::DeletedBoards),
        Some(v) => {
            app.run_command(wall_app::menu::Command::History);
            if v == "2" {
                app.history_show(0);
            }
        }
        None => {}
    }
    // WALL_CAMERA="x,y,zoom" sets the start view (used for screenshots).
    if let Some(v) = std::env::var("WALL_CAMERA").ok().map(|s| s.split(',').filter_map(|p| p.trim().parse::<f32>().ok()).collect::<Vec<_>>()) {
        if let [x, y, z] = v[..] {
            app.set_camera(wall_app::Camera { center: [x, y], zoom: z });
        }
    }
    let mut shell = Shell {
        app,
        gfx: None,
        frames: 0,
        fps_clock: Instant::now(),
        spent: [0.0; 3],
        worst_gap: 0.0,
        last_frame: None,
        screenshot: std::env::var("WALL_SCREENSHOT").ok(),
        bench: std::env::var_os("WALL_BENCH").is_some(),
        mods: ModifiersState::empty(),
        cursor: [0.0, 0.0],
        videos: video::Videos::default(),
        screenshot_frame: std::env::var("WALL_SCREENSHOT_FRAME").ok().and_then(|v| v.parse().ok()).unwrap_or(3),
        posters: LibraryPosters::default(),
        title,
        old_import: None,
        backups: backup::Backups::default(),
        batch: None,
        failed: Vec::new(),
        cloud: None,
        cloud_for: None,
        cloud_asks: Vec::new(),
        saved_look: (light, grid),
        saved_ui: settings::get_str("ui").unwrap_or_default(),
        saved_seen: 0,
        collector: None,
    };
    let proxy = event_loop.create_proxy();
    shell.collector = collect::Collector::start(move || {
        let _ = proxy.send_event(());
    });
    event_loop.run_app(&mut shell)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_the_last_library() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("WALL_SETTINGS", dir.path().join("cfg").join("settings.json"));
        assert_eq!(settings::last_library(), None);
        let lib = dir.path().join("Moods.wall");
        let app = open_library(&lib).unwrap();
        assert!(app.desktop);
        let last = settings::last_library().unwrap();
        assert_eq!(std::fs::canonicalize(last).unwrap(), std::fs::canonicalize(&lib).unwrap());
        assert_eq!(window_title(&lib), "Moods — Wall");
        // Windows doesn't move a folder with an open file in it.
        lock::release();
        // A library that was moved away isn't offered again.
        std::fs::rename(&lib, dir.path().join("gone.wall")).unwrap();
        assert_eq!(settings::last_library(), None);
    }
}

/// Opens a web address in the default browser. The app only sends
/// http(s) addresses without spaces or quotes, and they go to the opener
/// as one argument (no shell).
fn open_url(url: &str) {
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer.exe").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = r {
        show_error(&format!("Could not open {url}: {e}"));
    }
}
