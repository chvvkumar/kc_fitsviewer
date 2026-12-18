//! FITS and XISF readers. Both produce the same `Header` (geometry, sample format, keywords)
//! and the same planar 16-bit `Image`, so everything downstream is format-agnostic.
//! Header values are untrusted: sizes are checked against the real byte count before any pixel access.

use crate::pipeline::{par_chunks, Image};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

pub type Result<T> = std::result::Result<T, String>;

const TRUNCATED: &str = "truncated header";
const MAX_HEADER: usize = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fmt {
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl Fmt {
    pub fn bytes(self) -> usize {
        match self {
            Fmt::U8 => 1,
            Fmt::I16 | Fmt::U16 => 2,
            Fmt::I32 | Fmt::U32 | Fmt::F32 => 4,
            Fmt::F64 => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    Zlib,
    Lz4,
    Zstd,
}

/// XISF compressed pixel block description.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Compression {
    pub codec: Codec,
    /// Byte-shuffle item size, 0 when not shuffled.
    pub shuffle: usize,
    /// Uncompressed size; validated to equal the geometry size.
    pub raw_len: usize,
}

/// Most samples one decoded image may hold: 512 Mi 16-bit samples, 1 GiB of output.
/// Also bounds the inflate buffer, since the compressed block's size equals the geometry size.
const MAX_SAMPLES: usize = 512 << 20;
/// Largest raw (uncompressed, native sample format) pixel block accepted: bounds the inflate buffer for 8-byte samples.
const MAX_DATA_BYTES: usize = 2 << 30;

#[derive(Debug)]
pub struct Header {
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    pub fmt: Fmt,
    pub big_endian: bool,
    pub data_off: usize,
    pub bzero: f64,
    pub bscale: f64,
    /// Declared sample range (XISF `bounds`).
    pub bounds: Option<(f64, f64)>,
    /// FITS keywords, or XISF `FITSKeyword` elements. First occurrence wins.
    pub keys: HashMap<String, String>,
    /// Bytes the pixel block occupies in the file (compressed size when `compression` is set).
    pub stored_len: usize,
    pub compression: Option<Compression>,
    /// Colour index (0 R, 1 G, 2 B) of the 2x2 mosaic cell in file order
    /// `[(x0,y0), (x1,y0), (x0,y1), (x1,y1)]`. 1-channel images only.
    pub cfa: Option<[u8; 4]>,
    /// FITS `ROWORDER = BOTTOM-UP`. Pixels are not flipped.
    pub bottom_up: bool,
}

/// 2x2 R/G/B pattern string, shifted by odd column/row offsets.
fn parse_cfa(pat: &str, xoff: i64, yoff: i64) -> Option<[u8; 4]> {
    let cells: Vec<u8> = pat
        .trim()
        .bytes()
        .map(|c| match c.to_ascii_uppercase() {
            b'R' => Some(0),
            b'G' => Some(1),
            b'B' => Some(2),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if cells.len() != 4 {
        return None;
    }
    let (xo, yo) = ((xoff & 1) as usize, (yoff & 1) as usize);
    let at = |x: usize, y: usize| cells[((y + yo) & 1) * 2 + ((x + xo) & 1)];
    Some([at(0, 0), at(1, 0), at(0, 1), at(1, 1)])
}

fn key_int(keys: &HashMap<String, String>, k: &str) -> i64 {
    keys.get(k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) as i64
}

/// CFA from the BAYERPAT / XBAYROFF / YBAYROFF keywords (FITS cards or XISF FITSKeyword elements).
fn bayerpat_cfa(keys: &HashMap<String, String>) -> Option<[u8; 4]> {
    keys.get("BAYERPAT").and_then(|p| parse_cfa(p, key_int(keys, "XBAYROFF"), key_int(keys, "YBAYROFF")))
}

impl Header {
    pub fn samples(&self) -> usize {
        self.width * self.height * self.channels
    }
    pub fn data_len(&self) -> usize {
        self.samples() * self.fmt.bytes()
    }
    /// Errors when the file is shorter than the header claims (still being written, or cut short).
    pub fn check_len(&self, file_len: u64) -> Result<()> {
        if (self.data_off as u64).saturating_add(self.stored_len as u64) > file_len {
            return Err("incomplete file".into());
        }
        Ok(())
    }
}

fn geometry(width: f64, height: f64, channels: f64) -> Result<(usize, usize, usize)> {
    let ok = |v: f64| v.fract() == 0.0 && (1.0..=1e6).contains(&v);
    if !ok(width) || !ok(height) {
        return Err("bad image dimensions".into());
    }
    if channels != 1.0 && channels != 3.0 {
        return Err("unsupported channel count (data cube?)".into());
    }
    Ok((width as usize, height as usize, channels as usize))
}

/// Parses a FITS or XISF header. Headers larger than `MAX_HEADER` are rejected here, so every caller shares the guard.
pub fn parse_header(buf: &[u8]) -> Result<Header> {
    if buf.starts_with(b"XISF0100") {
        parse_xisf(buf)
    } else if buf.starts_with(b"SIMPLE  =") {
        parse_fits(buf)
    } else {
        Err("not a FITS or XISF file".into())
    }
}

fn parse_fits(buf: &[u8]) -> Result<Header> {
    let mut keys = HashMap::new();
    let mut end = None;
    for (i, card) in buf[..buf.len().min(MAX_HEADER)].chunks_exact(80).enumerate() {
        let key = std::str::from_utf8(&card[..8]).unwrap_or("").trim_end();
        if key == "END" {
            end = Some((i + 1) * 80);
            break;
        }
        if &card[8..10] != b"= " {
            continue;
        }
        let text = String::from_utf8_lossy(&card[10..]);
        let text = text.trim_start();
        let value = match text.strip_prefix('\'') {
            Some(rest) => {
                // quoted string; a doubled quote is a literal quote
                let mut out = String::new();
                let mut it = rest.chars().peekable();
                while let Some(c) = it.next() {
                    if c != '\'' {
                        out.push(c);
                    } else if it.peek() == Some(&'\'') {
                        out.push(it.next().unwrap());
                    } else {
                        break;
                    }
                }
                out.trim_end().to_string()
            }
            None => text.split('/').next().unwrap_or("").trim().to_string(),
        };
        keys.entry(key.to_string()).or_insert(value);
    }
    let end = match end {
        Some(e) => e,
        None if buf.len() > MAX_HEADER => return Err("header too large".into()),
        None => return Err(TRUNCATED.into()),
    };
    let num = |k: &str| keys.get(k).and_then(|v| v.parse::<f64>().ok());
    let fmt = match num("BITPIX").ok_or("missing BITPIX")? as i64 {
        8 => Fmt::U8,
        16 => Fmt::I16,
        32 => Fmt::I32,
        -32 => Fmt::F32,
        -64 => Fmt::F64,
        b => return Err(format!("unsupported BITPIX {b}")),
    };
    let channels = match num("NAXIS").unwrap_or(0.0) as i64 {
        2 => 1.0,
        3 => num("NAXIS3").unwrap_or(0.0),
        0 => return Err("no image in primary HDU (compressed or extension-only FITS)".into()),
        n => return Err(format!("unsupported NAXIS {n}")),
    };
    let (width, height, channels) = geometry(num("NAXIS1").unwrap_or(0.0), num("NAXIS2").unwrap_or(0.0), channels)?;
    let cfa = Some(&keys).filter(|_| channels == 1).and_then(bayerpat_cfa);
    let bottom_up = keys.get("ROWORDER").is_some_and(|v| v.trim().eq_ignore_ascii_case("BOTTOM-UP"));
    let stored_len = width * height * channels * fmt.bytes();
    Ok(Header {
        width,
        height,
        channels,
        fmt,
        big_endian: true,
        data_off: end.div_ceil(2880) * 2880,
        bzero: num("BZERO").unwrap_or(0.0),
        bscale: num("BSCALE").unwrap_or(1.0),
        bounds: None,
        keys,
        stored_len,
        compression: None,
        cfa,
        bottom_up,
    })
}

/// Attributes of every `<name ...>` element in `xml`.
// Limitation: quote-aware scan, not an XML parser; move to quick-xml if a real file breaks it.
fn elements(xml: &str, name: &str) -> Vec<HashMap<String, String>> {
    let open = format!("<{name}");
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        rest = &rest[at + open.len()..];
        if !rest.starts_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let mut attrs = HashMap::new();
        loop {
            rest = rest.trim_start();
            let Some(eq) = rest.find(['=', '>']) else { break };
            if rest.as_bytes()[eq] == b'>' {
                break;
            }
            let key = rest[..eq].trim();
            let after = rest[eq + 1..].trim_start();
            let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else { break };
            let Some(close) = after[1..].find(quote) else { break };
            let value = after[1..1 + close]
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            attrs.insert(key.to_string(), value);
            rest = &after[close + 2..];
        }
        found.push(attrs);
    }
    found
}

fn parse_xisf(buf: &[u8]) -> Result<Header> {
    if buf.len() < 16 {
        return Err(TRUNCATED.into());
    }
    let len = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
    if len > MAX_HEADER {
        return Err("header too large".into());
    }
    let xml = String::from_utf8_lossy(buf.get(16..16 + len).ok_or(TRUNCATED)?);
    let image = elements(&xml, "Image").into_iter().next().ok_or("no Image element")?;
    let attr = |k: &str| image.get(k).map(String::as_str);
    let pair = |s: &str| -> Vec<f64> { s.split(':').filter_map(|p| p.trim().parse().ok()).collect() };

    if image.contains_key("subblocks") {
        return Err("XISF compression subblocks not supported".into());
    }
    if attr("pixelStorage").is_some_and(|p| !p.eq_ignore_ascii_case("planar")) {
        return Err("unsupported XISF pixel storage".into());
    }
    let geo = pair(attr("geometry").ok_or("missing geometry")?);
    if geo.len() != 3 {
        return Err("unsupported geometry".into());
    }
    let (width, height, channels) = geometry(geo[0], geo[1], geo[2])?;
    let fmt = match attr("sampleFormat").unwrap_or("") {
        "UInt8" => Fmt::U8,
        "UInt16" => Fmt::U16,
        "UInt32" => Fmt::U32,
        "Float32" => Fmt::F32,
        "Float64" => Fmt::F64,
        f => return Err(format!("unsupported sampleFormat {f}")),
    };
    let location = attr("location").and_then(|l| l.strip_prefix("attachment:")).ok_or("unsupported XISF data location")?;
    let loc = pair(location);
    if loc.len() != 2 {
        return Err("bad attachment location".into());
    }
    let mut header = Header {
        width,
        height,
        channels,
        fmt,
        big_endian: attr("byteOrder") == Some("big"),
        data_off: loc[0] as usize,
        bzero: 0.0,
        bscale: 1.0,
        bounds: attr("bounds").map(pair).filter(|b| b.len() == 2).map(|b| (b[0], b[1])),
        keys: HashMap::new(),
        stored_len: loc[1] as usize,
        compression: None,
        cfa: None,
        bottom_up: false,
    };
    if loc[0] < 0.0 || loc[1] < 0.0 {
        return Err("bad attachment location".into());
    }
    match attr("compression") {
        None if header.stored_len != header.data_len() => return Err("attachment size does not match geometry".into()),
        None => {}
        Some(c) => {
            let comp = parse_compression(c)?;
            if comp.raw_len != header.data_len() {
                return Err("compressed size claim does not match geometry".into());
            }
            header.compression = Some(comp);
        }
    }
    let mut keys = HashMap::new();
    for mut k in elements(&xml, "FITSKeyword") {
        if let (Some(name), Some(value)) = (k.remove("name"), k.remove("value")) {
            keys.entry(name).or_insert(value.trim().trim_matches('\'').trim().to_string());
        }
    }
    let cfa = if channels != 1 {
        None
    } else if let Some(el) = elements(&xml, "ColorFilterArray").into_iter().next() {
        let dim = |k: &str| el.get(k).map(|v| v.trim()) == Some("2");
        el.get("pattern").filter(|_| dim("width") && dim("height")).and_then(|p| parse_cfa(p, 0, 0))
    } else {
        bayerpat_cfa(&keys)
    };
    Ok(Header { keys, cfa, ..header })
}

fn parse_compression(s: &str) -> Result<Compression> {
    let bad = || format!("bad XISF compression attribute ({s})");
    let mut parts = s.split(':');
    let spec = parts.next().ok_or_else(bad)?.trim().to_ascii_lowercase();
    let raw_len: usize = parts.next().and_then(|v| v.trim().parse().ok()).ok_or_else(bad)?;
    let (name, shuffled) = match spec.strip_suffix("+sh") {
        Some(n) => (n, true),
        None => (spec.as_str(), false),
    };
    let codec = match name {
        "zlib" => Codec::Zlib,
        "lz4" | "lz4hc" => Codec::Lz4,
        "zstd" => Codec::Zstd,
        _ => return Err(format!("unsupported XISF compression codec {name}")),
    };
    let shuffle = if shuffled {
        parts.next().and_then(|v| v.trim().parse().ok()).filter(|n| (1..=16).contains(n)).ok_or_else(bad)?
    } else {
        0
    };
    if parts.next().is_some() {
        return Err(bad());
    }
    Ok(Compression { codec, shuffle, raw_len })
}

/// Decompresses one block to exactly `c.raw_len` bytes, never producing more.
fn inflate(c: &Compression, src: &[u8]) -> Result<Vec<u8>> {
    let n = c.raw_len;
    let mut out = Vec::new();
    out.try_reserve_exact(n).map_err(|_| "out of memory for decompression")?;
    fn drain(r: impl Read, n: usize, out: &mut Vec<u8>) -> Result<()> {
        // one byte past the claim detects an oversized stream without unbounded growth
        r.take(n as u64 + 1).read_to_end(out).map_err(|e| format!("decompression failed: {e}"))?;
        Ok(())
    }
    match c.codec {
        Codec::Lz4 => {
            // lz4 block ratio is at most ~255:1; rejects tiny inputs claiming gigabytes
            if n / 255 > src.len() + 1 {
                return Err("lz4 size claim impossible for stored size".into());
            }
            out.resize(n, 0);
            let got = lz4_flex::block::decompress_into(src, &mut out).map_err(|e| format!("lz4 decompression failed: {e}"))?;
            out.truncate(got);
        }
        Codec::Zlib => drain(flate2::read::ZlibDecoder::new(src), n, &mut out)?,
        Codec::Zstd => {
            let mut d = ruzstd::decoding::StreamingDecoder::new(src).map_err(|e| format!("zstd: {e}"))?;
            drain(&mut d, n, &mut out)?
        }
    }
    if out.len() != n {
        return Err("decompressed size does not match header".into());
    }
    if c.shuffle > 1 {
        out = unshuffle(&out, c.shuffle);
    }
    Ok(out)
}

/// Inverse of XISF byte shuffling; trailing bytes (len not a multiple of `item`) stay in place.
fn unshuffle(src: &[u8], item: usize) -> Vec<u8> {
    let mut dst = src.to_vec();
    if item < 2 || item > src.len() {
        return dst; // no complete item: everything is tail
    }
    let n = src.len() / item;
    for b in 0..item {
        for (i, &v) in src[b * n..(b + 1) * n].iter().enumerate() {
            dst[i * item + b] = v;
        }
    }
    dst
}

/// Reads and parses only the header, and checks the file is long enough to hold its pixels.
pub fn read_header(path: &Path) -> Result<Header> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let file_len = file.metadata().map_err(|e| e.to_string())?.len();
    let mut buf = Vec::new();
    let mut want = 2880 * 4;
    loop {
        file.by_ref().take((want - buf.len()) as u64).read_to_end(&mut buf).map_err(|e| e.to_string())?;
        match parse_header(&buf) {
            Err(e) if e == TRUNCATED && buf.len() == want => {
                want = if buf.starts_with(b"XISF0100") {
                    16 + u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize
                } else {
                    want * 2
                };
                if want > MAX_HEADER || want <= buf.len() {
                    return Err("header too large".into());
                }
            }
            parsed => {
                let header = parsed?;
                header.check_len(file_len)?;
                return Ok(header);
            }
        }
    }
}

fn raw(fmt: Fmt, big_endian: bool, b: &[u8]) -> f64 {
    macro_rules! rd {
        ($t:ty) => {{
            let a = b.try_into().unwrap();
            (if big_endian { <$t>::from_be_bytes(a) } else { <$t>::from_le_bytes(a) }) as f64
        }};
    }
    match fmt {
        Fmt::U8 => b[0] as f64,
        Fmt::I16 => rd!(i16),
        Fmt::U16 => rd!(u16),
        Fmt::I32 => rd!(i32),
        Fmt::U32 => rd!(u32),
        Fmt::F32 => rd!(f32),
        Fmt::F64 => rd!(f64),
    }
}

/// Physical value range mapped onto 0..65535 for display. XISF `bounds` applies to float formats only;
/// integer formats ignore it, whatever the byte order.
fn range(h: &Header, data: &[u8]) -> (f64, f64) {
    if matches!(h.fmt, Fmt::F32 | Fmt::F64) {
        if let Some((lo, hi)) = h.bounds.filter(|b| b.1 > b.0) {
            return (lo, hi);
        }
    }
    match h.fmt {
        Fmt::U8 => (0.0, 255.0),
        Fmt::I16 | Fmt::U16 => (0.0, 65535.0),
        _ => {
            // Limitation: no declared range, so guess from a subsample: 0..1, else 0..65535, else min..max.
            let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
            for c in data.chunks_exact(h.fmt.bytes()).step_by(97) {
                let v = raw(h.fmt, h.big_endian, c) * h.bscale + h.bzero;
                if v.is_finite() {
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            if lo >= 0.0 && hi <= 1.0 {
                (0.0, 1.0)
            } else if lo >= 0.0 && hi <= 65535.0 {
                (0.0, 65535.0)
            } else if hi > lo {
                (lo, hi)
            } else {
                (0.0, 1.0)
            }
        }
    }
}

fn convert<const N: usize>(src: &[u8], dst: &mut [u16], threads: usize, f: impl Fn([u8; N]) -> u16 + Sync) {
    let per = dst.len().div_ceil(threads.max(1));
    par_chunks(dst, per, threads, |start, out| {
        let src = &src[start * N..(start + out.len()) * N];
        for (o, c) in out.iter_mut().zip(src.chunks_exact(N)) {
            *o = f(c.try_into().unwrap());
        }
    });
}

/// Zeroed `Vec<u16>` (lazily committed, like `vec!`) whose allocation failure is an `Err`, not an abort.
fn zeroed_u16(n: usize) -> Result<Vec<u16>> {
    let layout = std::alloc::Layout::array::<u16>(n).map_err(|_| "image too large")?;
    if layout.size() == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: non-zero size; the layout is exactly what `Vec<u16>` frees with for capacity `n`; zeroed bytes are valid u16.
    unsafe {
        let p = std::alloc::alloc_zeroed(layout) as *mut u16;
        if p.is_null() {
            return Err("out of memory for image".into());
        }
        Ok(Vec::from_raw_parts(p, n, n))
    }
}

/// Decodes a whole file held in memory to a planar 16-bit image.
pub fn decode(bytes: &[u8], threads: usize) -> Result<(Header, Image)> {
    let h = parse_header(bytes)?;
    h.check_len(bytes.len() as u64)?;
    // the one size gate: every format and codec passes here before any buffer is sized from the header
    if h.samples() > MAX_SAMPLES || h.data_len() > MAX_DATA_BYTES {
        return Err("image too large".into());
    }
    let owned;
    let data = match &h.compression {
        None => &bytes[h.data_off..h.data_off + h.data_len()],
        Some(c) => {
            owned = inflate(c, &bytes[h.data_off..h.data_off + h.stored_len])?;
            &owned[..]
        }
    };
    let mut out = zeroed_u16(h.samples())?;
    let (lo, hi) = range(&h, data);
    let unscaled = h.bscale == 1.0 && h.bzero == 0.0;
    match (h.fmt, h.big_endian) {
        // NINA / camera FITS: signed 16-bit offset by 32768
        (Fmt::I16, true) if h.bscale == 1.0 && h.bzero == 32768.0 => {
            convert::<2>(data, &mut out, threads, |b| u16::from_be_bytes(b) ^ 0x8000)
        }
        (Fmt::U16, false) if unscaled => convert::<2>(data, &mut out, threads, u16::from_le_bytes),
        // PixInsight XISF: little-endian float
        (Fmt::F32, false) if unscaled => {
            let (lo, k) = (lo as f32, (65535.0 / (hi - lo)) as f32);
            convert::<4>(data, &mut out, threads, move |b| ((f32::from_le_bytes(b) - lo) * k + 0.5) as u16)
        }
        (fmt, be) => {
            let (nb, k) = (fmt.bytes(), 65535.0 / (hi - lo));
            let per = out.len().div_ceil(threads.max(1));
            par_chunks(&mut out, per, threads, |start, o| {
                for (o, c) in o.iter_mut().zip(data[start * nb..].chunks_exact(nb)) {
                    // float-to-int `as` saturates and maps NaN to 0
                    *o = ((raw(fmt, be, c) * h.bscale + h.bzero - lo) * k + 0.5) as u16;
                }
            });
        }
    }
    let image = Image { w: h.width, h: h.height, c: h.channels, data: out };
    Ok((h, image))
}

/// File contents; `Deref`s to the bytes.
pub struct FileBuf {
    v: Vec<u8>,
    off: usize,
    len: usize,
}

impl std::ops::Deref for FileBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.v[self.off..self.off + self.len]
    }
}

/// Reads a whole file. `unbuffered` bypasses the Windows file cache (true cold-disk timing).
// Opened with Rust's default share mode (read + write + delete), so other programs are never blocked.
pub fn read_file(path: &Path, unbuffered: bool) -> std::io::Result<FileBuf> {
    if !unbuffered {
        let v = std::fs::read(path)?;
        let len = v.len();
        return Ok(FileBuf { v, off: 0, len });
    }
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const ALIGN: usize = 4096; // unbuffered IO needs sector-aligned buffer and length
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(path)?;
    let len = file.metadata()?.len() as usize;
    let padded = len.div_ceil(ALIGN) * ALIGN;
    let mut v = vec![0u8; padded + ALIGN];
    let off = v.as_ptr().align_offset(ALIGN);
    let mut got = 0;
    while got < len {
        let n = file.read(&mut v[off + got..off + padded])?;
        if n == 0 {
            break;
        }
        got += n;
        if got < len && got % ALIGN != 0 {
            // short read left the offset unaligned; unbuffered IO cannot continue from here
            return read_file(path, false);
        }
    }
    Ok(FileBuf { v, off, len: got.min(len) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits(cards: &[&str], data: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        for c in cards.iter().chain(&["END"]) {
            v.extend(format!("{c:<80}").bytes());
        }
        v.resize(v.len().div_ceil(2880) * 2880, b' ');
        v.extend(data);
        v
    }

    const NINA: [&str; 7] = [
        "SIMPLE  =                    T / C# FITS",
        "BITPIX  =                   16",
        "NAXIS   =                    2 / Dimensionality",
        "NAXIS1  =                    2",
        "NAXIS2  =                    1",
        "BZERO   =                32768",
        "FILTER  = 'B       '           / Active filter name",
    ];

    #[test]
    fn fits_16bit_bzero() {
        let file = fits(&NINA, &[0x80, 0x00, 0x00, 0x00]);
        let (h, img) = decode(&file, 1).unwrap();
        assert_eq!((h.width, h.height, h.channels, h.data_off), (2, 1, 1, 2880));
        assert_eq!(h.keys["FILTER"], "B");
        assert_eq!(img.data, vec![0, 32768]);
    }

    #[test]
    fn fits_generic_path_matches_fast_path() {
        // BSCALE present forces nothing; BZERO 0 takes the generic path and clamps negatives
        let mut cards = NINA.to_vec();
        cards[5] = "BZERO   =                    0";
        let file = fits(&cards, &[0x80, 0x00, 0x01, 0x00]);
        assert_eq!(decode(&file, 1).unwrap().1.data, vec![0, 256]);
    }

    #[test]
    fn fits_float_unit_range() {
        let mut cards = NINA.to_vec();
        cards[1] = "BITPIX  =                  -32";
        cards.remove(5);
        let data: Vec<u8> = [0.5f32, 1.0].iter().flat_map(|v| v.to_be_bytes()).collect();
        assert_eq!(decode(&fits(&cards, &data), 1).unwrap().1.data, vec![32768, 65535]);
    }

    #[test]
    fn short_file_is_incomplete_not_a_panic() {
        let file = fits(&NINA, &[0x80, 0x00]);
        assert_eq!(decode(&file, 1).err().unwrap(), "incomplete file");
        let mut huge = NINA.to_vec();
        huge[3] = "NAXIS1  =               999999";
        huge[4] = "NAXIS2  =               999999";
        assert_eq!(decode(&fits(&huge, &[0; 4]), 1).err().unwrap(), "incomplete file");
        assert!(decode(b"SIMPLE  = T", 1).is_err());
        assert!(decode(b"garbage", 1).is_err());
    }

    fn xisf(image_attrs: &str, data: &[u8]) -> Vec<u8> {
        let xml = format!(
            "<?xml version=\"1.0\"?><xisf version=\"1.0\"><Image {image_attrs} location=\"attachment:4096:{}\">\
             <FITSKeyword name=\"FILTER\" value=\"'L'\" comment=\"a &gt; b\"/></Image></xisf>",
            data.len()
        );
        let mut v = b"XISF0100".to_vec();
        v.extend((xml.len() as u32).to_le_bytes());
        v.extend([0; 4]);
        v.extend(xml.bytes());
        v.resize(4096, 0);
        v.extend(data);
        v
    }

    #[test]
    fn xisf_float32_bounds() {
        let data: Vec<u8> = [0.5f32, 1.0, 0.0, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let file = xisf("geometry=\"2:2:1\" sampleFormat=\"Float32\" bounds=\"0:1\" colorSpace=\"Gray\"", &data);
        let (h, img) = decode(&file, 2).unwrap();
        assert_eq!((h.width, h.height, h.data_off), (2, 2, 4096));
        assert_eq!(h.keys["FILTER"], "L");
        assert_eq!(img.data, vec![32768, 65535, 0, 65535]);
    }

    #[test]
    fn xisf_rejects_size_mismatch() {
        let file = xisf("geometry=\"2:2:1\" sampleFormat=\"UInt16\"", &[0; 6]);
        assert!(decode(&file, 1).is_err());
    }

    fn pixels() -> Vec<u8> {
        // 4x3 UInt16 LE, values chosen so every byte plane differs
        (0..12u16).flat_map(|i| (i * 1021 + 7).to_le_bytes()).collect()
    }

    fn shuffle(raw: &[u8], item: usize) -> Vec<u8> {
        let n = raw.len() / item;
        let mut out = raw.to_vec();
        for i in 0..n {
            for b in 0..item {
                out[b * n + i] = raw[i * item + b];
            }
        }
        out
    }

    fn compress(codec: &str, data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        match codec {
            "zlib" => {
                let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            "lz4" | "lz4hc" => lz4_flex::block::compress(data),
            _ => ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest),
        }
    }

    fn comp_file(codec: &str, sh: bool, raw_attr: usize, stored: &[u8]) -> Vec<u8> {
        let sh = if sh { format!("+sh:{raw_attr}:2") } else { format!(":{raw_attr}") };
        let codec_attr = format!("{codec}{sh}");
        xisf(&format!("geometry=\"4:3:1\" sampleFormat=\"UInt16\" compression=\"{codec_attr}\""), stored)
    }

    #[test]
    fn xisf_compressed_roundtrip_all_codecs() {
        let raw = pixels();
        for codec in ["zlib", "lz4", "lz4hc", "zstd"] {
            for sh in [false, true] {
                let src = if sh { shuffle(&raw, 2) } else { raw.clone() };
                let file = comp_file(codec, sh, raw.len(), &compress(codec, &src));
                let h = parse_header(&file).unwrap();
                assert!(h.compression.is_some());
                let (_, img) = decode(&file, 2).unwrap();
                let want: Vec<u16> = raw.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                assert_eq!(img.data, want, "{codec} sh={sh}");
            }
        }
    }

    #[test]
    fn unshuffle_keeps_tail() {
        let raw: Vec<u8> = (1..=11).collect(); // 5 items of 2 bytes + 1 tail byte
        assert_eq!(unshuffle(&shuffle(&raw, 2), 2), raw);
        let raw: Vec<u8> = (1..=14).collect();
        assert_eq!(unshuffle(&shuffle(&raw, 4), 4), raw);
    }

    #[test]
    fn xisf_corrupt_compressed_is_err() {
        let raw = pixels();
        for codec in ["zlib", "lz4", "zstd"] {
            let good = compress(codec, &raw);
            // truncated, garbage, empty
            for bad in [good[..good.len() / 2].to_vec(), vec![0xFF; good.len()], vec![0u8; 4]] {
                let file = comp_file(codec, false, raw.len(), &bad);
                assert!(decode(&file, 1).is_err(), "{codec}");
            }
            // stream decodes to more than the header claims
            let big = compress(codec, &[raw.clone(), raw.clone()].concat());
            assert!(decode(&comp_file(codec, false, raw.len(), &big), 1).is_err(), "{codec} oversized");
            // stream decodes to less than claimed
            let small = compress(codec, &raw[..raw.len() - 2]);
            assert!(decode(&comp_file(codec, false, raw.len(), &small), 1).is_err(), "{codec} short");
        }
    }

    #[test]
    fn xisf_compressed_bad_claims_rejected() {
        let raw = pixels();
        let z = compress("zlib", &raw);
        // declared uncompressed size disagrees with geometry
        assert!(decode(&comp_file("zlib", false, raw.len() + 2, &z), 1).is_err());
        // huge geometry with tiny stored block: never allocates
        let f = xisf("geometry=\"1000000:1000000:1\" sampleFormat=\"UInt16\" compression=\"lz4:2000000000000\"", &z);
        assert!(decode(&f, 1).is_err());
        let f = xisf("geometry=\"40000:40000:1\" sampleFormat=\"UInt16\" compression=\"lz4:3200000000\"", &z);
        assert!(decode(&f, 1).is_err());
        // subblocks, unknown codec, missing shuffle item size, trailing field
        for attr in ["zlib:24 subblocks=\"1\"", "bogus:24", "zlib+sh:24", "zlib+sh:24:0", "zlib:24:2", "zlib"] {
            let f = xisf(&format!("geometry=\"4:3:1\" sampleFormat=\"UInt16\" compression=\"{attr}\""), &z);
            if attr.contains("subblocks") {
                let f = xisf("geometry=\"4:3:1\" sampleFormat=\"UInt16\" compression=\"zlib:24\" subblocks=\"1\"", &z);
                assert!(parse_header(&f).is_err());
            } else {
                assert!(parse_header(&f).is_err(), "{attr}");
            }
        }
        // stored size beyond end of file
        let mut f = comp_file("zlib", false, raw.len(), &z);
        f.truncate(f.len() - 3);
        assert_eq!(decode(&f, 1).err().unwrap(), "incomplete file");
    }

    fn bayer_fits(extra: &[&str]) -> Vec<u8> {
        let mut cards = NINA.to_vec();
        cards.remove(5);
        cards.extend(extra);
        fits(&cards, &[0; 4])
    }

    #[test]
    fn fits_cfa_and_roworder() {
        let cfa = |extra: &[&str]| parse_header(&bayer_fits(extra)).unwrap().cfa;
        assert_eq!(cfa(&[]), None);
        assert_eq!(cfa(&["BAYERPAT= 'RGGB    '"]), Some([0, 1, 1, 2]));
        assert_eq!(cfa(&["BAYERPAT= 'GBRG    '"]), Some([1, 2, 0, 1]));
        assert_eq!(cfa(&["BAYERPAT= 'RGGB    '", "XBAYROFF=                    1"]), Some([1, 0, 2, 1]));
        assert_eq!(cfa(&["BAYERPAT= 'RGGB    '", "YBAYROFF=                    1"]), Some([1, 2, 0, 1]));
        assert_eq!(cfa(&["BAYERPAT= 'RGGB    '", "XBAYROFF=                    2", "YBAYROFF=                    3"]), Some([1, 2, 0, 1]));
        assert_eq!(cfa(&["BAYERPAT= 'CMYG    '"]), None);
        assert_eq!(cfa(&["BAYERPAT= 'RGGBRGGB'"]), None);
        assert!(!parse_header(&bayer_fits(&[])).unwrap().bottom_up);
        assert!(parse_header(&bayer_fits(&["ROWORDER= 'bottom-up'"])).unwrap().bottom_up);
        assert!(!parse_header(&bayer_fits(&["ROWORDER= 'TOP-DOWN'"])).unwrap().bottom_up);
    }

    #[test]
    fn xisf_cfa_element_and_keyword_fallback() {
        let data = [0u8; 8];
        let attrs = "geometry=\"2:2:1\" sampleFormat=\"UInt16\"";
        let with = |child: &str| -> Option<[u8; 4]> {
            let xml = format!(
                "<xisf><Image {attrs} location=\"attachment:4096:8\">{child}</Image></xisf>"
            );
            let mut v = b"XISF0100".to_vec();
            v.extend((xml.len() as u32).to_le_bytes());
            v.extend([0; 4]);
            v.extend(xml.bytes());
            v.resize(4096, 0);
            v.extend(data);
            parse_header(&v).unwrap().cfa
        };
        assert_eq!(with("<ColorFilterArray pattern=\"RGGB\" width=\"2\" height=\"2\"/>"), Some([0, 1, 1, 2]));
        assert_eq!(with("<ColorFilterArray pattern=\"BGGR\" width=\"2\" height=\"2\" name=\"x\"/>"), Some([2, 1, 1, 0]));
        assert_eq!(with("<ColorFilterArray pattern=\"RGGBRGGB\" width=\"4\" height=\"2\"/>"), None);
        assert_eq!(with("<ColorFilterArray pattern=\"RGGB\" width=\"4\" height=\"1\"/>"), None);
        assert_eq!(with("<FITSKeyword name=\"BAYERPAT\" value=\"'GRBG'\" comment=\"\"/>"), Some([1, 0, 2, 1]));
        assert_eq!(with(""), None);
    }

    fn zlib_small() -> Vec<u8> {
        compress("zlib", &pixels())
    }

    #[test]
    fn crafted_shuffle_item_fails_fast() {
        let z = zlib_small();
        for item in ["0", "17", "24", "1000000000000000000"] {
            let attrs = format!("geometry=\"4:3:1\" sampleFormat=\"UInt16\" compression=\"zlib+sh:24:{item}\"");
            let f = xisf(&attrs, &z);
            let t = std::time::Instant::now();
            assert!(decode(&f, 1).is_err(), "{item}");
            assert!(t.elapsed().as_secs() < 2);
        }
        assert_eq!(unshuffle(&[1, 2, 3], 24), vec![1, 2, 3]);
    }

    #[test]
    fn oversized_images_rejected_before_allocation() {
        let z = zlib_small();
        let t = std::time::Instant::now();
        // 46340^2 UInt8 bomb: 2.1 G samples
        let f = xisf("geometry=\"46340:46340:1\" sampleFormat=\"UInt8\" compression=\"zlib:2147395600\"", &z);
        assert_eq!(decode(&f, 1).err().unwrap(), "image too large");
        let f = xisf("geometry=\"30000:30000:1\" sampleFormat=\"Float64\" compression=\"zstd:7200000000\"", &z);
        assert_eq!(decode(&f, 1).err().unwrap(), "image too large");
        assert!(t.elapsed().as_secs() < 2);
        // legitimate large frames stay under the cap
        for (w, h, c) in [(12_500usize, 12_000usize, 1usize), (9_576, 6_388, 3)] {
            assert!(w * h * c <= MAX_SAMPLES);
        }
        assert!(zeroed_u16(1000).unwrap().iter().all(|&v| v == 0));
    }

    #[test]
    fn header_cap_shared_by_decode() {
        let mut f = b"SIMPLE  =                    T".to_vec();
        f.resize(80, b' ');
        while f.len() < MAX_HEADER + 4096 {
            f.extend(format!("{:<80}", "COMMENT filler").bytes());
        }
        assert_eq!(decode(&f, 1).err().unwrap(), "header too large");
        let mut x = b"XISF0100".to_vec();
        x.extend(u32::MAX.to_le_bytes());
        x.extend([0; 4]);
        assert_eq!(parse_header(&x).err().unwrap(), "header too large");
    }

    #[test]
    fn xisf_integer_formats_ignore_bounds_in_both_byte_orders() {
        let vals = [0u16, 500, 1000, 65535];
        for order in ["little", "big"] {
            let data: Vec<u8> = vals.iter().flat_map(|v| if order == "big" { v.to_be_bytes() } else { v.to_le_bytes() }).collect();
            let f = xisf(&format!("geometry=\"2:2:1\" sampleFormat=\"UInt16\" bounds=\"0:1000\" byteOrder=\"{order}\""), &data);
            assert_eq!(decode(&f, 1).unwrap().1.data, vals.to_vec(), "{order}");
        }
    }
}
