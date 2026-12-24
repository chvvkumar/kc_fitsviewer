//! Viewer window: folder list, flip, auto-stretch, neighbour prefetch, reject/undo, zoom and pan,
//! colour (Bayer and RGB) display, folder watching, recursive folder opens and persisted settings.

use crate::folder_list::{Action, FolderList, Row};
use eframe::egui::{
    self, Align2, Color32, ColorImage, FontId, Key, Painter, Pos2, Rect, Response, Sense,
    TextureFilter, TextureHandle, TextureOptions, Vec2, ViewportCommand,
};
use kcfits::cache::{
    default_budget, list_images, load_background, pattern_name, Bayer, Frame, Gate, Loader, Msg, Preview, Previews, Stats, Task,
    PIXEL_THREADS, PREVIEW_FACTOR, PREVIEW_FACTOR_SMALL, VANISHED,
};
use kcfits::cull::{self, History, Move};
use kcfits::decode::{read_header, Header};
use kcfits::pipeline::{debayer_crop, linear_curve, par_chunks, render, render_rgb_with, stf_curve, Image};
use kcfits::settings::{self, Settings};
use kcfits::tree::{self, Event as WalkEvent, Folder};
use kcfits::update::{self, Channel, Version};
use kcfits::watch::{self, Change, Watcher};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Tier 2 neighbour offsets in priority order (current, next, previous, further ahead), in the
/// direction of travel. A small RAM budget keeps only a prefix, at least the first two.
const WINDOW: [isize; 6] = [0, 1, -1, 2, 3, -2];
const LOAD_WORKERS: usize = 3;
const STATUS_HEIGHT: f32 = 22.0;
const BACKGROUND: Color32 = Color32::from_gray(18);
const TEXT: Color32 = Color32::from_gray(190);
const REJECTED_TEXT: Color32 = Color32::from_rgb(240, 130, 100);
/// The update flag in the status line.
const UPDATE_TEXT: Color32 = Color32::from_rgb(110, 190, 255);
/// Background deviation from the filter group, in percent, past which the status line flags it.
/// Largest zoom, as a multiple of 100% (one image pixel per physical screen pixel).
const MAX_ZOOM: f32 = 8.0;
/// Zoom step for `+` / `-`.
const ZOOM_STEP: f32 = std::f32::consts::SQRT_2;
/// Full-resolution tile side, in image pixels.
const TILE: usize = 512;
/// Time per pan/zoom frame spent rendering new tiles; the rest follow on later frames.
const TILE_BUDGET: Duration = Duration::from_millis(5);
/// Full-resolution tiles: real pixels when magnified, smooth when shrunk.
const DETAIL_OPTIONS: TextureOptions =
    TextureOptions { magnification: TextureFilter::Nearest, minification: TextureFilter::Linear, ..TextureOptions::LINEAR };
/// Longest the window waits on close for the settings file to be written.
const SAVE_ON_CLOSE: Duration = Duration::from_secs(2);
/// Longest folder path in the status line, in characters; longer ones lose their start.
const FOLDER_CHARS: usize = 48;

/// Every key the viewer handles; the F1 overlay is drawn from this table.
const KEYS: &[(&str, &str)] = &[
    ("Left / Right", "previous / next frame"),
    ("Home / End", "first / last frame of the filter group"),
    ("Up / Down", "previous / next filter group (filter sort only)"),
    ("PageUp / PageDown", "previous / next folder (folder opens)"),
    ("Ctrl+PageUp / Down", "first / last folder"),
    ("F", "folder list"),
    ("Delete", "reject: move into the rejected folder (rejected view: move back)"),
    ("Ctrl+Z", "undo the last move"),
    ("V", "switch between the folder and its rejected frames"),
    ("Wheel, + / -", "zoom about the cursor"),
    ("Drag", "pan"),
    ("Double-click", "fit / 100% at the clicked point"),
    ("1", "100% at the cursor (one image pixel per screen pixel)"),
    ("R", "zoom to fit"),
    ("K", "keep zoom and pan when flipping"),
    ("S", "sort by filter then time, or by time only"),
    ("L", "lock the stretch to this frame"),
    ("A", "auto-stretch on / off"),
    ("B", "Bayer pattern for this folder: header, RGGB, BGGR, GRBG, GBRG, mono"),
    ("I", "header info"),
    ("F1", "this help"),
    ("F3", "timing HUD"),
    ("F5", "re-read the folder and the folder tree"),
    ("F11", "full screen"),
    ("U", "open the page of the available update"),
    ("Esc", "close the folder list, leave full screen, or quit"),
];

/// Keys that act once per physical press. Every key that moves files or changes a mode is read
/// through `once_presses`, which ignores key-repeat events; only arrows and zoom keys repeat.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Once {
    Fullscreen,
    Escape,
    Info,
    Help,
    Hud,
    Relist,
    KeepView,
    Undo,
    ToggleView,
    Bayer,
    Reject,
    Sort,
    Lock,
    Stretch,
    NextFolder,
    PrevFolder,
    LastFolder,
    FirstFolder,
    FolderList,
    Update,
}

/// Key, whether Ctrl is held, and the action.
const ONCE_KEYS: &[(Key, bool, Once)] = &[
    (Key::F11, false, Once::Fullscreen),
    (Key::Escape, false, Once::Escape),
    (Key::I, false, Once::Info),
    (Key::F1, false, Once::Help),
    (Key::F3, false, Once::Hud),
    (Key::F5, false, Once::Relist),
    (Key::K, false, Once::KeepView),
    (Key::Z, true, Once::Undo),
    (Key::V, false, Once::ToggleView),
    (Key::B, false, Once::Bayer),
    (Key::Delete, false, Once::Reject),
    (Key::S, false, Once::Sort),
    (Key::L, false, Once::Lock),
    (Key::A, false, Once::Stretch),
    (Key::PageDown, false, Once::NextFolder),
    (Key::PageUp, false, Once::PrevFolder),
    (Key::PageDown, true, Once::LastFolder),
    (Key::PageUp, true, Once::FirstFolder),
    (Key::F, false, Once::FolderList),
    (Key::U, false, Once::Update),
];

/// Actions of this pass's key presses, in order. Key-repeat events are ignored, so holding a key
/// acts once.
fn once_presses(events: &[egui::Event]) -> Vec<Once> {
    events
        .iter()
        .filter_map(|e| match e {
            egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. } => {
                ONCE_KEYS.iter().find(|(k, ctrl, _)| k == key && modifiers.command == *ctrl).map(|(.., a)| *a)
            }
            _ => None,
        })
        .collect()
}

/// What `main` hands to the viewer.
#[derive(Default)]
pub struct Startup {
    /// File or folder to open.
    pub path: Option<PathBuf>,
    /// Paths forwarded by later launches (single instance).
    pub incoming: Option<Receiver<PathBuf>>,
    /// Filled with the UI context once the window exists, so code that started
    /// before the window (the single-instance listener) can request a repaint.
    pub ctx_slot: Arc<OnceLock<egui::Context>>,
    pub icon: Option<egui::IconData>,
}

pub fn run(startup: Startup) -> Result<(), String> {
    let Startup { path, incoming, ctx_slot, icon } = startup;
    let config = settings::config_path();
    let settings = settings::load_from(&config);
    let mut viewport = egui::ViewportBuilder::default().with_title("KCFITS Viewer").with_inner_size([1400.0, 900.0]);
    if let Some([x, y, w, h]) = settings.window.filter(|w| on_screen(*w)) {
        viewport = viewport.with_position([x, y]).with_inner_size([w, h]);
    }
    if settings.maximized {
        viewport = viewport.with_maximized(true);
    }
    if let Some(icon) = icon {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "KCFITS Viewer",
        options,
        Box::new(move |cc| {
            let _ = ctx_slot.set(cc.egui_ctx.clone());
            let mut viewer = Viewer::new(cc.egui_ctx.clone(), settings, config);
            viewer.incoming = incoming;
            viewer.check_for_update();
            if let Some(path) = &path {
                viewer.open(path);
            }
            Ok(Box::new(viewer))
        }),
    )
    .map_err(|e| e.to_string())
}

/// True if the title bar of a window at `[x, y, w, h]` (points) lies on a connected monitor.
// Limitation: runs before the process turns DPI-aware, so monitor coordinates are in points as well;
// a mixed-DPI multi-monitor layout can misjudge a window near a monitor edge.
fn on_screen([x, y, w, _]: [f32; 4]) -> bool {
    #[repr(C)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn MonitorFromRect(r: *const WinRect, flags: u32) -> isize;
    }
    let r = WinRect { left: (x + 40.0) as i32, top: y as i32, right: (x + w - 40.0).max(x + 41.0) as i32, bottom: (y + 30.0) as i32 };
    // SAFETY: `r` is a valid RECT; flag 0 (MONITOR_DEFAULTTONULL) returns 0 when no monitor intersects it.
    unsafe { MonitorFromRect(&r, 0) != 0 }
}

/// One file in the folder, with the header fields that decide flip order.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    path: PathBuf,
    filter: String,
    /// Capture time as a sortable string; empty until the header has been read.
    time: String,
    /// Size and modified time when the header was read. A move keeps both, so a watch event for
    /// a file the viewer itself moved back changes nothing.
    stamp: Option<(u64, SystemTime)>,
}

impl Entry {
    /// Name-order stand-in until the header has been read.
    fn placeholder(path: PathBuf) -> Entry {
        Entry { path, filter: String::new(), time: String::new(), stamp: None }
    }

    fn new(path: PathBuf, header: Option<&Header>) -> Entry {
        let meta = std::fs::metadata(&path).ok();
        let stamp = meta.map(|m| (m.len(), m.modified().unwrap_or(UNIX_EPOCH)));
        let key = |k: &str| header.and_then(|h| h.keys.get(k)).filter(|v| !v.is_empty()).cloned();
        let time = key("DATE-OBS").or_else(|| key("DATE-LOC")).or_else(|| key("DATE")).unwrap_or_else(|| {
            // No capture time in the header: modified time survives copying, creation time does not.
            let secs = stamp.and_then(|s| s.1.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            format!("~{secs:020}")
        });
        Entry { filter: key("FILTER").unwrap_or_default(), time, stamp, path }
    }

    fn read(path: PathBuf) -> Entry {
        let header = read_header(&path).ok();
        Entry::new(path, header.as_ref())
    }
}

fn read_entries(paths: Vec<PathBuf>) -> Vec<Entry> {
    let mut entries: Vec<Entry> = paths.into_iter().map(Entry::placeholder).collect();
    let per = entries.len().div_ceil(PIXEL_THREADS).max(1);
    par_chunks(&mut entries, per, PIXEL_THREADS, |_, chunk| {
        for e in chunk {
            *e = Entry::read(std::mem::take(&mut e.path));
        }
    });
    entries
}

/// Flip order: filter group (unless sorting by time only), then capture time, then path.
fn order(a: &Entry, b: &Entry, by_filter: bool) -> Ordering {
    let group = if by_filter { a.filter.cmp(&b.filter) } else { Ordering::Equal };
    group.then_with(|| a.time.cmp(&b.time)).then_with(|| a.path.cmp(&b.path))
}

/// Inserts `e` into `files` (sorted by `order`) at its place; returns the index.
fn insert_sorted(files: &mut Vec<Entry>, e: Entry, by_filter: bool) -> usize {
    let i = files.partition_point(|x| order(x, &e, by_filter) == Ordering::Less);
    files.insert(i, e);
    i
}

/// Listed files not in `files`, and indices of `files` no longer listed.
fn reconcile(files: &[Entry], listed: &[PathBuf]) -> (Vec<PathBuf>, Vec<usize>) {
    let have: HashSet<&Path> = files.iter().map(|e| e.path.as_path()).collect();
    let on_disk: HashSet<&Path> = listed.iter().map(PathBuf::as_path).collect();
    let missing = listed.iter().filter(|p| !have.contains(p.as_path())).cloned().collect();
    let vanished = files.iter().enumerate().filter(|(_, e)| !on_disk.contains(e.path.as_path())).map(|(i, _)| i).collect();
    (missing, vanished)
}

/// Neighbour frames tier 2 may hold within `budget`: the whole window, or a shorter prefix (at least
/// current and next) when the budget cannot hold it. Unknown frame size keeps the minimum.
fn window_len(budget: usize, frame_bytes: usize) -> usize {
    if frame_bytes == 0 {
        return 2;
    }
    (budget / frame_bytes).clamp(2, WINDOW.len())
}

/// Where the user left a folder: the frame and its index in flip order.
type Spot = (PathBuf, usize);

/// Where a folder open lands once header order is known.
#[derive(Clone, Debug, PartialEq)]
enum Land {
    First,
    /// The frame the user left the folder on, or the nearest index if it is gone.
    At(Spot),
}

/// Index of the landing frame in `files` (flip order).
fn landing(files: &[Entry], land: &Land) -> usize {
    match land {
        Land::First => 0,
        Land::At((path, i)) => files.iter().position(|e| &e.path == path).unwrap_or_else(|| (*i).min(files.len().saturating_sub(1))),
    }
}

/// Folder moves: PageDown, PageUp, Ctrl+PageDown, Ctrl+PageUp.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Nav {
    Next,
    Prev,
    Last,
    First,
}

/// Image folders found under an opened root (folder opens only).
struct Tree {
    root: PathBuf,
    folders: Vec<Folder>,
    /// Folder paths relative to the root ("" for the root itself), for the status line and list.
    rels: Vec<String>,
    /// Folder whose files are loaded; None while they belong to no folder of the tree. Set only
    /// by `Viewer::sync_at`, from the open folder.
    at: Option<usize>,
    /// Folders entered this session, and the frame each was left on (None until left).
    visits: HashMap<PathBuf, Option<Spot>>,
    /// Start of the walk the counts come from; moves started before it are already in them.
    counted_from: Instant,
}

impl Tree {
    fn new(root: PathBuf, counted_from: Instant) -> Tree {
        Tree { root, folders: Vec::new(), rels: Vec::new(), at: None, visits: HashMap::new(), counted_from }
    }

    fn push(&mut self, f: Folder) {
        self.rels.push(f.path.strip_prefix(&self.root).unwrap_or(&f.path).to_string_lossy().into_owned());
        self.folders.push(f);
    }

    /// Replaces the folders (F5); visits are kept.
    fn set(&mut self, folders: Vec<Folder>) {
        self.folders.clear();
        self.rels.clear();
        folders.into_iter().for_each(|f| self.push(f));
    }

    fn find(&self, dir: &Path) -> Option<usize> {
        self.folders.iter().position(|f| f.path == dir)
    }

    /// Folder `nav` leads to, or the notice at an end (no wrap-around). Outside the tree, Next and
    /// First lead to the first folder, Prev and Last to the last.
    fn step(&self, nav: Nav) -> Result<usize, &'static str> {
        let last = self.folders.len().saturating_sub(1);
        let Some(at) = self.at else {
            return match nav {
                _ if self.folders.is_empty() => Err("no folders"),
                Nav::Next | Nav::First => Ok(0),
                Nav::Prev | Nav::Last => Ok(last),
            };
        };
        match nav {
            Nav::Next | Nav::Last if at >= last => Err("last folder"),
            Nav::Prev | Nav::First if at == 0 => Err("first folder"),
            Nav::Next => Ok(at + 1),
            Nav::Prev => Ok(at - 1),
            Nav::Last => Ok(last),
            Nav::First => Ok(0),
        }
    }

    /// Folders beside the current one: next, then previous.
    fn neighbours(&self) -> Vec<usize> {
        let Some(at) = self.at else { return Vec::new() };
        [at + 1, at.wrapping_sub(1)].into_iter().filter(|&i| i < self.folders.len()).collect()
    }

    /// Frame or rejected count of the folder `dir` belongs to: its own frames, or the rejected
    /// files of the folder above when `dir` is a rejected subfolder.
    fn count_mut(&mut self, dir: &Path, rejected_dir: &str) -> Option<&mut usize> {
        if let Some(i) = self.find(dir) {
            return Some(&mut self.folders[i].frames);
        }
        let name = dir.file_name()?.to_string_lossy();
        let i = self.find(dir.parent()?).filter(|_| tree::is_rejected_name(&name, rejected_dir))?;
        Some(&mut self.folders[i].rejected)
    }

    /// Relative path of the current folder for the status line, cut from the left.
    fn label(&self) -> String {
        match self.at.and_then(|i| self.rels.get(i)).map(String::as_str) {
            None => "-".into(),
            Some("") => ".".into(),
            Some(rel) => shorten_left(rel, FOLDER_CHARS),
        }
    }
}

/// `s` cut to at most `max` characters by dropping its start, behind an ellipsis, at a path
/// separator when the cut leaves a whole component.
fn shorten_left(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n + 1 - max).collect();
    let tail = match tail.find(['\\', '/']) {
        Some(i) if i + 1 < tail.len() => &tail[i..],
        _ => &tail[..],
    };
    format!("\u{2026}{tail}")
}

/// A folder walk in progress.
struct Walk {
    root: PathBuf,
    rx: Receiver<WalkEvent>,
    /// F5: folders collect here and replace the list when the walk ends.
    refresh: Option<Vec<Folder>>,
    /// The first folder has been opened (a new root replaces the tree only then).
    started: bool,
    /// When the walk began; its counts include every move made before.
    began: Instant,
}

/// A neighbour folder made ready in the background: its list in header order and its landing frame.
struct Prepared {
    entries: Vec<Entry>,
    frame: Option<(PathBuf, Arc<Frame>)>,
}

/// Disk work for the folder list, done off the UI thread.
enum FolderJob {
    /// A watched file changed: read its header, or report it gone.
    Stat(PathBuf),
    /// List the folder again.
    List(PathBuf),
}

