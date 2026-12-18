// No console window when started from Explorer.
#![windows_subsystem = "windows"]

mod app;
mod folder_list;

use kcfits::{bench, register, single};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

extern "system" {
    fn AttachConsole(process_id: u32) -> i32;
}

const USAGE: &str = "usage: kcfits [<file or folder>]\n       kcfits --bench <folder> [--n <files>] [--threads <t>]\n       kcfits --register | --unregister   (add or remove the right-click entries)";

#[derive(Debug, PartialEq)]
enum Command {
    Open(Option<PathBuf>),
    Bench(Vec<String>),
    Register,
    Unregister,
    Usage,
}

/// The one place raw process arguments become a command.
fn parse_args(args: &[String], cwd: &Path) -> Command {
    match args.first().map(String::as_str) {
        Some("--bench") if args.len() >= 2 => Command::Bench(args[1..].to_vec()),
        Some("--register") if args.len() == 1 => Command::Register,
        Some("--unregister") if args.len() == 1 => Command::Unregister,
        Some(flag) if flag.starts_with("--") => Command::Usage,
        Some(p) => {
            // Explorer passes a root as "F:\" and the C runtime reads the backslash-quote as `F:"`.
            let p = match p.strip_suffix('"') {
                Some(root) => format!("{root}\\"),
                None => p.to_string(),
            };
            Command::Open(Some(cwd.join(p))) // join keeps an absolute path as is
        }
        None => Command::Open(None),
    }
}

fn canonical_lower(p: &Path) -> String {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_lowercase()
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    match parse_args(&args, &cwd) {
        Command::Bench(a) => bench::run(&a),
        Command::Register => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            register::register(&exe)?;
            println!("registered right-click entries for {}", exe.display());
            Ok(())
        }
        Command::Unregister => {
            register::unregister()?;
            println!("removed right-click entries");
            Ok(())
        }
        Command::Usage => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
        Command::Open(path) => {
            if let (Some(reg), Ok(exe)) = (register::registered_exe(), std::env::current_exe()) {
                if canonical_lower(&reg) != canonical_lower(&exe) {
                    eprintln!("the right-click entries point at {}, not this exe; run `kcfits --register` to fix it", reg.display());
                }
            }
            let ctx_slot = std::sync::Arc::new(OnceLock::<eframe::egui::Context>::new());
            let wake_slot = ctx_slot.clone();
            let incoming = match single::acquire(path.as_deref(), move || {
                if let Some(ctx) = wake_slot.get() {
                    ctx.request_repaint();
                }
            }) {
                single::Instance::Forwarded => return Ok(()),
                single::Instance::Primary(rx) => rx,
            };
            let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")).ok();
            app::run(app::Startup { path, incoming: Some(incoming), ctx_slot, icon })
        }
    }
}

fn main() {
    // A GUI-subsystem program has no console; borrow the parent's so command-line output is visible.
    unsafe { AttachConsole(u32::MAX) };
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Command {
        let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse_args(&a, Path::new(r"C:\work"))
    }
    fn open(s: &str) -> Command {
        Command::Open(Some(PathBuf::from(s)))
    }

    #[test]
    fn no_args() {
        assert_eq!(p(&[]), Command::Open(None));
    }
    #[test]
    fn drive_root_with_stray_quote() {
        assert_eq!(p(&["F:\""]), open(r"F:\"));
    }
    #[test]
    fn unc_share_root() {
        assert_eq!(p(&[r#"\\srv\share""#]), open(r"\\srv\share\"));
    }
    #[test]
    fn file_with_spaces() {
        assert_eq!(p(&[r"D:\a b\M 31.fits"]), open(r"D:\a b\M 31.fits"));
    }
    #[test]
    fn relative_path() {
        assert_eq!(p(&[r"sub\x.fits"]), open(r"C:\work\sub\x.fits"));
    }
    #[test]
    fn flags() {
        assert_eq!(p(&["--register"]), Command::Register);
        assert_eq!(p(&["--unregister"]), Command::Unregister);
        assert_eq!(p(&["--bench", "d", "--n", "3"]), Command::Bench(vec!["d".into(), "--n".into(), "3".into()]));
        assert_eq!(p(&["--bench"]), Command::Usage);
        assert_eq!(p(&["--bogus"]), Command::Usage);
        assert_eq!(p(&["--register", "x"]), Command::Usage);
    }
}
