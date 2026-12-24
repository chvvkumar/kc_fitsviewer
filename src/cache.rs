//! Background frame loading. The UI thread never touches the disk: it tells the `Loader` which
//! files it wants, in priority order, and receives decoded frames on a channel.
//!
//! Two tiers: tier 2 is full-resolution frames around the current one (`want`); tier 1 is a
//! small preview plus background statistics of every file in the folder (`scan`), produced by one
//! low-priority scan thread that only reads while no tier 2 work is pending. The same thread runs
//! idle tasks (`set_idle`, neighbour-folder preparation) under the same rule, interleaved with the
//! scan so the folder on screen keeps making progress.

use crate::decode::{decode, parse_header, Header};
use crate::pipeline::{downsample, downsample_cfa, fit_factor, stats, stats_cfa, Image};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::cell::Cell;
use std::time::{Duration, Instant};

/// Background median and MAD per displayed channel (R, G, B). A mono image repeats its one plane.
pub type Stats = [(u16, u16); 3];

/// The four Bayer patterns by name, as CFA colour indices in file order.
pub const BAYER_PATTERNS: [(&str, [u8; 4]); 4] =
    [("RGGB", [0, 1, 1, 2]), ("BGGR", [2, 1, 1, 0]), ("GRBG", [1, 0, 2, 1]), ("GBRG", [1, 2, 0, 1])];

/// Per-folder Bayer override for 1-plane images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bayer {
    /// The file's own pattern; mono when it names none.
    Header,
    Pattern([u8; 4]),
    Mono,
}

impl Bayer {
    /// Next in the `B` cycle: header, `default` (a pattern name), the other patterns, mono.
    pub fn next(self, default: &str) -> Bayer {
        let first = BAYER_PATTERNS.iter().position(|(n, _)| n.eq_ignore_ascii_case(default)).unwrap_or(0);
        let mut cycle = vec![Bayer::Header];
        cycle.extend((0..4).map(|i| Bayer::Pattern(BAYER_PATTERNS[(first + i) % 4].1)));
        cycle.push(Bayer::Mono);
        let at = cycle.iter().position(|b| *b == self).unwrap_or(0);
        cycle[(at + 1) % cycle.len()]
    }

    pub fn name(self) -> &'static str {
        match self {
            Bayer::Header => "header",
            Bayer::Pattern(p) => pattern_name(p),
            Bayer::Mono => "mono",
        }
    }
}

pub fn pattern_name(cfa: [u8; 4]) -> &'static str {
    BAYER_PATTERNS.iter().find(|(_, p)| *p == cfa).map_or("?", |(n, _)| n)
}

/// The CFA of an image whose `h` rows were put in reverse order.
pub fn flip_cfa(cfa: [u8; 4], h: usize) -> [u8; 4] {
    if h % 2 == 0 {
        [cfa[2], cfa[3], cfa[0], cfa[1]]
    } else {
        cfa
    }
}

/// Pattern a decoded image is shown with: the override applied to 1-plane images, then adjusted
/// for the row flip of a bottom-up file. None shows mono (1 plane) or plain RGB (3 planes).
pub fn display_cfa(h: &Header, bayer: Bayer) -> Option<[u8; 4]> {
    if h.channels != 1 {
        return None;
    }
    let cfa = match bayer {
        Bayer::Header => h.cfa,
        Bayer::Pattern(p) => Some(p),
        Bayer::Mono => None,
    }?;
    Some(if h.bottom_up { flip_cfa(cfa, h.height) } else { cfa })
}

/// Reverses the row order of every plane (bottom-up files), so the first stored row is drawn at the bottom.
// Limitation: single-threaded swap, about 5 ms per 18 MB frame; bottom-up files are rare.
fn flip_rows(img: &mut Image) {
    let w = img.w;
    if w == 0 || img.h == 0 {
        return;
    }
    for plane in img.data.chunks_mut(w * img.h) {
        let h = plane.len() / w;
        for y in 0..h / 2 {
            let (top, bottom) = plane.split_at_mut((h - 1 - y) * w);
            top[y * w..][..w].swap_with_slice(&mut bottom[..w]);
        }
    }
}

/// Display statistics: per colour for a Bayer mosaic (never mono stats of mixed colours) and for
/// RGB planes, the one plane repeated for mono.
fn colour_stats(img: &Image, cfa: Option<[u8; 4]>) -> Stats {
    let n = img.w * img.h;
    match cfa {
        Some(cfa) => stats_cfa(&img.data[..n], img.w, cfa),
        None if img.c >= 3 => std::array::from_fn(|c| stats(&img.data[c * n..][..n], img.w)),
        None => [stats(&img.data[..n], img.w); 3],
    }
}

/// Downsample factor for a Bayer mosaic: the nearest even factor not below `f`.
fn even(f: usize) -> usize {
    (f + (f & 1)).clamp(2, 254)
}

/// `img` box-averaged by `f`; a Bayer mosaic is averaged per colour into RGB (`f` must be even).
fn reduce(img: &Image, cfa: Option<[u8; 4]>, f: usize, threads: usize) -> Image {
    match cfa {
        Some(cfa) => downsample_cfa(img, cfa, f, threads),
        None => downsample(img, f, threads),
    }
}

/// Threads used for pixel work on one frame. Measured: no gain past 8 (memory-bound).
pub const PIXEL_THREADS: usize = 8;
/// Threads the scan uses for decode and downsample, so it leaves the CPU to tier 2.
// Limitation: 2 threads keep the scan disk-bound on SATA; raise it if a fast NVMe makes the scan CPU-bound.
const SCAN_THREADS: usize = 2;
/// Tier 1 preview downsample factor, and the fallback when tier 1 outgrows its share of the budget.
pub const PREVIEW_FACTOR: usize = 4;
pub const PREVIEW_FACTOR_SMALL: usize = 8;

pub const IMAGE_EXTENSIONS: [&str; 5] = ["fits", "fit", "fts", "fz", "xisf"];

