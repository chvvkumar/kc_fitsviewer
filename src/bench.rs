//! `kcfits --bench <folder>`: times every stage of the open-and-display pipeline on real files.

use crate::decode::{decode, read_file, read_header, Result};
use crate::pipeline::{downsample, fit_factor, render, stats, stf_lut};
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Instant;

const STAGES: [&str; 10] = [
    "read cold (no OS cache)",
    "read warm (OS cache)",
    "decode to u16, 1 thread",
    "decode to u16",
    "stats (median + MAD)",
    "downsample to fit view",
    "downsample /4 (tier 1)",
    "build stretch LUT",
    "render fit view",
    "render 100% crop 3840x2160",
];
const COLD: usize = 0;
const WARM: usize = 1;
const DEC1: usize = 2;
const DEC: usize = 3;
const STATS: usize = 4;
const FIT: usize = 5;
const QUARTER: usize = 6;
const LUT: usize = 7;
const RFIT: usize = 8;
const RCROP: usize = 9;
/// Screen the fit view is sized for.
const SCREEN: (usize, usize) = (3840, 2160);

fn timed<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let t = Instant::now();
    let v = f();
    (v, t.elapsed().as_secs_f64() * 1e3)
}

fn pct(values: &[f64], p: f64) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn flag(args: &[String], name: &str, default: usize) -> usize {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(default)
}

pub fn run(args: &[String]) -> Result<()> {
    let dir = Path::new(&args[0]);
    let n = flag(args, "--n", 20).max(1);
    let threads = flag(args, "--threads", std::thread::available_parallelism().map_or(4, |p| p.get())).clamp(1, 64);

    let files = crate::cache::list_images(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if files.is_empty() {
        return Err(format!("no FITS or XISF files in {}", dir.display()));
    }

    println!("folder : {}", dir.display());
    let (bad, ms) = timed(|| files.iter().filter(|f| read_header(f).is_err()).count());
    println!("headers: {} files in {ms:.0} ms ({:.2} ms/file), {bad} unreadable", files.len(), ms / files.len() as f64);

    let sample: Vec<&PathBuf> = files.iter().step_by((files.len() / n).max(1)).take(n).collect();
    let mut rows: Vec<[f64; STAGES.len()]> = Vec::new();
    let mut mb = 0.0;
    for path in &sample {
        let mut row = [0.0; STAGES.len()];
        let io = |e: std::io::Error| format!("{}: {e}", path.display());
        let (cold, t) = timed(|| read_file(path, true));
        black_box(cold.map_err(io)?);
        row[COLD] = t;
        read_file(path, false).map_err(io)?; // fill the OS cache
        let (buf, t) = timed(|| read_file(path, false));
        let buf = buf.map_err(io)?;
        row[WARM] = t;

        let (one, t) = timed(|| decode(&buf, 1));
        row[DEC1] = t;
        let (header, _) = match one {
            Ok(v) => v,
            Err(e) => {
                println!("skip   : {} ({e})", path.display());
                continue;
            }
        };
        let ((_, img), t) = timed(|| decode(&buf, threads).unwrap());
        row[DEC] = t;
        let ((med, mad), t) = timed(|| stats(&img.data[..img.w * img.h], img.w));
        row[STATS] = t;
        let factor = fit_factor(img.w, img.h, SCREEN);
        let (fit, t) = timed(|| downsample(&img, factor, threads));
        row[FIT] = t;
        row[QUARTER] = timed(|| black_box(downsample(&img, 4, threads))).1;
        let (lut, t) = timed(|| stf_lut(med, mad));
        row[LUT] = t;
        row[RFIT] = timed(|| black_box(render(&fit, 0, 0, fit.w, fit.h, &lut, threads))).1;
        let (cw, ch) = (img.w.min(SCREEN.0), img.h.min(SCREEN.1));
        row[RCROP] = timed(|| black_box(render(&img, (img.w - cw) / 2, (img.h - ch) / 2, cw, ch, &lut, threads))).1;

        if rows.is_empty() {
            mb = buf.len() as f64 / (1 << 20) as f64;
            println!(
                "image  : {}x{} x{} {:?} {}, {mb:.1} MB, fit view /{factor} = {}x{}",
                img.w,
                img.h,
                img.c,
                header.fmt,
                if header.big_endian { "big-endian" } else { "little-endian" },
                fit.w,
                fit.h
            );
            println!(
                "check  : median {med}, MAD {mad} (16-bit scale), FILTER {:?}, DATE-OBS {:?}, cfa {:?}, bottom_up {}",
                header.keys.get("FILTER"),
                header.keys.get("DATE-OBS"),
                header.cfa,
                header.bottom_up
            );
            print!("threads: decode / fit-downsample ms at");
            for t in [1, 2, 4, 8, 16, threads] {
                let d = timed(|| black_box(decode(&buf, t).unwrap())).1;
                let s = timed(|| black_box(downsample(&img, factor, t))).1;
                print!("  {t}t {d:.1}/{s:.1}");
            }
            println!();
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err("no decodable files in sample".into());
    }

    println!("\n{} files sampled, {threads} threads, times in ms", rows.len());
    println!("{:<30}{:>9}{:>9}{:>9}", "stage", "median", "p95", "max");
    let line = |name: &str, v: Vec<f64>| println!("{name:<30}{:>9.1}{:>9.1}{:>9.1}", pct(&v, 0.5), pct(&v, 0.95), pct(&v, 1.0));
    for (s, name) in STAGES.iter().enumerate() {
        line(name, rows.iter().map(|r| r[s]).collect());
    }
    let sum = |idx: &[usize]| -> Vec<f64> { rows.iter().map(|r| idx.iter().map(|&i| r[i]).sum()).collect() };
    println!("\nderived (CPU + disk only; texture upload and present not included)");
    line("flip, prefetched, fit view", sum(&[LUT, RFIT]));
    line("flip, prefetched, 100% crop", sum(&[LUT, RCROP]));
    line("flip, uncached, warm disk", sum(&[WARM, DEC, STATS, FIT, LUT, RFIT]));
    line("flip, uncached, cold disk", sum(&[COLD, DEC, STATS, FIT, LUT, RFIT]));
    let scan = sum(&[COLD, DEC, STATS, QUARTER]);
    line("scan, per file", scan.clone());
    let cold = pct(&rows.iter().map(|r| r[COLD]).collect::<Vec<_>>(), 0.5);
    println!(
        "cold read {:.0} MB/s; full scan of {} files, one at a time: about {:.0} s",
        mb / cold * 1e3,
        files.len(),
        pct(&scan, 0.5) * files.len() as f64 / 1e3
    );
    Ok(())
}
