# PDF-Reada

An open source PDF viewer for Windows, written in Rust with [egui](https://github.com/emilk/egui) and [pdfium](https://pdfium.googlesource.com/pdfium/) (via `pdfium-render`).

Current features: open a PDF (button or drag and drop), page navigation, zoom.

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

Not chosen yet. Add a `LICENSE` file before accepting contributions.
