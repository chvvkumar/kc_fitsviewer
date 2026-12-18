//! User settings in a flat `key = value` subset of TOML, hand-parsed.
//! Loading never fails: anything missing or invalid falls back to the default.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub keep_view: bool,
    pub bayer_default: String,
    pub rejected_dir: String,
    /// 0 = automatic.
    pub ram_budget_mb: u64,
    /// x, y, width, height.
    pub window: Option<[f32; 4]>,
    pub maximized: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            keep_view: false,
            bayer_default: "RGGB".into(),
            rejected_dir: "rejected".into(),
            ram_budget_mb: 0,
            window: None,
            maximized: false,
        }
    }
}

const BAYER: [&str; 4] = ["RGGB", "BGGR", "GRBG", "GBRG"];
const FILE: &str = "kcfits.toml";

/// `kcfits.toml` beside the exe, or under `%APPDATA%\KCFITS Viewer` if that folder is not writable.
pub fn config_path() -> PathBuf {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    if let Some(dir) = beside {
        let probe = dir.join(format!(".kcfits-probe-{}", std::process::id()));
        if std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok() {
            let _ = std::fs::remove_file(&probe);
            return dir.join(FILE);
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("KCFITS Viewer").join(FILE);
        }
        return dir.join(FILE);
    }
    PathBuf::from(FILE)
}

/// A single plain folder name: it is later used to move the user's files, so it must stay inside the image folder.
pub fn valid_dir_name(name: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
        "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let s = name;
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    !s.is_empty()
        && s.len() <= 255
        && s != "."
        && s != ".."
        && !s.ends_with('.')
        && !s.ends_with(' ')
        && !s.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
        && !RESERVED.contains(&stem.as_str())
}

fn parse_string(v: &str) -> Option<String> {
    let inner = v.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut it = inner.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next()? {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                _ => return None,
            },
            '"' => return None,
            c => out.push(c),
        }
    }
    Some(out)
}

fn parse_window(v: &str) -> Option<[f32; 4]> {
    let parts: Vec<f32> = v
        .strip_prefix('[')?
        .strip_suffix(']')?
        .split(',')
        .map(|p| p.trim().parse::<f32>())
        .collect::<Result<_, _>>()
        .ok()?;
    let w: [f32; 4] = parts.try_into().ok()?;
    let pos = |x: f32| x.abs() <= 100_000.0; // also false for NaN and inf
    let size = |x: f32| (16.0..=16384.0).contains(&x);
    (pos(w[0]) && pos(w[1]) && size(w[2]) && size(w[3])).then_some(w)
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn load_from(path: &Path) -> Settings {
    let mut s = Settings::default();
    let Ok(text) = std::fs::read_to_string(path) else {
        return s;
    };
    for line in text.lines() {
        let line = line.trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "keep_view" => s.keep_view = v.parse().unwrap_or(s.keep_view),
            "maximized" => s.maximized = v.parse().unwrap_or(s.maximized),
            "ram_budget_mb" => s.ram_budget_mb = v.parse().unwrap_or(s.ram_budget_mb),
            "bayer_default" => {
                if let Some(b) = parse_string(v).map(|b| b.to_ascii_uppercase()).filter(|b| BAYER.contains(&b.as_str())) {
                    s.bayer_default = b;
                }
            }
            "rejected_dir" => {
                if let Some(d) = parse_string(v).filter(|d| valid_dir_name(d)) {
                    s.rejected_dir = d;
                }
            }
            "window" => s.window = parse_window(v),
            _ => {}
        }
    }
    s
}

impl Settings {
    /// Write to a uniquely named temp file in the same folder, flush it to disk, then rename over the target.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let mut t = format!(
            "keep_view = {}\nbayer_default = {}\nrejected_dir = {}\nram_budget_mb = {}\nmaximized = {}\n",
            self.keep_view,
            quote(&self.bayer_default),
            quote(&self.rejected_dir),
            self.ram_budget_mb,
            self.maximized
        );
        if let Some(w) = self.window {
            t += &format!("window = [{:?}, {:?}, {:?}, {:?}]\n", w[0], w[1], w[2], w[3]);
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        }
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}-{}.tmp", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let tmp = PathBuf::from(tmp);
        let written = std::fs::File::create(&tmp).and_then(|mut f| {
            use std::io::Write;
            f.write_all(t.as_bytes())?;
            f.sync_all()
        });
        written.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("write {}: {e}", tmp.display())
        })?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("rename to {}: {e}", path.display())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kcfits-settings-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn round_trip() {
        let d = tmpdir("rt");
        let p = d.join("kcfits.toml");
        let s = Settings {
            keep_view: true,
            bayer_default: "GBRG".into(),
            rejected_dir: "bad subs".into(),
            ram_budget_mb: 4096,
            window: Some([10.5, 20.0, 1280.0, 720.0]),
            maximized: true,
        };
        s.save_to(&p).unwrap();
        assert_eq!(load_from(&p), s);
        let s2 = Settings { window: None, ..s };
        s2.save_to(&p).unwrap();
        assert_eq!(load_from(&p), s2);
        assert!(std::fs::read_dir(&d).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn garbage_gives_defaults() {
        let d = tmpdir("gb");
        let p = d.join("kcfits.toml");
        assert_eq!(load_from(&p), Settings::default());
        std::fs::write(&p, "\u{0}\u{1}junk\nkeep_view = maybe\nram_budget_mb = -5\nwindow = [1,2]\nwindow = [a,b,c,d]\nbayer_default = 7\nunknown = 1\n=\n[table]\n").unwrap();
        assert_eq!(load_from(&p), Settings::default());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rejected_dir_validation() {
        let d = tmpdir("rd");
        let p = d.join("kcfits.toml");
        for bad in ["", "..", ".", "a/b", "a\\b", "..\\x", "C:", "C:\\x", "/abs", "CON", "nul.txt", "x.", "a:b", "x*"] {
            std::fs::write(&p, format!("rejected_dir = \"{}\"\n", bad.replace('\\', "\\\\"))).unwrap();
            assert_eq!(load_from(&p).rejected_dir, "rejected", "{bad:?}");
        }
        std::fs::write(&p, "rejected_dir = \"culled\"\n").unwrap();
        assert_eq!(load_from(&p).rejected_dir, "culled");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn window_and_bayer_validated() {
        let d = tmpdir("wb");
        let p = d.join("kcfits.toml");
        for bad in ["[1e30, 1e30, 1e30, 1e30]", "[0, 0, 8, 600]", "[0, 0, 800, 20000]", "[200000, 0, 800, 600]", "[0, -200000, 800, 600]"] {
            std::fs::write(&p, format!("window = {bad}\n")).unwrap();
            assert_eq!(load_from(&p).window, None, "{bad}");
        }
        std::fs::write(&p, "window = [-50, 10, 800, 600]\nbayer_default = \"bggr\"\n").unwrap();
        let s = load_from(&p);
        assert_eq!((s.window, s.bayer_default.as_str()), (Some([-50.0, 10.0, 800.0, 600.0]), "BGGR"));
        for bad in ["RGBG", "", "XXXX", "rggbb"] {
            std::fs::write(&p, format!("bayer_default = \"{bad}\"\n")).unwrap();
            assert_eq!(load_from(&p).bayer_default, "RGGB", "{bad:?}");
        }
        assert!(valid_dir_name("rejected") && !valid_dir_name("..") && !valid_dir_name("a/b"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
