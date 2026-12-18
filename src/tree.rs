//! Finds every folder under a root that directly holds image files, for recursive folder opens.

use crate::cache::{is_image, list_images};
use std::cmp::Ordering;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrd};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// Folders deeper than this below the root are not entered.
pub const MAX_DEPTH: usize = 12;
/// The walk stops after this many image folders.
pub const MAX_FOLDERS: usize = 5000;

/// One folder that directly holds at least one image file.
#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub path: PathBuf,
    /// Image files directly inside.
    pub frames: usize,
    /// Image files directly inside its rejected subfolder (0 when there is none).
    pub rejected: usize,
}

#[derive(Debug)]
pub enum Event {
    /// Sent in final order (path order, natural sort, parent before children).
    Found(Folder),
    /// Always the last event. `limit` says why the walk stopped early, if it did.
    Done { limit: Option<String> },
}

/// Windows file attribute bits: hidden, system, reparse point (junction, symlink, mount point).
const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;
const REPARSE: u32 = 0x400;

/// Compares names the way Explorer does: digit runs by value, letters case-insensitively.
/// Ties (same text apart from case or leading zeros) fall back to the raw strings, so the
/// order is total.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (la, lb) = (a.to_lowercase(), b.to_lowercase());
    let (mut x, mut y) = (la.chars().peekable(), lb.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let (u, v) = (digit_run(&mut x), digit_run(&mut y));
                let (u, v) = (u.trim_start_matches('0'), v.trim_start_matches('0'));
                // Limitation: a digit char never equals a non-digit, so digit vs other is plain char order
                match u.len().cmp(&v.len()).then_with(|| u.cmp(v)) {
                    Ordering::Equal => {}
                    o => return o,
                }
            }
            (Some(p), Some(q)) => match p.cmp(&q) {
                Ordering::Equal => {
                    x.next();
                    y.next();
                }
                o => return o,
            },
        }
    }
}

/// Consumes and returns the run of ASCII digits at the front of `it`.
fn digit_run(it: &mut std::iter::Peekable<std::str::Chars>) -> String {
    let mut s = String::new();
    while let Some(c) = it.next_if(|c| c.is_ascii_digit()) {
        s.push(c);
    }
    s
}

/// True when a folder called `name` is the rejected folder `rejected_dir` (the setting), in any case.
pub fn is_rejected_name(name: &str, rejected_dir: &str) -> bool {
    name.to_lowercase() == rejected_dir.to_lowercase()
}

/// What one directory listing yields.
struct Scan {
    frames: usize,
    /// Image files in the rejected subfolder.
    rejected: usize,
    /// Walkable subfolders (no rejected, hidden, system or reparse ones), unsorted.
    subs: Vec<(String, PathBuf)>,
}

/// Lists `dir` once, using only what the directory entries carry. `None` when it cannot be read.
fn scan(dir: &Path, rejected_dir: &str) -> Option<Scan> {
    let mut s = Scan { frames: 0, rejected: 0, subs: Vec::new() };
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(t) = e.file_type() else { continue };
        let path = e.path();
        if t.is_file() || (t.is_symlink() && path.is_file()) {
            s.frames += is_image(&path) as usize;
        } else if t.is_dir() {
            let Ok(md) = e.metadata() else { continue };
            let attrs = md.file_attributes();
            let name = e.file_name().to_string_lossy().into_owned();
            if attrs & REPARSE != 0 {
                continue;
            }
            if is_rejected_name(&name, rejected_dir) {
                s.rejected = list_images(&path).map_or(0, |v| v.len());
            } else if attrs & (HIDDEN | SYSTEM) == 0 {
                s.subs.push((name, path));
            }
        }
    }
    Some(s)
}

/// Counts for one folder: (image files in it, image files in its rejected subfolder).
pub fn count(dir: &Path, rejected_dir: &str) -> (usize, usize) {
    scan(dir, rejected_dir).map_or((0, 0), |s| (s.frames, s.rejected))
}

/// State of one walk.
struct Walker<F: Fn()> {
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
    wake: F,
    rejected_dir: String,
    max_depth: usize,
    max_folders: usize,
    found: usize,
    limit: Option<String>,
    cancelled: bool,
}