pub fn is_image(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| IMAGE_EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Image files directly inside `dir` (not recursive), sorted by name. The file type comes with
/// the directory entry, so only a symlink costs an extra metadata call.
pub fn list_images(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let file = |e: &std::fs::DirEntry| e.file_type().is_ok_and(|t| t.is_file() || (t.is_symlink() && e.path().is_file()));
    let mut files: Vec<PathBuf> =
        std::fs::read_dir(dir)?.flatten().filter(|e| is_image(&e.path()) && file(e)).map(|e| e.path()).collect();
    files.sort();
    Ok(files)
}

/// Default cache budget: a quarter of physical RAM, at most 4 GiB.
pub fn default_budget() -> usize {
    #[repr(C)]
    struct MemoryStatusEx {
        len: u32,
        _load: u32,
        total_phys: u64,
        _rest: [u64; 6],
    }
    extern "system" {
        fn GlobalMemoryStatusEx(m: *mut MemoryStatusEx) -> i32;
    }
    let mut m = MemoryStatusEx { len: std::mem::size_of::<MemoryStatusEx>() as u32, _load: 0, total_phys: 0, _rest: [0; 6] };
    // SAFETY: `m` is a correctly sized MEMORYSTATUSEX with `dwLength` set.
    let total = if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 { m.total_phys } else { 8 << 30 };
    (total / 4).min(4 << 30) as usize
}

/// Tier 1 entry: the image box-averaged by `factor` (RGB for a Bayer mosaic), and background
/// statistics of the full image.
pub struct Preview {
    pub image: Image,
    pub factor: usize,
    /// Full-resolution size.
    pub w: usize,
    pub h: usize,
    pub stats: Stats,
}

impl Preview {
    pub fn bytes(&self) -> usize {
        self.image.data.len() * 2
    }
}

/// Builds a preview of `full` at `factor`, from `fit` when that is a cheap exact step on the way.
fn preview(full: &Image, cfa: Option<[u8; 4]>, fit: Option<(&Image, usize)>, factor: usize, stats: Stats, threads: usize) -> Preview {
    let factor = factor.min(full.w).min(full.h).clamp(1, 255);
    let factor = if cfa.is_some() { even(factor) } else { factor };
    let image = match fit {
        Some((fit, ff)) if factor % ff == 0 => downsample(fit, factor / ff, threads),
        _ => reduce(full, cfa, factor, threads),
    };
    Preview { image, factor, w: full.w, h: full.h, stats }
}

/// One decoded file, ready to stretch and draw.
pub struct Frame {
    pub header: Arc<Header>,
    /// Full resolution as stored (rows reversed for a bottom-up file), for zoomed views.
    pub full: Arc<Image>,
    /// Pattern `full` is demosaiced with; None for mono and 3-plane RGB.
    pub cfa: Option<[u8; 4]>,
    /// `full` box-averaged by `fit_factor` so it fits the screen; RGB for a Bayer mosaic.
    pub fit: Image,
    pub fit_factor: usize,
    pub stats: Stats,
    /// Tier 1 preview of the same file, made while the pixels were in memory.
    pub preview: Arc<Preview>,
    /// Read + decode + stats + downsample time.
    pub load_ms: f64,
    /// Bayer override the frame was built with.
    pub bayer: Bayer,
}

impl Frame {
    /// Bytes of `full` and `fit` (the preview is counted with tier 1).
    pub fn bytes(&self) -> usize {
        (self.full.data.len() + self.fit.data.len()) * 2
    }
}

/// Load error for a file that no longer exists (moved or deleted by another program).
pub const VANISHED: &str = "file no longer exists";

/// Reads a file through one open: the header first, then only the bytes it describes. A file that
/// is not a supported image is rejected after a few kilobytes, however large it is.
fn read_image(path: &Path) -> Result<Vec<u8>, String> {
    let io = |e: std::io::Error| if e.kind() == std::io::ErrorKind::NotFound { VANISHED.to_string() } else { e.to_string() };
    let mut file = std::fs::File::open(path).map_err(io)?;
    let len = file.metadata().map_err(io)?.len();
    let mut buf = Vec::new();
    let mut want = 2880 * 4u64;
    loop {
        (&mut file).take(want - buf.len() as u64).read_to_end(&mut buf).map_err(io)?;
        match parse_header(&buf) {
            // Limitation: matches decode's "truncated header" text; a typed error there would be sturdier.
            Err(e) if e == "truncated header" && buf.len() as u64 == want => {
                want = if buf.starts_with(b"XISF0100") { 16 + u32::from_le_bytes(buf[8..12].try_into().unwrap()) as u64 } else { want * 2 };
                if want <= buf.len() as u64 {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
            Ok(h) => {
                h.check_len(len)?;
                let end = (h.data_off + h.stored_len) as u64;
                if end > buf.len() as u64 {
                    buf.try_reserve_exact((end - buf.len() as u64) as usize).map_err(|_| "out of memory for file")?;
                    file.take(end - buf.len() as u64).read_to_end(&mut buf).map_err(io)?;
                }
                buf.truncate(end as usize);
                return Ok(buf);
            }
        }
    }
}

/// Decoded file, rows in display order.
fn read_decode(path: &Path, threads: usize) -> Result<(Header, Image), String> {
    let (header, mut full) = decode(&read_image(path)?, threads)?;
    if header.bottom_up {
        flip_rows(&mut full);
    }
    Ok((header, full))
}

/// Stats, fit copy and preview of a decoded image, shown with `bayer`.
fn derive(header: Arc<Header>, full: Arc<Image>, bayer: Bayer, screen: (usize, usize), preview_factor: usize, t: Instant, threads: usize) -> Frame {
    let cfa = display_cfa(&header, bayer);
    let stats = colour_stats(&full, cfa);
    let fit_factor = fit_factor(full.w, full.h, screen);
    let fit_factor = if cfa.is_some() { even(fit_factor) } else { fit_factor };
    // Limitation: factor 1 copies the image; share the buffer if small-sensor RAM use matters.
    let fit = reduce(&full, cfa, fit_factor, threads);
    let preview = Arc::new(preview(&full, cfa, Some((&fit, fit_factor)), preview_factor, stats, threads));
    Frame { header, full, cfa, fit, fit_factor, stats, preview, load_ms: t.elapsed().as_secs_f64() * 1e3, bayer }
}

pub fn load(path: &Path, screen: (usize, usize), preview_factor: usize, bayer: Bayer) -> Result<Frame, String> {
    load_with(path, screen, preview_factor, bayer, PIXEL_THREADS)
}

/// `load` for background work (idle tasks): the scan's thread count, leaving the CPU to tier 2.
pub fn load_background(path: &Path, screen: (usize, usize), preview_factor: usize, bayer: Bayer) -> Result<Frame, String> {
    load_with(path, screen, preview_factor, bayer, SCAN_THREADS)
}

fn load_with(path: &Path, screen: (usize, usize), preview_factor: usize, bayer: Bayer, threads: usize) -> Result<Frame, String> {
    let t = Instant::now();
    let (header, full) = read_decode(path, threads)?;
    Ok(derive(Arc::new(header), Arc::new(full), bayer, screen, preview_factor, t, threads))
}

/// Longest an idle task works between two scan files of the folder on screen.
const PREP_SLICE: Duration = Duration::from_millis(50);

/// Low-priority work for the scan thread. It calls `Gate::wait` before each step and stops when
/// that returns false.
pub type Task = Box<dyn FnOnce(&Gate) + Send>;

/// Handed to an idle task: lets it wait while tier 2 is busy, and tells it whether it is still wanted.
pub struct Gate<'a> {
    shared: &'a Shared,
    key: PathBuf,
    tx: &'a Sender<Msg>,
    wake: &'a (dyn Fn() + Send + Sync),
    /// Start of the task's current slice; a scan file is read once it is `PREP_SLICE` old.
    slice: Cell<Instant>,
}

impl Gate<'_> {
    /// Blocks while tier 2 has work pending or in flight, and reads one scan file of the folder on
    /// screen once the task has worked for `PREP_SLICE`. False once the task is no longer wanted
    /// (replaced by `set_idle`) or the loader is dropping: the task should return.
    pub fn wait(&self) -> bool {
        let mut s = self.shared.state.lock().unwrap();
        loop {
            if s.stop || !s.idle_keys.contains(&self.key) {
                return false;
            }
            if s.tier2_idle() {
                if self.slice.get().elapsed() < PREP_SLICE {
                    return true;
                }
                let Some(job) = take_scan(&mut s) else { return true };
                drop(s);
                scan_file(self.shared, self.tx, self.wake, job);
                self.slice.set(Instant::now());
                s = self.shared.state.lock().unwrap();
                continue;
            }
            s = self.shared.wake_workers.wait(s).unwrap();
        }
    }
}

/// What the loader sends back.
pub enum Msg {
    /// Tier 2 result, tagged with the folder generation it was requested in.
    Frame(u64, PathBuf, Result<Arc<Frame>, String>),
    /// Tier 1 result, tagged with the scan generation it belongs to.
    Preview(u64, PathBuf, Result<Arc<Preview>, String>),
}

/// The folder scan: files in flip order, which are done, and where to spread out from.
#[derive(Default)]
struct Scan {
    gen: u64,
    paths: Vec<PathBuf>,
    /// Taken by the scan, or loaded by tier 2.
    taken: Vec<bool>,
    /// Files finished (scanned, loaded by tier 2, or done before the scan started).
    finished: usize,
    centre: usize,
}

impl Scan {
    /// Nearest file to `centre` not yet taken, alternating forward and back.
    fn next(&self) -> Option<usize> {
        let n = self.paths.len();
        let c = self.centre.min(n.saturating_sub(1));
        (0..n).flat_map(|d| [c.checked_add(d), c.checked_sub(d)]).flatten().filter(|&i| i < n).find(|&i| !self.taken[i])
    }

    /// Tier 2 decoded `path`: the scan need not read it.
    fn mark(&mut self, path: &Path) {
        if let Some(i) = self.paths.iter().position(|p| p == path).filter(|&i| !self.taken[i]) {
            self.taken[i] = true;
            self.finished += 1;
        }
    }
}

struct State {
    wanted: Vec<PathBuf>,
    /// Decoded frames to rebuild with the current Bayer override, without reading the file.
    redo: Vec<(PathBuf, Arc<Frame>)>,
    busy: HashSet<PathBuf>,
    /// File the scan thread is reading; workers leave it to the scan's hand-off.
    scanning: Option<PathBuf>,
    /// Folder generation; tier 2 results carry the one current when their work was taken.
    folder: u64,
    screen: (usize, usize),
    preview_factor: usize,
    bayer: Bayer,
    scan: Scan,
    /// Idle tasks not started yet, in order, by key.
    idle: Vec<(PathBuf, Task)>,
    /// Keys of every idle task still wanted, started or not.
    idle_keys: Vec<PathBuf>,
    /// Key of the idle task the scan thread is running.
    idle_running: Option<PathBuf>,
    stop: bool,
}

impl State {
    /// No tier 2 request pending or in flight: the scan thread may work.
    fn tier2_idle(&self) -> bool {
        self.wanted.is_empty() && self.redo.is_empty() && self.busy.is_empty()
    }
}

struct Shared {
    state: Mutex<State>,
    wake_workers: Condvar,
}

pub struct Loader {
    shared: Arc<Shared>,
    pub results: Receiver<Msg>,
}

type Wake = Arc<dyn Fn() + Send + Sync>;

impl Loader {
    /// `workers` tier 2 threads plus one scan thread. `wake` runs on a worker thread after each
    /// result is sent (the UI uses it to request a repaint).
    pub fn new(workers: usize, wake: impl Fn() + Send + Sync + 'static) -> Loader {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                wanted: Vec::new(),
                redo: Vec::new(),
                busy: HashSet::new(),
                scanning: None,
                folder: 0,
                screen: (3840, 2160),
                preview_factor: PREVIEW_FACTOR,
                bayer: Bayer::Header,
                scan: Scan::default(),
                idle: Vec::new(),
                idle_keys: Vec::new(),
                idle_running: None,
                stop: false,
            }),
            wake_workers: Condvar::new(),
        });
        let (tx, results) = channel();
        let wake: Wake = Arc::new(wake);
        for _ in 0..workers.max(1) {
            let (shared, tx, wake) = (shared.clone(), tx.clone(), wake.clone());
            std::thread::spawn(move || worker(&shared, &tx, &*wake));
        }
        let shared2 = shared.clone();
        std::thread::spawn(move || scanner(&shared2, &tx, &*wake));
        Loader { shared, results }
    }

    /// Replaces the request list. Earlier entries load first; anything not listed and not
    /// already being read is forgotten, so held-down keys never build a backlog.
    pub fn want(&self, paths: Vec<PathBuf>) {
        self.shared.state.lock().unwrap().wanted = paths;
        self.shared.wake_workers.notify_all();
    }

    /// Starts a new folder generation, dropping pending tier 2 work. Returns the generation that
    /// tier 2 results requested from now on carry.
    pub fn new_folder(&self) -> u64 {
        let mut s = self.shared.state.lock().unwrap();
        s.folder += 1;
        s.wanted.clear();
        s.redo.clear();
        s.folder
    }

    /// Pixel size the fit-view copy is made for.
    pub fn set_screen(&self, screen: (usize, usize)) {
        self.shared.state.lock().unwrap().screen = screen;
    }

    /// Downsample factor for previews made from now on.
    pub fn set_preview_factor(&self, factor: usize) {
        self.shared.state.lock().unwrap().preview_factor = factor;
    }

    /// Bayer override for frames and previews made from now on.
    pub fn set_bayer(&self, bayer: Bayer) {
        self.shared.state.lock().unwrap().bayer = bayer;
    }

    /// Rebuilds already decoded frames with the current Bayer override, ahead of any file read.
    /// Results arrive as `Msg::Frame`.
    pub fn rederive(&self, frames: Vec<(PathBuf, Arc<Frame>)>) {
        self.shared.state.lock().unwrap().redo = frames;
        self.shared.wake_workers.notify_all();
    }

    /// Replaces the scan with `paths` (flip order); `done[i]` skips a file. Returns the new scan
    /// generation; results of earlier scans carry older generations. An empty list stops scanning.
    pub fn scan(&self, paths: Vec<PathBuf>, done: Vec<bool>) -> u64 {
        assert_eq!(paths.len(), done.len());
        let mut s = self.shared.state.lock().unwrap();
        let (gen, centre) = (s.scan.gen + 1, s.scan.centre);
        s.scan = Scan { gen, finished: done.iter().filter(|&&d| d).count(), paths, taken: done, centre };
        drop(s);
        self.shared.wake_workers.notify_all();
        gen
    }

    /// Index in the scan list the scan spreads out from (the current frame).
    pub fn scan_centre(&self, i: usize) {
        self.shared.state.lock().unwrap().scan.centre = i;
    }

    /// Replaces the idle tasks. They run one at a time on the scan thread, in order, ahead of the
    /// scan and only while tier 2 is idle. A running task whose key is listed again keeps running
    /// (its new copy is dropped); one whose key is not listed is told to stop at its next `wait`.
    pub fn set_idle(&self, tasks: Vec<(PathBuf, Task)>) {
        let mut s = self.shared.state.lock().unwrap();
        s.idle_keys = tasks.iter().map(|(k, _)| k.clone()).collect();
        let running = s.idle_running.clone();
        s.idle = tasks.into_iter().filter(|(k, _)| Some(k) != running.as_ref()).collect();
        drop(s);
        self.shared.wake_workers.notify_all();
    }

    /// Files finished and total in the current scan.
    pub fn scan_progress(&self) -> (usize, usize) {
        let s = self.shared.state.lock().unwrap();
        (s.scan.finished, s.scan.paths.len())
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.wake_workers.notify_all();
    }
}

