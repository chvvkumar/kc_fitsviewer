//! Pixel pipeline shared by every format: downsample, background stats, STF stretch, render.
//! All images are planar 16-bit (`c` planes of `w * h`).

pub struct Image {
    pub w: usize,
    pub h: usize,
    pub c: usize,
    pub data: Vec<u16>,
}

/// Runs `f(start_index, chunk)` over `dst` split into chunks of `per` elements, one thread each.
// Limitation: spawns scoped threads per call (~50 us each); swap for a pool if the viewer shows it.
pub fn par_chunks<T: Send>(dst: &mut [T], per: usize, threads: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    if threads <= 1 || per == 0 || dst.len() <= per {
        return f(0, dst);
    }
    let f = &f;
    std::thread::scope(|s| {
        for (i, chunk) in dst.chunks_mut(per).enumerate() {
            s.spawn(move || f(i * per, chunk));
        }
    });
}

/// Smallest integer downsample factor that fits a `w` x `h` image inside `screen`, clamped to what
/// `downsample` accepts. A zero-sized screen counts as 1 pixel.
pub fn fit_factor(w: usize, h: usize, screen: (usize, usize)) -> usize {
    w.div_ceil(screen.0.max(1)).max(h.div_ceil(screen.1.max(1))).clamp(1, 255)
}

/// Box-average downsample by integer factor `f`. Edge pixels that do not fill a box are dropped.
pub fn downsample(img: &Image, f: usize, threads: usize) -> Image {
    assert!((1..=255).contains(&f));
    let (ow, oh) = (img.w / f, img.h / f);
    let mut data = vec![0u16; ow * oh * img.c];
    if ow > 0 && oh > 0 {
        let div = (f * f) as u32;
        for (ch, plane) in data.chunks_mut(ow * oh).enumerate() {
            let src = &img.data[ch * img.w * img.h..][..img.w * img.h];
            par_chunks(plane, oh.div_ceil(threads.max(1)) * ow, threads, |start, out| {
                let mut acc = vec![0u32; ow];
                for (r, orow) in out.chunks_mut(ow).enumerate() {
                    let oy = start / ow + r;
                    acc.fill(0);
                    for dy in 0..f {
                        let row = &src[(oy * f + dy) * img.w..][..ow * f];
                        for (a, px) in acc.iter_mut().zip(row.chunks_exact(f)) {
                            *a += px.iter().map(|&p| p as u32).sum::<u32>();
                        }
                    }
                    for (o, a) in orow.iter_mut().zip(&acc) {
                        *o = (a / div) as u16;
                    }
                }
            });
        }
    }
    Image { w: ow, h: oh, c: img.c, data }
}

/// Median and MAD (median absolute deviation) of one plane, from a ~200k pixel grid subsample.
// Limitation: an even grid step samples a single CFA colour on Bayer data; per-channel stats come with OSC support.
pub fn stats(plane: &[u16], w: usize) -> (u16, u16) {
    let h = if w == 0 { 0 } else { plane.len() / w };
    let step = (((plane.len() / 200_000) as f64).sqrt() as usize).max(1);
    let mut s: Vec<u16> = (0..h)
        .step_by(step)
        .flat_map(|y| plane[y * w..(y + 1) * w].iter().step_by(step).copied())
        .collect();
    if s.is_empty() {
        return (0, 0);
    }
    let mid = s.len() / 2;
    let med = *s.select_nth_unstable(mid).1;
    for v in &mut s {
        *v = v.abs_diff(med);
    }
    let mad = *s.select_nth_unstable(mid).1;
    (med, mad)
}

/// Midtones transfer function (PixInsight definition): maps `m` to 0.5, 0 to 0, 1 to 1.
pub fn mtf(m: f64, x: f64) -> f64 {
    if x <= 0.0 {
        0.0
    } else if x >= 1.0 {
        1.0
    } else {
        (m - 1.0) * x / ((2.0 * m - 1.0) * x - m)
    }
}