impl<F: Fn()> Walker<F> {
    /// Visits `dir` then its subfolders. Returns false when the whole walk must stop.
    fn visit(&mut self, dir: &Path, depth: usize) -> bool {
        if self.cancel.load(AtomicOrd::Relaxed) {
            self.cancelled = true;
            return false;
        }
        let Some(mut s) = scan(dir, &self.rejected_dir) else { return true };
        if s.frames > 0 {
            if self.found >= self.max_folders {
                self.limit = Some(format!("stopped after {} folders", self.max_folders));
                return false;
            }
            self.found += 1;
            if !self.send(Event::Found(Folder { path: dir.to_path_buf(), frames: s.frames, rejected: s.rejected })) {
                return false;
            }
        }
        // Limitation: any subfolder below the depth cap flags the limit, even if it holds no images
        if depth >= self.max_depth {
            if !s.subs.is_empty() && self.limit.is_none() {
                self.limit = Some(format!("folders deeper than {} levels were not scanned", self.max_depth));
            }
            return true;
        }
        s.subs.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        s.subs.iter().all(|(_, p)| self.visit(p, depth + 1))
    }

    /// Sends an event and wakes the UI. False when the receiver is gone or the walk was cancelled
    /// (checked again here, since a slow listing can outlast the cancel).
    fn send(&mut self, ev: Event) -> bool {
        if self.cancel.load(AtomicOrd::Relaxed) {
            self.cancelled = true;
            return false;
        }
        let ok = self.tx.send(ev).is_ok();
        (self.wake)();
        ok
    }
}

/// Walks `root` on a background thread. Folders named `rejected_dir` (any case, any depth) are
/// skipped with everything below them. `wake` runs after each event is sent. Setting `cancel`
/// stops the walk; no further events are sent after that.
pub fn walk(root: &Path, rejected_dir: &str, cancel: Arc<AtomicBool>, wake: impl Fn() + Send + 'static) -> Receiver<Event> {
    walk_with(root, rejected_dir, cancel, wake, MAX_DEPTH, MAX_FOLDERS)
}