fn worker(shared: &Shared, tx: &Sender<Msg>, wake: &(dyn Fn() + Send + Sync)) {
    loop {
        let (path, redo, screen, factor, bayer, gen) = {
            let mut s = shared.state.lock().unwrap();
            loop {
                if s.stop {
                    return;
                }
                let (screen, factor, bayer, gen) = (s.screen, s.preview_factor, s.bayer, s.folder);
                // Rebuilds need no disk read: they go first.
                if let Some((path, frame)) = s.redo.pop() {
                    s.busy.insert(path.clone());
                    break (path, Some(frame), screen, factor, bayer, gen);
                }
                if let Some(i) = s.wanted.iter().position(|p| !s.busy.contains(p) && s.scanning.as_ref() != Some(p)) {
                    let path = s.wanted.remove(i);
                    s.busy.insert(path.clone());
                    break (path, None, screen, factor, bayer, gen);
                }
                s = shared.wake_workers.wait(s).unwrap();
            }
        };
        // A panic while decoding must not kill the worker or leave the path stuck in `busy`.
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| match &redo {
            Some(f) => Ok(derive(f.header.clone(), f.full.clone(), bayer, screen, factor, Instant::now(), PIXEL_THREADS)),
            None => load(&path, screen, factor, bayer),
        }))
        .unwrap_or_else(|_| Err("internal error while decoding".into()))
        .map(Arc::new);
        let ok = result.is_ok();
        let sent = tx.send(Msg::Frame(gen, path.clone(), result)).is_ok();
        // Limitation: a `want` that lands after this line but before the UI drains the result can
        // decode the file twice; the UI drains before it asks, which keeps that window tiny.
        let mut s = shared.state.lock().unwrap();
        s.busy.remove(&path);
        if ok {
            s.scan.mark(&path);
        }
        drop(s);
        // The scan thread waits for tier 2 to go idle.
        shared.wake_workers.notify_all();
        if !sent {
            return;
        }
        wake();
    }
}

