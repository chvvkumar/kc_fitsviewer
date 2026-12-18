//! Non-recursive folder watch reporting only FITS/XISF files. A created or modified file is reported
//! as `Upsert` once its size and modified time have been stable for `SETTLE`; removals are immediate.

use crate::cache::is_image;
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

/// How long a file must stay unchanged before it is reported.
const SETTLE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, PartialEq)]
pub enum Change {
    Upsert(PathBuf),
    Removed(PathBuf),
    /// The watcher reported an error or may have dropped events: relist the folder.
    Rescan,
}

/// Stops watching when dropped.
pub struct Watcher(#[allow(dead_code)] RecommendedWatcher);

fn changes(ev: Event) -> Vec<Change> {
    let mut it = ev.paths.into_iter();
    let mut out = Vec::new();
    match ev.kind {
        EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            out.extend(it.map(Change::Upsert))
        }
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            out.extend(it.map(Change::Removed))
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            out.extend(it.next().map(Change::Removed));
            out.extend(it.next().map(Change::Upsert));
        }
        // Other renames and data/metadata changes: the file's current state decides.
        EventKind::Modify(_) => out.extend(it.map(|p| if p.exists() { Change::Upsert(p) } else { Change::Removed(p) })),
        _ => {}
    }
    out.retain(|c| match c {
        Change::Upsert(p) | Change::Removed(p) => is_image(p),
        Change::Rescan => true,
    });
    out
}

fn raw_changes(res: notify::Result<Event>) -> Vec<Change> {
    match res {
        Ok(ev) => changes(ev),
        Err(_) => vec![Change::Rescan],
    }
}

fn stat(p: &Path) -> Option<(u64, Option<SystemTime>)> {
    std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()))
}

/// Turns raw events into settled ones. Ends when the watcher is dropped or the receiver is gone.
fn settle(raw: Receiver<Change>, tx: std::sync::mpsc::Sender<Change>, wake: impl Fn()) {
    let mut pending: HashMap<PathBuf, (Option<(u64, Option<SystemTime>)>, Instant)> = HashMap::new();
    let send = |c: Change| tx.send(c).map(|_| wake()).is_ok();
    loop {
        let ev = raw.recv_timeout(POLL);
        match ev {
            Ok(Change::Upsert(p)) => {
                pending.insert(p.clone(), (stat(&p), Instant::now()));
            }
            Ok(Change::Removed(p)) => {
                pending.remove(&p);
                if !send(Change::Removed(p)) {
                    return;
                }
            }
            Ok(Change::Rescan) => {
                if !send(Change::Rescan) {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        let mut ready = Vec::new();
        pending.retain(|p, (seen, since)| {
            let cur = stat(p);
            if cur.is_none() {
                return false; // gone; its Removed event follows
            }
            if cur != *seen {
                (*seen, *since) = (cur, now);
            } else if now.duration_since(*since) >= SETTLE {
                ready.push(p.clone());
                return false;
            }
            true
        });
        for p in ready {
            if !send(Change::Upsert(p)) {
                return;
            }
        }
    }
}

pub fn watch(
    dir: &Path,
    wake: impl Fn() + Send + 'static,
) -> Result<(Watcher, Receiver<Change>), String> {
    let (tx, rx) = channel();
    let (raw_tx, raw_rx) = channel();
    std::thread::spawn(move || settle(raw_rx, tx, wake));
    let mut w = notify::recommended_watcher(move |res: notify::Result<Event>| {
        for c in raw_changes(res) {
            let _ = raw_tx.send(c);
        }
    })
    .map_err(|e| format!("watch {}: {e}", dir.display()))?;
    w.watch(dir, RecursiveMode::NonRecursive)
        .map_err(|e| format!("watch {}: {e}", dir.display()))?;
    Ok((Watcher(w), rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Collect changes until `pred` matches or 5 s pass.
    fn wait_for(rx: &Receiver<Change>, pred: impl Fn(&Change) -> bool) -> Vec<Change> {
        let end = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(c) => {
                    let hit = pred(&c);
                    got.push(c);
                    if hit {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        got
    }

    #[test]
    fn reports_only_images() {
        let dir = std::env::temp_dir().join(format!("kcfits-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (watcher, rx) = watch(&dir, || {}).unwrap();
        let (img, txt) = (dir.join("a.FITS"), dir.join("notes.txt"));

        std::fs::write(&txt, "x").unwrap();
        std::fs::write(&img, "x").unwrap();
        let got = wait_for(&rx, |c| *c == Change::Upsert(img.clone()));
        assert!(got.contains(&Change::Upsert(img.clone())), "{got:?}");

        std::fs::write(&txt, "yy").unwrap();
        std::fs::write(&img, "yy").unwrap();
        let got = wait_for(&rx, |c| *c == Change::Upsert(img.clone()));
        assert!(got.contains(&Change::Upsert(img.clone())), "{got:?}");

        std::fs::remove_file(&txt).unwrap();
        std::fs::remove_file(&img).unwrap();
        let got = wait_for(&rx, |c| *c == Change::Removed(img.clone()));
        assert!(got.contains(&Change::Removed(img.clone())), "{got:?}");

        std::thread::sleep(Duration::from_millis(300));
        let rest: Vec<_> = rx.try_iter().collect();
        assert!(rest.iter().all(|c| matches!(c, Change::Upsert(p) | Change::Removed(p) if p == &img)), "{rest:?}");
        // a removal after the last write cancels its pending Upsert
        std::fs::write(&img, "z").unwrap();
        std::fs::remove_file(&img).unwrap();
        std::thread::sleep(SETTLE + Duration::from_millis(400));
        let rest: Vec<_> = rx.try_iter().collect();
        assert!(!rest.contains(&Change::Upsert(img.clone())), "{rest:?}");
        drop(watcher);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn repeated_writes_coalesce_into_one_upsert() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("kcfits-watch-co-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (watcher, rx) = watch(&dir, || {}).unwrap();
        let img = dir.join("b.fits");
        let mut f = std::fs::File::create(&img).unwrap();
        for _ in 0..8 {
            f.write_all(&[0u8; 1024]).unwrap();
            f.flush().unwrap();
            std::thread::sleep(Duration::from_millis(120));
            assert!(rx.try_recv().is_err(), "reported before the writer finished");
        }
        drop(f);
        let got = wait_for(&rx, |c| *c == Change::Upsert(img.clone()));
        assert!(got.contains(&Change::Upsert(img.clone())), "{got:?}");
        std::thread::sleep(SETTLE + Duration::from_millis(300));
        assert!(rx.try_iter().all(|c| c != Change::Upsert(img.clone())), "second Upsert");
        drop(watcher);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_error_requests_rescan() {
        assert_eq!(raw_changes(Err(notify::Error::generic("lost"))), vec![Change::Rescan]);
    }
}