/// Auto-stretch curve, 16-bit sample to 8-bit level, 65536 entries (PixInsight STF defaults:
/// shadows clipped 2.8 sigma below the median, background placed at 0.25).
// Limitation: no inverted branch for median > 0.5 (overexposed frames, flats); add if those look wrong.
pub fn stf_curve(med: u16, mad: u16) -> Vec<u8> {
    let med = med as f64 / 65535.0;
    let sigma = 1.4826 * mad as f64 / 65535.0;
    let c0 = (med - 2.8 * sigma).clamp(0.0, 1.0);
    // degenerate stretch (flat frame, or clip point and median at white): show the data linearly instead
    if mad == 0 || c0 >= 1.0 - 1e-5 || med - c0 >= 0.999 {
        return (0..=65535u32).map(|i| (i as f64 / 65535.0 * 255.0 + 0.5) as u8).collect();
    }
    let m = mtf(0.25, med - c0);
    let span = (1.0 - c0).max(f64::EPSILON);
    (0..=65535u32).map(|i| (mtf(m, (i as f64 / 65535.0 - c0) / span) * 255.0 + 0.5) as u8).collect()
}

/// Straight curve, 16-bit sample to 8-bit level, 65536 entries: 0..65535 maps linearly onto 0..255,
/// with no statistics involved (display with auto-stretch off).
pub fn linear_curve() -> Vec<u8> {
    (0..=65535u32).map(|i| (i as f64 / 65535.0 * 255.0 + 0.5) as u8).collect()
}

/// Auto-stretch lookup table, 16-bit sample to opaque grey RGBA (`stf_curve` on all three channels).
pub fn stf_lut(med: u16, mad: u16) -> Vec<u32> {
    stf_curve(med, mad).into_iter().map(|g| 0xFF00_0000 | (g as u32) * 0x01_0101).collect()
}

/// Maps the `cw` x `ch` region at (`x0`, `y0`) through a 65536-entry lookup table (any pixel type).
/// The region must lie inside the image.
// Limitation: draws plane 0 only; RGB and debayer paths come with OSC support.
pub fn render<T: Copy + Default + Send + Sync>(img: &Image, x0: usize, y0: usize, cw: usize, ch: usize, lut: &[T], threads: usize) -> Vec<T> {
    assert!(lut.len() == 65536 && x0 + cw <= img.w && y0 + ch <= img.h);
    let mut out = vec![T::default(); cw * ch];
    if cw > 0 {
        par_chunks(&mut out, ch.div_ceil(threads.max(1)) * cw, threads, |start, rows| {
            for (r, orow) in rows.chunks_mut(cw).enumerate() {
                let y = y0 + start / cw + r;
                let src = &img.data[y * img.w + x0..][..cw];
                for (o, &v) in orow.iter_mut().zip(src) {
                    *o = lut[v as usize];
                }
            }
        });
    }
    out
}

/// Runs `f(first_row, [r, g, b])` over three `w` x `h` planes stored back to back, split into
/// row bands, one thread each.
fn par_planes3(data: &mut [u16], w: usize, h: usize, threads: usize, f: impl Fn(usize, [&mut [u16]; 3]) + Sync) {
    let rows = h.div_ceil(threads.max(1));
    if w == 0 || rows == 0 {
        return;
    }
    let (r, rest) = data.split_at_mut(w * h);
    let (g, b) = rest.split_at_mut(w * h);
    let per = rows * w;
    let mut bands: Vec<[&mut [u16]; 3]> =
        r.chunks_mut(per).zip(g.chunks_mut(per)).zip(b.chunks_mut(per)).map(|((r, g), b)| [r, g, b]).collect();
    par_chunks(&mut bands, 1, threads, |i, band| {
        for (j, planes) in band.iter_mut().enumerate() {
            f((i + j) * rows, std::mem::take(planes));
        }
    });
}

fn check_cfa(cfa: [u8; 4]) {
    assert!(cfa.iter().all(|&c| c < 3), "CFA colour index must be 0, 1 or 2");
}

