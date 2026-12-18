//! Rejecting frames: moving files into a subfolder and back. Never replaces, copies or deletes:
//! every move is one same-volume rename that fails if the destination name is taken.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One completed move, enough to put the file back, and the size and modified time of the file
/// moved, so undo can tell whether the file now at `to` is still that file.
#[derive(Clone, Debug, PartialEq)]
pub struct Move {
    pub from: PathBuf,
    pub to: PathBuf,
    pub stamp: (u64, SystemTime),
}

/// `p` in verbatim form (`\\?\C:\...`, `\\?\UNC\server\share\...`), so the path length limit
/// of the plain Win32 form does not apply. Relative paths are made absolute first.
pub fn verbatim(p: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let abs: Vec<u16> = std::path::absolute(p)?.as_os_str().encode_wide().collect();
    let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let (prefix, rest) = if abs.starts_with(&w(r"\\?\")) || abs.starts_with(&w(r"\\.\")) {
        ("", &abs[..])
    } else if abs.starts_with(&w(r"\\")) {
        // \\server\share\x -> \\?\UNC\server\share\x
        (r"\\?\UNC", &abs[1..])
    } else {
        (r"\\?\", &abs[..])
    };
    let mut out = w(prefix);
    out.extend_from_slice(rest);
    Ok(out)
}

/// Renames `from` to `to` atomically, failing (and changing nothing) if `to` exists or is on
/// another volume. `std::fs::rename` replaces an existing destination on Windows, so it is not used.
/// Both paths go to Windows in verbatim form, so paths over 260 characters work.
pub fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let nul = |mut v: Vec<u16>| {
        v.push(0);
        v
    };
    let (from, to) = (nul(verbatim(from)?), nul(verbatim(to)?));
    // Flags 0: no MOVEFILE_REPLACE_EXISTING, no MOVEFILE_COPY_ALLOWED.
    // SAFETY: both are NUL-terminated UTF-16 strings that outlive the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Size and modified time of `path`.
fn stamp(path: &Path) -> io::Result<(u64, SystemTime)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.len(), meta.modified()?))
}

/// Moves `path` into `dir`, keeping its name.
pub fn move_into(path: &Path, dir: &Path) -> io::Result<Move> {
    let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file path"))?;
    let to = dir.join(name);
    let stamp = stamp(path)?;
    move_no_replace(path, &to)?;
    Ok(Move { from: path.to_path_buf(), to, stamp })
}

/// Moves `path` into the subfolder `name` beside it, creating the folder if missing. This is the
/// one place files move into the rejected folder, so the destination is checked here: `name` must
/// be a plain folder name, and the folder must be a real directory (not a junction or symlink)
/// that resolves to a direct child of the image folder. Otherwise nothing moves. A folder this
/// call created is removed again (if still empty) when the move fails.
pub fn reject(path: &Path, name: &str) -> io::Result<Move> {
    if !crate::settings::valid_dir_name(name) {
        return Err(refused(&format!("\"{name}\" is not a plain folder name")));
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = parent.join(name);
    let created = match std::fs::create_dir(&dir) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    let result = check_child_dir(parent, &dir).and_then(|()| move_into(path, &dir));
    if result.is_err() && created {
        // remove_dir fails on a non-empty folder, so only an empty one goes.
        let _ = std::fs::remove_dir(&dir);
    }
    result
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{why}; nothing was moved"))
}

/// Errors unless `dir` is a plain directory directly inside `parent`, after resolving links.
fn check_child_dir(parent: &Path, dir: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused(&format!("{} is a link (junction or symlink), not a folder", dir.display())));
    }
    if !meta.is_dir() {
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        return Err(refused(&format!("a file named \"{name}\" blocks the {name} folder")));
    }
    if dir.canonicalize()?.parent() != Some(parent.canonicalize()?.as_path()) {
        return Err(refused(&format!("{} is not inside the image folder", dir.display())));
    }
    Ok(())
}

/// Moves a rejected file back to the folder above its own.
pub fn unreject(path: &Path) -> io::Result<Move> {
    let dir = path.parent().and_then(Path::parent).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent folder"))?;
    move_into(path, dir)
}

/// Undoes `m`: moves the file at `m.to` back to `m.from`, only if it is still the file that was
/// moved (same size and modified time). Never replaces.
// Limitation: check then move is not atomic; a file swapped in between the two calls would move.
pub fn restore(m: &Move) -> io::Result<()> {
    if stamp(&m.to)? != m.stamp {
        return Err(refused(&format!("{} is not the file that was moved there (size or time differs)", m.to.display())));
    }
    move_no_replace(&m.to, &m.from)
}