/// Runs `task` under its key, then clears the key.
fn run_idle(shared: &Shared, tx: &Sender<Msg>, wake: &(dyn Fn() + Send + Sync), key: PathBuf, task: Task) {
    let gate = Gate { shared, key, tx, wake, slice: Cell::new(Instant::now()) };
    // A panic in a task must not kill the scan thread.
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| task(&gate)));
    shared.state.lock().unwrap().idle_running = None;
    shared.wake_workers.notify_all();
}

/// One scan file taken under the lock: scan generation, folder generation, path, preview factor, Bayer.
type ScanJob = (u64, u64, PathBuf, usize, Bayer);

/// Takes the next scan file, only while tier 2 has nothing pending or in flight.
fn take_scan(s: &mut State) -> Option<ScanJob> {
    if !s.tier2_idle() {
        return None;
    }
    let i = s.scan.next()?;
    s.scan.taken[i] = true;
    let path = s.scan.paths[i].clone();
    s.scanning = Some(path.clone());
    Some((s.scan.gen, s.folder, path, s.preview_factor, s.bayer))
}

/// The tier 1 scan thread: one file at a time, only while tier 2 has nothing pending or in flight.
/// An idle task goes first and reads scan files itself between its steps (`Gate::wait`).
fn scanner(shared: &Shared, tx: &Sender<Msg>, wake: &(dyn Fn() + Send + Sync)) {
    loop {
        let job = {
            let mut s = shared.state.lock().unwrap();
            loop {
                if s.stop {
                    return;
                }
                if s.tier2_idle() && !s.idle.is_empty() {
                    let (key, task) = s.idle.remove(0);
                    s.idle_running = Some(key.clone());
                    drop(s);
                    run_idle(shared, tx, wake, key, task);
                    s = shared.state.lock().unwrap();
                    continue;
                }
                if let Some(job) = take_scan(&mut s) {
                    break job;
                }
                s = shared.wake_workers.wait(s).unwrap();
            }
        };
        if !scan_file(shared, tx, wake, job) {
            return;
        }
    }
}