/// Bayer mosaic to RGB, box-averaged by even factor `f`: each output colour is the mean of that
/// colour's sites in the `f` x `f` box (`f == 2` is superpixel debayer). Edge pixels that do not
/// fill a box are dropped. A colour missing from `cfa` comes out 0.
pub fn downsample_cfa(img: &Image, cfa: [u8; 4], f: usize, threads: usize) -> Image {
    assert!(img.c == 1 && f >= 2 && f % 2 == 0 && f <= 254);
    check_cfa(cfa);
    let (ow, oh) = (img.w / f, img.h / f);
    let mut data = vec![0u16; ow * oh * 3];
    let div: [u32; 3] = std::array::from_fn(|c| ((f / 2) * (f / 2) * cfa.iter().filter(|&&k| k as usize == c).count()) as u32);
    par_planes3(&mut data, ow, oh, threads, |row0, mut planes| {
        // sums per 2x2 cell position (k = py * 2 + px), mapped to colours once per output row
        let mut acc = [vec![0u32; ow], vec![0u32; ow], vec![0u32; ow], vec![0u32; ow]];
        for r in 0..planes[0].len() / ow {
            let oy = row0 + r;
            for a in &mut acc {
                a.fill(0);
            }
            for dy in 0..f {
                let [a0, a1, a2, a3] = &mut acc;
                let (ae, ao) = if dy & 1 == 0 { (a0, a1) } else { (a2, a3) };
                let row = &img.data[(oy * f + dy) * img.w..][..ow * f];
                for ((e, o), px) in ae.iter_mut().zip(ao.iter_mut()).zip(row.chunks_exact(f)) {
                    for p in px.chunks_exact(2) {
                        *e += p[0] as u32;
                        *o += p[1] as u32;
                    }
                }
            }
            for (c, (plane, &d)) in planes.iter_mut().zip(&div).enumerate() {
                if d == 0 {
                    continue;
                }
                let m: [u32; 4] = std::array::from_fn(|k| (cfa[k] as usize == c) as u32);
                let sum = |x: usize| m[0] * acc[0][x] + m[1] * acc[1][x] + m[2] * acc[2][x] + m[3] * acc[3][x];
                let out = &mut plane[r * ow..][..ow];
                if d.is_power_of_two() {
                    let sh = d.trailing_zeros();
                    for (x, o) in out.iter_mut().enumerate() {
                        *o = (sum(x) >> sh) as u16;
                    }
                } else {
                    for (x, o) in out.iter_mut().enumerate() {
                        *o = (sum(x) / d) as u16;
                    }
                }
            }
        }
    });
    Image { w: ow, h: oh, c: 3, data }
}

/// Bilinear demosaic of the `cw` x `ch` region at (`x0`, `y0`) of a Bayer mosaic, RGB out at full
/// resolution. Neighbours outside the region are used where the image has them; at the image
/// border the mosaic is mirrored (index -1 reads 1), which keeps the CFA phase.
// Limitation: plain bilinear, colour fringes on sharp edges; swap for an edge-aware demosaic if stars show zippering.
pub fn debayer_crop(img: &Image, cfa: [u8; 4], x0: usize, y0: usize, cw: usize, ch: usize, threads: usize) -> Image {
    assert!(img.c == 1 && x0 + cw <= img.w && y0 + ch <= img.h);
    check_cfa(cfa);
    let (w, h) = (img.w, img.h);
    // Limitation: a 1-pixel-wide or -tall image mirrors onto itself and breaks the CFA phase.
    let mirror = |i: isize, n: usize| if i < 0 { (n > 1) as usize } else if i as usize >= n { n.saturating_sub(2) } else { i as usize };
    let mut data = vec![0u16; cw * ch * 3];
    par_planes3(&mut data, cw, ch, threads, |row0, mut planes| {
        // rows above, at and below, padded by one mirrored pixel each side
        let mut pad = [vec![0u16; cw + 2], vec![0u16; cw + 2], vec![0u16; cw + 2]];
        for r in 0..planes[0].len() / cw {
            let y = y0 + row0 + r;
            for (k, p) in pad.iter_mut().enumerate() {
                let src = &img.data[mirror(y as isize + k as isize - 1, h) * w..][..w];
                p[1..=cw].copy_from_slice(&src[x0..x0 + cw]);
                p[0] = src[mirror(x0 as isize - 1, w)];
                p[cw + 1] = src[mirror((x0 + cw) as isize, w)];
            }
            let [u, m, d] = &pad;
            for (c, plane) in planes.iter_mut().enumerate() {
                let out = &mut plane[r * cw..][..cw];
                for px in 0..2 {
                    let is = |dy: usize, dx: usize| cfa[((y & 1) ^ dy) * 2 + (px ^ dx)] as usize == c;
                    let (own, hz, vt, dg) = (is(0, 0), is(0, 1), is(1, 0), is(1, 1));
                    let n = 2 * hz as u32 + 2 * vt as u32 + 4 * dg as u32;
                    let start = px ^ (x0 & 1);
                    if own {
                        for j in (start..cw).step_by(2) {
                            out[j] = m[j + 1];
                        }
                    } else if n > 0 {
                        for j in (start..cw).step_by(2) {
                            let i = j + 1;
                            let mut s = 0u32;
                            if hz {
                                s += m[i - 1] as u32 + m[i + 1] as u32;
                            }
                            if vt {
                                s += u[i] as u32 + d[i] as u32;
                            }
                            if dg {
                                s += u[i - 1] as u32 + u[i + 1] as u32 + d[i - 1] as u32 + d[i + 1] as u32;
                            }
                            out[j] = ((s + n / 2) / n) as u16;
                        }
                    }
                }
            }
        }
    });
    Image { w: cw, h: ch, c: 3, data }
}

