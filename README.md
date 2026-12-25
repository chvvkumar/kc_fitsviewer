# KCFITS Viewer

A Windows viewer for culling astrophotography sub-exposures: it flips through FITS and XISF frames from NINA, ASIStudio or PixInsight and moves the bad ones into a `rejected` subfolder with one key.

![A colour frame fitted to the window, with the status line below](docs/main.jpg)

## Quick start

You need Windows 11, 64-bit. Windows 10 is untested.

1. Download `kcfits.exe` from the [Releases page](https://github.com/chvvkumar/kc_fitsviewer/releases). It is one file with no installer.
2. Run it. The file is not code-signed, so Windows may show "Windows protected your PC". Choose "More info", then "Run anyway".
3. Drop a folder of subs, or one sub, onto the window.
4. Press Right and Left to flip. Press Delete on a bad frame. Press Ctrl+Z to bring it back.

The first frame appears stretched, with a status line at the bottom like this:

```
IR_ZWO ASI533MC Pro_Askar_140APO_1X_deg_20.00s_100G_70Of_3.10HFR_0003.fits   zoom 44%            F1 - Help   scan 119/149   IR 133/149   [133/149]
```

After Delete, the frame is in a `rejected` folder beside the others and the next frame is on screen.

Try your first session on a copy of a folder.

## Common tasks

### Cull one folder

Drop any file from the folder. Frames are ordered by filter, then by capture time, both read from the headers. The list is in name order for the moment it takes to read them. A frame with no date in its header sorts by its file modified time.

Up and Down jump between filter groups. Home and End go to the ends of the current group. S switches to time order across all filters; Up and Down do nothing there.

### Culling a whole night or Session or multiple folders

Drop the top folder. Folder below it that have images becomes their own list, with its own order, statistics and `rejected` subfolder. PageDown and PageUp move between folders. F opens the folder list. Each row shows the folder's frame count, its rejected count when above zero, and a mark if you opened it in this session. Counts date from when the tree was read and follow your own rejects; F5 reads the tree again.

![The folder list over a dimmed frame, one row per image folder with its frame count](docs/folders.png)

The walk skips folders named by your `rejected_dir` setting (`rejected` unless you changed it), skips hidden and system folders, and does not follow junctions or symbolic links. It goes no deeper than 12 levels below the dropped folder and stops at 5000 image folders. A notice tells you when either limit applied.

Coming back to a folder returns you to the frame you left. A folder you have not opened yet starts at its first frame.

### Judge star shapes at full resolution

Press 1 to see one image pixel per screen pixel at the cursor. Press K so the zoom and position carry over to the next frame, then flip: the same stars stay in view while they change. The view carries over only between frames of the same pixel size. R returns to fit.

![The same frame at 100%](docs/zoom.jpg)

### Find frames hit by cloud or dawn

Each frame gets its own automatic stretch, which hides changes in sky brightness. L locks the stretch to the current frame, so brighter and darker frames look brighter and darker.

### Review what you rejected

V switches to the folder's rejected frames. There, Delete moves a frame back.

### Look at finished images

Automatic stretch assumes raw, linear data and washes out an image that is already processed. Press A to turn it off: pixel values go straight to the screen and colour channels keep their own balance. The status line shows `NO STRETCH`. The choice lasts until you press A again or close the viewer. Embedded ICC profiles are not applied.

### Colour cameras

Bayer frames display in colour with a separate stretch per channel, so the background is neutral. The pattern comes from the `BAYERPAT`, `XBAYROFF` and `YBAYROFF` header keywords. If the header is missing or wrong, B cycles the pattern for the current folder: the header's own, then the four patterns starting with your `bayer_default`, then mono.

## Rejecting and undo

- Delete moves the file into `rejected` inside the folder you are viewing. Nothing is ever deleted.
- A move never replaces a file and never copies one. If a file of that name is already there, or the file is open in another program, the move fails, the file stays put, and the status line says why.
- Delete acts only on the frame you can see. While a frame or a folder is still loading, Delete, Ctrl+Z and V do nothing and the status line says so.
- Delete, Ctrl+Z and V act once per key press. Holding the key down does not repeat them.
- Ctrl+Z undoes moves in reverse order for the whole session, across folders. It refuses if the file at that place is no longer the one it moved.

## Keys

F1 shows this list in the viewer.

![The key list overlay opened with F1](docs/help.jpg)

| Key | Action |
| --- | --- |
| Left / Right | previous / next frame |
| Home / End | first / last frame of the filter group |
| Up / Down | previous / next filter group (filter sort only) |
| PageUp / PageDown | previous / next folder (folder opens) |
| Ctrl+PageUp / Down | first / last folder |
| F | folder list |
| Delete | reject: move into the rejected folder (rejected view: move back) |
| Ctrl+Z | undo the last move |
| V | switch between the folder and its rejected frames |
| Wheel, + / - | zoom about the cursor |
| Drag | pan |
| Double-click | fit / 100% at the clicked point |
| 1 | 100% at the cursor (one image pixel per screen pixel) |
| R | zoom to fit |
| K | keep zoom and pan when flipping |
| S | sort by filter then time, or by time only |
| L | lock the stretch to this frame |
| A | auto-stretch on / off |
| B | Bayer pattern for this folder: header, RGGB, BGGR, GRBG, GBRG, mono |
| I | header info |
| F1 | this help |
| F3 | timing HUD |
| F5 | re-read the folder and the folder tree |
| F11 | full screen |
| U | open the page of the available update |
| Esc | close the folder list, leave full screen, or quit |

## Status line

At the left: file name, folder position when you opened a folder, zoom, then flags. At the right: scan progress while the scan runs, then filter and position in the filter group, then position in the folder.

- `loading` or `cannot show: <reason>` follows the name when a frame has no image yet or cannot be read.
- `folder 3/14` and a shortened folder path appear when you opened a folder. A `+` after the count means the walk is still running.
- Flags: `KEEP` (K), `LOCK` (L), `NO STRETCH` (A), `bayer <pattern>` (B), `reading headers`, `time order` (S), and `REJECTED VIEW` at the start of the line.
- `update <version> (U)`, in blue, appears when a newer version is out and the update check is on. U opens its release page in your browser. See [Update check](#update-check).

I shows header values for the frame. F3 shows flip and render times and cache sizes.

## Settings

The viewer keeps its settings in `kcfits.toml` beside `kcfits.exe`, or in `%APPDATA%\KCFITS Viewer\kcfits.toml` when that folder is not writable. It writes the file when you toggle K and when you close the window. An invalid value falls back to its default.

| Key | Default | Meaning |
| --- | --- | --- |
| `keep_view` | `false` | Keep zoom and pan when flipping |
| `bayer_default` | `"RGGB"` | First pattern B offers after the header's own: RGGB, BGGR, GRBG or GBRG |
| `rejected_dir` | `"rejected"` | Name of the subfolder for rejected files. One plain folder name, no path |
| `ram_budget_mb` | `0` | Cache limit in MB. 0 means a quarter of physical RAM, at most 4096 |
| `maximized` | `false` | Start maximized |
| `window` | none | Window position and size as `[x, y, width, height]` |
| `update_check` | `true` | Ask GitHub once a day whether a newer version is out. `false` sends nothing and shows no update flag |
| `update_channel` | none | Which releases to look for: `"stable"`, `"beta"` or `"alpha"`. Unset follows the build you run |

The viewer also writes two keys of its own there. `update_checked` is the time the next check is counted from: the last answer, or 23 hours before the last attempt that brought none. `update_found` is the newest version a check found.

## Update check

At start, when the last check is at least 24 hours old, the viewer asks GitHub for the newest KCFITS Viewer release. When a newer version is out, the status line shows `update <version> (U)` and U opens that release's page in your browser. The viewer downloads and installs nothing.

- What is sent: one request to `api.github.com` per day, with the viewer's version in the `User-Agent` header. No identifier, no file names, no settings. GitHub sees your IP address, as any website does.
- The flag stays until you update, or until a later check finds a still newer version and shows that one. A release that was withdrawn stays flagged until a newer one is out.
- A check without an answer is silent. The next start, an hour later at the earliest, tries again.
- To turn it off, set `update_check = false` in `kcfits.toml`. The viewer then sends no request and shows no flag, also not for a version found earlier.
- Channels: `stable` looks for stable releases only, `beta` for beta and stable, `alpha` for all three. A stable build follows `stable` unless `update_channel` says otherwise.
- Proxy: the request uses a proxy named in the environment variables `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY`, and honours `NO_PROXY`. A proxy set only in the Windows settings is not used; behind one the check gets no answer.

## Right-click entries in Explorer

```
kcfits --register
```

This adds "Open in KCFITS Viewer" to the right-click menu of `.fits`, `.fit`, `.fts`, `.fz` and `.xisf` files, of folders, and of the background of an open folder. It also lists the viewer under "Open with" for those five file types, without changing their default program. The entries are per-user keys under `HKEY_CURRENT_USER\Software\Classes`, so you do not need administrator rights. On Windows 11 they appear under "Show more options".

```
kcfits --unregister
```

This removes them. If you move `kcfits.exe`, run `--register` again.

Opening a second file while a window is open sends it to that window.

## Supported formats

- FITS: the primary image, or the first extension when it is an image and the primary HDU is empty; 8, 16 and 32-bit integer, 32 and 64-bit float; mono, Bayer or 3-plane RGB.
- Tile-compressed FITS (`.fz`, or `.fits` as AstroFiler and astropy write it): the first extension after an empty primary HDU; GZIP_1, GZIP_2 or RICE_1 with one image row per tile; quantized float images with or without subtractive dithering.
- XISF: monolithic files; UInt8, UInt16, UInt32, Float32, Float64; uncompressed, or zlib, lz4, lz4hc or zstd with optional byte shuffle.
- Not read: HCOMPRESS and PLIO tile compression, tiles other than single rows, FITS extensions after the first, table extensions, random groups, tile-compressed data cubes, distributed XISF. An uncompressed FITS data cube that is not RGB shows its first plane only.

## Speed

Measured on one machine: 26 megapixel ASI2600MM frames (6248 x 4176, 50 MB each) on a SATA SSD, Intel i7-13700K.

| Measurement | Result |
| --- | --- |
| Flip to the next frame, key press to screen | about 15 to 20 ms |
| Background scan of a folder, files not yet in the Windows cache | about 8 frames per second |
| Walk of a tree with 114 image folders and 10,339 files | 0.2 s |
| Peak memory with a 242-frame folder | about 1.6 GB |

The viewer keeps full-resolution frames near the current one and a reduced copy of every scanned frame. `ram_budget_mb` limits the total.

## Build from source

You need Rust stable. With the `x86_64-pc-windows-gnu` toolchain, rustc also needs `dlltool` and `as` from a MinGW distribution, for example WinLibs. `windres` from the same distribution is optional: it embeds the program icon. The MSVC toolchain is untested.

```
cargo build --release
```

The result is `target\release\kcfits.exe`. Without `windres` the build prints a warning and the program has no icon.

```
cargo test --release
```

For development, this prints timings of each decode stage on a folder of your own files:

```
kcfits --bench <folder> [--n <files>] [--threads <t>]
```

## Limits

- Compressed XISF has been tested on generated files only.
- The first time Windows opens an XISF file, antivirus scanning can delay it by up to a second per file. Later opens are fast.
- Folders other than the one you are viewing are not watched for changes. F5 re-reads the tree.