/// Reads one scan file and sends its preview, plus the whole frame when tier 2 asked for the file
/// meanwhile. False when the results channel is closed.
fn scan_file(shared: &Shared, tx: &Sender<Msg>, wake: &(dyn Fn() + Send + Sync), (gen, folder, path, factor, bayer): ScanJob) -> bool {
    let t = Instant::now();
    let decoded = std::panic::catch_unwind(|| read_decode(&path, SCAN_THREADS)).unwrap_or_else(|_| Err("internal error while decoding".into()));
    // Tier 2 asked for this file while it was being read: hand it the whole frame. A failed
    // read leaves the request to a worker, which reports the error to the viewer.
    let handoff = {
        let mut s = shared.state.lock().unwrap();
        s.scanning = None;
        let i = s.wanted.iter().position(|p| *p == path).filter(|_| decoded.is_ok() && !s.busy.contains(&path) && s.folder == folder);
        i.map(|i| {
            s.wanted.remove(i);
            s.busy.insert(path.clone());
            s.screen
        })
    };
    if handoff.is_none() {
        shared.wake_workers.notify_all();
    }
    let mut msgs = Vec::new();
    let result = decoded.and_then(|(header, full)| {
        std::panic::catch_unwind(move || match handoff {
            Some(screen) => {
                let frame = Arc::new(derive(Arc::new(header), Arc::new(full), bayer, screen, factor, t, PIXEL_THREADS));
                (frame.preview.clone(), Some(frame))
            }
            None => {
                let cfa = display_cfa(&header, bayer);
                let st = colour_stats(&full, cfa);
                (Arc::new(preview(&full, cfa, None, factor, st, SCAN_THREADS)), None)
            }
        })
        .map_err(|_| "internal error while decoding".to_string())
    });
    let preview = match result {
        Ok((preview, frame)) => {
            if let Some(frame) = frame {
                msgs.push(Msg::Frame(folder, path.clone(), Ok(frame)));
            }
            Ok(preview)
        }
        Err(e) => Err(e),
    };
    msgs.insert(0, Msg::Preview(gen, path.clone(), preview));
    let sent = msgs.into_iter().all(|m| tx.send(m).is_ok());
    let mut s = shared.state.lock().unwrap();
    if handoff.is_some() {
        s.busy.remove(&path);
    }
    if s.scan.gen == gen {
        s.scan.finished += 1;
    }
    drop(s);
    shared.wake_workers.notify_all();
    if sent {
        wake();
    }
    sent
}

/// Tier 1 store: previews kept for the session, bounded by a byte limit.
#[derive(Default)]
pub struct Previews {
    map: HashMap<PathBuf, Arc<Preview>>,
    bytes: usize,
}

