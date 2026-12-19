# PDF-Reada

An open source PDF viewer for Windows, written in Rust with [egui](https://github.com/emilk/egui) and [pdfium](https://pdfium.googlesource.com/pdfium/) (via `pdfium-render`).

Features:

- Continuous scrolling through the whole document, fitted to the window width and centred (also when maximised)
- **Scroll** tool (default): drag the page to scroll. Middle-mouse drag always scrolls
- **Select text** tool: drag to select across lines and pages, `Ctrl+C` to copy, `Ctrl+A` to select all, `Esc` to clear
- Text search with highlighting (case-insensitive): `Ctrl+F`, `Enter` / `Shift+Enter` for next / previous
- Right-click menu: switch Scroll / Select text, Copy, Select all, Rotate, Zoom, Find
- Rotate the view left or right with the toolbar arrows, or `Ctrl+[` / `Ctrl+]`
- Password-protected PDFs: you are asked for the password when you open one
- Zoom: `Ctrl+Plus` / `Ctrl+Minus`, `Ctrl`+mouse wheel, `Ctrl+0` to fit width
- Open with `Ctrl+O`, drag and drop, or `pdf-reada.exe file.pdf` (so "Open with…" works)
- `Page Up` / `Page Down` / `Home` / `End` to move around

## Build

Download a pdfium build from [pdfium-binaries](https://github.com/bblanchon/pdfium-binaries/releases) and place `pdfium.dll` (Windows) next to the executable, or point `PDFIUM_DYNAMIC_LIB_PATH` at the folder containing the library.

```bash
cargo run --release
cargo test
```

Cross-compile for Windows from Linux (needs `mingw-w64` and `rustup target add x86_64-pc-windows-gnu`):

```bash
cargo build --release --target x86_64-pc-windows-gnu
```

## License

[MIT](LICENSE)