/// Rank `k` (0-based, ascending) of the samples counted in a 65536-bin histogram.
fn hist_rank(hist: &[u32], k: u32) -> usize {
    let mut acc = 0;
    hist.iter().position(|&n| {
        acc += n;
        acc > k
    }).unwrap_or(0)
}

/// Median and MAD per colour (R, G, B) of a Bayer mosaic, from a grid subsample of whole 2x2
/// cells (so every colour is sampled), at most ~200k sites per colour. A missing colour gives (0, 0).
pub fn stats_cfa(plane: &[u16], w: usize, cfa: [u8; 4]) -> [(u16, u16); 3] {
    check_cfa(cfa);
    let h = if w == 0 { 0 } else { plane.len() / w };
    let (cx, cy) = (w / 2, h / 2);
    let most = cfa.iter().map(|&c| cfa.iter().filter(|&&k| k == c).count()).max().unwrap();
    let step = (((cx * cy * most / 200_000) as f64).sqrt() as usize).max(1);
    let mut hist = vec![0u32; 3 * 65536];
    for y in (0..cy).step_by(step) {
        for k in 0..2 {
            let (a, b) = (cfa[k * 2] as usize * 65536, cfa[k * 2 + 1] as usize * 65536);
            for p in plane[(2 * y + k) * w..][..2 * cx].chunks_exact(2).step_by(step) {
                hist[a + p[0] as usize] += 1;
                hist[b + p[1] as usize] += 1;
            }
        }
    }
    let mut dev = vec![0u32; 65536];
    std::array::from_fn(|c| {
        let hist = &hist[c * 65536..][..65536];
        let n: u32 = hist.iter().sum();
        if n == 0 {
            return (0, 0);
        }
        let med = hist_rank(hist, n / 2);
        dev.fill(0);
        for (v, &k) in hist.iter().enumerate() {
            dev[v.abs_diff(med)] += k;
        }
        (med as u16, hist_rank(&dev, n / 2) as u16)
    })
}

/// Maps the `cw` x `ch` region at (`x0`, `y0`) of an RGB image to opaque RGBA (`0xAABBGGRR`),
/// each channel through its own 65536-entry curve. The region must lie inside the image.
pub fn render_rgb(img: &Image, x0: usize, y0: usize, cw: usize, ch: usize, curves: [&[u8]; 3], threads: usize) -> Vec<u32> {
    render_rgb_with(img, x0, y0, cw, ch, curves, threads, |r, g, b| 0xFF00_0000 | (b as u32) << 16 | (g as u32) << 8 | r as u32)
}