enum Found {
    Entry(Entry),
    Gone(PathBuf),
    Listing(PathBuf, Vec<PathBuf>),
    /// An open request and its folder, the file asked for, the listing and the watch.
    Opened(OpenReq, Result<Opening, String>),
    /// A reject or un-reject (`bool`), started at the `Instant`, and its move or error.
    Moved(Entry, bool, Instant, Result<Move, String>),
    /// An undo, the moved file's entry and view, when it started, and its entry read again, or the error.
    Undone(Move, Undo, Instant, Result<Entry, String>),
    /// A folder open (request generation) became a walk of the folder tree under it, begun then.
    Walking(u64, PathBuf, Instant, Receiver<WalkEvent>),
    /// A neighbour folder was prepared.
    Prepared(PathBuf, Vec<Entry>, Option<(PathBuf, Arc<Frame>)>),
    /// The watch of a folder entered from prepared data, for the open of that generation.
    Watched(u64, PathBuf, Result<(Watcher, Receiver<Change>), String>),
}

/// History data: the list entry, and whether the move was made in the rejected view.
type Undo = (Entry, bool);

/// A folder to open, resolved off the UI thread.
struct OpenReq {
    /// Only the newest request is applied.
    gen: u64,
    path: PathBuf,
    bayer: Bayer,
    /// Open in the rejected view (Delete moves files back out). Set only by `V` and by undoing a
    /// move made in that view, never inferred from the folder name.
    rejected: bool,
    /// Folder-view file to return to when `V` leaves the rejected view.
    back_to: Option<PathBuf>,
    via: Via,
    /// Notice shown once the open is applied.
    note: Option<String>,
}

/// Where an open comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Via {
    /// Drop, command line or a forwarded launch. A folder is walked; a file leaves folder navigation.
    User,
    /// A folder of the tree: opens even when empty or unreadable, showing no frames.
    Tree,
    /// V or undo: stays within the tree, if any.
    Inside,
}

/// A resolved open: folder, the file asked for, its images, and the folder watch.
type Opening = (PathBuf, Option<PathBuf>, Vec<PathBuf>, Result<(Watcher, Receiver<Change>), String>);

/// Disk work of an open: what `path` is, and its folder's images. A path that does not exist is
/// an error, not its parent folder. A tree folder (`tree_folder`) is a folder, empty if unreadable.
fn resolve_open(path: &Path, tree_folder: bool, wake: impl Fn() + Send + 'static) -> Result<Opening, String> {
    if tree_folder {
        // Limitation: an unreadable folder shows "no frames"; the failed watch notice says why.
        return Ok((path.to_path_buf(), None, list_images(path).unwrap_or_default(), watch::watch(path, wake)));
    }
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("{} does not exist", path.display()),
        _ => format!("{}: {e}", path.display()),
    })?;
    let (dir, file) = if meta.is_dir() { (path, None) } else { (path.parent().unwrap_or(Path::new(".")), Some(path)) };
    let paths = list_images(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if paths.is_empty() {
        return Err(format!("no FITS or XISF files in {}", dir.display()));
    }
    Ok((dir.to_path_buf(), file.map(Path::to_path_buf), paths, watch::watch(dir, wake)))
}

fn folder_worker(jobs: Receiver<FolderJob>, found: Sender<Found>, ctx: egui::Context) {
    for job in jobs {
        let result = match job {
            FolderJob::Stat(path) => match read_header(&path) {
                Ok(h) => Some(Found::Entry(Entry::new(path, Some(&h)))),
                Err(_) if !path.exists() => Some(Found::Gone(path)),
                // Still being written (header length check) or not an image: a later event retries.
                Err(_) => None,
            },
            FolderJob::List(dir) => list_images(&dir).ok().map(|l| Found::Listing(dir, l)),
        };
        if let Some(f) = result {
            if found.send(f).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    }
}

/// Writes settings in order, keeping only the newest of a burst. Reports the sequence number
/// saved, and the error text of a failed save.
fn settings_saver(config: PathBuf, rx: Receiver<(u64, Settings)>, done: Sender<u64>, notes: Sender<String>, ctx: egui::Context) {
    while let Ok(mut job) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        if let Err(e) = job.1.save_to(&config) {
            let _ = notes.send(format!("settings not saved: {e}"));
            ctx.request_repaint();
        }
        let _ = done.send(job.0);
    }
}

/// A notice when the right-click entries open a different exe than this one.
fn stale_registration() -> Option<String> {
    let registered = kcfits::register::registered_exe()?;
    let exe = std::env::current_exe().ok()?;
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_lowercase();
    (canon(&registered) != canon(&exe))
        .then(|| format!("right-click entries open {}; run kcfits --register to point them here", registered.display()))
}

/// Zoom and pan: screen points per image pixel, and the image pixel at the centre of the view.
#[derive(Clone, Copy, PartialEq)]
struct View {
    scale: f32,
    centre: Vec2,
}

/// Resolves `view` for an image of `dims` pixels in `area`: fit when unset, otherwise zoom
/// clamped to [fit or 100%, MAX_ZOOM] and pan clamped so the image always covers or centres.
fn place(view: Option<View>, area: Rect, dims: Vec2, ppp: f32) -> View {
    // A zero-sized area would give scale 0 and NaN pan; the smallest positive scale keeps both finite.
    let fit = (area.width() / dims.x).min(area.height() / dims.y).max(f32::MIN_POSITIVE);
    let Some(v) = view else { return View { scale: fit, centre: dims / 2.0 } };
    let scale = v.scale.clamp(fit.min(1.0 / ppp), MAX_ZOOM / ppp);
    let half = area.size() / (2.0 * scale);
    let axis = |c: f32, half: f32, len: f32| if 2.0 * half >= len { len / 2.0 } else { c.clamp(half, len - half) };
    View { scale, centre: Vec2::new(axis(v.centre.x, half.x, dims.x), axis(v.centre.y, half.y, dims.y)) }
}

/// Pixels of one file: the decoded frame (tier 2) or only its preview (tier 1).
#[derive(Clone)]
enum Pixels {
    Full(Arc<Frame>),
    Preview(Arc<Preview>),
}

impl Pixels {
    /// Full-resolution size.
    fn dims(&self) -> (usize, usize) {
        match self {
            Pixels::Full(f) => (f.full.w, f.full.h),
            Pixels::Preview(p) => (p.w, p.h),
        }
    }

    /// Downsampled copy drawn at fit, and its factor.
    fn low(&self) -> (&Image, usize) {
        match self {
            Pixels::Full(f) => (&f.fit, f.fit_factor),
            Pixels::Preview(p) => (&p.image, p.factor),
        }
    }

    fn full(&self) -> Option<&Arc<Frame>> {
        match self {
            Pixels::Full(f) => Some(f),
            Pixels::Preview(_) => None,
        }
    }

    /// Background median and MAD of the full image, per displayed channel.
    fn stats(&self) -> Stats {
        match self {
            Pixels::Full(f) => f.stats,
            Pixels::Preview(p) => p.stats,
        }
    }

