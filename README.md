<p align="center"><img src="assets/icon-128.png" alt="PDF-Reada icon" width="96"></p>

# PDF-Reada

A small, fast, open source PDF viewer for Windows. No installer, no account, no network, no bloat.

It does one thing: open a PDF and let you read, search, copy and print it.

- **Portable.** Unzip and run `pdf-reada.exe`. Nothing to install, no admin rights, no Visual C++ runtime needed (CI checks this on every build).
- **Light.** A native Rust program: one ~5 MB exe plus the pdfium engine (`pdfium.dll`, ~8 MB). No Electron, no browser engine, no .NET.
- **Private.** It never connects to the internet and keeps no settings, history or cache. There is no telemetry, updater or ads. It contains no networking code.
- **Viewer only.** No annotating, form filling, signing or editing, on purpose.

<p align="center"><img src="docs/screenshot.png" alt="PDF-Reada showing a PDF in a tab" width="560"></p>

## What it does

- Continuous scrolling, fitted to the window width and centred, also when maximised
- **Scroll** tool (default): drag the page to scroll. **Select text** tool: drag to select across lines and pages, then copy
- Text search with highlighting: `Ctrl+F`, `Enter` / `Shift+Enter` for next / previous
- **Print** (`Ctrl+P`, the Print… button or the right-click menu): the standard Windows print dialog with printer, page range, copies and collate. Pages are shrunk to fit, never enlarged, centred, and landscape pages are turned to fit. It follows your view rotation. A PDF's "no printing" setting is respected (see *Limits*)
- Rotate the view left or right (toolbar, or `Ctrl+[` / `Ctrl+]`)
- Password-protected PDFs: you are asked for the password when you open one
- Zoom with `Ctrl+Plus` / `Ctrl+Minus` / `Ctrl`+mouse wheel; `Ctrl+0` fits the width, `Ctrl+2` fits a whole page, `Ctrl+1` shows actual size
- **Links** work: click a link to jump to its page, or to open a web or mail link in your browser (hover to see where it goes; other kinds of link are ignored)
- **Contents** panel (`Ctrl+B`) shows the document's table of contents when it has one; click an entry to jump there
- **Go to page** with `Ctrl+G`, or click the page number in the toolbar
- **Page layouts**: one page, two pages side by side, or book view (the first page stands alone as a cover). Click the layout button in the toolbar, or press `Ctrl+6` / `Ctrl+7` / `Ctrl+8`
- **Full screen** (`F11` or `F5`): no toolbar, one page (or spread) fitted to the screen on black. Space, `Enter`, the arrow keys, the mouse wheel or a click move on; right-click goes back; `Esc` leaves
- **Reloads itself** when another program rewrites the open file (a LaTeX build, a report export), keeping your page and zoom. Files up to 100 MB are read into memory, so they are never locked while you view them
- **About** (`F1`, far right of the toolbar): the app and pdfium versions, licences, and a button that copies the details for a bug report
- Right-click menu: Scroll / Select text, Copy, Select all, Rotate, Zoom, Fit width, page layout, Full screen, Find, Print
- **Tabs**: open several PDFs at once. The tab strip appears when two or more are open. Each tab keeps its own page, zoom, rotation and search. `Ctrl+Tab` / `Ctrl+Shift+Tab` switch, `Ctrl+W` or the × (or a middle-click) closes one
- **One window**: opening another PDF (from File Explorer, "Open with", or the command line) while PDF-Reada is running adds a tab to the existing window and brings it to the front. This uses a local Windows pipe, not the network
- Open with `Ctrl+O` (pick several at once), drag and drop, or the command line (below)

### Command line

```
pdf-reada.exe report.pdf -page 12 -zoom 150
pdf-reada.exe book.pdf -zoom fit-page
```

| Option | Meaning |
| --- | --- |
| `-page N` | Open at page *N* (the last page if *N* is too big) |
| `-zoom N` | Zoom *N* percent, where 100 is actual size (10 to 800) |
| `-zoom fit-width` / `fit-page` / `actual` | Fit the width, fit a whole page, or actual size |

Unknown options are ignored.

## Install

1. Download `PDF-Reada-<version>-windows-x64.zip` from the [Releases](../../releases) page.
2. Check it (optional): compare with `SHA256SUMS.txt` from the same release.
   ```powershell
   Get-FileHash .\PDF-Reada-<version>-windows-x64.zip -Algorithm SHA256
   ```
3. Unzip it somewhere permanent, e.g. `C:\Tools\PDF-Reada`, and run `pdf-reada.exe`. Keep `pdfium.dll` beside it.

The exe is not code-signed yet, so Windows SmartScreen may warn about an unrecognised app the first time: choose **More info → Run anyway**.

### Make it your default PDF app

1. Right-click any PDF in File Explorer and choose **Open with → Choose another app**.
2. Scroll down and choose **Choose an app on your PC** (Windows 10: **Look for another app on this PC**), then pick `pdf-reada.exe`.
3. Click **Always**.

Don't move the folder afterwards, or Windows loses track of it. To undo: Settings → Apps → Default apps → search for `.pdf`. The same steps ship in `README.txt` inside the zip.

## Limits

- It is a viewer, not an editor.
- Opening a second PDF reuses the running window only when both come from the same copy of `pdf-reada.exe` (same folder) and the same Windows user, so copies of different versions kept side by side stay separate.
- Print restrictions set inside a PDF are advisory and are read only for older encryption (RC4 / AES-128). For AES-256 files the setting can't be read, so printing is allowed.
- Printing uses plain Windows GDI. It is intended to work with any printer driver, including "Microsoft Print to PDF", but it is newer than the rest of the app, so please report problems.

## Build

Download a pdfium build from [pdfium-binaries](https://github.com/bblanchon/pdfium-binaries/releases) and put `pdfium.dll` next to the executable, or point `PDFIUM_DYNAMIC_LIB_PATH` at the folder containing the library.

```bash
cargo run --release
cargo test
```

Cross-compile for Windows from Linux (needs `mingw-w64` and `rustup target add x86_64-pc-windows-gnu`):

```bash
cargo build --release --target x86_64-pc-windows-gnu
```

## Releasing

Every pull request is tested and packaged by the *Windows build* workflow (merging to `main` doesn't build again). Pushing a version tag builds once more and publishes a GitHub Release with `SHA256SUMS.txt` attached:

```bash
# set `version` in Cargo.toml (e.g. 1.0.0), commit and push, then:
git tag v1.0.0
git push origin v1.0.0
```

The tag must match the version in `Cargo.toml`, or the build fails. A tag with a suffix such as `v1.0.0-rc1` becomes a pre-release.

## Licences

PDF-Reada is [MIT](LICENSE) licensed.

It bundles the [pdfium](https://pdfium.googlesource.com/pdfium/) PDF engine (BSD-3-Clause / Apache-2.0, built by [pdfium-binaries](https://github.com/bblanchon/pdfium-binaries)) and uses Rust libraries listed in [THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt). The release zip includes all of these licences.
