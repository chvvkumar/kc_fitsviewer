//! Explorer right-click entries under `HKCU\Software\Classes` (per user, no admin).
//! `unregister` deletes the keys and values `register` creates, then any parent key `register` may have
//! created that is left completely empty (no values, no subkeys). A non-empty key is never deleted.

use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteKeyValueW, RegDeleteKeyW, RegDeleteTreeW, RegGetValueW, RegOpenKeyExW, RegQueryInfoKeyW,
    RegSetKeyValueW, HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ, REG_SZ,
};

const CLASSES: &str = r"Software\Classes";
const PROGID: &str = "KCFITS.Image";
const VERB_TEXT: &str = "Open in KCFITS Viewer";
const EXTS: [&str; 5] = [".fits", ".fit", ".fts", ".fz", ".xisf"];

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn set(base: &str, sub: &str, name: Option<&str>, val: &str) -> Result<(), String> {
    let key = w(&format!(r"{base}\{sub}"));
    let name = name.map(w);
    let data = w(val);
    let rc = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()),
            REG_SZ,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("registry write {sub}: error {rc}"))
    }
}

fn ok_or_missing(rc: u32, what: &str) -> Result<(), String> {
    if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("registry delete {what}: error {rc}"))
    }
}

fn del_tree(base: &str, sub: &str) -> Result<(), String> {
    let key = w(&format!(r"{base}\{sub}"));
    ok_or_missing(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) }, sub)
}

fn del_value(base: &str, sub: &str, name: &str) -> Result<(), String> {
    let (key, name) = (w(&format!(r"{base}\{sub}")), w(name));
    ok_or_missing(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) }, sub)
}

/// Whether the key exists and, if so, whether it has no values and no subkeys.
fn key_state(base: &str, sub: &str) -> Option<bool> {
    let key = w(&format!(r"{base}\{sub}"));
    let mut h: HKEY = 0;
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_READ, &mut h) } != ERROR_SUCCESS {
        return None;
    }
    let (mut subkeys, mut values) = (0u32, 0u32);
    let rc = unsafe {
        RegQueryInfoKeyW(
            h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut subkeys,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut values,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    unsafe { RegCloseKey(h) };
    (rc == ERROR_SUCCESS).then_some(subkeys == 0 && values == 0)
}

/// Deletes `sub` only if it exists and is completely empty. A key that cannot be inspected is left alone.
fn del_if_empty(base: &str, sub: &str) -> Result<(), String> {
    if key_state(base, sub) != Some(true) {
        return Ok(());
    }
    let key = w(&format!(r"{base}\{sub}"));
    ok_or_missing(unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, key.as_ptr()) }, sub)
}

fn get_default(base: &str, sub: &str) -> Option<String> {
    let key = w(&format!(r"{base}\{sub}"));
    let mut buf = vec![0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), std::ptr::null(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes)
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let n = (bytes as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n]);
    Some(s.trim_end_matches('\0').to_string())
}

fn verb(base: &str, sub: &str, exe: &str, arg: &str) -> Result<(), String> {
    set(base, sub, None, VERB_TEXT)?;
    set(base, sub, Some("Icon"), &format!("\"{exe}\",0"))?;
    set(base, &format!(r"{sub}\command"), None, &format!("\"{exe}\" \"{arg}\""))
}

fn verb_keys() -> Vec<String> {
    let mut v: Vec<String> = EXTS.iter().map(|e| format!(r"SystemFileAssociations\{e}\shell\KCFITS")).collect();
    v.push(r"Directory\shell\KCFITS".into());
    v.push(r"Directory\Background\shell\KCFITS".into());
    v
}

fn register_in(base: &str, exe: &Path) -> Result<(), String> {
    let exe = exe.to_str().ok_or("exe path is not valid Unicode")?;
    if exe.contains('"') {
        return Err("exe path contains a quote".into());
    }
    if exe.contains('%') {
        return Err("exe path contains a percent sign".into());
    }
    set(base, PROGID, None, "KCFITS Viewer image")?;
    set(base, &format!(r"{PROGID}\DefaultIcon"), None, &format!("\"{exe}\",0"))?;
    set(base, &format!(r"{PROGID}\shell\open\command"), None, &format!("\"{exe}\" \"%1\""))?;
    for e in EXTS {
        set(base, &format!(r"{e}\OpenWithProgids"), Some(PROGID), "")?;
        verb(base, &format!(r"SystemFileAssociations\{e}\shell\KCFITS"), exe, "%1")?;
    }
    verb(base, r"Directory\shell\KCFITS", exe, "%1")?;
    verb(base, r"Directory\Background\shell\KCFITS", exe, "%V")
}