    /// The same decoded data (not merely the same file).
    fn same(&self, other: &Pixels) -> bool {
        match (self, other) {
            (Pixels::Full(a), Pixels::Full(b)) => Arc::ptr_eq(a, b),
            (Pixels::Preview(a), Pixels::Preview(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Display curve for one image: a grey table, or one 8-bit curve per colour.
enum Lut {
    Grey(Vec<Color32>),
    Rgb([Vec<u8>; 3]),
}

impl Lut {
    /// Auto-stretch from `stretch` (unlinked per colour), or the straight curve on every channel
    /// when None (auto-stretch off).
    fn new(stretch: Option<Stats>, rgb: bool) -> Lut {
        let curve = |c: usize| stretch.map_or_else(linear_curve, |s| stf_curve(s[c].0, s[c].1));
        if rgb {
            Lut::Rgb(std::array::from_fn(curve))
        } else {
            Lut::Grey(curve(0).into_iter().map(Color32::from_gray).collect())
        }
    }

    /// Stretched pixels of the `w` x `h` region at (`x0`, `y0`) of `img` (1 plane for grey, 3 for RGB).
    fn paint(&self, img: &Image, x0: usize, y0: usize, w: usize, h: usize, threads: usize) -> Vec<Color32> {
        match self {
            Lut::Grey(lut) => render(img, x0, y0, w, h, lut, threads),
            Lut::Rgb([r, g, b]) => render_rgb_with(img, x0, y0, w, h, [r, g, b], threads, Color32::from_rgb),
        }
    }
}

/// The file on screen and the stretch it is drawn with (None: auto-stretch off).
struct Shown {
    path: PathBuf,
    pixels: Pixels,
    stretch: Option<Stats>,
}

struct Viewer {
    ctx: egui::Context,
    loader: Loader,
    /// Folder being viewed.
    dir: PathBuf,
    files: Vec<Entry>,
    current: usize,
    direction: isize,
    by_filter: bool,
    headers: Option<Receiver<Vec<Entry>>>,
    /// Paths forwarded by later launches of the program.
    incoming: Option<Receiver<PathBuf>>,
    /// Tier 2: decoded frames around the current one.
    frames: HashMap<PathBuf, Arc<Frame>>,
    errors: HashMap<PathBuf, String>,
    /// Tier 1: previews and background stats of every file scanned this session.
    previews: Previews,
    /// Scan whose results are accepted; results of older scans are dropped.
    scan_gen: u64,
    /// Folder opened, until its scan completes; then the scan time.
    scan_started: Option<Instant>,
    scan_secs: f64,
    /// Total bytes tier 1 and tier 2 may hold.
    cache_budget: usize,
    /// Bayer override for the folder.
    bayer: Bayer,
    shown: Option<Shown>,
    /// Bumped whenever `shown` changes; textures are keyed by it.
    shown_id: u64,
    lut: Option<((Option<Stats>, bool), Arc<Lut>)>,
    /// Whole image, downsampled to the screen, for `shown_id`.
    fit_tex: Option<(TextureHandle, u64)>,
    /// Full-resolution tiles of the shown frame for zoomed views, by tile column and row.
    tiles: HashMap<(usize, usize), TextureHandle>,
    /// `shown_id` the tiles were rendered for.
    tiles_key: Option<u64>,
    /// Stretch locked to one frame's statistics.
    lock: Option<Stats>,
    /// Auto-stretch (A); off shows the data straight. Session only, on at start.
    stretch_on: bool,
    history: History<Undo>,
    /// Folder-view file to return to when leaving the rejected view.
    back_to: Option<PathBuf>,
    /// In the rejected view, entered only through `V`: Delete moves files back out.
    rejected_mode: bool,
    /// Newest open request; older results are dropped.
    open_gen: u64,
    /// The newest open, not applied yet, and where it comes from: what the viewer shows still
    /// belongs to the folder before it.
    pending: Option<(Via, PathBuf)>,
    /// Loader folder generation of the open folder; tier 2 results of others are dropped.
    folder_gen: u64,
    /// A reject or undo is running off the UI thread; further ones wait for it.
    move_running: bool,
    /// File whose image or "cannot show" notice is on screen; None while loading.
    on_screen: Option<PathBuf>,
    /// Window title shows this file.
    titled: PathBuf,
    /// Index of each path in `files`; rebuilt by `reindex` whenever `files` changes.
    index: HashMap<PathBuf, usize>,
    found_tx: Sender<Found>,
    /// Watch on `dir`; dropping it stops watching.
    watcher: Option<(Watcher, Receiver<Change>)>,
    folder_jobs: Sender<FolderJob>,
    found: Receiver<Found>,
    settings: Settings,
    save_seq: u64,
    saver: Sender<(u64, Settings)>,
    saved: Receiver<u64>,
    /// Notices from background threads (settings save, registration check).
    notes: Receiver<String>,
    /// None is fit.
    view: Option<View>,
    keep_view: bool,
    zoom_pct: f32,
    info: bool,
    hud: bool,
    help: bool,
    fullscreen: bool,
    flip_started: Option<Instant>,
    flip_ms: f64,
    /// Key press to the start of the UI pass after the new image was presented.
    present_from: Option<Instant>,
    present_ms: f64,
    render_ms: f64,
    /// Where the last flip's image came from.
    flip_source: &'static str,
    last_pass: Instant,
    /// The previous pass changed zoom or pan; this pass measures how long it took to show.
    moving: bool,
    move_ms: f64,
    move_worst_ms: f64,
    notice: String,
    /// Image folders under the opened root; None when a file was opened.
    tree: Option<Tree>,
    walk: Option<Walk>,
    /// Cancel flag of the newest walk, set when another open starts or the viewer closes.
    walk_cancel: Arc<AtomicBool>,
    folder_list: FolderList,
    /// The folder list was open last pass.
    list_was_open: bool,
    /// Pointer input reaches the image again from this time on (set when the folder list closes).
    pointer_from: Option<Instant>,
    /// Landing frame of a folder open, applied when header order arrives unless the user moved first.
    land: Option<Land>,
    /// Neighbour folders made ready in the background, by folder path.
    prepared: HashMap<PathBuf, Prepared>,
    /// Size of the last shown image: keep-view carries zoom and pan only to an image of this size.
    view_dims: Option<(usize, usize)>,
    /// Pixel size the fit copies are made for.
    screen: (usize, usize),
    /// Release channel the update check follows.
    channel: Channel,
    /// A newer version is out: the status line flags it and U opens its page.
    update: Option<Version>,
    /// Answer of the update check running in the background.
    update_rx: Option<Receiver<Result<Option<Version>, update::Failed>>>,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Viewer {
    fn new(ctx: egui::Context, settings: Settings, config: PathBuf) -> Viewer {
        // Ctrl +/- must not rescale the UI: 100% zoom depends on a fixed pixels-per-point.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let wake = ctx.clone();
        let (notes_tx, notes) = channel();
        let (folder_jobs, jobs) = channel();
        let (found_tx, found) = channel();
        let (c, f) = (ctx.clone(), found_tx.clone());
        std::thread::spawn(move || folder_worker(jobs, f, c));
        let (saver, save_rx) = channel();
        let (saved_tx, saved) = channel();
        let (c, n) = (ctx.clone(), notes_tx.clone());
        std::thread::spawn(move || settings_saver(config, save_rx, saved_tx, n, c));
        let (channel, bad_channel) = update::effective_channel(&settings.update_channel, &update::running());
        let bad_channel = bad_channel.then(|| "update_channel in kcfits.toml is not stable, beta or alpha; following this build's channel".to_string());
        let c = ctx.clone();
        std::thread::spawn(move || {
            // One message, so neither startup notice replaces the other.
            let notes: Vec<String> = bad_channel.into_iter().chain(stale_registration()).collect();
            if !notes.is_empty() {
                let _ = notes_tx.send(notes.join("   "));
                c.request_repaint();
            }
        });
        let cache_budget = if settings.ram_budget_mb > 0 { (settings.ram_budget_mb as usize).saturating_mul(1 << 20) } else { default_budget() };
        Viewer {
            loader: Loader::new(LOAD_WORKERS, move || wake.request_repaint()),
            ctx,
            dir: PathBuf::new(),
            files: Vec::new(),
            current: 0,
            direction: 1,
            by_filter: true,
            headers: None,
            incoming: None,
            frames: HashMap::new(),
            errors: HashMap::new(),
            previews: Previews::default(),
            scan_gen: 0,
            scan_started: None,
            scan_secs: 0.0,
            cache_budget,
            bayer: Bayer::Header,
            shown: None,
            shown_id: 0,
            lut: None,
            fit_tex: None,
            tiles: HashMap::new(),
            tiles_key: None,
            lock: None,
            stretch_on: true,
            history: History::default(),
            back_to: None,
            rejected_mode: false,
            open_gen: 0,
            pending: None,
            folder_gen: 0,
            move_running: false,
            on_screen: None,
            titled: PathBuf::new(),
            index: HashMap::new(),
            found_tx,
            watcher: None,
            folder_jobs,
            found,
            keep_view: settings.keep_view,
            save_seq: 0,
            saver,
            saved,
            notes,
            view: None,
            zoom_pct: 0.0,
            info: false,
            hud: false,
            help: false,
            fullscreen: false,
            flip_started: None,
            flip_ms: 0.0,
            present_from: None,
            present_ms: 0.0,
            render_ms: 0.0,
            flip_source: "",
            last_pass: Instant::now(),
            moving: false,
            move_ms: 0.0,
            move_worst_ms: 0.0,
            notice: String::new(),
            tree: None,
            walk: None,
            walk_cancel: Arc::new(AtomicBool::new(false)),
            folder_list: FolderList::default(),
            list_was_open: false,
            pointer_from: None,
            land: None,
            prepared: HashMap::new(),
            view_dims: None,
            screen: (3840, 2160),
            channel,
            update: update::flag(&settings, &update::running()),
            update_rx: None,
            settings,
        }
    }

    /// Starts the daily update check in the background when it is due. Nothing waits for it: a
    /// check still running when the viewer closes ends with the process, and the attempt is
    /// already on disk.
    fn check_for_update(&mut self) {
        if !update::begin(&mut self.settings, unix_now()) {
            return;
        }
        self.save_settings();
        let (tx, rx) = channel();
        self.update_rx = Some(rx);
        let (channel, ctx) = (self.channel, self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(update::check(channel));
            ctx.request_repaint();
        });
    }

    /// Records the answer of the update check. A failed check, or one whose thread died, is silent
    /// and changes nothing: the start already put the next attempt an hour away.
    fn receive_update(&mut self) {
        let result = match self.update_rx.as_ref().map(|rx| rx.try_recv()) {
            None | Some(Err(TryRecvError::Empty)) => return,
            Some(Err(TryRecvError::Disconnected)) => Err(update::Failed),
            Some(Ok(result)) => result,
        };
        self.update_rx = None;
        if let Ok(found) = result {
            self.settings.update_checked = unix_now();
            self.settings.update_found = update::merged(self.settings.update_found, found, self.channel, &update::running());
            self.update = self.settings.update_found;
            self.save_settings();
        }
    }

    /// Opens a file (its folder only), or a folder and every image folder under it, with no Bayer
    /// override, in the folder view. It supersedes any open still running.
    fn open(&mut self, path: &Path) {
        let cancel = self.new_walk();
        if let Some(req) = self.next_req(path, Via::User) {
            self.spawn_open(req, Some(cancel));
        }
    }

    /// Stops the running walk and returns the cancel flag for the next one.
    fn new_walk(&mut self) -> Arc<AtomicBool> {
        self.cancel_walk();
        self.walk_cancel = Arc::new(AtomicBool::new(false));
        self.walk_cancel.clone()
    }

    /// A new open request for `path`, superseding every earlier one. An open from inside the viewer
    /// (`via` other than User) never supersedes a user open still running: it is refused with a
    /// notice, and the user's open goes on.
    fn next_req(&mut self, path: &Path, via: Via) -> Option<OpenReq> {
        if let (Some((Via::User, p)), false) = (&self.pending, via == Via::User) {
            self.notice = format!("still opening {}", p.display());
            return None;
        }
        self.open_gen += 1;
        Some(OpenReq { gen: self.open_gen, path: path.to_path_buf(), bayer: Bayer::Header, rejected: false, back_to: None, via, note: None })
    }

    /// True, with a notice, while an open is still running. Keys that act on the folder on screen
    /// or start an open of their own are refused until it is applied: the files on screen still
    /// belong to the folder being left.
    fn refused_while_opening(&mut self) -> bool {
        let Some((_, p)) = &self.pending else { return false };
        self.notice = format!("still opening {}; key ignored", p.display());
        true
    }

    /// Resolves and lists `req.path` off the UI thread; `opened` applies the result. With `walk`,
    /// a folder is walked for image folders instead (`Found::Walking`).
    fn spawn_open(&mut self, req: OpenReq, walk: Option<Arc<AtomicBool>>) {
        self.notice = format!("opening {}", req.path.display());
        self.pending = Some((req.via, req.path.clone()));
        let (tx, ctx, rejected_dir) = (self.found_tx.clone(), self.ctx.clone(), self.settings.rejected_dir.clone());
        std::thread::spawn(move || {
            let c = ctx.clone();
            let wake = move || c.request_repaint();
            let found = match walk {
                Some(cancel) if req.path.is_dir() => {
                    let began = Instant::now();
                    Found::Walking(req.gen, req.path.clone(), began, tree::walk(&req.path, &rejected_dir, cancel, wake))
                }
                _ => {
                    let result = resolve_open(&req.path, req.via == Via::Tree, wake);
                    Found::Opened(req, result)
                }
            };
            if tx.send(found).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    /// Stops the running walk; its later events are never read.
    fn cancel_walk(&mut self) {
        self.walk_cancel.store(true, Atomic::Relaxed);
        self.walk = None;
    }

    /// Shows a resolved folder, unless a newer open was asked for meanwhile. A failed open keeps
    /// the folder on screen.
    fn opened(&mut self, req: OpenReq, result: Result<Opening, String>) {
        if req.gen != self.open_gen {
            return;
        }
        self.pending = None;
        let (dir, file, paths, watcher) = match result {
            Ok(o) => o,
            Err(_) if req.rejected => return self.notice = "no rejected frames in this folder".into(),
            Err(e) => return self.notice = e,
        };
        if req.via == Via::User {
            // A file opened by the user: that folder only, no folder navigation.
            self.leave_tree();
        }
        // Show at once in name order; header order arrives from a background thread, and a folder
        // open then lands on its first frame in that order (or where the user left it).
        self.show_folder(dir, &req, paths.iter().cloned().map(Entry::placeholder).collect(), file.as_ref(), None);
        match watcher {
            Ok(w) => self.watcher = Some(w),
            Err(e) => self.notice = format!("not watching this folder (F5 re-reads it): {e}"),
        }
        if let Some(f) = file.as_ref().filter(|f| !paths.contains(f)) {
            self.notice = format!("{} is not an image in this folder; showing the first frame", f.display());
        }
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            if tx.send(read_entries(paths)).is_ok() {
                ctx.request_repaint();
            }
        });
        self.headers = Some(rx);
    }

    /// The one sequence that enters a folder: `enter`, then `files` shown on `file` when given,
    /// else on the landing frame (where the user left a tree folder, else the first). `frame` is a
    /// decoded frame of the list kept from before; one built with another Bayer override is dropped.
    fn show_folder(&mut self, dir: PathBuf, req: &OpenReq, files: Vec<Entry>, file: Option<&PathBuf>, frame: Option<(PathBuf, Arc<Frame>)>) {
        self.enter(dir.clone(), req);
        self.files = files;
        self.reindex();
        let land = self.land_for(&dir);
        self.current = match file {
            Some(f) => self.index_of(Some(f)),
            None => landing(&self.files, &land),
        };
        self.land = file.is_none().then_some(land);
        if let Some((path, frame)) = frame.filter(|(p, f)| f.bayer == self.bayer && self.find(p).is_some()) {
            self.store_preview(path.clone(), frame.preview.clone());
            self.frames.insert(path, frame);
        }
        self.flip_started = Some(Instant::now());
        self.request_frames();
    }

    /// Leaves the current folder for `dir`: remembers where the user was, drops the old folder's
    /// caches, watch and per-folder modes (stretch lock, Bayer override, rejected view unless
    /// `req` asks for it), and moves the tree's current folder to `dir`.
    fn enter(&mut self, dir: PathBuf, req: &OpenReq) {
        self.remember();
        self.keep_as_prepared();
        self.pending = None;
        self.dir = dir;
        self.rejected_mode = req.rejected;
        self.back_to = req.back_to.clone();
        self.notice = req.note.clone().unwrap_or_default();
        self.watcher = None;
        self.folder_gen = self.loader.new_folder();
        self.frames.clear();
        self.errors.clear();
        self.bayer = req.bayer;
        self.loader.set_bayer(req.bayer);
        // The scan starts once header order is known (`sort`); until then nothing of the old folder may land.
        self.previews.clear();
        self.scan_gen = self.loader.scan(Vec::new(), Vec::new());
        self.loader.set_preview_factor(PREVIEW_FACTOR);
        self.scan_started = Some(Instant::now());
        self.lock = None;
        self.headers = None;
        self.land = None;
        self.follow_tree();
    }

    /// Tree folder the open folder belongs to (the folder above, in the rejected view).
    fn tree_folder(&self) -> Option<PathBuf> {
        let dir = if self.rejected_mode { self.dir.parent()? } else { self.dir.as_path() };
        self.tree.as_ref()?.find(dir).map(|_| dir.to_path_buf())
    }

    /// Records the frame the user is on in the current tree folder, for coming back to it.
    fn remember(&mut self) {
        let spot = match self.rejected_mode {
            true => self.back_to.clone().map(|p| (p, 0)),
            false => self.current_path().cloned().map(|p| (p, self.current)),
        };
        if let (Some(dir), Some(spot)) = (self.tree_folder(), spot) {
            if let Some(v) = self.tree.as_mut().and_then(|t| t.visits.get_mut(&dir)) {
                *v = Some(spot);
            }
        }
    }

    /// The folder being left is prepared already: its list in header order and its current frame
    /// stay in memory (dropped by `prepare_neighbours` unless it is a neighbour of the new folder).
    /// A frame built with a Bayer override is not kept: the folder is entered again without it.
    fn keep_as_prepared(&mut self) {
        if self.rejected_mode || self.headers.is_some() {
            return;
        }
        let (Some(dir), Some(path)) = (self.tree_folder(), self.current_path().cloned()) else { return };
        let frame = self.frames.get(&path).filter(|f| f.bayer == Bayer::Header).cloned().map(|f| (path, f));
        self.prepared.insert(dir, Prepared { entries: self.files.clone(), frame });
    }

    /// Sets the tree's current folder from the open folder; the only place `Tree::at` is written,
    /// so the folder index always names the folder whose files are loaded.
    fn sync_at(&mut self) {
        let dir = self.tree_folder();
        if let Some(tree) = self.tree.as_mut() {
            tree.at = dir.and_then(|d| tree.find(&d));
        }
    }

    /// Moves the tree's current folder to the open folder, marks it visited, and prepares its neighbours.
    fn follow_tree(&mut self) {
        self.sync_at();
        let Some(dir) = self.tree_folder() else { return };
        if let Some(tree) = self.tree.as_mut() {
            tree.visits.entry(dir).or_insert(None);
        }
        self.prepare_neighbours();
    }

    /// Landing for a folder open: where the user left a tree folder, else its first frame.
    fn land_for(&self, dir: &Path) -> Land {
        let spot = self.tree.as_ref().and_then(|t| t.visits.get(dir).cloned().flatten());
        spot.map_or(Land::First, Land::At)
    }

    /// Ends folder navigation (a file was opened).
    fn leave_tree(&mut self) {
        self.tree = None;
        self.prepared.clear();
        self.loader.set_idle(Vec::new());
        self.folder_list.close();
    }

    /// PageUp / PageDown and their Ctrl forms: the next folder, or a notice at an end.
    fn nav(&mut self, nav: Nav) {
        match self.tree.as_ref().map(|t| t.step(nav)) {
            Some(Ok(i)) => self.switch_folder(i),
            Some(Err(end)) => self.notice = end.into(),
            None => {}
        }
    }

    /// Goes to folder `i` of the tree: at once from prepared data, else through a normal open.
    fn switch_folder(&mut self, i: usize) {
        let Some(dir) = self.tree.as_ref().and_then(|t| t.folders.get(i)).map(|f| f.path.clone()) else { return };
        let Some(req) = self.next_req(&dir, Via::Tree) else { return };
        self.land = None;
        match self.prepared.remove(&dir) {
            Some(p) => self.enter_prepared(req, p),
            None => self.spawn_open(req, None),
        }
    }

    /// Enters a prepared folder on the UI thread: list in header order, landing frame decoded.
    /// The watch starts off the UI thread and a fresh listing then catches changes since.
    fn enter_prepared(&mut self, req: OpenReq, p: Prepared) {
        let dir = req.path.clone();
        let mut entries = p.entries;
        let by_filter = self.by_filter;
        entries.sort_by(|a, b| order(a, b, by_filter));
        self.show_folder(dir.clone(), &req, entries, None, p.frame);
        // Header order is known: there is no later landing.
        self.land = None;
        self.start_scan();
        let (gen, ctx) = (req.gen, self.ctx.clone());
        self.background(move || Found::Watched(gen, dir.clone(), watch::watch(&dir, move || ctx.request_repaint())));
    }

    /// Keeps the preparation of the folders beside the current one, drops the rest, and queues
    /// what is missing as idle work: after tier 2, sharing the scan thread with the tier 1 scan,
    /// paused while flipping.
    fn prepare_neighbours(&mut self) {
        // Limitation: a task that finishes just before this call is queued again and runs twice; harmless, the result is replaced.
        let Some(tree) = &self.tree else { return self.loader.set_idle(Vec::new()) };
        let near: Vec<PathBuf> = tree.neighbours().into_iter().map(|i| tree.folders[i].path.clone()).collect();
        self.prepared.retain(|d, _| near.contains(d));
        let tasks = near.into_iter().filter(|d| !self.prepared.contains_key(d)).map(|d| (d.clone(), self.prep_task(d))).collect();
        self.loader.set_idle(tasks);
    }

    /// Idle task preparing folder `dir`: list, headers, sort, landing frame decode.
    fn prep_task(&self, dir: PathBuf) -> Task {
        let (land, by_filter, screen) = (self.land_for(&dir), self.by_filter, self.screen);
        let (tx, ctx) = (self.found_tx.clone(), self.ctx.clone());
        Box::new(move |gate: &Gate| {
            let Ok(paths) = list_images(&dir) else { return };
            let mut entries = Vec::with_capacity(paths.len());
            for p in paths {
                if !gate.wait() {
                    return;
                }
                entries.push(Entry::read(p));
            }
            entries.sort_by(|a, b| order(a, b, by_filter));
            let frame = match entries.get(landing(&entries, &land)) {
                Some(e) if gate.wait() => load_background(&e.path, screen, PREVIEW_FACTOR, Bayer::Header).ok().map(|f| (e.path.clone(), Arc::new(f))),
                Some(_) => return,
                None => None,
            };
            if tx.send(Found::Prepared(dir, entries, frame)).is_ok() {
                ctx.request_repaint();
            }
        })
    }

    /// Applies a move the viewer made to the kept data of folders other than the open one: the
    /// file leaves the list it was in, and a folder it entered is prepared again from disk.
    fn move_in_prepared(&mut self, from: &Path, to: &Path) {
        if let Some(p) = from.parent().and_then(|d| self.prepared.get_mut(d)) {
            p.entries.retain(|e| e.path != from);
            if p.frame.as_ref().is_some_and(|(f, _)| f == from) {
                p.frame = None;
            }
        }
        if to.parent().is_some_and(|d| self.prepared.remove(d).is_some()) {
            self.prepare_neighbours();
        }
    }

    /// Bytes held by prepared neighbour folders (their landing frames).
    fn prepared_bytes(&self) -> usize {
        self.prepared.values().filter_map(|p| p.frame.as_ref()).map(|(_, f)| f.bytes() + f.preview.bytes()).sum()
    }

    /// Applies the events of the running walk.
    fn receive_walk(&mut self) {
        let events: Vec<WalkEvent> = match &self.walk {
            Some(w) => w.rx.try_iter().collect(),
            None => return,
        };
        for e in events {
            match e {
                WalkEvent::Found(f) => self.found_folder(f),
                WalkEvent::Done { limit } => self.walk_done(limit),
            }
        }
    }

    /// A walk found an image folder: the first one of a new root opens at once, later ones join
    /// the list (F5 collects them until the walk ends).
    fn found_folder(&mut self, f: Folder) {
        let Some(walk) = self.walk.as_mut() else { return };
        if let Some(list) = walk.refresh.as_mut() {
            return list.push(f);
        }
        if !walk.started {
            walk.started = true;
            let (root, began) = (walk.root.clone(), walk.began);
            self.leave_tree();
            // The user's open became a tree; opening its first folder is the open still running.
            self.pending = None;
            self.tree = Some(Tree::new(root, began));
        }
        let Some(tree) = self.tree.as_mut() else { return };
        tree.push(f);
        let n = tree.folders.len();
        if n == 1 {
            self.switch_folder(0);
        } else if tree.at.is_some_and(|at| n == at + 2) {
            // The new folder is the current one's next neighbour.
            self.prepare_neighbours();
        }
    }

    fn walk_done(&mut self, limit: Option<String>) {
        let Some(walk) = self.walk.take() else { return };
        if let Some(found) = walk.refresh {
            self.refreshed(found, walk.began);
        } else if !walk.started {
            self.pending = None;
            self.notice = format!("no FITS or XISF files in {} or its subfolders", walk.root.display());
        }
        if let Some(reason) = limit {
            self.notice = reason;
        }
    }

    /// F5's walk (begun at `began`) ended: new folder list and counts; the user stays in the
    /// current folder if it still exists, else goes to the one now at its place.
    fn refreshed(&mut self, found: Vec<Folder>, began: Instant) {
        // Limitation: the list is swapped when the walk ends, not grown as it runs; fine at 15-200 ms per walk.
        let Some(tree) = self.tree.as_mut() else { return };
        if found.is_empty() {
            return self.notice = format!("no FITS or XISF files in {} or its subfolders any more", tree.root.display());
        }
        let was = tree.at;
        tree.set(found);
        tree.counted_from = began;
        self.prepared.clear();
        self.sync_at();
        let Some(tree) = self.tree.as_ref() else { return };
        match (tree.at, was) {
            (None, Some(i)) => {
                let i = i.min(tree.folders.len() - 1);
                self.switch_folder(i);
            }
            _ => self.prepare_neighbours(),
        }
    }

    /// F5 with a tree: walks the root again in the background.
    fn rewalk(&mut self) {
        let Some(root) = self.tree.as_ref().map(|t| t.root.clone()) else { return };
        let cancel = self.new_walk();
        let (ctx, began) = (self.ctx.clone(), Instant::now());
        let rx = tree::walk(&root, &self.settings.rejected_dir, cancel, move || ctx.request_repaint());
        self.walk = Some(Walk { root, rx, refresh: Some(Vec::new()), started: true, began });
    }

    /// Keeps the tree's counts in step with a move the viewer made (started at `started`): one
    /// image fewer where the file was, one more where it went. A move started before the walk the
    /// counts come from is in them already.
    fn count_move(&mut self, from: &Path, to: &Path, started: Instant) {
        let Some(tree) = self.tree.as_mut() else { return };
        if started < tree.counted_from {
            return;
        }
        for (path, add) in [(from, false), (to, true)] {
            if let Some(n) = path.parent().and_then(|d| tree.count_mut(d, &self.settings.rejected_dir)) {
                *n = if add { *n + 1 } else { n.saturating_sub(1) };
            }
        }
    }

    /// Rebuilds the path index after `files` changed.
    fn reindex(&mut self) {
        self.index = self.files.iter().enumerate().map(|(i, e)| (e.path.clone(), i)).collect();
    }

    /// Index of `path` in the list.
    fn find(&self, path: &Path) -> Option<usize> {
        self.index.get(path).copied()
    }

    fn current_path(&self) -> Option<&PathBuf> {
        self.files.get(self.current).map(|e| &e.path)
    }

    /// Index of `path` in the list, or 0.
    fn index_of(&self, path: Option<&PathBuf>) -> usize {
        path.and_then(|k| self.find(k)).unwrap_or(0)
    }

    fn sort(&mut self) {
        let keep = self.current_path().cloned();
        let by_filter = self.by_filter;
        self.files.sort_by(|a, b| order(a, b, by_filter));
        self.reindex();
        self.current = self.index_of(keep.as_ref());
        self.request_frames();
        if self.headers.is_none() {
            self.start_scan();
        }
    }

    /// (Re)starts the tier 1 scan over the list in flip order, skipping files already previewed.
    fn start_scan(&mut self) {
        let paths: Vec<PathBuf> = self.files.iter().map(|e| e.path.clone()).collect();
        let done = paths.iter().map(|p| self.previews.contains(p)).collect();
        self.loader.scan_centre(self.current);
        self.scan_gen = self.loader.scan(paths, done);
    }

    /// Stores a tier 1 preview of a file in the list, inside what the budget leaves after tier 2.
    fn store_preview(&mut self, path: PathBuf, preview: Arc<Preview>) {
        if self.previews.contains(&path) {
            return;
        }
        if self.find(&path).is_none() {
            return;
        }
        let index = &self.index;
        let tier2: usize = self.frames.values().map(|f| f.bytes()).sum();
        let limit = self.cache_budget.saturating_sub(tier2 + self.prepared_bytes());
        let current = self.current;
        if self.previews.insert(path, preview, limit, |p| index.get(p).map_or(usize::MAX, |&i| i.abs_diff(current))) {
            self.loader.set_preview_factor(PREVIEW_FACTOR_SMALL);
        }
    }

    /// Index range of the filter group containing the current frame.
    fn group(&self) -> (usize, usize) {
        let filter = &self.files[self.current].filter;
        let start = self.files[..self.current].iter().rposition(|e| &e.filter != filter).map_or(0, |i| i + 1);
        let end = self.files[self.current..].iter().position(|e| &e.filter != filter).map_or(self.files.len(), |i| self.current + i);
        (start, end)
    }

    fn go(&mut self, index: isize) {
        // The user moved: a pending folder landing no longer applies.
        self.land = None;
        let index = index.clamp(0, self.files.len() as isize - 1) as usize;
        if index != self.current {
            self.direction = if index > self.current { 1 } else { -1 };
            self.current = index;
            self.flip_started = Some(Instant::now());
            self.notice.clear();
            self.request_frames();
        }
    }

    /// Forgets everything cached for a file.
    fn forget(&mut self, path: &Path) {
        self.frames.remove(path);
        self.errors.remove(path);
        self.previews.remove(path);
    }

    /// Removes entry `i` from the list. If it was the current frame, the next one in the
    /// direction of travel becomes current (the previous one at the end of the list).
    fn drop_entry(&mut self, i: usize) {
        let e = self.files.remove(i);
        self.reindex();
        self.forget(&e.path);
        let at_end = self.direction < 0 || i == self.files.len();
        if i < self.current || (i == self.current && at_end && i > 0) {
            self.current -= 1;
        }
        if i == self.current {
            self.flip_started = Some(Instant::now());
        }
        self.request_frames();
    }

    /// Adds a file at its sorted place, or refreshes it if it changed on disk. The current frame
    /// stays current. Returns true if the list gained or changed a file.
    fn upsert(&mut self, e: Entry) -> bool {
        let keep = self.current_path().cloned();
        if let Some(i) = self.find(&e.path) {
            if self.files[i].stamp == e.stamp {
                return false;
            }
            self.files.remove(i);
            self.forget(&e.path);
        }
        insert_sorted(&mut self.files, e, self.by_filter);
        self.reindex();
        self.current = self.index_of(keep.as_ref());
        self.request_frames();
        true
    }

    /// Applies a result of the folder thread. Returns true if the scan needs new files.
    fn apply(&mut self, found: Found) -> bool {
        match found {
            Found::Entry(e) if e.path.parent() == Some(self.dir.as_path()) => {
                // A load that found the file missing was wrong (it was moved back meanwhile): load again.
                if self.errors.get(&e.path).is_some_and(|x| x == VANISHED) {
                    self.errors.remove(&e.path);
                }
                self.upsert(e)
            }
            Found::Gone(path) => {
                if let Some(i) = self.find(&path) {
                    if i == self.current {
                        self.notice = "skipped a frame that was moved or deleted outside the viewer".into();
                    }
                    self.drop_entry(i);
                }
                false
            }
            Found::Opened(req, result) => {
                self.opened(req, result);
                false
            }
            Found::Moved(entry, unrejecting, t, result) => {
                self.moved(entry, unrejecting, t, result);
                false
            }
            Found::Undone(m, data, t, result) => self.undone(m, data, t, result),
            Found::Walking(gen, root, began, rx) => {
                if gen == self.open_gen {
                    self.walk = Some(Walk { root, rx, refresh: None, started: false, began });
                }
                false
            }
            Found::Prepared(dir, entries, frame) => {
                let near = self.tree.as_ref().is_some_and(|t| t.neighbours().iter().any(|&i| t.folders[i].path == dir));
                // Data kept in memory from the user's own visit is newer than a background read.
                if near {
                    self.prepared.entry(dir).or_insert(Prepared { entries, frame });
                }
                false
            }
            Found::Watched(gen, dir, result) => {
                if gen == self.open_gen && dir == self.dir {
                    match result {
                        Ok(w) => self.watcher = Some(w),
                        Err(e) => self.notice = format!("not watching this folder (F5 re-reads it): {e}"),
                    }
                    self.relist();
                }
                false
            }
            Found::Listing(dir, listed) if dir == self.dir => {
                let (missing, vanished) = reconcile(&self.files, &listed);
                for i in vanished.into_iter().rev() {
                    self.drop_entry(i);
                }
                for path in missing {
                    let _ = self.folder_jobs.send(FolderJob::Stat(path));
                }
                false
            }
            // Results for a folder no longer open.
            Found::Entry(_) | Found::Listing(..) => false,
        }
    }

    /// F5, or a watcher that may have dropped events: re-list the folder off the UI thread.
    fn relist(&mut self) {
        if !self.dir.as_os_str().is_empty() {
            let _ = self.folder_jobs.send(FolderJob::List(self.dir.clone()));
        }
    }

    /// Delete: moves the current frame into the rejected folder, or back out of it in the rejected
    /// view, off the UI thread. It acts only on the file whose image (or "cannot show" notice) is on
    /// screen, and only one move runs at a time.
    fn reject(&mut self) {
        if self.move_running {
            return self.notice = "a move is still running; nothing else was moved".into();
        }
        let Some(entry) = self.files.get(self.current).cloned() else { return };
        self.land = None;
        if self.on_screen.as_ref() != Some(&entry.path) {
            return self.notice = "this frame is not on screen yet; nothing was moved".into();
        }
        let (unrejecting, name) = (self.rejected_mode, self.settings.rejected_dir.clone());
        self.move_running = true;
        self.notice = format!("moving {}", file_name(&entry.path));
        let t = Instant::now();
        self.background(move || {
            let result = if unrejecting { cull::unreject(&entry.path) } else { cull::reject(&entry.path, &name) };
            Found::Moved(entry, unrejecting, t, result.map_err(|e| why(&e)))
        });
    }

    /// Runs `job` on its own thread and delivers its result with the folder results.
    fn background(&self, job: impl FnOnce() -> Found + Send + 'static) {
        let (tx, ctx) = (self.found_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            if tx.send(job()).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    /// A reject or un-reject finished: drops the file from the list (the next frame shows), or
    /// reports why nothing moved.
    fn moved(&mut self, entry: Entry, unrejecting: bool, t: Instant, result: Result<Move, String>) {
        self.move_running = false;
        let m = match result {
            Ok(m) => m,
            Err(e) => return self.notice = format!("cannot move {}: {e}", file_name(&entry.path)),
        };
        let path = entry.path.clone();
        self.count_move(&m.from, &m.to, t);
        // The user may have left the file's folder before the move finished.
        self.move_in_prepared(&m.from, &m.to);
        self.history.push(m, (entry, unrejecting));
        if let Some(i) = self.find(&path) {
            let was_current = i == self.current;
            self.drop_entry(i);
            if was_current && !self.files.is_empty() {
                // The flip time then covers the whole Delete: the move and the next image.
                self.flip_started = Some(t);
            }
        }
        if unrejecting && self.rejected_mode && self.files.is_empty() {
            self.toggle_view();
        }
        self.notice = format!("{} previous frame, Ctrl+Z undoes", if unrejecting { "restored" } else { "rejected" });
    }

    /// Ctrl+Z: moves the last moved file back, off the UI thread, and shows it.
    fn undo(&mut self) {
        if self.move_running {
            return self.notice = "a move is still running; nothing was undone".into();
        }
        let Some((m, data)) = self.history.pop() else {
            let failed = self.history.failed().len();
            return self.notice = if failed > 0 { format!("nothing left to undo ({failed} set aside)") } else { "nothing to undo".into() };
        };
        self.move_running = true;
        self.land = None;
        self.notice = format!("undoing {}", file_name(&m.from));
        let t = Instant::now();
        self.background(move || {
            // The restored file's header is read here, so it sorts into its group.
            let result = cull::restore(&m).map(|()| Entry::read(m.from.clone())).map_err(|e| why(&e));
            Found::Undone(m, data, t, result)
        });
    }

    /// An undo finished: shows the restored file, or sets the move aside so the next Ctrl+Z goes
    /// on with the one before it. Returns true if the scan needs the file.
    fn undone(&mut self, m: Move, data: Undo, started: Instant, result: Result<Entry, String>) -> bool {
        self.move_running = false;
        let entry = match result {
            Ok(e) => e,
            Err(e) => {
                self.notice = format!("cannot undo {}: {e}. Set aside; Ctrl+Z goes on with the move before it", m.to.display());
                self.history.set_aside(m, data, e);
                return false;
            }
        };
        self.count_move(&m.to, &m.from, started);
        self.move_in_prepared(&m.to, &m.from);
        if m.from.parent() != Some(self.dir.as_path()) {
            let Some(mut req) = self.next_req(&m.from, Via::Inside) else {
                self.notice = format!("restored {}; {}", file_name(&m.from), self.notice);
                return false;
            };
            req.rejected = data.1;
            // Undoing a move made in another folder of the tree goes to that folder and says so.
            let folder = if data.1 { m.from.parent().and_then(Path::parent) } else { m.from.parent() };
            if let Some(tree) = self.tree.as_ref() {
                if let Some(i) = folder.and_then(|f| tree.find(f)).filter(|&i| Some(i) != tree.at) {
                    req.note = Some(format!("undone in folder {}", if tree.rels[i].is_empty() { "." } else { &tree.rels[i] }));
                }
            }
            self.spawn_open(req, None);
            return false;
        }
        self.notice = "undone".into();
        let path = entry.path.clone();
        self.upsert(entry);
        self.current = self.index_of(Some(&path));
        self.flip_started = Some(Instant::now());
        self.request_frames();
        true
    }

    /// V: switches between the folder and its rejected subfolder, keeping the Bayer override.
    fn toggle_view(&mut self) {
        if self.rejected_mode {
            let back = self.back_to.clone().unwrap_or_else(|| self.dir.parent().unwrap_or(Path::new(".")).to_path_buf());
            let Some(mut req) = self.next_req(&back, Via::Inside) else { return };
            req.bayer = self.bayer;
            self.spawn_open(req, None);
        } else if !self.dir.as_os_str().is_empty() {
            let rejected = self.dir.join(&self.settings.rejected_dir);
            let Some(mut req) = self.next_req(&rejected, Via::Inside) else { return };
            (req.bayer, req.rejected, req.back_to) = (self.bayer, true, self.current_path().cloned());
            self.spawn_open(req, None);
        }
    }

    /// B: next Bayer override. Decoded frames are rebuilt from the pixels in memory; previews
    /// have to be made again from the files.
    fn cycle_bayer(&mut self) {
        self.bayer = self.bayer.next(&self.settings.bayer_default);
        self.loader.set_bayer(self.bayer);
        self.lock = None;
        self.loader.rederive(self.frames.iter().map(|(p, f)| (p.clone(), f.clone())).collect());
        self.previews.clear();
        self.loader.set_preview_factor(PREVIEW_FACTOR);
        if self.headers.is_none() {
            self.start_scan();
        }
    }

    /// Bytes of one decoded frame of this folder, once one has been seen.
    fn frame_bytes(&self) -> usize {
        self.frames.values().map(|f| f.bytes()).max().unwrap_or(0)
    }

    /// Keeps the frames around the current one, drops the rest, and asks the loader for what is missing.
    fn request_frames(&mut self) {
        let at = |offset: isize| {
            let i = self.current as isize + offset * self.direction;
            (i >= 0).then(|| self.files.get(i as usize)).flatten().map(|e| e.path.clone())
        };
        let n = window_len(self.cache_budget.saturating_sub(self.prepared_bytes()), self.frame_bytes());
        let window: Vec<PathBuf> = WINDOW[..n].iter().filter_map(|&o| at(o)).collect();
        self.frames.retain(|path, _| window.contains(path));
        self.errors.retain(|path, _| window.contains(path));
        let missing = window.into_iter().filter(|p| !self.frames.contains_key(p) && !self.errors.contains_key(p)).collect();
        self.loader.want(missing);
        self.loader.scan_centre(self.current);
    }

    fn receive(&mut self) {
        if let Some(path) = self.incoming.as_ref().and_then(|rx| rx.try_iter().last()) {
            self.open(&path);
            self.ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
        // Notes of one pass share the line; none replaces another.
        let notes: Vec<String> = self.notes.try_iter().collect();
        if !notes.is_empty() {
            self.notice = notes.join("   ");
        }
        self.receive_update();
        while let Ok(msg) = self.loader.results.try_recv() {
            let (path, result) = match msg {
                Msg::Frame(gen, path, result) if gen == self.folder_gen => (path, result),
                // Requested for a folder no longer open.
                Msg::Frame(..) => continue,
                Msg::Preview(gen, path, Ok(preview)) if gen == self.scan_gen => {
                    self.store_preview(path, preview);
                    continue;
                }
                // Stale scans and files the scan could not decode: nothing to keep.
                Msg::Preview(..) => continue,
            };
            match result {
                // Built before the Bayer override changed: dropped, and loaded again if still wanted.
                Ok(frame) if frame.bayer != self.bayer => {}
                Ok(frame) => {
                    self.store_preview(path.clone(), frame.preview.clone());
                    self.frames.insert(path, frame);
                }
                // The folder thread checks the file is really gone before it leaves the list.
                Err(e) if e == VANISHED => self.vanished(path),
                Err(e) => drop(self.errors.insert(path, e)),
            }
        }
        if let Some(entries) = self.headers.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.headers = None;
            // Frames moved away while the headers were being read stay out; files the watcher added meanwhile stay in.
            let have: HashSet<&PathBuf> = self.files.iter().map(|e| &e.path).collect();
            let mut merged: Vec<Entry> = entries.into_iter().filter(|e| have.contains(&e.path)).collect();
            let read: HashSet<PathBuf> = merged.iter().map(|e| e.path.clone()).collect();
            merged.extend(self.files.iter().filter(|e| !read.contains(&e.path)).cloned());
            let keep = self.current_path().cloned();
            self.files = merged;
            self.current = self.index_of(keep.as_ref());
            self.sort();
            if let Some(land) = self.land.take() {
                // Nobody moved since the open: land on the first frame in header order (or where the user left).
                self.current = landing(&self.files, &land);
                self.flip_started = Some(Instant::now());
                self.request_frames();
            }
        }
        self.receive_walk();
        self.receive_folder();
        // Results for frames no longer near the current one are dropped here.
        self.request_frames();
        if let Some(t) = self.scan_started {
            let (done, total) = self.loader.scan_progress();
            if total > 0 && done == total {
                self.scan_secs = t.elapsed().as_secs_f64();
                self.scan_started = None;
            }
        }
    }

    /// A load found `path` missing. The folder thread checks it is really gone before it leaves
    /// the list (an undo may have put it back meanwhile); until then it is not loaded again.
    fn vanished(&mut self, path: PathBuf) {
        self.errors.insert(path.clone(), VANISHED.into());
        let _ = self.folder_jobs.send(FolderJob::Stat(path));
    }

    /// Watch events go to the folder thread; its results update the list.
    fn receive_folder(&mut self) {
        let mut rescan = false;
        if let Some((_, changes)) = &self.watcher {
            for change in changes.try_iter() {
                match change {
                    Change::Upsert(p) | Change::Removed(p) => drop(self.folder_jobs.send(FolderJob::Stat(p))),
                    Change::Rescan => rescan = true,
                }
            }
        }
        if rescan {
            self.relist();
        }
        let mut added = false;
        while let Ok(found) = self.found.try_recv() {
            added |= self.apply(found);
        }
        if added && self.headers.is_none() {
            self.start_scan();
        }
    }

    /// The one place keyboard input reaches the viewer. Returns whether the viewer takes pointer
    /// input (wheel, drag, clicks) this pass: not while the folder list is open.
    fn keys(&mut self) -> bool {
        let ctx = self.ctx.clone();
        let pressed = |key| ctx.input(|i| i.key_pressed(key));
        self.press(ctx.input(|i| once_presses(&i.events)));
        let open = self.folder_list.is_open();
        let pointer = self.pointer_allowed(open, Instant::now());
        if open {
            return false;
        }
        if let Some(path) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf())) {
            self.open(&path);
            // Explorer keeps keyboard focus after a drop; take it so the arrow keys work at once
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
        if self.files.is_empty() {
            return pointer;
        }
        let (start, end) = self.group();
        let current = self.current as isize;
        if pressed(Key::ArrowRight) {
            self.go(current + 1);
        }
        if pressed(Key::ArrowLeft) {
            self.go(current - 1);
        }
        if pressed(Key::Home) {
            self.go(start as isize);
        }
        if pressed(Key::End) {
            self.go(end as isize - 1);
        }
        if pressed(Key::ArrowDown) && self.by_filter {
            self.go(end as isize);
        }
        if pressed(Key::ArrowUp) && self.by_filter && start > 0 {
            self.current = start - 1;
            let previous = self.group().0;
            self.current = current as usize;
            self.go(previous as isize);
        }
        pointer
    }

    /// Whether pointer input reaches the image this pass: not while the folder list is open, nor
    /// for the double-click time after it closes, so the second click of a double-click on a list
    /// row never acts on the image.
    fn pointer_allowed(&mut self, list_open: bool, now: Instant) -> bool {
        if std::mem::replace(&mut self.list_was_open, list_open) && !list_open {
            let delay = self.ctx.options(|o| o.input_options.max_double_click_delay);
            self.pointer_from = Some(now + Duration::from_secs_f64(delay));
        }
        !list_open && self.pointer_from.is_none_or(|t| now >= t)
    }

    /// Once-per-press actions in order. While the folder list is open nothing acts but Esc
    /// (which closes it): no reject, undo, view switch or anything else behind the list.
    fn press(&mut self, actions: Vec<Once>) {
        for action in actions {
            if !self.folder_list.is_open() || action == Once::Escape {
                self.act(action);
            }
        }
    }

    /// One key action from `ONCE_KEYS`.
    fn act(&mut self, action: Once) {
        let ctx = self.ctx.clone();
        let opens = matches!(action, Once::NextFolder | Once::PrevFolder | Once::LastFolder | Once::FirstFolder | Once::Relist);
        if (opens || matches!(action, Once::Reject | Once::Undo | Once::ToggleView)) && self.refused_while_opening() {
            return;
        }
        match action {
            Once::Fullscreen => {
                self.fullscreen = !self.fullscreen;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
            }
            Once::Escape if self.folder_list.is_open() => self.folder_list.close(),
            Once::Escape if self.fullscreen => {
                self.fullscreen = false;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            }
            Once::Escape => ctx.send_viewport_cmd(ViewportCommand::Close),
            Once::Info => self.info = !self.info,
            Once::Help => self.help = !self.help,
            Once::Hud => {
                self.hud = !self.hud;
                self.move_worst_ms = 0.0;
            }
            Once::Relist => {
                self.relist();
                self.rewalk();
            }
            Once::NextFolder => self.nav(Nav::Next),
            Once::PrevFolder => self.nav(Nav::Prev),
            Once::LastFolder => self.nav(Nav::Last),
            Once::FirstFolder => self.nav(Nav::First),
            Once::FolderList => {
                if let Some(t) = &self.tree {
                    self.folder_list.open_at(t.at.unwrap_or(0));
                    ctx.request_repaint();
                }
            }
            Once::KeepView => {
                self.keep_view = !self.keep_view;
                self.settings.keep_view = self.keep_view;
                self.save_settings();
            }
            Once::Undo => self.undo(),
            Once::ToggleView => self.toggle_view(),
            Once::Stretch => self.stretch_on = !self.stretch_on,
            // The address holds nothing but the parsed version.
            Once::Update => {
                if let Some(v) = &self.update {
                    ctx.open_url(egui::OpenUrl::new_tab(update::release_url(v)));
                }
            }
            // The rest act on the list.
            _ if self.files.is_empty() => {}
            Once::Bayer => self.cycle_bayer(),
            Once::Reject => self.reject(),
            Once::Sort => {
                self.by_filter = !self.by_filter;
                self.sort();
            }
            Once::Lock if !self.stretch_on => self.notice = "auto-stretch is off (A); there is no stretch to lock".into(),
            Once::Lock => {
                let stats = self.current_path().and_then(|p| self.stats_of(p));
                self.lock = if self.lock.is_some() { None } else { stats };
            }
        }
    }

    /// Queues the settings for the saver thread; returns the sequence number to wait for.
    fn save_settings(&mut self) -> u64 {
        self.save_seq += 1;
        let _ = self.saver.send((self.save_seq, self.settings.clone()));
        self.save_seq
    }

    /// Keeps the window geometry current in the settings, and saves them when the window closes.
    fn track_window(&mut self) {
        let (outer, inner, maximized, fullscreen, minimized, closing) = self.ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.maximized, v.fullscreen, v.minimized, v.close_requested())
        });
        let full = fullscreen == Some(true);
        if let (Some(m), false) = (maximized, full) {
            self.settings.maximized = m;
        }
        if !full && maximized != Some(true) && minimized != Some(true) {
            if let (Some(o), Some(i)) = (outer, inner) {
                self.settings.window = Some([o.min.x, o.min.y, i.width(), i.height()]);
            }
        }
        if closing {
            let seq = self.save_settings();
            let end = Instant::now() + SAVE_ON_CLOSE;
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                match self.saved.recv_timeout(left) {
                    Ok(done) if done >= seq => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
    }

    /// Background statistics of a file, from tier 2 or tier 1.
    fn stats_of(&self, path: &Path) -> Option<Stats> {
        self.frames.get(path).map(|f| f.stats).or_else(|| self.previews.get(path).map(|p| p.stats))
    }

    /// Makes the current frame the shown one once it is decoded, or its preview until then. A
    /// newly shown image opens at fit unless keep-view is on.
    fn pick_shown(&mut self) {
        let Some(path) = self.current_path().cloned() else {
            self.shown = None;
            self.on_screen = None;
            if self.tree.is_some() {
                self.title(&self.dir.clone());
            }
            return;
        };
        self.title(&path);
        let pixels = match (self.frames.get(&path), self.previews.get(&path)) {
            (Some(f), _) => Pixels::Full(f.clone()),
            (None, Some(p)) => Pixels::Preview(p.clone()),
            (None, None) => {
                // Never leave another file's image up as if it were this one: a placeholder
                // names this file and why it is not shown.
                self.shown = None;
                let failed = self.errors.contains_key(&path);
                if failed {
                    // Nothing more will arrive for this flip.
                    self.flip_started = None;
                }
                self.on_screen = failed.then_some(path);
                return;
            }
        };
        self.on_screen = Some(path.clone());
        let stretch = self.stretch_on.then(|| self.lock.unwrap_or(pixels.stats()));
        if self.shown.as_ref().is_some_and(|s| s.path == path && s.stretch == stretch && s.pixels.same(&pixels)) {
            return;
        }
        // Keep-view carries zoom and pan only to an image of the same size.
        if self.shown.as_ref().is_none_or(|s| s.path != path) && (!self.keep_view || self.view_dims != Some(pixels.dims())) {
            self.view = None;
        }
        self.view_dims = Some(pixels.dims());
        self.shown = Some(Shown { path, pixels, stretch });
        self.shown_id += 1;
    }

    /// Window title names the current file, and the full folder path after a folder open. `path`
    /// is the folder itself when it has no frames.
    fn title(&mut self, path: &Path) {
        if self.titled != path {
            self.titled = path.to_path_buf();
            let title = match &self.tree {
                Some(_) if path == self.dir => format!("{} - KCFITS Viewer", self.dir.display()),
                Some(_) => format!("{} - {} - KCFITS Viewer", file_name(path), self.dir.display()),
                None => format!("{} - KCFITS Viewer", file_name(path)),
            };
            self.ctx.send_viewport_cmd(ViewportCommand::Title(title));
        }
    }

    fn lut(&mut self, stretch: Option<Stats>, rgb: bool) -> Arc<Lut> {
        match &self.lut {
            Some((k, lut)) if *k == (stretch, rgb) => lut.clone(),
            _ => {
                let lut = Arc::new(Lut::new(stretch, rgb));
                self.lut = Some(((stretch, rgb), lut.clone()));
                lut
            }
        }
    }

    /// Stretches the shown frame's screen-size copy (or its preview) into the fit texture, if not already there.
    fn ensure_fit(&mut self) -> Option<TextureHandle> {
        if let Some((tex, id)) = &self.fit_tex {
            if *id == self.shown_id {
                return Some(tex.clone());
            }
        }
        let s = self.shown.as_ref()?;
        let (pixels, stretch) = (s.pixels.clone(), s.stretch);
        let (low, _) = pixels.low();
        if low.w == 0 || low.h == 0 {
            return None;
        }
        let t = Instant::now();
        let lut = self.lut(stretch, low.c >= 3);
        let image = ColorImage::new([low.w, low.h], lut.paint(low, 0, 0, low.w, low.h, PIXEL_THREADS));
        let tex = upload(&self.ctx, self.fit_tex.take().map(|(t, _)| t), "fit", image, TextureOptions::LINEAR);
        self.render_ms = t.elapsed().as_secs_f64() * 1e3;
        self.fit_tex = Some((tex.clone(), self.shown_id));
        Some(tex)
    }

    /// Renders missing full-resolution tiles of the shown frame, nearest first, one tile per
    /// thread, until `budget` is spent (no limit when None). Returns true if none are left missing.
    /// A Bayer frame is demosaiced per tile at full resolution.
    fn render_tiles(&mut self, frame: &Frame, stretch: Option<Stats>, missing: &[(usize, usize)], budget: Option<Duration>) -> bool {
        let t = Instant::now();
        let lut = self.lut(stretch, frame.fit.c >= 3);
        let mut done = 0;
        for batch in missing.chunks(PIXEL_THREADS) {
            if budget.is_some_and(|b| t.elapsed() > b) {
                break;
            }
            let mut jobs: Vec<((usize, usize), Option<ColorImage>)> = batch.iter().map(|&k| (k, None)).collect();
            par_chunks(&mut jobs, 1, PIXEL_THREADS, |_, chunk| {
                for ((tx, ty), image) in chunk {
                    let (x0, y0) = (*tx * TILE, *ty * TILE);
                    let (w, h) = (TILE.min(frame.full.w - x0), TILE.min(frame.full.h - y0));
                    let px = match frame.cfa {
                        Some(cfa) => lut.paint(&debayer_crop(&frame.full, cfa, x0, y0, w, h, 1), 0, 0, w, h, 1),
                        None => lut.paint(&frame.full, x0, y0, w, h, 1),
                    };
                    *image = Some(ColorImage::new([w, h], px));
                }
            });
            for (k, image) in jobs {
                self.tiles.insert(k, self.ctx.load_texture("tile", image.unwrap(), DETAIL_OPTIONS));
            }
            done += batch.len();
            self.render_ms = t.elapsed().as_secs_f64() * 1e3;
        }
        done == missing.len()
    }

    /// Mouse and keyboard zoom and pan on the image `area`.
    fn zoom_input(&mut self, resp: &Response, area: Rect, dims: Vec2, ppp: f32) {
        let before = self.view;
        let cur = place(self.view, area, dims, ppp);
        let (scroll, pinch, hover, plus, minus, one, reset) = self.ctx.input(|i| {
            let p = |k| i.key_pressed(k);
            (i.smooth_scroll_delta().y, i.zoom_delta(), i.pointer.hover_pos(), p(Key::Plus) || p(Key::Equals), p(Key::Minus), p(Key::Num1), p(Key::R))
        });
        let anchor = hover.filter(|p| area.contains(*p)).unwrap_or(area.center());
        let mut factor = pinch * 2f32.powf(scroll / 200.0);
        if plus {
            factor *= ZOOM_STEP;
        }
        if minus {
            factor /= ZOOM_STEP;
        }
        let zoom_at = |p: Pos2, scale: f32| {
            let q = cur.centre + (p - area.center()) / cur.scale;
            let scale = place(Some(View { scale, centre: cur.centre }), area, dims, ppp).scale;
            Some(place(Some(View { scale, centre: q - (p - area.center()) / scale }), area, dims, ppp))
        };
        if factor != 1.0 {
            self.view = zoom_at(anchor, cur.scale * factor);
        }
        if one {
            self.view = zoom_at(anchor, 1.0 / ppp);
        }
        if resp.double_clicked() {
            let at_100 = self.view.is_some() && (cur.scale * ppp - 1.0).abs() < 1e-3;
            self.view = if at_100 { None } else { zoom_at(resp.interact_pointer_pos().unwrap_or(anchor), 1.0 / ppp) };
        }
        if reset {
            self.view = None;
        }
        let drag = resp.drag_delta();
        if resp.dragged() && drag != Vec2::ZERO {
            let v = place(self.view, area, dims, ppp);
            self.view = Some(place(Some(View { scale: v.scale, centre: v.centre - drag / v.scale }), area, dims, ppp));
        }
        if self.view != before {
            // Repaint at once so the next pass measures how long this view took to reach the screen.
            self.moving = true;
            self.ctx.request_repaint();
        }
    }

    /// Draws the shown frame at the current zoom and pan; zoom and pan follow the pointer only when
    /// `pointer` (see `keys`).
    fn draw_image(&mut self, painter: &Painter, resp: &Response, area: Rect, pointer: bool) {
        let Some(pixels) = self.shown.as_ref().map(|s| s.pixels.clone()) else {
            let hint = match self.current_path() {
                Some(p) => match self.errors.get(p) {
                    Some(e) => format!("cannot show {}: {e}", file_name(p)),
                    None => format!("loading {}", file_name(p)),
                },
                None if self.dir.as_os_str().is_empty() => "Drop a FITS or XISF file, or a folder, here".into(),
                None => "No frames in this folder. Ctrl+Z undoes the last move, V shows rejected frames.".into(),
            };
            painter.text(area.center(), Align2::CENTER_CENTER, hint, FontId::proportional(18.0), TEXT);
            return;
        };
        let (w, h) = pixels.dims();
        let (low, low_factor) = pixels.low();
        let dims = Vec2::new(w as f32, h as f32);
        let ppp = self.ctx.pixels_per_point();
        if pointer {
            self.zoom_input(resp, area, dims, ppp);
        }
        let v = place(self.view, area, dims, ppp);
        self.zoom_pct = v.scale * ppp * 100.0;
        // Image origin on whole physical pixels, so 100% maps each image pixel to exactly one.
        let origin = (((area.center() - v.centre * v.scale).to_vec2() * ppp).round() / ppp).to_pos2();
        let screen = |x: usize, y: usize| origin + Vec2::new(x as f32, y as f32) * v.scale;
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let span = |lo: f32, hi: f32, o: f32, len: usize| (((lo - o) / v.scale).floor().max(0.0) as usize, (((hi - o) / v.scale).ceil().max(0.0) as usize).min(len));
        let ((x0, x1), (y0, y1)) = (span(area.left(), area.right(), origin.x, w), span(area.top(), area.bottom(), origin.y, h));
        // The fit copy would show each of its pixels on more than one screen pixel: draw full-resolution tiles instead.
        let mut complete = false;
        let mut wanted = Vec::new();
        // Only the preview so far: it is drawn upscaled until the frame arrives.
        if let Some(frame) = pixels.full().filter(|_| v.scale * ppp * low_factor as f32 > 1.001 && x1 > x0 && y1 > y0) {
            if self.tiles_key != Some(self.shown_id) {
                self.tiles.clear();
                self.tiles_key = Some(self.shown_id);
            }
            let mid = ((x0 + x1) / 2 / TILE, (y0 + y1) / 2 / TILE);
            wanted = (y0 / TILE..=(y1 - 1) / TILE).flat_map(|ty| (x0 / TILE..=(x1 - 1) / TILE).map(move |tx| (tx, ty))).collect();
            wanted.sort_by_key(|&(tx, ty)| tx.abs_diff(mid.0).max(ty.abs_diff(mid.1)));
            let missing: Vec<(usize, usize)> = wanted.iter().copied().filter(|k| !self.tiles.contains_key(k)).collect();
            // A flip renders the whole view at once; pan and zoom spread new tiles over frames.
            let budget = self.flip_started.is_none().then_some(TILE_BUDGET);
            let stretch = self.shown.as_ref().and_then(|s| s.stretch);
            complete = self.render_tiles(frame, stretch, &missing, budget);
            if !complete {
                self.ctx.request_repaint();
            }
            // Limitation: drops every off-screen tile once the cache is well past the view; an LRU would keep more for panning back.
            if self.tiles.len() > 2 * wanted.len() + 32 {
                self.tiles.retain(|k, _| wanted.contains(k));
            }
        }
        if !complete {
            if let Some(tex) = self.ensure_fit() {
                let f = low_factor;
                painter.image(tex.id(), Rect::from_min_max(origin, screen(low.w * f, low.h * f)), uv, Color32::WHITE);
            }
        }
        for k in &wanted {
            if let Some(tex) = self.tiles.get(k) {
                let (tx, ty) = (k.0 * TILE, k.1 * TILE);
                let rect = Rect::from_min_max(screen(tx, ty), screen((tx + TILE).min(w), (ty + TILE).min(h)));
                painter.image(tex.id(), rect, uv, Color32::WHITE);
            }
        }
        self.finish_flip();
    }

    /// Records flip time once the current frame is on a texture, and asks for one more pass to
    /// measure when it reached the screen.
    fn finish_flip(&mut self) {
        let Some(s) = &self.shown else { return };
        if self.current_path() != Some(&s.path) {
            return;
        }
        if let Some(started) = self.flip_started.take() {
            self.flip_ms = started.elapsed().as_secs_f64() * 1e3;
            self.flip_source = match &s.pixels {
                Pixels::Preview(_) => "preview",
                Pixels::Full(f) if self.flip_ms < f.load_ms => "cached",
                Pixels::Full(_) => "from disk",
            };
            self.present_from = Some(started);
            self.ctx.request_repaint();
        }
    }

    /// Start-of-pass timing: closes the flip-to-present and pan/zoom frame measurements.
    fn pass_timing(&mut self) {
        let now = Instant::now();
        if let Some(started) = self.present_from.take() {
            self.present_ms = (now - started).as_secs_f64() * 1e3;
        }
        if std::mem::take(&mut self.moving) {
            self.move_ms = (now - self.last_pass).as_secs_f64() * 1e3;
            self.move_worst_ms = self.move_worst_ms.max(self.move_ms);
        }
        self.last_pass = now;
    }

    /// Appends the update flag to `s` between `lead` and `trail`; returns its byte range in `s`,
    /// empty when no update is known.
    fn update_flag(&self, s: &mut String, lead: &str, trail: &str) -> std::ops::Range<usize> {
        let Some(v) = &self.update else { return 0..0 };
        *s += lead;
        let start = s.len();
        *s += &format!("update {v} (U)");
        let flag = start..s.len();
        *s += trail;
        flag
    }

    /// Status line: the text at the left edge, the byte range of it drawn in the update colour,
    /// and the text at the right edge (scan progress, then filter and position).
    fn status(&self) -> (String, std::ops::Range<usize>, String) {
        let mut s = if self.rejected_mode { "REJECTED VIEW   ".to_string() } else { String::new() };
        let Some(entry) = self.files.get(self.current) else {
            if self.tree.is_some() {
                s += &format!("no frames{}   ", self.folder_status());
            }
            let flag = self.update_flag(&mut s, "", "   ");
            return (s + &self.notice, flag, String::new());
        };
        s += &entry.path.file_name().unwrap_or_default().to_string_lossy();
        s += &self.folder_status();
        if let Some(e) = self.errors.get(&entry.path) {
            s += &format!("   cannot show: {e}");
        } else if self.stats_of(&entry.path).is_none() {
            s += "   loading";
        }
        s += &format!("   zoom {:.0}%", self.zoom_pct);
        if self.keep_view {
            s += "   KEEP";
        }
        if !self.stretch_on {
            s += "   NO STRETCH";
        } else if self.lock.is_some() {
            s += "   LOCK";
        }
        if self.bayer != Bayer::Header {
            s += &format!("   bayer {}", self.bayer.name());
        }
        if self.headers.is_some() {
            s += "   reading headers";
        }
        if !self.by_filter {
            s += "   time order";
        }
        let flag = self.update_flag(&mut s, "   ", "");
        if !self.notice.is_empty() {
            s += "   ";
            s += &self.notice;
        }
        let (start, end) = self.group();
        let (done, total) = self.loader.scan_progress();
        let scan = if done < total { format!("scan {done}/{total}   ") } else { String::new() };
        let group = if entry.filter.is_empty() { String::new() } else { format!("{} ", entry.filter) };
        (s, flag, format!("{scan}{group}{}/{}   [{}/{}]", self.current - start + 1, end - start, self.current + 1, self.files.len()))
    }

    /// `   folder 3/14+  rel\path` after a folder open (`+` while the walk runs; `-` for a folder
    /// outside the tree); empty otherwise.
    fn folder_status(&self) -> String {
        let Some(t) = &self.tree else { return String::new() };
        let more = if self.walk.is_some() { "+" } else { "" };
        let at = t.at.map_or("-".into(), |i| (i + 1).to_string());
        format!("   folder {at}/{}{more}  {}", t.folders.len(), t.label())
    }

    fn info_text(&self) -> Option<String> {
        let frame = self.frames.get(self.current_path()?)?;
        let h = &frame.header;
        let colour = match frame.cfa {
            Some(cfa) => format!("Bayer {}", pattern_name(cfa)),
            None if frame.full.c >= 3 => "RGB".into(),
            None => "mono".into(),
        };
        let mut lines = vec![format!("{} x {}  {:?}  {colour}", h.width, h.height, h.fmt)];
        if self.tree.is_some() {
            lines.push(format!("{:<13}{}", "folder", self.dir.display()));
        }
        for (label, key) in [
            ("object", "OBJECT"),
            ("filter", "FILTER"),
            ("exposure", "EXPTIME"),
            ("gain", "GAIN"),
            ("offset", "OFFSET"),
            ("sensor temp", "CCD-TEMP"),
            ("time (UTC)", "DATE-OBS"),
            ("altitude", "CENTALT"),
            ("airmass", "AIRMASS"),
            ("focuser", "FOCPOS"),
            ("focuser temp", "FOCTEMP"),
            ("pier side", "PIERSIDE"),
        ] {
            if let Some(v) = h.keys.get(key) {
                lines.push(format!("{label:<13}{v}"));
            }
        }
        Some(lines.join("\n"))
    }

    fn hud_text(&self) -> String {
        let tier2: usize = self.frames.values().map(|f| f.bytes()).sum();
        let load = self.current_path().and_then(|p| self.frames.get(p)).map_or(0.0, |f| f.load_ms);
        let scan = if self.scan_started.is_some() { "running".to_string() } else { format!("{:.1} s", self.scan_secs) };
        format!(
            "flip to texture  {:.1} ms ({})\nflip to screen   {:.1} ms\nrender           {:.1} ms\nload             {load:.1} ms\npan/zoom frame   {:.1} ms, worst {:.1}\ntier 1 previews  {}, {} MB\ntier 2 frames    {}, {} MB\nfolders ready    {}, {} MB\ncache budget     {} MB\nscan             {scan}",
            self.flip_ms,
            self.flip_source,
            self.present_ms,
            self.render_ms,
            self.move_ms,
            self.move_worst_ms,
            self.previews.len(),
            self.previews.bytes() >> 20,
            self.frames.len(),
            tier2 >> 20,
            self.prepared.len(),
            self.prepared_bytes() >> 20,
            self.cache_budget >> 20,
        )
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Short reason for a failed move, for the status line.
fn why(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(80 | 183) => "a file with that name is already there".into(),
        Some(32 | 33) => "the file is open in another program".into(),
        Some(17) => "the destination is on another drive".into(),
        _ => e.to_string(),
    }
}

/// Replaces a texture's pixels, or creates it.
fn upload(ctx: &egui::Context, old: Option<TextureHandle>, name: &str, image: ColorImage, options: TextureOptions) -> TextureHandle {
    match old {
        Some(mut tex) => {
            tex.set(image, options);
            tex
        }
        None => ctx.load_texture(name, image, options),
    }
}

fn overlay(painter: &egui::Painter, corner: Pos2, anchor: Align2, text: String) {
    let galley = painter.layout_no_wrap(text, FontId::monospace(13.0), TEXT);
    let rect = anchor.anchor_size(corner, galley.size() + Vec2::splat(12.0));
    painter.rect_filled(rect, 4.0, Color32::from_black_alpha(190));
    painter.galley(rect.min + Vec2::splat(6.0), galley, TEXT);
}

impl eframe::App for Viewer {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.pass_timing();
        let screen = self.ctx.input(|i| i.viewport().monitor_size.map(|s| s * i.pixels_per_point));
        if let Some(s) = screen {
            self.screen = (s.x as usize, s.y as usize);
            self.loader.set_screen(self.screen);
        }
        // Drain loader results before handling keys, so a flip never re-requests a frame that just arrived.
        self.receive();
        // The list runs before the viewer's input: it takes the key events it handles.
        self.show_folder_list();
        let pointer = self.keys();
        self.track_window();
        self.pick_shown();

        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(BACKGROUND)).show(ui, |ui| {
            let full = ui.max_rect();
            let area = Rect::from_min_max(full.min, full.max - Vec2::new(0.0, STATUS_HEIGHT));
            let resp = ui.interact(area, egui::Id::unique("image"), Sense::click_and_drag());
            let painter = ui.painter().with_clip_rect(area);
            self.draw_image(&painter, &resp, area, pointer);
            let painter = ui.painter();
            let (left, flag, right) = self.status();
            let colour = if self.rejected_mode { REJECTED_TEXT } else { TEXT };
            let y = full.bottom() - STATUS_HEIGHT / 2.0;
            let taken = painter.text(Pos2::new(full.right() - 8.0, y), Align2::RIGHT_CENTER, right, FontId::monospace(13.0), colour);
            // a long file name is clipped where the right-hand text starts
            let room = Rect::from_min_max(Pos2::new(full.left(), area.bottom()), Pos2::new(taken.left() - 16.0, full.bottom()));
            let mut job = egui::text::LayoutJob::default();
            for (part, colour) in [(&left[..flag.start], colour), (&left[flag.clone()], UPDATE_TEXT), (&left[flag.end..], colour)] {
                job.append(part, 0.0, egui::TextFormat::simple(FontId::monospace(13.0), colour));
            }
            let galley = painter.layout_job(job);
            painter.with_clip_rect(room).galley(Pos2::new(full.left() + 8.0, y - galley.size().y / 2.0), galley, colour);
            if self.info {
                if let Some(text) = self.info_text() {
                    overlay(painter, area.left_top() + Vec2::splat(10.0), Align2::LEFT_TOP, text);
                }
            }
            if self.hud {
                overlay(painter, area.right_top() + Vec2::new(-10.0, 10.0), Align2::RIGHT_TOP, self.hud_text());
            }
            if self.help {
                let text = KEYS.iter().map(|(k, d)| format!("{k:<20}{d}")).collect::<Vec<_>>().join("\n");
                overlay(painter, area.center(), Align2::CENTER_CENTER, text);
            }
        });
    }
}

impl Viewer {
    /// Draws the folder list while it is open and applies what the user chose.
    fn show_folder_list(&mut self) {
        if !self.folder_list.is_open() {
            return;
        }
        let Some(tree) = &self.tree else { return self.folder_list.close() };
        let rows: Vec<Row> = tree
            .folders
            .iter()
            .zip(&tree.rels)
            .map(|(f, rel)| Row { rel_path: rel, frames: f.frames, rejected: f.rejected, visited: tree.visits.contains_key(&f.path) })
            .collect();
        let (at, ctx) = (tree.at, self.ctx.clone());
        let action = self.folder_list.show(&ctx, &rows, at.unwrap_or(usize::MAX));
        match action {
            Some(Action::Open(i)) => {
                self.folder_list.close();
                if Some(i) != at && !self.refused_while_opening() {
                    self.switch_folder(i);
                }
                ctx.request_repaint();
            }
            Some(Action::Close) => self.folder_list.close(),
            None => {}
        }
    }
}

impl Drop for Viewer {
    /// Quitting stops a running walk.
    fn drop(&mut self) {
        self.cancel_walk();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, filter: &str, time: &str) -> Entry {
        Entry { path: PathBuf::from(format!(r"C:\d\{name}")), filter: filter.into(), time: time.into(), stamp: None }
    }

    fn sample() -> Vec<Entry> {
        vec![
            entry("a", "R", "3"),
            entry("b", "L", "2"),
            entry("c", "R", "1"),
            entry("d", "", "~5"),
            entry("e", "L", "2"),
            entry("f", "B", "9"),
            entry("g", "L", "0"),
        ]
    }

    #[test]
    fn ordered_insert_matches_full_sort() {
        for by_filter in [true, false] {
            let mut sorted = sample();
            sorted.sort_by(|a, b| order(a, b, by_filter));
            // every insertion order of the same entries gives the sorted list
            for rotate in 0..sample().len() {
                let mut items = sample();
                items.rotate_left(rotate);
                if rotate % 2 == 1 {
                    items.reverse();
                }
                let mut list = Vec::new();
                for e in items {
                    insert_sorted(&mut list, e, by_filter);
                }
                assert_eq!(list, sorted, "by_filter {by_filter}, rotation {rotate}");
            }
        }
    }

    #[test]
    fn reconcile_finds_missing_and_vanished() {
        let files = sample();
        let mut listed: Vec<PathBuf> = files.iter().map(|e| e.path.clone()).collect();
        listed.retain(|p| !p.ends_with("b") && !p.ends_with("f"));
        listed.push(PathBuf::from(r"C:\d\new"));
        let (missing, vanished) = reconcile(&files, &listed);
        assert_eq!(missing, vec![PathBuf::from(r"C:\d\new")]);
        assert_eq!(vanished, vec![1, 5]);
        assert_eq!(reconcile(&files, &files.iter().map(|e| e.path.clone()).collect::<Vec<_>>()), (vec![], vec![]));
    }

    #[test]
    fn small_budget_shrinks_neighbour_window() {
        let frame = 60 << 20;
        assert_eq!(window_len(4096 << 20, frame), 6);
        assert_eq!(window_len(4 * frame + 1, frame), 4);
        assert_eq!(window_len(frame / 2, frame), 2, "never below current and next");
        assert_eq!(window_len(4096 << 20, 0), 2, "size unknown until the first frame");
        assert_eq!(&WINDOW[..2], &[0, 1], "the minimum is the current frame and one ahead");
    }

    fn viewer(files: Vec<Entry>, current: usize) -> Viewer {
        let config = std::env::temp_dir().join(format!("kcfits-app-test-{}.toml", std::process::id()));
        let mut v = Viewer::new(egui::Context::default(), Settings::default(), config);
        v.dir = PathBuf::from(r"C:\d");
        v.files = files;
        v.reindex();
        v.current = current;
        v
    }

    fn names(v: &Viewer) -> Vec<String> {
        v.files.iter().map(|e| e.path.file_name().unwrap().to_string_lossy().into_owned()).collect()
    }

    /// Watch results: an added file lands at its sorted place, the viewed frame stays, and a
    /// repeated event for an unchanged file (the viewer's own move back) changes nothing.
    #[test]
    fn watch_results_keep_the_current_frame() {
        let mut files = sample();
        files.sort_by(|a, b| order(a, b, true));
        let mut v = viewer(files, 3);
        let viewed = v.files[3].path.clone();
        assert!(v.apply(Found::Entry(entry("new", "L", "1"))));
        assert_eq!(v.files.len(), 8);
        assert_eq!(v.current_path(), Some(&viewed));
        let mut sorted = v.files.clone();
        sorted.sort_by(|a, b| order(a, b, true));
        assert_eq!(v.files, sorted);
        assert!(!v.apply(Found::Entry(entry("new", "L", "1"))), "unchanged file re-reported");
        assert_eq!(v.files.len(), 8);
        // another folder's result is ignored
        let mut other = entry("x", "L", "1");
        other.path = PathBuf::from(r"C:\other\x");
        assert!(!v.apply(Found::Entry(other)));
        // removal of another file keeps the viewed one; removal of the viewed one steps to the next
        v.apply(Found::Gone(PathBuf::from(r"C:\d\new")));
        assert_eq!((v.files.len(), v.current_path()), (7, Some(&viewed)));
        let next = v.files[v.current + 1].path.clone();
        v.apply(Found::Gone(viewed.clone()));
        assert_eq!(v.current_path(), Some(&next));
        assert!(!names(&v).contains(&viewed.file_name().unwrap().to_string_lossy().into_owned()));
    }

    #[test]
    fn rescan_reconciles_without_moving_the_current_frame() {
        let mut files = sample();
        files.sort_by(|a, b| order(a, b, true));
        let mut v = viewer(files, 4);
        let viewed = v.files[4].path.clone();
        let mut listed: Vec<PathBuf> = v.files.iter().map(|e| e.path.clone()).filter(|p| p != &v.files[0].path && p != &v.files[6].path).collect();
        listed.push(PathBuf::from(r"C:\d\zz"));
        v.apply(Found::Listing(PathBuf::from(r"C:\d"), listed));
        assert_eq!(v.files.len(), 5);
        assert_eq!(v.current_path(), Some(&viewed));
        // a listing of another folder is ignored
        v.apply(Found::Listing(PathBuf::from(r"C:\other"), vec![]));
        assert_eq!(v.files.len(), 5);
    }

    /// The index map matches the list.
    fn assert_index(v: &Viewer) {
        assert_eq!(v.index.len(), v.files.len());
        for (i, e) in v.files.iter().enumerate() {
            assert_eq!(v.find(&e.path), Some(i));
        }
    }

    /// A 64 x 48 FITS file with FILTER `L`.
    fn fits() -> Vec<u8> {
        let mut f = Vec::new();
        for card in ["SIMPLE  =                    T", "BITPIX  =                   16", "NAXIS   =                    2", "NAXIS1  =                   64",
            "NAXIS2  =                   48", "BZERO   =                32768", "FILTER  = 'L'", "END"]
        {
            f.extend(format!("{card:<80}").bytes());
        }
        f.resize(2880, b' ');
        f.resize(2880 + 64 * 48 * 2, 0x11);
        f.resize(f.len().div_ceil(2880) * 2880, 0);
        f
    }

    fn folder(tag: &str, names: &[&str]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kcfits-app-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for n in names {
            std::fs::write(d.join(n), fits()).unwrap();
        }
        d
    }

    /// Applies background results until `done` holds.
    fn settle(v: &mut Viewer, done: impl Fn(&Viewer) -> bool) {
        let t = Instant::now();
        while !done(v) {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out; notice: {}", v.notice);
            v.receive_walk();
            if let Ok(f) = v.found.recv_timeout(Duration::from_millis(20)) {
                v.apply(f);
            }
        }
    }

    fn opened_at(d: &Path, file: &str) -> Viewer {
        let mut v = viewer(Vec::new(), 0);
        v.dir = PathBuf::new();
        v.open(&d.join(file));
        settle(&mut v, |v| !v.files.is_empty());
        v.headers = None;
        v
    }

    /// Delete with the current file's own image or "cannot show" notice on screen.
    fn delete(v: &mut Viewer) {
        v.on_screen = v.current_path().cloned();
        v.reject();
        settle(v, |v| !v.move_running);
    }

    fn has(v: &Viewer, p: &Path) -> bool {
        v.files.iter().any(|e| e.path == p)
    }

    /// Delete acts only on the file on screen. A frame not shown yet is never
    /// moved while the previous image is up; an undecodable current file shows its own notice and
    /// may be rejected, and ends the flip.
    #[test]
    fn delete_acts_only_on_the_file_on_screen() {
        let d = folder("notshown", &["a.fits", "b.fits", "c.fits"]);
        let mut v = opened_at(&d, "a.fits");
        let a = d.join("a.fits");
        v.frames.insert(a.clone(), Arc::new(kcfits::cache::load(&a, (1920, 1080), 4, Bayer::Header).unwrap()));
        v.pick_shown();
        assert_eq!(v.on_screen.as_ref(), Some(&a));
        v.go(1); // b: not decoded, no preview
        v.pick_shown();
        assert!(v.shown.is_none(), "a must not stay on screen as if it were b");
        v.reject();
        assert!(!v.move_running && d.join("b.fits").exists() && !d.join("rejected").exists());
        v.errors.insert(d.join("b.fits"), "bad file".into());
        v.pick_shown();
        assert!(v.flip_started.is_none(), "a failed current frame ends the flip");
        assert_eq!(v.on_screen.as_ref(), Some(&d.join("b.fits")));
        v.reject();
        settle(&mut v, |v| !v.move_running);
        assert!(d.join("rejected").join("b.fits").exists() && a.exists());
        assert!(!has(&v, &d.join("b.fits")));
        assert_index(&v);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Destructive and mode keys act once per press; repeats are ignored.
    #[test]
    fn key_repeat_never_repeats_an_action() {
        let key = |key, repeat, modifiers| egui::Event::Key { key, physical_key: None, pressed: true, repeat, modifiers };
        let none = egui::Modifiers::NONE;
        let events = [
            key(Key::Delete, false, none),
            key(Key::Delete, true, none),
            key(Key::Delete, true, none),
            key(Key::Z, false, egui::Modifiers::COMMAND),
            key(Key::Z, true, egui::Modifiers::COMMAND),
            key(Key::Z, false, none),
            key(Key::V, true, none),
            key(Key::ArrowRight, false, none),
            egui::Event::Key { key: Key::V, physical_key: None, pressed: false, repeat: false, modifiers: none },
        ];
        assert_eq!(once_presses(&events), vec![Once::Reject, Once::Undo]);
    }

    /// Findings 3 and 10: a frame undone while headers are read stays in the list, with its
    /// header read, at its sorted place.
    #[test]
    fn undo_during_header_read_keeps_the_entry() {
        let d = folder("hdrrace", &["a.fits", "b.fits", "c.fits"]);
        let a = d.join("a.fits");
        let mut v = opened_at(&d, "a.fits");
        delete(&mut v);
        assert!(!a.exists());
        v.open(&d);
        settle(&mut v, |v| v.headers.is_some() && v.files.len() == 2);
        let (tx, rx) = channel();
        v.headers = Some(rx); // a slow header read still running
        let listed: Vec<PathBuf> = v.files.iter().map(|e| e.path.clone()).collect();
        v.undo();
        settle(&mut v, |v| !v.move_running);
        assert!(a.exists() && has(&v, &a));
        assert_eq!(v.files[v.find(&a).unwrap()].filter, "L", "restored entry has its header");
        tx.send(read_entries(listed)).unwrap();
        v.receive();
        assert!(v.headers.is_none());
        assert!(has(&v, &a), "header results dropped the restored frame");
        assert_eq!(names(&v), ["a.fits", "b.fits", "c.fits"]);
        assert_index(&v);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A failed undo is reported and set aside; the next Ctrl+Z restores the older move.
    #[test]
    fn failed_undo_is_set_aside() {
        let d = folder("setaside", &["1.fits", "2.fits", "3.fits"]);
        let mut v = opened_at(&d, "1.fits");
        delete(&mut v);
        delete(&mut v);
        std::fs::remove_file(d.join("rejected").join("2.fits")).unwrap();
        v.undo();
        settle(&mut v, |v| !v.move_running);
        assert!(v.notice.contains("cannot undo") && v.notice.contains("2.fits"), "{}", v.notice);
        assert_eq!(v.history.failed().len(), 1);
        v.undo();
        settle(&mut v, |v| !v.move_running);
        assert!(d.join("1.fits").exists() && has(&v, &d.join("1.fits")));
        assert_eq!(v.current_path(), Some(&d.join("1.fits")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// While a move runs, another Delete moves nothing.
    #[test]
    fn one_move_at_a_time() {
        let d = folder("inflight", &["a.fits", "b.fits"]);
        let mut v = opened_at(&d, "a.fits");
        v.on_screen = v.current_path().cloned();
        v.reject();
        assert!(v.move_running);
        v.reject();
        settle(&mut v, |v| !v.move_running);
        assert_eq!(std::fs::read_dir(d.join("rejected")).unwrap().count(), 1);
        assert!(d.join("b.fits").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Findings 11 and 12: un-reject mode comes only from V, and opening another folder clears the
    /// way back.
    #[test]
    fn rejected_view_only_through_v() {
        let d = folder("mode", &["a.fits", "b.fits"]);
        let rejected = d.join("rejected");
        std::fs::create_dir(&rejected).unwrap();
        std::fs::write(rejected.join("x.fits"), fits()).unwrap();
        // A folder that happens to be named "rejected", opened directly: Delete rejects into it.
        let mut v = opened_at(&rejected, "x.fits");
        assert!(!v.rejected_mode);
        delete(&mut v);
        assert!(rejected.join("rejected").join("x.fits").exists());
        std::fs::rename(rejected.join("rejected").join("x.fits"), rejected.join("x.fits")).unwrap();
        // V from the folder: rejected view, Delete moves back out.
        let mut v = opened_at(&d, "a.fits");
        v.toggle_view();
        settle(&mut v, |v| v.rejected_mode);
        assert_eq!(v.back_to.as_ref(), Some(&d.join("a.fits")));
        v.open(&d.join("b.fits"));
        settle(&mut v, |v| !v.rejected_mode);
        assert_eq!(v.back_to, None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A VANISHED result for a file that is back on disk keeps it in the list.
    #[test]
    fn vanished_is_confirmed_before_dropping() {
        let d = folder("vanish", &["a.fits", "b.fits"]);
        let mut v = opened_at(&d, "a.fits");
        std::fs::remove_file(d.join("b.fits")).unwrap();
        v.vanished(d.join("a.fits"));
        v.vanished(d.join("b.fits"));
        settle(&mut v, |v| v.files.len() == 1);
        assert!(has(&v, &d.join("a.fits")));
        assert!(!v.errors.contains_key(&d.join("a.fits")), "a must load again");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A missing path and a file not in the listing both give a notice.
    #[test]
    fn open_notices() {
        let d = folder("notice", &["a.fits"]);
        std::fs::write(d.join("notes.txt"), b"x").unwrap();
        let mut v = viewer(Vec::new(), 0);
        v.open(&d.join("gone.fits"));
        settle(&mut v, |v| v.notice.contains("does not exist"));
        assert!(v.files.is_empty());
        v.open(&d.join("notes.txt"));
        settle(&mut v, |v| !v.files.is_empty());
        assert!(v.notice.contains("not an image in this folder"), "{}", v.notice);
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn tree_of(n: usize) -> Tree {
        let mut t = Tree::new(PathBuf::from(r"C:\root"), Instant::now());
        for i in 0..n {
            t.push(Folder { path: PathBuf::from(format!(r"C:\root\f{i}")), frames: 1, rejected: 0 });
        }
        t.at = Some(0);
        t
    }

    #[test]
    fn folder_steps_stop_at_the_ends() {
        let mut t = tree_of(3);
        assert_eq!([Nav::Next, Nav::Prev, Nav::Last, Nav::First].map(|n| t.step(n)), [Ok(1), Err("first folder"), Ok(2), Err("first folder")]);
        t.at = Some(1);
        assert_eq!([Nav::Next, Nav::Prev, Nav::Last, Nav::First].map(|n| t.step(n)), [Ok(2), Ok(0), Ok(2), Ok(0)]);
        t.at = Some(2);
        assert_eq!([Nav::Next, Nav::Prev, Nav::Last, Nav::First].map(|n| t.step(n)), [Err("last folder"), Ok(1), Err("last folder"), Ok(0)]);
        t.at = None;
        assert_eq!([Nav::Next, Nav::Prev, Nav::Last, Nav::First].map(|n| t.step(n)), [Ok(0), Ok(2), Ok(2), Ok(0)], "outside the tree");
        assert_eq!(t.neighbours(), Vec::<usize>::new());
        t.at = Some(0);
        let one = tree_of(1);
        assert_eq!(one.step(Nav::Next), Err("last folder"));
        assert_eq!(one.step(Nav::Prev), Err("first folder"));
        assert_eq!(one.neighbours(), Vec::<usize>::new());
        assert_eq!(t.neighbours(), vec![1]);
        t.at = Some(1);
        assert_eq!(t.neighbours(), vec![2, 0]);
        assert_eq!(t.rels[2], "f2");
    }

    #[test]
    fn landing_frame_choice() {
        let mut files = sample();
        files.sort_by(|a, b| order(a, b, true));
        let path = |i: usize| files[i].path.clone();
        assert_eq!(landing(&files, &Land::First), 0);
        assert_eq!(landing(&files, &Land::At((path(4), 1))), 4, "remembered frame still there");
        assert_eq!(landing(&files, &Land::At((PathBuf::from(r"C:\d\gone"), 5))), 5, "gone: nearest index");
        assert_eq!(landing(&files, &Land::At((PathBuf::from(r"C:\d\gone"), 50))), 6, "gone past the end: last frame");
        assert_eq!(landing(&[], &Land::At((PathBuf::from(r"C:\d\gone"), 3))), 0);
    }

    /// A folder open shows the first file by name, then lands on the first frame in header order
    /// when that arrives, unless the user moved first.
    #[test]
    fn header_order_landing_unless_the_user_moved() {
        let by_name: Vec<Entry> = sample().into_iter().map(|e| Entry::placeholder(e.path)).collect();
        let mut sorted = sample();
        sorted.sort_by(|a, b| order(a, b, true));
        for (moved, land, expect) in [
            (false, Land::First, sorted[0].path.clone()),
            (false, Land::At((PathBuf::from(r"C:\d\gone"), 4)), sorted[4].path.clone()),
            (true, Land::First, by_name[1].path.clone()),
        ] {
            let mut v = viewer(by_name.clone(), 0);
            v.land = Some(land);
            let (tx, rx) = channel();
            v.headers = Some(rx);
            if moved {
                v.go(1);
            }
            tx.send(sample()).unwrap();
            v.receive();
            assert_eq!(v.current_path(), Some(&expect), "moved {moved}");
            assert!(v.land.is_none());
        }
    }

    #[test]
    fn status_path_is_cut_from_the_left() {
        assert_eq!(shorten_left(r"a\b", 10), r"a\b");
        assert_eq!(shorten_left(r"M31\2026-12-08\LIGHT\Ha", 16), "\u{2026}\\LIGHT\\Ha");
        assert_eq!(shorten_left("abcdefghij", 5), "\u{2026}ghij");
        assert_eq!(shorten_left(r"x\verylongname", 6), "\u{2026}gname", "no whole component fits");
        let mut t = tree_of(1);
        assert_eq!(t.label(), "f0");
        t.rels[0] = String::new();
        assert_eq!(t.label(), ".");
    }

    /// The list keeps only neighbour preparation; results for other folders are dropped.
    #[test]
    fn preparation_kept_only_for_neighbours() {
        let mut v = viewer(Vec::new(), 0);
        let mut t = tree_of(4);
        t.at = Some(2);
        let dir = |i: usize| t.folders[i].path.clone();
        for i in [0, 1, 3] {
            v.prepared.insert(dir(i), Prepared { entries: Vec::new(), frame: None });
        }
        let (d0, d1, d3) = (dir(0), dir(1), dir(3));
        v.tree = Some(t);
        v.prepare_neighbours();
        let mut kept: Vec<&PathBuf> = v.prepared.keys().collect();
        kept.sort();
        assert_eq!(kept, [&d1, &d3]);
        v.apply(Found::Prepared(d0.clone(), Vec::new(), None));
        assert!(!v.prepared.contains_key(&d0), "result for a folder that is not a neighbour");
        v.tree.as_mut().unwrap().at = Some(1);
        v.prepare_neighbours();
        assert!(!v.prepared.contains_key(&d3));
        v.apply(Found::Prepared(d0.clone(), Vec::new(), None));
        assert!(v.prepared.contains_key(&d0));
    }

    /// With the folder list open, no key acts but Esc, even pressed in the same pass as F.
    #[test]
    fn folder_list_blocks_every_key_but_esc() {
        let d = folder("gate", &["a.fits", "b.fits"]);
        let mut v = opened_at(&d, "a.fits");
        v.on_screen = v.current_path().cloned();
        let mut t = Tree::new(d.clone(), Instant::now());
        t.push(Folder { path: d.clone(), frames: 2, rejected: 0 });
        v.tree = Some(t);
        v.press(vec![Once::FolderList, Once::Reject]);
        assert!(v.folder_list.is_open());
        v.press(vec![Once::Reject, Once::Undo, Once::ToggleView, Once::Sort, Once::Lock, Once::NextFolder, Once::Relist]);
        assert!(!v.move_running && !v.rejected_mode && v.by_filter && v.lock.is_none() && v.walk.is_none());
        std::thread::sleep(Duration::from_millis(200));
        assert!(d.join("a.fits").exists() && !d.join("rejected").exists(), "a file moved behind the list");
        assert!(v.found.try_recv().is_err(), "background work started behind the list");
        v.press(vec![Once::Escape]);
        assert!(!v.folder_list.is_open());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Image folders `names` (relative to a new root, "" for the root) with two frames each.
    fn tree_folders(tag: &str, names: &[&str]) -> (PathBuf, Vec<Folder>) {
        let root = folder(tag, &[]);
        let folders = names
            .iter()
            .map(|n| {
                let d = root.join(n);
                std::fs::create_dir_all(&d).unwrap();
                for f in ["1.fits", "2.fits"] {
                    std::fs::write(d.join(f), fits()).unwrap();
                }
                Folder { path: d, frames: 2, rejected: 0 }
            })
            .collect();
        (root, folders)
    }

    fn at_folder(v: &mut Viewer, dir: &Path) {
        settle(v, |v| v.dir == dir && !v.files.is_empty());
    }

    /// Walk events from an older open are ignored, the first folder opens at once, later ones
    /// join, and a newer open cancels the walk.
    #[test]
    fn walk_events_build_the_tree() {
        let (root, folders) = tree_folders("walk", &["", "a", "b"]);
        let mut v = viewer(Vec::new(), 0);
        v.dir = PathBuf::new();
        v.open_gen = 3;
        let (old_tx, old_rx) = channel();
        v.apply(Found::Walking(2, root.clone(), Instant::now(), old_rx));
        assert!(v.walk.is_none() && old_tx.send(WalkEvent::Done { limit: None }).is_err(), "older walk accepted");
        let (tx, rx) = channel();
        v.apply(Found::Walking(3, root.clone(), Instant::now(), rx));
        tx.send(WalkEvent::Found(folders[0].clone())).unwrap();
        at_folder(&mut v, &root);
        tx.send(WalkEvent::Found(folders[1].clone())).unwrap();
        tx.send(WalkEvent::Found(folders[2].clone())).unwrap();
        v.receive_walk();
        assert_eq!(v.tree.as_ref().map(|t| (t.folders.len(), t.at)), Some((3, Some(0))));
        assert!(v.folder_status().starts_with("   folder 1/3+  ."), "{}", v.folder_status());
        tx.send(WalkEvent::Done { limit: Some("stopped after 5000 folders".into()) }).unwrap();
        v.receive_walk();
        assert!(v.walk.is_none() && v.notice == "stopped after 5000 folders");
        assert!(v.folder_status().starts_with("   folder 1/3  ."));
        // a newer open cancels a running walk; a file open leaves folder navigation
        let (tx, rx) = channel();
        v.open_gen += 1;
        v.apply(Found::Walking(v.open_gen, root.clone(), Instant::now(), rx));
        let flag = v.walk_cancel.clone();
        v.open(&folders[1].path.join("2.fits"));
        assert!(flag.load(Atomic::Relaxed) && v.walk.is_none());
        assert!(tx.send(WalkEvent::Done { limit: None }).is_err());
        settle(&mut v, |v| v.tree.is_none());
        assert_eq!(v.current_path(), Some(&folders[1].path.join("2.fits")));
        assert_eq!(v.folder_status(), "");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Folder moves, landing where the user left a folder, prepared neighbours, counts after a
    /// reject, and an undo made in another folder taking the user (and the folder index) there.
    #[test]
    fn folders_switch_remember_and_undo_across() {
        let (root, folders) = tree_folders("switch", &["", "a", "b"]);
        let mut v = viewer(Vec::new(), 0);
        v.dir = PathBuf::new();
        let (tx, rx) = channel();
        v.apply(Found::Walking(v.open_gen, root.clone(), Instant::now(), rx));
        for f in &folders {
            tx.send(WalkEvent::Found(f.clone())).unwrap();
        }
        tx.send(WalkEvent::Done { limit: None }).unwrap();
        at_folder(&mut v, &root);
        v.headers = None;
        let rejected = v.current_path().cloned().unwrap();
        delete(&mut v);
        assert_eq!((v.tree.as_ref().unwrap().folders[0].frames, v.tree.as_ref().unwrap().folders[0].rejected), (1, 1));
        // the next folder is prepared in the background, then entered at once
        settle(&mut v, |v| v.prepared.get(&folders[1].path).is_some_and(|p| p.frame.is_some()));
        v.nav(Nav::Next);
        assert_eq!(v.dir, folders[1].path, "a prepared folder is entered without waiting");
        assert!(v.current_path().is_some_and(|p| v.frames.contains_key(p)), "its landing frame is decoded");
        assert_eq!(v.tree.as_ref().unwrap().at, Some(1));
        v.go(1);
        let left_on = v.current_path().cloned().unwrap();
        v.nav(Nav::Last);
        at_folder(&mut v, &folders[2].path);
        v.nav(Nav::Next);
        assert_eq!(v.notice, "last folder");
        v.nav(Nav::Prev);
        at_folder(&mut v, &folders[1].path);
        assert_eq!(v.current_path(), Some(&left_on), "back where the user left the folder");
        assert!(v.tree.as_ref().unwrap().visits.contains_key(&folders[2].path));
        // undo the reject made in the root folder
        v.undo();
        settle(&mut v, |v| !v.move_running && v.dir == root && v.files.len() == 2);
        assert!(rejected.exists());
        assert_eq!(v.current_path(), Some(&rejected));
        assert_eq!(v.tree.as_ref().unwrap().at, Some(0));
        assert!(v.notice.contains("undone in folder ."), "{}", v.notice);
        assert!(v.folder_status().starts_with("   folder 1/3"));
        assert_eq!((v.tree.as_ref().unwrap().folders[0].frames, v.tree.as_ref().unwrap().folders[0].rejected), (2, 0));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Two image folders (the root and `a`) under a root opened as a tree, header order known.
    fn tree_viewer(tag: &str) -> (PathBuf, Vec<Folder>, Viewer) {
        let (root, folders) = tree_folders(tag, &["", "a"]);
        let mut v = viewer(Vec::new(), 0);
        v.dir = PathBuf::new();
        let (tx, rx) = channel();
        v.apply(Found::Walking(v.open_gen, root.clone(), Instant::now(), rx));
        for f in &folders {
            tx.send(WalkEvent::Found(f.clone())).unwrap();
        }
        tx.send(WalkEvent::Done { limit: None }).unwrap();
        at_folder(&mut v, &root);
        v.headers = None;
        (root, folders, v)
    }

    /// Applies loader results until the current frame is decoded.
    fn decoded(v: &mut Viewer, done: impl Fn(&Frame) -> bool) {
        let t = Instant::now();
        while !v.current_path().and_then(|p| v.frames.get(p)).is_some_and(|f| done(f)) {
            assert!(t.elapsed() < Duration::from_secs(20), "frame never decoded");
            v.receive();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// While a folder open is pending, the status line names the folder whose files are on screen,
    /// and Delete, Ctrl+Z, V, folder keys and F5 do nothing but say why. The index moves when the
    /// folder is entered.
    #[test]
    fn keys_wait_for_a_pending_folder_open() {
        let (root, folders, mut v) = tree_viewer("pend");
        v.loader.set_idle(Vec::new());
        v.prepared.clear();
        let x = v.current_path().cloned().unwrap();
        v.on_screen = Some(x.clone());
        v.press(vec![Once::NextFolder]);
        assert_eq!(v.dir, root, "not prepared: the open is pending");
        assert!(v.folder_status().starts_with("   folder 1/2  ."), "{}", v.folder_status());
        v.press(vec![Once::Reject, Once::Undo, Once::ToggleView, Once::PrevFolder, Once::Relist]);
        assert!(v.notice.starts_with("still opening") && v.notice.ends_with("key ignored"), "{}", v.notice);
        assert!(!v.move_running && !v.rejected_mode && v.walk.is_none());
        at_folder(&mut v, &folders[1].path);
        assert!(v.pending.is_none());
        assert!(v.folder_status().starts_with("   folder 2/2  a"), "{}", v.folder_status());
        std::thread::sleep(Duration::from_millis(200));
        assert!(x.exists() && !root.join("rejected").exists(), "a frame of the folder being left was moved");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// An open that fails (here the one an undo starts in another folder) leaves the folder index
    /// on the folder still on screen.
    #[test]
    fn failed_open_keeps_the_folder_index() {
        let (root, folders, mut v) = tree_viewer("failopen");
        delete(&mut v);
        v.nav(Nav::Next);
        at_folder(&mut v, &folders[1].path);
        v.undo();
        settle(&mut v, |v| !v.move_running);
        assert!(v.pending.is_some(), "the undo opens the root folder");
        let t = Instant::now();
        let req = loop {
            assert!(t.elapsed() < Duration::from_secs(20));
            match v.found.recv_timeout(Duration::from_millis(20)) {
                Ok(Found::Opened(req, _)) => break req,
                Ok(f) => drop(v.apply(f)),
                Err(_) => {}
            }
        };
        v.apply(Found::Opened(req, Err("cannot read the folder".into())));
        assert_eq!((v.dir.clone(), v.tree.as_ref().unwrap().at), (folders[1].path.clone(), Some(1)));
        assert!(v.pending.is_none() && v.notice == "cannot read the folder");
        assert!(v.folder_status().starts_with("   folder 2/2  a"), "{}", v.folder_status());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A reject that completes after the user left the folder is applied to the folder's kept
    /// list, and a late background preparation never replaces data kept in memory.
    #[test]
    fn late_move_reaches_the_kept_folder() {
        let (root, folders, mut v) = tree_viewer("latemove");
        settle(&mut v, |v| v.prepared.get(&folders[1].path).is_some_and(|p| p.frame.is_some()));
        decoded(&mut v, |_| true);
        let x = v.current_path().cloned().unwrap();
        v.on_screen = Some(x.clone());
        v.reject();
        v.nav(Nav::Next);
        assert_eq!(v.dir, folders[1].path);
        settle(&mut v, |v| !v.move_running);
        assert!(!x.exists());
        let kept = &v.prepared[&root];
        assert!(!kept.entries.iter().any(|e| e.path == x) && kept.frame.is_none());
        v.nav(Nav::Prev);
        assert_eq!(v.dir, root);
        assert!(!has(&v, &x) && !v.frames.contains_key(&x), "the rejected frame is shown again");
        assert_eq!(v.files.len(), 1);
        // a background result for a folder kept in memory is dropped
        let kept = v.prepared[&folders[1].path].entries.len();
        let stale = vec![Entry::placeholder(folders[1].path.join("old.fits")); kept + 1];
        v.apply(Found::Prepared(folders[1].path.clone(), stale, None));
        assert_eq!(v.prepared[&folders[1].path].entries.len(), kept);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A Bayer override is not carried back into a folder through its kept data.
    #[test]
    fn bayer_override_ends_with_the_folder() {
        let (root, folders, mut v) = tree_viewer("bayer");
        decoded(&mut v, |_| true);
        v.cycle_bayer();
        let over = v.bayer;
        assert_ne!(over, Bayer::Header);
        decoded(&mut v, |f| f.bayer == over);
        settle(&mut v, |v| v.prepared.get(&folders[1].path).is_some_and(|p| p.frame.is_some()));
        v.nav(Nav::Next);
        assert!(v.prepared[&root].frame.is_none(), "frame built with the override kept");
        v.prepared.get_mut(&root).unwrap().frame = Some((v.files[0].path.clone(), Arc::new(kcfits::cache::load(&root.join("1.fits"), (64, 64), 4, over).unwrap())));
        v.nav(Nav::Prev);
        assert_eq!((v.dir.clone(), v.bayer), (root.clone(), Bayer::Header));
        assert!(v.frames.values().all(|f| f.bayer == Bayer::Header), "frame built with the old override shown");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A pending open of a new root is not cancelled by F5 or by actions inside the old tree:
    /// they are refused with a notice, and the root open completes.
    #[test]
    fn root_open_survives_f5_and_folder_actions() {
        let (root, folders, mut v) = tree_viewer("rootopen");
        let other = folder("rootopen-new", &[]);
        v.open(&other);
        assert!(matches!(&v.pending, Some((Via::User, p)) if *p == other));
        v.act(Once::Relist);
        assert!(v.notice.starts_with("still opening") && v.walk.is_none(), "{}", v.notice);
        v.press(vec![Once::NextFolder, Once::ToggleView, Once::Undo]);
        assert!(v.next_req(&folders[1].path, Via::Tree).is_none(), "an open from inside superseded the user's");
        settle(&mut v, |v| v.pending.is_none());
        assert!(v.notice.contains("no FITS or XISF files in") && v.notice.contains("rootopen-new"), "{}", v.notice);
        assert_eq!(v.dir, root, "the folder on screen stays");
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&other).unwrap();
    }

    /// Moves started before the walk the counts come from are not counted again; the rejected
    /// folder matches in any case, ASCII or not.
    #[test]
    fn counts_skip_moves_the_walk_already_saw() {
        let mut v = viewer(Vec::new(), 0);
        v.settings.rejected_dir = "Ärger".into();
        let before = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        v.tree = Some(tree_of(2));
        let (from, to) = (PathBuf::from(r"C:\root\f0\x.fits"), PathBuf::from(r"C:\root\f0\äRGER\x.fits"));
        let counts = |v: &Viewer| (v.tree.as_ref().unwrap().folders[0].frames, v.tree.as_ref().unwrap().folders[0].rejected);
        v.count_move(&from, &to, before);
        assert_eq!(counts(&v), (1, 0), "a move the walk saw was counted twice");
        v.count_move(&from, &to, Instant::now());
        assert_eq!(counts(&v), (0, 1));
    }

    /// Pointer input waits for the double-click time after the folder list closes.
    #[test]
    fn pointer_waits_after_the_folder_list_closes() {
        let mut v = viewer(Vec::new(), 0);
        let t = Instant::now();
        assert!(v.pointer_allowed(false, t));
        assert!(!v.pointer_allowed(true, t));
        assert!(!v.pointer_allowed(false, t), "the pass the list closes");
        assert!(!v.pointer_allowed(false, t + Duration::from_millis(200)), "second click of a double-click");
        assert!(v.pointer_allowed(false, t + Duration::from_secs(1)));
    }

    /// The flag comes from the stored version alone, U acts once per press and opens only the page
    /// built from that version, and only an answer of a check changes what is stored.
    #[test]
    fn update_flag_key_and_check_result() {
        let key = |repeat, modifiers| egui::Event::Key { key: Key::U, physical_key: None, pressed: true, repeat, modifiers };
        let none = egui::Modifiers::NONE;
        assert_eq!(once_presses(&[key(false, none), key(true, none), key(false, egui::Modifiers::COMMAND)]), vec![Once::Update], "no repeat, no Ctrl+U");
        let opened = |v: &Viewer| {
            v.ctx.output(|o| o.commands.iter().filter_map(|c| if let egui::OutputCommand::OpenUrl(u) = c { Some(u.url.clone()) } else { None }).collect::<Vec<_>>())
        };
        let answer = |v: &mut Viewer, result| {
            let (tx, rx) = channel();
            v.update_rx = Some(rx);
            tx.send(result).unwrap();
            v.receive_update();
            assert!(v.update_rx.is_none());
        };
        let mut v = viewer(Vec::new(), 0);
        assert!(v.update.is_none() && v.update_rx.is_none(), "no check starts on its own in a test");
        v.press(vec![Once::Update]);
        assert!(opened(&v).is_empty() && v.status().1.is_empty() && !v.status().0.contains("update"));
        // Nothing newer, with nothing stored: still no flag.
        answer(&mut v, Ok(None));
        answer(&mut v, Ok(Some(update::running())));
        assert!(v.update.is_none() && v.settings.update_found.is_none() && v.settings.update_checked > 1_700_000_000);
        // Switched off or not due: no check starts and nothing is written.
        let before = v.settings.clone();
        v.check_for_update();
        v.settings.update_check = false;
        v.settings.update_checked = 0;
        v.check_for_update();
        assert!(v.update_rx.is_none() && v.save_seq == 2, "two answers saved, no start");
        v.settings = before;

        let newer = Version::parse("999.0.0");
        answer(&mut v, Ok(newer));
        assert!(v.settings.update_found == newer && v.update == newer);
        let (left, flag, _) = v.status();
        assert_eq!(&left[flag], "update 999.0.0 (U)");
        v.tree = Some(tree_of(1));
        v.press(vec![Once::FolderList, Once::Update]);
        assert!(v.folder_list.is_open() && opened(&v).is_empty(), "the folder list takes the key");
        v.press(vec![Once::Escape, Once::Update]);
        assert_eq!(opened(&v), ["https://github.com/chvvkumar/kc_fitsviewer/releases/tag/v999.0.0"]);
        v.tree = None;
        v.files = vec![entry("a.fits", "L", "")];
        v.notice = "note".into();
        let (left, flag, _) = v.status();
        assert!(left.ends_with("   update 999.0.0 (U)   note") && &left[flag] == "update 999.0.0 (U)", "{left}");

        // A failed check and a check thread that died change nothing: the start recorded the attempt.
        let (before, saves) = (v.settings.clone(), v.save_seq);
        answer(&mut v, Err(update::Failed));
        let (tx, rx) = channel::<Result<Option<Version>, update::Failed>>();
        v.update_rx = Some(rx);
        v.receive_update();
        assert!(v.update_rx.is_some(), "still running");
        drop(tx);
        v.receive_update();
        assert!(v.update_rx.is_none() && v.update == newer && v.settings == before && v.save_seq == saves);
        // An answer with nothing newer keeps the flag: it never lowers what is stored.
        v.settings.update_checked = 0;
        answer(&mut v, Ok(None));
        answer(&mut v, Ok(Some(update::running())));
        assert!(v.update == newer && v.settings.update_found == newer && v.settings.update_checked > 1_700_000_000);

        // At start: a stored newer version is flagged before any check. A bad channel falls back,
        // with a notice from a background thread.
        let config = std::env::temp_dir().join(format!("kcfits-app-test-update-{}.toml", std::process::id()));
        let start = |s: Settings| Viewer::new(egui::Context::default(), s, config.clone());
        let mut v = start(Settings { update_found: newer, update_channel: "nightly".into(), ..Settings::default() });
        assert!(v.update == newer && v.channel == update::running().channel());
        let t = Instant::now();
        while !v.notice.contains("update_channel") {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out; notice: {}", v.notice);
            std::thread::sleep(Duration::from_millis(5));
            v.receive();
        }
        // Not flagged: a version the channel does not see, and any version with the check switched off.
        assert!(start(Settings { update_found: Version::parse("999.0.0-beta.1"), update_channel: "stable".into(), ..Settings::default() }).update.is_none());
        assert!(start(Settings { update_found: newer, update_check: false, ..Settings::default() }).update.is_none());
    }

    /// Notes that arrive in the same pass share the line.
    #[test]
    fn notes_of_one_pass_are_joined() {
        let mut v = viewer(Vec::new(), 0);
        let (tx, rx) = channel();
        v.notes = rx;
        tx.send("first".to_string()).unwrap();
        tx.send("second".to_string()).unwrap();
        v.receive();
        assert_eq!(v.notice, "first   second");
        v.receive();
        assert_eq!(v.notice, "first   second", "no note: the line stays");
    }

    /// A toggles auto-stretch once per press. Off: the frame is drawn again from memory with no
    /// stretch, the status line says so, L does nothing, and the background figure stays.
    #[test]
    fn stretch_off_shows_the_data_straight() {
        let key = |repeat| egui::Event::Key { key: Key::A, physical_key: None, pressed: true, repeat, modifiers: egui::Modifiers::NONE };
        assert_eq!(once_presses(&[key(false), key(true)]), vec![Once::Stretch]);
        let d = folder("nostretch", &["a.fits", "b.fits"]);
        let mut v = opened_at(&d, "a.fits");
        let a = d.join("a.fits");
        v.frames.insert(a.clone(), Arc::new(kcfits::cache::load(&a, (1920, 1080), 4, Bayer::Header).unwrap()));
        v.pick_shown();
        let id = v.shown_id;
        assert!(v.stretch_on && v.shown.as_ref().unwrap().stretch.is_some());
        v.press(vec![Once::Stretch]);
        assert!(!v.stretch_on);
        v.pick_shown();
        assert!(v.shown_id > id && v.shown.as_ref().unwrap().stretch.is_none());
        let status = || v.status().0;
        assert!(status().contains("NO STRETCH") && status().contains("zoom "), "{}", status());
        v.press(vec![Once::Lock]);
        assert!(v.lock.is_none() && v.notice.contains("auto-stretch is off"), "{}", v.notice);
        v.go(1);
        assert!(!v.stretch_on, "off for every frame until toggled");
        v.press(vec![Once::Stretch]);
        assert!(v.stretch_on && !v.status().0.contains("NO STRETCH"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Off, every channel goes through the same straight curve (colour balance kept); on, the
    /// colour curves stay per channel.
    #[test]
    fn stretch_off_curves() {
        let Lut::Rgb([r, g, b]) = Lut::new(None, true) else { panic!("colour table expected") };
        assert!(r == g && g == b && r == linear_curve());
        let Lut::Rgb([r, g, _]) = Lut::new(Some([(1000, 20), (2000, 40), (3000, 60)]), true) else { panic!("colour table expected") };
        assert_ne!(r, g);
        let Lut::Grey(grey) = Lut::new(None, false) else { panic!("grey table expected") };
        assert_eq!((grey.len(), grey[0], grey[65535]), (65536, Color32::from_gray(0), Color32::from_gray(255)));
    }

    /// Zooming in a zero-sized image area does not panic and stays finite.
    #[test]
    fn zero_sized_area_zoom() {
        let dims = Vec2::new(3008.0, 3008.0);
        for size in [Vec2::new(800.0, 0.0), Vec2::new(0.0, 600.0), Vec2::ZERO] {
            let area = Rect::from_min_size(Pos2::ZERO, size);
            let cur = place(None, area, dims, 1.0);
            let v = place(Some(View { scale: cur.scale * ZOOM_STEP, centre: cur.centre }), area, dims, 1.0);
            assert!(v.scale.is_finite() && v.centre.x.is_finite() && v.centre.y.is_finite());
        }
    }
}