/// Session undo stack of moves, each with caller data (the viewer keeps the list entry). Moves
/// whose undo failed are set aside, so they no longer block older ones.
pub struct History<T> {
    done: Vec<(Move, T)>,
    set_aside: Vec<(Move, T, String)>,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        History { done: Vec::new(), set_aside: Vec::new() }
    }
}

impl<T> History<T> {
    pub fn push(&mut self, m: Move, data: T) {
        self.done.push((m, data));
    }

    /// Takes the most recent move, to be restored (`restore`) and, if that fails, set aside.
    pub fn pop(&mut self) -> Option<(Move, T)> {
        self.done.pop()
    }

    /// Keeps a move whose undo failed, with the reason, out of the undo order.
    pub fn set_aside(&mut self, m: Move, data: T, why: String) {
        self.set_aside.push((m, data, why));
    }

    /// Moves whose undo failed, oldest first.
    pub fn failed(&self) -> &[(Move, T, String)] {
        &self.set_aside
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kcfits-cull-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One Ctrl+Z as the viewer does it: take the top move, restore it, set it aside on failure.
    fn undo<T: Clone>(h: &mut History<T>) -> Option<io::Result<T>> {
        let (m, t) = h.pop()?;
        Some(match restore(&m) {
            Ok(()) => Ok(t),
            Err(e) => {
                h.set_aside(m, t, e.to_string());
                Err(e)
            }
        })
    }

    #[test]
    fn reject_then_undo_restores_identical_file() {
        let dir = temp("undo");
        let file = dir.join("a.fits");
        let bytes: Vec<u8> = (0..10_000u32).map(|i| (i * 7) as u8).collect();
        std::fs::write(&file, &bytes).unwrap();
        let mut history = History::default();
        let m = reject(&file, "rejected").unwrap();
        assert_eq!(m.to, dir.join("rejected").join("a.fits"));
        assert!(!file.exists() && m.to.exists());
        history.push(m, ());
        undo(&mut history).unwrap().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        assert!(!dir.join("rejected").join("a.fits").exists());
        assert!(undo(&mut history).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reject_never_replaces_existing() {
        let dir = temp("clash");
        let file = dir.join("a.fits");
        std::fs::write(&file, b"new").unwrap();
        std::fs::create_dir_all(dir.join("rejected")).unwrap();
        std::fs::write(dir.join("rejected").join("a.fits"), b"old").unwrap();
        assert!(reject(&file, "rejected").is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("rejected").join("a.fits")).unwrap(), b"old");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreject_moves_back_and_failed_undo_is_set_aside() {
        let dir = temp("unreject");
        std::fs::create_dir_all(dir.join("rejected")).unwrap();
        let file = dir.join("rejected").join("b.fits");
        std::fs::write(&file, b"b").unwrap();
        let m = unreject(&file).unwrap();
        assert_eq!(m.to, dir.join("b.fits"));
        assert_eq!(std::fs::read(&m.to).unwrap(), b"b");
        // Something takes the name back in `rejected`: undo must fail and change nothing.
        std::fs::write(&file, b"other").unwrap();
        let mut history = History::default();
        history.push(m.clone(), ());
        assert!(undo(&mut history).unwrap().is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"other");
        assert_eq!(std::fs::read(&m.to).unwrap(), b"b");
        assert_eq!(history.failed().len(), 1);
        assert!(undo(&mut history).is_none(), "a failed undo is not retried");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reject_refuses_bad_names() {
        let dir = temp("names");
        let file = dir.join("a.fits");
        std::fs::write(&file, b"a").unwrap();
        for bad in ["..", ".", "", "a\\b", "a/b", "C:\\x", "CON", "x."] {
            let e = reject(&file, bad).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
            assert!(file.exists(), "{bad:?} moved the file");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "a folder was created");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reject_refuses_a_junction() {
        let dir = temp("junction");
        let elsewhere = temp("junction-target");
        let file = dir.join("a.fits");
        std::fs::write(&file, b"a").unwrap();
        let link = dir.join("rejected");
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&elsewhere).output().unwrap();
        assert!(made.status.success(), "mklink /J failed: {}", String::from_utf8_lossy(&made.stderr));
        let e = reject(&file, "rejected").unwrap_err();
        assert!(e.to_string().contains("junction"), "{e}");
        assert!(file.exists());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        // a real folder of the same name works
        std::fs::remove_dir(&link).unwrap();
        assert!(elsewhere.exists(), "removing the junction removed its target");
        reject(&file, "rejected").unwrap();
        assert!(link.join("a.fits").exists());
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&elsewhere).unwrap();
    }

    #[test]
    fn undo_is_last_in_first_out() {
        let dir = temp("order");
        let mut history = History::default();
        for name in ["1.fits", "2.fits", "3.fits"] {
            std::fs::write(dir.join(name), name).unwrap();
            history.push(reject(&dir.join(name), "rejected").unwrap(), name);
        }
        let order: Vec<&str> = std::iter::from_fn(|| undo(&mut history).map(|r| r.unwrap())).collect();
        assert_eq!(order, ["3.fits", "2.fits", "1.fits"]);
        for name in ["1.fits", "2.fits", "3.fits"] {
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), name.as_bytes());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A failed undo is set aside and the next Ctrl+Z restores the older move.
    #[test]
    fn failed_undo_does_not_block_older_ones() {
        let dir = temp("stuck");
        let mut h = History::default();
        for n in ["1.fits", "2.fits"] {
            std::fs::write(dir.join(n), n).unwrap();
            h.push(reject(&dir.join(n), "rejected").unwrap(), n);
        }
        std::fs::remove_file(dir.join("rejected").join("2.fits")).unwrap();
        assert!(undo(&mut h).unwrap().is_err());
        assert_eq!(h.failed()[0].1, "2.fits");
        assert_eq!(undo(&mut h).unwrap().unwrap(), "1.fits");
        assert_eq!(std::fs::read(dir.join("1.fits")).unwrap(), b"1.fits");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Undo refuses to move a different file that now has the moved file's name.
    #[test]
    fn undo_refuses_a_different_file() {
        let dir = temp("stale");
        let f = dir.join("a.fits");
        std::fs::write(&f, b"original").unwrap();
        let m = reject(&f, "rejected").unwrap();
        std::fs::remove_file(&m.to).unwrap();
        std::fs::write(&m.to, b"someone else").unwrap();
        let e = restore(&m).unwrap_err();
        assert!(e.to_string().contains("not the file that was moved"), "{e}");
        assert!(!f.exists());
        assert_eq!(std::fs::read(&m.to).unwrap(), b"someone else");
        // same size, other time: still refused
        std::fs::remove_file(&m.to).unwrap();
        std::fs::write(&m.to, b"ORIGINAL").unwrap();
        let t = m.stamp.1 + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&m.to).unwrap().set_modified(t).unwrap();
        assert!(restore(&m).is_err());
        assert!(!f.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A path over 300 characters is rejected and restored byte-identical.
    #[test]
    fn long_path_reject_and_undo() {
        let mut dir = temp("long");
        for i in 0..7 {
            dir = dir.join(format!("{i}_{}", "x".repeat(40)));
        }
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("frame_0001.fits");
        assert!(f.as_os_str().len() > 300, "{}", f.as_os_str().len());
        let bytes: Vec<u8> = (0..50_000u32).map(|i| (i * 13) as u8).collect();
        std::fs::write(&f, &bytes).unwrap();
        let m = reject(&f, "rejected").unwrap();
        assert!(!f.exists() && m.to.exists());
        restore(&m).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), bytes);
        assert!(!m.to.exists());
        std::fs::remove_dir_all(temp("long")).unwrap();
    }

    #[test]
    fn verbatim_forms() {
        let v = |p: &str| String::from_utf16(&verbatim(Path::new(p)).unwrap()).unwrap();
        assert_eq!(v(r"C:\a\..\b\c.fits"), r"\\?\C:\b\c.fits");
        assert_eq!(v(r"\\srv\share\d\c.fits"), r"\\?\UNC\srv\share\d\c.fits");
        assert_eq!(v(r"\\?\C:\x"), r"\\?\C:\x");
    }

    /// A failed move leaves no `rejected` folder it created, and keeps one that was there.
    #[test]
    fn failed_reject_removes_only_the_folder_it_created() {
        let dir = temp("cleanup");
        assert!(reject(&dir.join("missing.fits"), "rejected").is_err());
        assert!(!dir.join("rejected").exists());
        std::fs::create_dir(dir.join("rejected")).unwrap();
        assert!(reject(&dir.join("missing.fits"), "rejected").is_err());
        assert!(dir.join("rejected").is_dir());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file named `rejected` gets its own message, and both files stay intact.
    #[test]
    fn rejected_is_a_file() {
        let dir = temp("isfile");
        let f = dir.join("a.fits");
        std::fs::write(&f, b"a").unwrap();
        std::fs::write(dir.join("rejected"), b"not a dir").unwrap();
        let e = reject(&f, "rejected").unwrap_err();
        assert!(e.to_string().contains("a file named \"rejected\" blocks"), "{e}");
        assert_eq!(std::fs::read(&f).unwrap(), b"a");
        assert_eq!(std::fs::read(dir.join("rejected")).unwrap(), b"not a dir");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