fn unregister_in(base: &str) -> Result<(), String> {
    del_tree(base, PROGID)?;
    for e in EXTS {
        del_value(base, &format!(r"{e}\OpenWithProgids"), PROGID)?;
    }
    for k in verb_keys() {
        del_tree(base, &k)?;
    }
    // parents `register` may have created, deepest first; each goes only if now completely empty
    let mut parents: Vec<String> = Vec::new();
    for e in EXTS {
        parents.extend([
            format!(r"{e}\OpenWithProgids"),
            e.to_string(),
            format!(r"SystemFileAssociations\{e}\shell"),
            format!(r"SystemFileAssociations\{e}"),
        ]);
    }
    parents.extend(
        [r"SystemFileAssociations", r"Directory\Background\shell", r"Directory\Background", r"Directory\shell", "Directory"]
            .map(String::from),
    );
    for p in parents {
        del_if_empty(base, &p)?;
    }
    Ok(())
}

fn registered_exe_in(base: &str) -> Option<PathBuf> {
    let cmd = get_default(base, &format!(r"{PROGID}\shell\open\command"))?;
    let rest = cmd.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(PathBuf::from(&rest[..end]))
}

pub fn register(exe: &Path) -> Result<(), String> {
    register_in(CLASSES, exe)
}

pub fn unregister() -> Result<(), String> {
    unregister_in(CLASSES)
}

/// The exe path currently registered, to detect a stale path after the exe was moved.
pub fn registered_exe() -> Option<PathBuf> {
    registered_exe_in(CLASSES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_roundtrip_in_throwaway_root() {
        let top = format!(r"Software\KCFITS-selftest-{}", std::process::id());
        let base = format!(r"{top}\Classes");
        let exe = PathBuf::from("C:\\Program Files\\KC FITS\\Pr\u{e9}fix \u{4e2d}\\kcfits.exe");
        assert!(registered_exe_in(&base).is_none());
        // a foreign program's value under an extension key must survive
        set(&base, r".fits\OpenWithProgids", Some("Other.App"), "").unwrap();
        set(&base, ".fits", None, "OtherDefault").unwrap();
        // a foreign subkey keeps its parents alive
        set(&base, r"Directory\shell\Foreign", None, "x").unwrap();

        register_in(&base, &exe).unwrap();
        assert_eq!(registered_exe_in(&base), Some(exe.clone()));
        let cmd = get_default(&base, r"Directory\Background\shell\KCFITS\command").unwrap();
        assert_eq!(cmd, format!("\"{}\" \"%V\"", exe.display()));
        assert_eq!(get_default(&base, ".fits"), Some("OtherDefault".into()));
        assert_eq!(get_default(&base, r"SystemFileAssociations\.xisf\shell\KCFITS"), Some(VERB_TEXT.into()));
        register_in(&base, &exe).unwrap(); // idempotent

        unregister_in(&base).unwrap();
        assert!(registered_exe_in(&base).is_none());
        assert!(get_default(&base, r"Directory\shell\KCFITS").is_none());
        assert!(get_default(&base, r"SystemFileAssociations\.fit\shell\KCFITS").is_none());
        let kept = w(&format!(r"{base}\.fits\OpenWithProgids"));
        let name = w("Other.App");
        let rc = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, kept.as_ptr(), name.as_ptr(), 0xFFFF, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
        };
        assert_eq!(rc, ERROR_SUCCESS, "foreign value deleted");
        assert_eq!(get_default(&base, ".fits"), Some("OtherDefault".into()));
        // non-empty parents survive, empty ones created by register are gone
        assert_eq!(key_state(&base, r".fits\OpenWithProgids"), Some(false));
        assert_eq!(key_state(&base, r"Directory\shell"), Some(false));
        assert_eq!(key_state(&base, "Directory"), Some(false));
        for gone in [r".fit\OpenWithProgids", ".fit", r"SystemFileAssociations\.xisf\shell", "SystemFileAssociations", r"Directory\Background"] {
            assert_eq!(key_state(&base, gone), None, "{gone} left behind");
        }
        assert!(register_in(&base, Path::new("C:\\50%1off\\kcfits.exe")).is_err());
        assert!(register_in(&base, Path::new("C:\\a\"b\\kcfits.exe")).is_err());

        let t = w(&top);
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, t.as_ptr()) };
        assert!(get_default(&base, ".fits").is_none(), "throwaway root not removed");
    }
}