impl Previews {
    pub fn get(&self, path: &Path) -> Option<&Arc<Preview>> {
        self.map.get(path)
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.map.contains_key(path)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn remove(&mut self, path: &Path) {
        if let Some(p) = self.map.remove(path) {
            self.bytes -= p.bytes();
        }
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }

    /// Stores `p` under `limit` bytes. Over the limit, a preview finer than the small factor is
    /// halved first, then the previews with the largest `distance` (from the current frame) are
    /// evicted; if `p` itself is farthest it is not stored. Returns true when the limit was hit,
    /// so the caller makes new previews at the small factor.
    pub fn insert(&mut self, path: PathBuf, mut p: Arc<Preview>, limit: usize, distance: impl Fn(&Path) -> usize) -> bool {
        self.remove(&path);
        let over = self.bytes + p.bytes() > limit;
        if over && p.factor < PREVIEW_FACTOR_SMALL && p.image.w >= 2 && p.image.h >= 2 {
            // Limitation: halving on the UI thread costs about 1 ms per preview, only for the few in flight when the limit is first hit.
            p = Arc::new(Preview { image: downsample(&p.image, 2, 1), factor: p.factor * 2, ..*p });
        }
        let mine = distance(&path);
        while self.bytes + p.bytes() > limit {
            let far = self.map.keys().map(|k| (distance(k), k)).max().filter(|(d, _)| *d > mine).map(|(_, k)| k.clone());
            match far {
                Some(k) => self.remove(&k),
                None => return over,
            }
        }
        self.bytes += p.bytes();
        self.map.insert(path, p);
        over
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A 16-bit FITS file of `planes` planes of `w` x `h`, pixel (x, y, plane) = `px(x, y, plane)`, with extra header cards.
    fn fits_with(w: usize, h: usize, planes: usize, extra: &[&str], px: impl Fn(usize, usize, usize) -> u16) -> Vec<u8> {
        let mut cards = vec![
            "SIMPLE  =                    T".to_string(),
            "BITPIX  =                   16".into(),
            format!("NAXIS   = {:>20}", if planes == 1 { 2 } else { 3 }),
            format!("NAXIS1  = {w:>20}"),
            format!("NAXIS2  = {h:>20}"),
        ];
        if planes > 1 {
            cards.push(format!("NAXIS3  = {planes:>20}"));
        }
        cards.push("BZERO   =                32768".into());
        cards.extend(extra.iter().map(|c| c.to_string()));
        cards.push("END".into());
        let mut f: Vec<u8> = cards.iter().flat_map(|c| format!("{c:<80}").into_bytes()).collect();
        f.resize(f.len().div_ceil(2880) * 2880, b' ');
        for c in 0..planes {
            for y in 0..h {
                for x in 0..w {
                    f.extend((px(x, y, c) ^ 0x8000).to_be_bytes());
                }
            }
        }
        f.resize(f.len().div_ceil(2880) * 2880, 0);
        f
    }

    /// A 16-bit FITS file of `w` x `h` pixels, all `value`.
    fn fits(w: usize, h: usize, value: u16) -> Vec<u8> {
        fits_with(w, h, 1, &[], |_, _, _| value)
    }

    const RGB: [u16; 3] = [1000, 2000, 3000];

    /// Mono, Bayer (header and override) and 3-plane RGB files each get the right statistics path.
    #[test]
    fn colour_statistics_path_selection() {
        let dir = temp_dir("colour");
        let rggb = [0u8, 1, 1, 2];
        let mosaic = |x: usize, y: usize, _| RGB[rggb[(y & 1) * 2 + (x & 1)] as usize];
        let files = [
            ("mono.fits", fits_with(64, 48, 1, &[], |x, _, _| 500 + (x as u16 & 1))),
            ("bayer.fits", fits_with(64, 48, 1, &["BAYERPAT= 'RGGB'"], mosaic)),
            ("plain.fits", fits_with(64, 48, 1, &[], mosaic)),
            ("rgb.fits", fits_with(64, 48, 3, &[], |_, _, c| RGB[c])),
        ];
        for (name, data) in &files {
            std::fs::write(dir.join(name), data).unwrap();
        }
        let get = |name: &str, bayer| load(&dir.join(name), (32, 32), 4, bayer).unwrap();
        let colour = [(1000, 0), (2000, 0), (3000, 0)];

        let f = get("mono.fits", Bayer::Header);
        assert_eq!((f.cfa, f.fit.c, f.stats[0], f.stats[2]), (None, 1, f.stats[1], f.stats[1]));
        let f = get("bayer.fits", Bayer::Header);
        assert_eq!((f.cfa, f.fit.c, f.stats, f.fit_factor), (Some(rggb), 3, colour, 2));
        assert_eq!((f.preview.image.c, f.preview.stats, f.preview.factor), (3, colour, 4));
        assert!(f.fit.data.chunks(f.fit.w * f.fit.h).zip(RGB).all(|(p, v)| p.iter().all(|&x| x == v)), "superpixel fit");
        // the override decides: mono on a Bayer header, a pattern on a 1-plane file without one
        let f = get("bayer.fits", Bayer::Mono);
        assert_eq!((f.cfa, f.fit.c), (None, 1));
        let f = get("plain.fits", Bayer::Header);
        assert_eq!((f.cfa, f.fit.c), (None, 1));
        let f = get("plain.fits", Bayer::Pattern(rggb));
        assert_eq!((f.cfa, f.stats), (Some(rggb), colour));
        let f = get("plain.fits", Bayer::Pattern([2, 1, 1, 0]));
        assert_eq!(f.stats, [(3000, 0), (2000, 0), (1000, 0)]);
        // RGB planes: per-plane stats, no demosaic, and overrides do not apply
        for bayer in [Bayer::Header, Bayer::Pattern(rggb), Bayer::Mono] {
            let f = get("rgb.fits", bayer);
            assert_eq!((f.cfa, f.fit.c, f.stats), (None, 3, colour));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A bottom-up file is flipped, and its CFA follows, for even and odd heights.
    #[test]
    fn bottom_up_flips_rows_and_cfa() {
        let dir = temp_dir("flip");
        for h in [6usize, 5] {
            let path = dir.join(format!("{h}.fits"));
            // stored row y holds 100 * y + colour, so both the order and the colour are visible
            let grbg = [1u8, 0, 2, 1];
            let data = fits_with(4, h, 1, &["BAYERPAT= 'GRBG'", "ROWORDER= 'BOTTOM-UP'"], |x, y, _| 100 * y as u16 + grbg[(y & 1) * 2 + (x & 1)] as u16);
            std::fs::write(&path, data).unwrap();
            let f = load(&path, (64, 64), 2, Bayer::Header).unwrap();
            let cfa = f.cfa.unwrap();
            assert_eq!(cfa, if h % 2 == 0 { [2, 1, 1, 0] } else { grbg }, "height {h}");
            for y in 0..h {
                for x in 0..4 {
                    let v = f.full.data[y * 4 + x];
                    assert_eq!(v / 100, (h - 1 - y) as u16, "row order, height {h}");
                    assert_eq!(v % 100, cfa[(y & 1) * 2 + (x & 1)] as u16, "colour at ({x}, {y}), height {h}");
                }
            }
        }
        assert_eq!(flip_cfa([0, 1, 1, 2], 4), [1, 2, 0, 1]);
        assert_eq!(flip_cfa([0, 1, 1, 2], 3), [0, 1, 1, 2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bayer_cycle_starts_at_the_default() {
        let mut b = Bayer::Header;
        let mut names = Vec::new();
        for _ in 0..6 {
            b = b.next("GRBG");
            names.push(b.name());
        }
        assert_eq!(names, ["GRBG", "GBRG", "RGGB", "BGGR", "mono", "header"]);
    }

    /// The loader rejects a large non-image file after its first bytes, and reads only the pixel block of a good one.
    #[test]
    fn header_checked_before_whole_file_is_read() {
        let dir = temp_dir("hdr");
        let junk = dir.join("junk.fits");
        std::fs::write(&junk, vec![b'x'; 64 << 20]).unwrap();
        let t = Instant::now();
        assert_eq!(read_image(&junk).err().unwrap(), "not a FITS or XISF file");
        assert!(t.elapsed().as_millis() < 200);
        let good = dir.join("good.fits");
        let mut data = fits(4, 2, 7);
        let image_len = data.len();
        data.extend(vec![0u8; 5 * 2880]); // trailing extension the viewer never needs
        std::fs::write(&good, &data).unwrap();
        assert_eq!(read_image(&good).unwrap().len(), 2880 + 16);
        assert!(image_len > 2880 + 16);
        assert_eq!(read_image(&dir.join("gone.fits")).err().unwrap(), VANISHED);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A rebuild with a new override reuses the decoded pixels and arrives as a frame.
    #[test]
    fn rederive_rebuilds_without_reading() {
        let dir = temp_dir("redo");
        let path = dir.join("p.fits");
        std::fs::write(&path, fits_with(16, 16, 1, &[], |x, y, _| RGB[[0usize, 1, 1, 2][(y & 1) * 2 + (x & 1)]])).unwrap();
        let loader = Loader::new(1, || {});
        loader.want(vec![path.clone()]);
        let Msg::Frame(_, _, Ok(mono)) = recv(&loader) else { panic!("no frame") };
        assert_eq!(mono.fit.c, 1);
        std::fs::remove_file(&path).unwrap(); // a re-read would fail
        loader.set_bayer(Bayer::Pattern([0, 1, 1, 2]));
        loader.rederive(vec![(path.clone(), mono.clone())]);
        let Msg::Frame(_, p, Ok(colour)) = recv(&loader) else { panic!("no rebuilt frame") };
        assert_eq!((p, colour.fit.c, colour.bayer), (path, 3, Bayer::Pattern([0, 1, 1, 2])));
        assert!(Arc::ptr_eq(&mono.full, &colour.full));
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kcfits-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn recv(loader: &Loader) -> Msg {
        loader.results.recv_timeout(Duration::from_secs(20)).expect("loader result")
    }

    #[test]
    fn loader_delivers_frames_and_errors() {
        let dir = temp_dir("cache");
        let (good, bad) = (dir.join("a.fits"), dir.join("b.FIT"));
        std::fs::write(&good, fits(4, 2, 0x8000)).unwrap();
        std::fs::write(&bad, b"not an image").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        assert_eq!(list_images(&dir).unwrap(), vec![good.clone(), bad.clone()]);

        let loader = Loader::new(2, || {});
        loader.want(vec![good.clone(), bad.clone()]);
        let mut got = HashMap::new();
        while got.len() < 2 {
            if let Msg::Frame(_, path, result) = recv(&loader) {
                got.insert(path, result);
            }
        }
        let frame = got[&good].as_ref().unwrap();
        assert_eq!((frame.full.w, frame.full.h, frame.fit_factor, frame.stats[0].0), (4, 2, 1, 32768));
        assert!(got[&bad].is_err());
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Fixed defect: a (1, 1) screen clamps the fit factor, and a failed load does not break the next one.
    #[test]
    fn tiny_screen_and_load_after_failure() {
        let dir = temp_dir("tiny");
        let (good, bad) = (dir.join("a.fits"), dir.join("b.fits"));
        std::fs::write(&good, fits(600, 400, 1000)).unwrap();
        std::fs::write(&bad, b"SIMPLE  = broken").unwrap();
        let loader = Loader::new(1, || {});
        loader.set_screen((1, 1));
        for path in [&bad, &good] {
            loader.want(vec![path.clone()]);
            let Msg::Frame(_, p, result) = recv(&loader) else { panic!("unexpected scan result") };
            assert_eq!(&p, path);
            if path == &bad {
                assert!(result.is_err());
            } else {
                let f = result.unwrap();
                assert_eq!((f.fit_factor, f.fit.w, f.fit.h, f.stats[1].0), (255, 2, 1, 1000));
                assert_eq!((f.preview.factor, f.preview.image.w, f.preview.image.h), (4, 150, 100));
            }
        }
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_delivers_previews_and_skips_bad_files() {
        let dir = temp_dir("scan");
        let mut paths = Vec::new();
        for i in 0..5u16 {
            let p = dir.join(format!("{i}.fits"));
            if i == 2 {
                std::fs::write(&p, b"garbage").unwrap();
            } else {
                std::fs::write(&p, fits(64, 32, 100 * (i + 1))).unwrap();
            }
            paths.push(p);
        }
        paths.push(dir.join("missing.fits"));
        let loader = Loader::new(1, || {});
        loader.scan_centre(3);
        let gen = loader.scan(paths.clone(), vec![false; paths.len()]);
        let mut got = Vec::new();
        while got.len() < paths.len() {
            match recv(&loader) {
                Msg::Preview(g, path, result) => got.push((g, path, result)),
                Msg::Frame(..) => panic!("scan sent a frame nobody asked for"),
            }
        }
        // spreads out from the centre
        assert_eq!(got[0].1, paths[3]);
        for (g, path, result) in &got {
            assert_eq!(*g, gen);
            let i = paths.iter().position(|p| p == path).unwrap();
            match result {
                Ok(p) if i != 2 && i != 5 => {
                    assert_eq!((p.stats[1], p.factor, p.image.w, p.image.h, p.w, p.h), ((100 * (i as u16 + 1), 0), 4, 16, 8, 64, 32));
                }
                Err(_) if i == 2 || i == 5 => {}
                _ => panic!("file {i}: unexpected result"),
            }
        }
        // poll: `finished` is counted just after the last result is sent
        let t = Instant::now();
        while loader.scan_progress() != (6, 6) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(loader.scan_progress(), (6, 6));
        // a new scan with everything done sends nothing, and old results would carry the old generation
        assert_eq!(loader.scan(paths.clone(), vec![true; paths.len()]), gen + 1);
        assert_eq!(loader.scan_progress(), (6, 6));
        assert!(loader.results.recv_timeout(Duration::from_millis(100)).is_err());
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A tier 2 request made during a scan is served before any scan work that had not started
    /// when it was made: at most the files the scan had already taken arrive before it.
    #[test]
    fn tier2_request_beats_the_scan() {
        let dir = temp_dir("prio");
        let n = 60;
        let paths: Vec<PathBuf> = (0..n).map(|i| dir.join(format!("{i:02}.fits"))).collect();
        let data = fits(1024, 512, 500);
        for p in &paths {
            std::fs::write(p, &data).unwrap();
        }
        let loader = Loader::new(1, || {});
        loader.scan(paths.clone(), vec![false; n]);
        assert!(matches!(recv(&loader), Msg::Preview(..)));
        let target = paths[n - 1].clone();
        loader.want(vec![target.clone()]);
        // Taken files: everything the scan can still send ahead of the frame.
        let taken = {
            let s = loader.shared.state.lock().unwrap();
            s.scan.taken.iter().filter(|&&t| t).count()
        };
        assert!(taken < n / 2, "scan ran ahead before the request was made ({taken} of {n})");
        let mut before = 1;
        loop {
            match recv(&loader) {
                Msg::Preview(..) => before += 1,
                Msg::Frame(_, p, r) => {
                    assert_eq!(p, target);
                    assert!(r.is_ok());
                    break;
                }
            }
        }
        assert!(before <= taken, "{before} scan results before the frame, {taken} taken when it was requested");
        // the rest of the scan still completes, without reading the file tier 2 loaded
        let mut previews = before + 1; // the frame's file counts as scanned
        while previews < n {
            if let Msg::Preview(..) = recv(&loader) {
                previews += 1;
            }
        }
        assert!(loader.results.recv_timeout(Duration::from_millis(100)).is_err());
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fake(factor: usize, w: usize, h: usize) -> Arc<Preview> {
        Arc::new(Preview { image: Image { w, h, c: 1, data: vec![7; w * h] }, factor, w: w * factor, h: h * factor, stats: [(7, 0); 3] })
    }

    #[test]
    fn budget_halves_then_evicts_farthest() {
        let mut t1 = Previews::default();
        let at = |p: &Path| p.to_str().unwrap().parse::<usize>().unwrap();
        let p = |i: usize| PathBuf::from(i.to_string());
        // 100x100 at factor 4 is 20000 bytes; limit holds three of them
        let limit = 60_000;
        for i in 1..=3 {
            assert!(!t1.insert(p(i), fake(4, 100, 100), limit, at));
        }
        assert_eq!((t1.len(), t1.bytes()), (3, 60_000));
        // the fourth would exceed: stored halved (factor 8, 5000 bytes) after evicting the farthest (3)
        assert!(t1.insert(p(0), fake(4, 100, 100), limit, at));
        assert_eq!(t1.get(&p(0)).unwrap().factor, 8);
        assert_eq!((t1.get(&p(0)).unwrap().image.w, t1.get(&p(0)).unwrap().image.h), (50, 50));
        assert!(!t1.contains(&p(3)));
        assert_eq!((t1.len(), t1.bytes()), (3, 45_000));
        // factor 8 arrivals: fit until full, then the farthest goes; a new farthest-of-all is dropped
        assert!(!t1.insert(p(4), fake(8, 50, 50), limit, at));
        assert!(!t1.insert(p(5), fake(8, 50, 50), limit, at));
        assert!(!t1.insert(p(6), fake(8, 50, 50), limit, at));
        assert_eq!(t1.bytes(), 60_000);
        assert!(t1.insert(p(7), fake(8, 50, 50), limit, at));
        assert!(!t1.contains(&p(7)));
        assert!(!t1.insert(p(0), fake(8, 50, 50), limit, at)); // replaces itself: fits once the old one is out
        assert!(t1.bytes() <= limit);
        t1.remove(&p(1));
        assert_eq!(t1.bytes(), 40_000);
        assert!(t1.bytes() <= limit);
    }

    /// While the scan reads a file, a worker never starts a second read of it; the
    /// request is served by the scan's hand-off.
    #[test]
    fn scan_hands_off_instead_of_a_second_read() {
        let dir = temp_dir("handoff");
        let p = dir.join("big.fits");
        std::fs::write(&p, fits(4000, 3000, 1234)).unwrap();
        let loader = Loader::new(1, || {});
        loader.scan(vec![p.clone()], vec![false]);
        let t = Instant::now();
        while loader.shared.state.lock().unwrap().scanning.is_none() {
            assert!(t.elapsed() < Duration::from_secs(5), "scan never took the file");
        }
        loader.want(vec![p.clone()]);
        let (mut frames, mut previews) = (0, 0);
        while frames + previews < 2 {
            {
                let s = loader.shared.state.lock().unwrap();
                assert!(!(s.busy.contains(&p) && s.scanning.as_ref() == Some(&p)), "a worker read the file the scan was reading");
            }
            match loader.results.recv_timeout(Duration::from_millis(1)) {
                Ok(Msg::Frame(_, _, r)) => frames += r.map(|_| 1).unwrap(),
                Ok(Msg::Preview(..)) => previews += 1,
                Err(_) => assert!(t.elapsed() < Duration::from_secs(60)),
            }
        }
        assert_eq!((frames, previews), (1, 1));
        assert!(loader.results.recv_timeout(Duration::from_millis(200)).is_err(), "the file was read twice");
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Tier 2 results carry the folder generation they were requested in.
    #[test]
    fn frames_carry_the_folder_generation() {
        let dir = temp_dir("gen");
        let p = dir.join("a.fits");
        std::fs::write(&p, fits(8, 8, 9)).unwrap();
        let loader = Loader::new(1, || {});
        loader.want(vec![p.clone()]);
        let Msg::Frame(g0, ..) = recv(&loader) else { panic!("no frame") };
        let g1 = loader.new_folder();
        assert_ne!(g0, g1);
        loader.want(vec![p.clone()]);
        let Msg::Frame(g, ..) = recv(&loader) else { panic!("no frame") };
        assert_eq!(g, g1);
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An idle task starts before scan files, but the scan of the folder on screen still goes on
    /// between its steps. A running task survives being listed again, and one no longer listed is
    /// told to stop at its next `wait`.
    #[test]
    fn idle_tasks_interleave_with_the_scan_and_stop_when_dropped() {
        let dir = temp_dir("idle");
        let paths: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("{i}.fits"))).collect();
        for p in &paths {
            std::fs::write(p, fits(64, 32, 100)).unwrap();
        }
        let loader = Loader::new(1, || {});
        let (tx, rx) = channel();
        let task: Task = Box::new(move |g: &Gate| {
            while g.wait() {
                std::thread::sleep(Duration::from_millis(5));
            }
            tx.send(()).unwrap();
        });
        let t = Instant::now();
        loader.set_idle(vec![(PathBuf::from("a"), task)]);
        loader.scan(paths.clone(), vec![false; 3]);
        for i in 0..3 {
            assert!(matches!(recv(&loader), Msg::Preview(..)));
            if i == 0 {
                assert!(t.elapsed() >= PREP_SLICE, "the scan ran ahead of the idle task");
            }
        }
        assert!(rx.try_recv().is_err(), "the task ended; the scan did not interleave with it");
        let again: Task = Box::new(|_: &Gate| panic!("a second copy of a running task ran"));
        loader.set_idle(vec![(PathBuf::from("a"), again)]);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "a task listed again was stopped");
        loader.set_idle(Vec::new());
        rx.recv_timeout(Duration::from_secs(5)).expect("the dropped task was told to stop");
        drop(loader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The listing takes the file type from the directory entry; folders are skipped.
    #[test]
    fn listing_skips_folders_named_like_images() {
        let dir = temp_dir("list");
        std::fs::write(dir.join("a.fits"), b"x").unwrap();
        std::fs::create_dir(dir.join("b.fits")).unwrap();
        assert_eq!(list_images(&dir).unwrap(), vec![dir.join("a.fits")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