/// `render_rgb` packing each pixel with `pack(r, g, b)`, so a GUI colour type is written directly.
#[allow(clippy::too_many_arguments)]
pub fn render_rgb_with<T: Copy + Default + Send>(
    img: &Image,
    x0: usize,
    y0: usize,
    cw: usize,
    ch: usize,
    curves: [&[u8]; 3],
    threads: usize,
    pack: impl Fn(u8, u8, u8) -> T + Sync,
) -> Vec<T> {
    assert!(img.c >= 3 && x0 + cw <= img.w && y0 + ch <= img.h);
    let [cr, cg, cb]: [&[u8; 65536]; 3] = curves.map(|c| c.try_into().expect("curve must have 65536 entries"));
    let plane = img.w * img.h;
    let mut out = vec![T::default(); cw * ch];
    if cw > 0 {
        par_chunks(&mut out, ch.div_ceil(threads.max(1)) * cw, threads, |start, rows| {
            for (r, orow) in rows.chunks_mut(cw).enumerate() {
                let off = (y0 + start / cw + r) * img.w + x0;
                let (sr, sg, sb) = (&img.data[off..][..cw], &img.data[plane + off..][..cw], &img.data[2 * plane + off..][..cw]);
                for (((o, &r), &g), &b) in orow.iter_mut().zip(sr).zip(sg).zip(sb) {
                    *o = pack(cr[r as usize], cg[g as usize], cb[b as usize]);
                }
            }
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stf_degenerate_inputs_give_usable_curves() {
        for (med, mad) in [(0u16, 0u16), (65535, 0), (65535, 30000), (40000, 0)] {
            let c = stf_curve(med, mad);
            assert_eq!(c.len(), 65536);
            assert!(c.windows(2).all(|w| w[0] <= w[1]), "{med},{mad} not monotonic");
            assert!(c[0] < c[65535], "{med},{mad} constant");
            assert!(c[32768] > 0 && c[32768] < 255, "{med},{mad} binary");
        }
    }

    #[test]
    fn linear_curve_is_straight() {
        let c = linear_curve();
        assert_eq!(c.len(), 65536);
        assert_eq!((c[0], c[65535]), (0, 255));
        assert!(c.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(c[32768], 128);
    }

    #[test]
    fn fit_factor_is_clamped_and_zero_safe() {
        assert_eq!(fit_factor(6000, 4000, (3840, 2160)), 2);
        assert_eq!(fit_factor(100, 100, (3840, 2160)), 1);
        assert_eq!(fit_factor(600, 400, (1, 1)), 255);
        assert_eq!(fit_factor(1_000_000, 1, (0, 0)), 255);
        assert_eq!(fit_factor(0, 0, (0, 0)), 1);
    }

    #[test]
    fn mtf_identities() {
        assert!((mtf(0.3, 0.3) - 0.5).abs() < 1e-12);
        // the midtones balance that sends x to t is mtf(t, x)
        let (t, x) = (0.25, 0.01);
        assert!((mtf(mtf(t, x), x) - t).abs() < 1e-12);
        assert_eq!((mtf(0.2, 0.0), mtf(0.2, 1.0)), (0.0, 1.0));
    }

    #[test]
    fn lut_puts_background_at_quarter() {
        let lut = stf_lut(1000, 20);
        assert_eq!(lut[0] & 0xFF, 0);
        assert_eq!(lut[65535] & 0xFF, 255);
        let bg = lut[1000] & 0xFF;
        assert!((63..=65).contains(&bg), "background grey {bg}");
        assert!(lut.windows(2).all(|p| p[0] & 0xFF <= p[1] & 0xFF));
    }

    #[test]
    fn stats_median_mad() {
        let plane: Vec<u16> = (0..101).collect();
        assert_eq!(stats(&plane, 101), (50, 25));
    }

    #[test]
    fn downsample_averages_same_with_threads() {
        let img = Image { w: 5, h: 4, c: 1, data: (0..20).collect() };
        let d = downsample(&img, 2, 1);
        assert_eq!((d.w, d.h), (2, 2));
        assert_eq!(d.data, vec![3, 5, 13, 15]);
        assert_eq!(downsample(&img, 2, 4).data, d.data);
    }

    #[test]
    fn render_crop() {
        let img = Image { w: 3, h: 2, c: 1, data: vec![0, 1, 2, 3, 4, 5] };
        let lut: Vec<u32> = (0..65536).collect();
        assert_eq!(render(&img, 1, 0, 2, 2, &lut, 2), vec![1, 2, 4, 5]);
    }

    const PATTERNS: [[u8; 4]; 4] = [[0, 1, 1, 2], [2, 1, 1, 0], [1, 0, 2, 1], [1, 2, 0, 1]];

    /// Mosaic whose site at (x, y) is `f(colour, x, y)`.
    fn mosaic(w: usize, h: usize, cfa: [u8; 4], f: impl Fn(usize, usize, usize) -> u16) -> Image {
        let data = (0..w * h).map(|i| (i % w, i / w)).map(|(x, y)| f(cfa[(y & 1) * 2 + (x & 1)] as usize, x, y)).collect();
        Image { w, h, c: 1, data }
    }

    fn noise(n: usize) -> impl Iterator<Item = u16> {
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        (0..n).map(move |_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 48) as u16
        })
    }

    #[test]
    fn stf_lut_unchanged_by_refactor() {
        for (med, mad) in [(1000, 20), (30000, 4000), (65535, 1)] {
            let (m, s) = (med as f64 / 65535.0, 1.4826 * mad as f64 / 65535.0);
            let c0 = (m - 2.8 * s).clamp(0.0, 1.0);
            let mm = mtf(0.25, m - c0);
            let span = (1.0 - c0).max(f64::EPSILON);
            let old: Vec<u32> = (0..=65535u32)
                .map(|i| {
                    let g = (mtf(mm, (i as f64 / 65535.0 - c0) / span) * 255.0 + 0.5) as u32;
                    0xFF00_0000 | g << 16 | g << 8 | g
                })
                .collect();
            assert!(stf_lut(med, mad) == old, "({med}, {mad})");
        }
    }

    #[test]
    fn debayer_flat_colour_is_exact_everywhere() {
        let rgb = [1000u16, 2000, 3000];
        for (w, h) in [(8, 6), (7, 5)] {
            for cfa in PATTERNS {
                let img = mosaic(w, h, cfa, |c, _, _| rgb[c]);
                for (x0, y0, cw, ch) in [(0, 0, w, h), (1, 1, w - 1, h - 1), (1, 0, 3, 4), (2, 1, w - 2, 3), (0, 3, 5, h - 3)] {
                    for t in [1, 3] {
                        let d = debayer_crop(&img, cfa, x0, y0, cw, ch, t);
                        assert_eq!((d.w, d.h, d.c), (cw, ch, 3));
                        for (c, plane) in d.data.chunks(cw * ch).enumerate() {
                            assert!(plane.iter().all(|&v| v == rgb[c]), "{cfa:?} {w}x{h} crop ({x0},{y0}) colour {c}: {plane:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn debayer_crop_matches_full_frame_and_bilinear() {
        let (w, h) = (13, 10);
        let src: Vec<u16> = noise(w * h).collect();
        for cfa in PATTERNS {
            let img = Image { w, h, c: 1, data: src.clone() };
            let full = debayer_crop(&img, cfa, 0, 0, w, h, 1);
            let (x0, y0, cw, ch) = (3, 1, 7, 6);
            let crop = debayer_crop(&img, cfa, x0, y0, cw, ch, 4);
            for c in 0..3 {
                for y in 0..ch {
                    for x in 0..cw {
                        assert_eq!(crop.data[c * cw * ch + y * cw + x], full.data[c * w * h + (y0 + y) * w + x0 + x]);
                    }
                }
            }
            // hand bilinear at an interior site: neighbours of colour c in the 3x3 box, own value if it matches
            let (x, y) = (5usize, 4usize);
            let at = |x: usize, y: usize| src[y * w + x] as u32;
            for c in 0..3 {
                let mut v = Vec::new();
                for (dx, dy) in [(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)] {
                    let (xx, yy) = ((x as isize + dx) as usize, (y as isize + dy) as usize);
                    if cfa[(yy & 1) * 2 + (xx & 1)] as usize == c {
                        v.push(at(xx, yy));
                        if (dx, dy) == (0, 0) {
                            break;
                        }
                    }
                }
                let want = if cfa[(y & 1) * 2 + (x & 1)] as usize == c { v[0] } else { (v.iter().sum::<u32>() + v.len() as u32 / 2) / v.len() as u32 };
                assert_eq!(full.data[c * w * h + y * w + x] as u32, want, "{cfa:?} colour {c}");
            }
        }
    }

    #[test]
    fn downsample_cfa_averages() {
        // RGGB 4x4, values = index
        let img = Image { w: 5, h: 4, c: 1, data: (0..20).collect() };
        let cfa = [0, 1, 1, 2];
        let d = downsample_cfa(&img, cfa, 2, 1);
        assert_eq!((d.w, d.h, d.c), (2, 2, 3));
        // cell (0,0): R=0, G=(1+5)/2=3, B=6; cell (1,0): R=2, G=(3+7)/2=5, B=8; next row +10
        assert_eq!(d.data, vec![0, 2, 10, 12, 3, 5, 13, 15, 6, 8, 16, 18]);
        let d4 = downsample_cfa(&img, cfa, 4, 1);
        // R sites 0,2,10,12 -> 6; G 1,3,5,7,11,13,15,17 -> 9; B 6,8,16,18 -> 12
        assert_eq!((d4.w, d4.h, d4.data.clone()), (1, 1, vec![6, 9, 12]));
        let big = Image { w: 102, h: 75, c: 1, data: noise(102 * 75).collect() };
        for f in [2, 4, 6] {
            assert_eq!(downsample_cfa(&big, [1, 2, 0, 1], f, 1).data, downsample_cfa(&big, [1, 2, 0, 1], f, 7).data);
        }
    }

    #[test]
    fn stats_cfa_per_colour() {
        // 202x202: 10201 cells, all sampled. R = cell index, G = 7, B = 3.
        let w = 202;
        let img = mosaic(w, w, [2, 1, 1, 0], |c, x, y| [((y / 2) * (w / 2) + x / 2) as u16, 7, 3][c]);
        // R ranks 0..10200: median 5100; deviations 0,1,1,2,2,..: rank 5100 is 2550
        assert_eq!(stats_cfa(&img.data, w, [2, 1, 1, 0]), [(5100, 2550), (7, 0), (3, 0)]);
        assert_eq!(stats_cfa(&[], 0, [0, 1, 1, 2]), [(0, 0); 3]);
        // big frame: even grid step must still see all three colours
        let (w, h) = (2000, 1000);
        let img = mosaic(w, h, [0, 1, 1, 2], |c, _, _| [100, 200, 300][c]);
        assert_eq!(stats_cfa(&img.data, w, [0, 1, 1, 2]), [(100, 0), (200, 0), (300, 0)]);
    }

    #[test]
    fn render_rgb_channel_order() {
        let img = Image { w: 2, h: 1, c: 3, data: vec![1, 2, 3, 4, 5, 6] };
        let id: Vec<u8> = (0..65536).map(|i| i as u8).collect();
        let out = render_rgb(&img, 0, 0, 2, 1, [&id, &id, &id], 2);
        assert_eq!(out, vec![0xFF05_0301, 0xFF06_0402]);
        assert_eq!(out[0].to_le_bytes(), [1, 3, 5, 255]);
        assert_eq!(render_rgb(&img, 1, 0, 1, 1, [&id, &id, &id], 1), vec![0xFF06_0402]);
    }

    #[test]
    #[ignore]
    fn perf_osc() {
        let (w, h, t) = (6248, 4176, 8);
        let cfa = [0, 1, 1, 2];
        let img = Image { w, h, c: 1, data: noise(w * h).map(|v| 1000 + (v >> 4)).collect() };
        let best = |f: &mut dyn FnMut()| {
            (0..7)
                .map(|_| {
                    let s = std::time::Instant::now();
                    f();
                    s.elapsed().as_secs_f64() * 1e3
                })
                .fold(f64::MAX, f64::min)
        };
        let (cw, ch) = (3840, 2160);
        let (x0, y0) = ((w - cw) / 2 + 1, (h - ch) / 2 + 1);
        let ds = best(&mut || drop(std::hint::black_box(downsample_cfa(&img, cfa, 2, t))));
        let ds4 = best(&mut || drop(std::hint::black_box(downsample_cfa(&img, cfa, 4, t))));
        let db = best(&mut || drop(std::hint::black_box(debayer_crop(&img, cfa, x0, y0, cw, ch, t))));
        let rgb = debayer_crop(&img, cfa, x0, y0, cw, ch, t);
        let curve = stf_curve(1500, 100);
        let rr = best(&mut || drop(std::hint::black_box(render_rgb(&rgb, 0, 0, cw, ch, [&curve, &curve, &curve], t))));
        let st = best(&mut || {
            std::hint::black_box(stats_cfa(&img.data, w, cfa));
        });
        let lut = stf_lut(1500, 100);
        let grey = best(&mut || drop(std::hint::black_box(render(&img, x0, y0, cw, ch, &lut, t))));
        let fill = best(&mut || {
            let mut v = vec![0u32; cw * ch];
            par_chunks(&mut v, ch.div_ceil(t) * cw, t, |_, c| c.fill(1));
            drop(std::hint::black_box(v));
        });
        println!("{w}x{h} mosaic, {t} threads, best of 7, ms:");
        println!("downsample_cfa f=2      {ds:7.2}  (target 10)");
        println!("downsample_cfa f=4      {ds4:7.2}");
        println!("debayer_crop 3840x2160  {db:7.2}  (target 10)");
        println!("render_rgb 3840x2160    {rr:7.2}  (target 6)");
        println!("stats_cfa               {st:7.2}  (target 3)");
        println!("reference: grey render 3840x2160 {grey:.2}, fresh 33 MB vec fill (page-fault floor) {fill:.2}");
    }
}