/// `walk` with the limits as parameters, so tests can hit them cheaply.
fn walk_with(root: &Path, rejected_dir: &str, cancel: Arc<AtomicBool>, wake: impl Fn() + Send + 'static, max_depth: usize, max_folders: usize) -> Receiver<Event> {
    let (tx, rx) = channel();
    let (root, rejected_dir) = (root.to_path_buf(), rejected_dir.to_string());
    std::thread::spawn(move || {
        let mut w = Walker { tx, cancel, wake, rejected_dir, max_depth, max_folders, found: 0, limit: None, cancelled: false };
        w.visit(&root, 0);
        if !w.cancelled {
            let limit = w.limit.take();
            w.send(Event::Done { limit });
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;

    static N: AtomicUsize = AtomicUsize::new(0);

    /// Temp tree removed on drop.
    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            let p = std::env::temp_dir().join(format!("kcfits_tree_{}_{}", std::process::id(), N.fetch_add(1, AtomicOrd::Relaxed)));
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        /// Creates empty files (and parent dirs) named by relative paths.
        fn files(&self, names: &[&str]) {
            for n in names {
                let p = self.0.join(n);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, b"x").unwrap();
            }
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run(root: &Path, rej: &str, d: usize, f: usize) -> (Vec<Folder>, Option<String>) {
        let rx = walk_with(root, rej, Arc::new(AtomicBool::new(false)), || {}, d, f);
        let (mut v, mut lim) = (Vec::new(), None);
        for ev in rx {
            match ev {
                Event::Found(x) => v.push(x),
                Event::Done { limit } => lim = limit,
            }
        }
        (v, lim)
    }

    fn rel(root: &Path, v: &[Folder]) -> Vec<String> {
        v.iter().map(|f| f.path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")).collect()
    }

    #[test]
    fn order_natural_parent_first_mixed_case() {
        let t = Tmp::new();
        t.files(&["a.fits", "Angle_10/x.FIT", "angle_9/x.fts", "angle_9/sub/y.xisf", "Angle_2/z.fits", "Angle_2/b/n.fits", "Angle_2/a/n.fits"]);
        let (v, lim) = run(&t.0, "rejected", 12, 5000);
        assert_eq!(lim, None);
        assert_eq!(rel(&t.0, &v), ["", "Angle_2", "Angle_2/a", "Angle_2/b", "angle_9", "angle_9/sub", "Angle_10"]);
    }

    #[test]
    fn dates_sort_naturally() {
        let t = Tmp::new();
        t.files(&["Date_2026-12-10/a.fits", "Date_2026-12-08/a.fits"]);
        let (v, _) = run(&t.0, "rejected", 12, 5000);
        assert_eq!(rel(&t.0, &v), ["Date_2026-12-08", "Date_2026-12-10"]);
    }

    #[test]
    fn rejected_excluded_but_counted() {
        let t = Tmp::new();
        t.files(&["a.fits", "b.fits", "Rejected/r1.fits", "Rejected/r2.fits", "Rejected/r3.fits", "s/c.fits", "s/REJECTED/d.fits", "s/REJECTED/deep/e.fits", "only/REJECTED/f.fits"]);
        let (v, _) = run(&t.0, "rejected", 12, 5000);
        assert_eq!(rel(&t.0, &v), ["", "s"]);
        assert_eq!((v[0].frames, v[0].rejected), (2, 3));
        assert_eq!((v[1].frames, v[1].rejected), (1, 1));
    }

    #[test]
    fn root_named_rejected_is_walked() {
        let t = Tmp::new();
        let r = t.0.join("Rejected");
        t.files(&["Rejected/a.fits", "Rejected/sub/b.fits", "Rejected/Rejected/c.fits"]);
        let (v, _) = run(&r, "rejected", 12, 5000);
        assert_eq!(rel(&r, &v), ["", "sub"]);
        assert_eq!(v[0].rejected, 1);
    }

    #[test]
    fn non_images_ignored() {
        let t = Tmp::new();
        t.files(&["a.txt", "b.jpg", "fits", "sub/c.png", "d/e.fits.bak", "ok/f.XISF"]);
        let (v, _) = run(&t.0, "rejected", 12, 5000);
        assert_eq!(rel(&t.0, &v), ["ok"]);
    }

    #[test]
    fn hidden_folder_skipped() {
        let t = Tmp::new();
        t.files(&["a.fits", "hid/b.fits", "hid/in/c.fits", "vis/d.fits"]);
        let st = Command::new("attrib").arg("+h").arg(t.0.join("hid")).status().unwrap();
        assert!(st.success());
        let (v, _) = run(&t.0, "rejected", 12, 5000);
        assert_eq!(rel(&t.0, &v), ["", "vis"]);
    }

    #[test]
    fn junction_not_followed() {
        let t = Tmp::new();
        t.files(&["real/a.fits", "other/b.fits"]);
        let link = t.0.join("real").join("link");
        let st = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(t.0.join("other")).output().unwrap();
        assert!(st.status.success());
        let (v, lim) = run(&t.0.join("real"), "rejected", 12, 5000);
        assert_eq!((rel(&t.0.join("real"), &v), lim), (vec![String::new()], None));
        // a junction named like the rejected folder counts as zero
        let rj = t.0.join("real").join("rejected");
        let st = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&rj).arg(t.0.join("other")).output().unwrap();
        assert!(st.status.success());
        assert_eq!(count(&t.0.join("real"), "rejected"), (1, 0));
        fs::remove_dir(&link).unwrap();
        fs::remove_dir(&rj).unwrap();
    }

    #[test]
    fn depth_limit() {
        let t = Tmp::new();
        t.files(&["a.fits", "d1/a.fits", "d1/d2/a.fits", "d1/d2/d3/a.fits"]);
        let (v, lim) = run(&t.0, "rejected", 2, 5000);
        assert_eq!(rel(&t.0, &v), ["", "d1", "d1/d2"]);
        assert!(lim.is_some());
        let (v, lim) = run(&t.0, "rejected", 3, 5000);
        assert_eq!((v.len(), lim), (4, None));
    }

    #[test]
    fn folder_limit() {
        let t = Tmp::new();
        t.files(&["a/x.fits", "b/x.fits", "c/x.fits"]);
        let (v, lim) = run(&t.0, "rejected", 12, 2);
        assert_eq!(rel(&t.0, &v), ["a", "b"]);
        assert!(lim.is_some());
        let (v, lim) = run(&t.0, "rejected", 12, 3);
        assert_eq!((v.len(), lim), (3, None));
    }

    #[test]
    fn cancel_sends_nothing() {
        let t = Tmp::new();
        t.files(&["a.fits", "b/c.fits"]);
        let rx = walk(&t.0, "rejected", Arc::new(AtomicBool::new(true)), || {});
        assert_eq!(rx.iter().count(), 0);
    }

    /// A cancel set after a folder was listed (during a slow listing) still stops its report.
    #[test]
    fn cancel_checked_before_each_send() {
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut w = Walker { tx, cancel: cancel.clone(), wake: || {}, rejected_dir: "rejected".into(), max_depth: 12, max_folders: 5000, found: 0, limit: None, cancelled: false };
        assert!(w.send(Event::Done { limit: None }));
        cancel.store(true, AtomicOrd::Relaxed);
        assert!(!w.send(Event::Found(Folder { path: PathBuf::from("x"), frames: 1, rejected: 0 })));
        assert!(w.cancelled);
        drop(w);
        assert_eq!(rx.iter().count(), 1);
    }

    #[test]
    fn rejected_name_any_case() {
        assert!(is_rejected_name("REJECTED", "rejected"));
        assert!(is_rejected_name("Ärger", "äRGER"));
        assert!(!is_rejected_name("rejected2", "rejected"));
    }

    #[test]
    fn wake_per_event() {
        let t = Tmp::new();
        t.files(&["a.fits", "b/c.fits"]);
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let rx = walk(&t.0, "rejected", Arc::new(AtomicBool::new(false)), move || {
            n2.fetch_add(1, AtomicOrd::SeqCst);
        });
        assert_eq!(rx.iter().count(), 3);
        assert_eq!(n.load(AtomicOrd::SeqCst), 3);
    }

    #[test]
    fn missing_root() {
        let t = Tmp::new();
        let (v, lim) = run(&t.0.join("nope"), "rejected", 12, 5000);
        assert!(v.is_empty());
        assert_eq!(lim, None);
        assert_eq!(count(&t.0.join("nope"), "rejected"), (0, 0));
    }

    #[test]
    fn count_one_folder() {
        let t = Tmp::new();
        t.files(&["a.fits", "b.txt", "Rejected/c.fit", "Rejected/d.fits", "sub/e.fits"]);
        assert_eq!(count(&t.0, "rejected"), (1, 2));
    }

    #[test]
    fn natural_cmp_properties() {
        use Ordering::*;
        assert_eq!(natural_cmp("Angle_9", "Angle_10"), Less);
        assert_eq!(natural_cmp("a2", "A10"), Less);
        assert_eq!(natural_cmp("abc", "ABD"), Less);
        assert_eq!(natural_cmp("x01", "x1"), Less);
        assert_eq!(natural_cmp("x1", "x01"), Greater);
        assert_eq!(natural_cmp("x", "x"), Equal);
        assert_eq!(natural_cmp("a", "A"), Greater);
        let big = |n: usize, d: char| format!("f{}", d.to_string().repeat(n));
        assert_eq!(natural_cmp(&big(100, '9'), &big(101, '1')), Less);
        assert_eq!(natural_cmp(&big(300, '1'), &big(300, '2')), Less);
        assert_eq!(natural_cmp("f00000000000000000000000000000000000000000001", "f2"), Less);
        let names = ["", "a", "A", "a1", "a01", "a001", "a10", "a9", "b", "1", "01", "10", "_", "a_1", "a-1", "é", "É", "a1b2", "a1b10", "a1c"];
        for a in names {
            assert_eq!(natural_cmp(a, a), Equal);
            for b in names {
                assert_eq!(natural_cmp(a, b), natural_cmp(b, a).reverse(), "{a:?} {b:?}");
                for c in names {
                    if natural_cmp(a, b) != Greater && natural_cmp(b, c) != Greater {
                        assert_ne!(natural_cmp(a, c), Greater, "{a:?} {b:?} {c:?}");
                    }
                }
            }
        }
        let mut v = names.to_vec();
        v.sort_by(|a, b| natural_cmp(a, b));
    }

    /// Timing check on a real tree: `cargo test --lib --release tree::tests::timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn timing() {
        for run_no in 1..=2 {
            let t0 = std::time::Instant::now();
            let rx = walk(Path::new(r"F:\Astro Incoming\Rusty"), "rejected", Arc::new(AtomicBool::new(false)), || {});
            let (mut folders, mut frames, mut rejected, mut lim) = (0, 0, 0, None);
            for ev in rx {
                match ev {
                    Event::Found(f) => {
                        folders += 1;
                        frames += f.frames;
                        rejected += f.rejected;
                    }
                    Event::Done { limit } => lim = limit,
                }
            }
            println!("TIMING run {run_no}: folders {folders} frames {frames} rejected {rejected} limit {lim:?} ms {}", t0.elapsed().as_millis());
        }
    }
}
