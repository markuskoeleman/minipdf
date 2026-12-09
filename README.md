# minipdf

A deliberately small, Wayland-only PDF viewer prototype for Hyprland.

- MuPDF renders PDF pages in-process.
- `j` / `k`: next / previous page in the normal viewer. When a two-page spread is actually visible, they advance / retreat by one spread; if the window is too narrow and Book View falls back to one page, they retain normal one-page movement.
- `w`: toggle adaptive Book View. Each page is independently fitted to the same maximum size it would have in single-page mode (using cropped bounds when `c` is enabled). A spread is shown only when both independently maximized pages fit side by side; neither page is reduced to force a spread. Otherwise the current page stays at its normal size. Page pairs remain 1–2, 3–4, and so on.
- `gg` (two `g` presses within one second): jump to the first page; `G` (Shift+g): jump to the last page, like Vim.
- `/`: open the minimal search prompt. Type a query and press `Enter` to search the PDF; `Backspace` edits the query and `Esc` cancels the prompt. After a search has been submitted, `Esc` in normal view clears all search highlights/results and stops any remaining scan.
- `n` / `N` (Shift+n): jump to the next / previous search match, wrapping around the document. Search begins on the current page and continues through the document, wrapping to the beginning. Matches are highlighted; the current match uses a stronger highlight. Search uses MuPDF's native page text search and scans incrementally in short event-loop slices, so input remains responsive while results are collected.
- `f`: show keyboard labels for internal PDF links on the current page (or both visible pages in Book View); type a label to follow it in the current instance.
- `Ctrl+o` / `Ctrl+i`: go backward / forward through `f` jump history in the normal viewer. Each window keeps up to 32 page-changing jumps from page links and outline labels. A new `f` jump after going back discards the forward history.
- `F` (Shift+f): show the same page-link labels, but open the selected destination in a new minipdf process. Press `Space` before typing a label to open a second instance at the current page instead. This also works on pages without links.
- Single-character hint labels use the key order `jfdksla;ghrueiwovmcnxtyqpzb` for both page links and outline entries. Two-character hints favor easy-to-reach keys, hand alternation, and home-row rolls. Each hint session labels up to 729 targets.
- `o`: open the document outline. The outline is a real expandable tree, not a flattened table of contents:
  - `j` / `k`: move through visible entries.
  - `l`: expand a collapsed entry, or move into the first child of an expanded entry.
  - `h`: collapse the selected expanded entry immediately; from a child, move to its parent and collapse that section in the same keypress.
  - `Enter`: navigate to the selected entry.
  - `gg` / `G`: select the first / last visible outline entry.
  - `f` / `F`: show labels for navigable entries currently visible in the outline; follow in this instance / open a new instance. Labels occupy a fixed gutter immediately before titles, so titles never shift when hints appear.
  - `Esc` / `o`: close the outline.
- `Esc` cancels link hints and returns to the view they were opened from; it closes the outline when the outline is open; after a submitted search, it clears the search results/highlights. With no active interaction or search, it does nothing. Use `q` to quit. `Backspace` removes the last typed hint character.
- `i`: toggle RGB color inversion for the PDF page.
- `b`: toggle MuPDF synthetic bold for PDF text. MuPDF expands FreeType glyph outlines before rasterization; the page is rendered through the ordinary native pixmap path.
- `c`: toggle automatic margin trimming. The first activation analyses each page once using a tiny grayscale preview and caches only its content rectangle.
- `q`: quit.
- In single-page mode, the full page or trimmed content rectangle is fitted to the available window area and centered. In Book View, each page is fitted independently to that same single-page maximum. The companion is measured before rasterization and is rendered only if the two actual-size bitmaps plus the gutter fit; pages may have different scales and are never shrunk just to force a spread.
- Pure-black background; no intentional top/bottom page padding (a small horizontal gutter remains).
- No menus, toolbar, status bar, GTK, egui, wgpu, or continuous redraw loop.
- The last rendered page is cached as preconverted `0x00RRGGBB` pixels in Softbuffer's native format. Conversion from MuPDF's RGB pixmap happens once per page render; normal full-frame presentation copies cached rows directly. In outline mode, moving the selection restores and redraws only the previous and new rows, without rerendering the PDF or copying the full page. Structural outline changes redraw the outline body. Closing the outline reuses the cached page.
- The outline is an opaque full-window view (the PDF page is not visible underneath it) and is extracted once into a compact node arena with parent/child IDs. Its visible-row projection is rebuilt only on expand/collapse, without cloning titles or path vectors. Opening the outline selects the closest outline destination at or before the current page and expands its ancestors. Page link annotations are loaded lazily and cached per page.
- `F` starts another instance of the current executable with the same PDF path and current `i`, `b`, `c`, and Book View settings. It passes the destination page using the one-based `--page N` argument; in page-link hint mode, `Space` starts a sibling instance on the current page.

## Build on Arch Linux

Install the native build tools / Wayland development libraries:

```sh
sudo pacman -S --needed base-devel cmake clang pkgconf wayland libxkbcommon ttf-dejavu
```

Then build and install minipdf:

```sh
cargo build --release
sudo ./install.sh
```

The installer copies `target/release/minipdf` to `/usr/local/bin/minipdf`.

The release build is silent: application diagnostics are compiled out, panic output is suppressed, and debug timing instrumentation is not compiled into the binary. On Linux, if the program is launched as a command attached to a terminal, it detaches into a new session and redirects standard input/output/error to `/dev/null`; this lets a terminal emulator close when it was opened solely to run minipdf. If you type `minipdf` into an already-open interactive shell, that shell and its terminal window remain open at the prompt after minipdf detaches—minipdf does not attempt to close a user's interactive shell. To have a terminal emulator close after launching from its shell, use `exec minipdf /path/to/file.pdf` (which replaces the shell); otherwise launch minipdf directly from a Wayland/Hyprland `exec` binding or application launcher. New instances opened with `F` have their standard streams disconnected as well.

The viewer also accepts startup options (used internally for new-instance navigation):

```sh
./target/release/minipdf ~/Documents/example.pdf --page 12 --invert --bold --crop --book-view
```

Or:

```sh
cargo run --release -- ~/Documents/example.pdf
```

## Notes

The dependency features are intentionally restricted:

- `mupdf` disables its default optional format, OCR, and system-font feature set; `base14-fonts` is retained so ordinary PDF text has the standard fallback fonts available.
- `winit` and `softbuffer` are built with Wayland enabled and X11/KMS disabled.
- `softbuffer` exposes a CPU-writable `u32` presentation buffer. On Wayland, presentation can use shared-memory buffers without a client-side image copy. Outline updates use `Buffer::age()` to reconstruct stale buffers and `present_with_damage()` to submit only changed regions; page changes remain full-frame updates. No GPU rendering stack is used by this prototype.
- `fontdue` rasterizes and caches antialiased UI glyphs from an installed monospace TrueType font. `ttf-dejavu` provides the default Arch font path; `MINIPDF_FONT=/path/to/font.ttf` can select a different font. If no supported system font is found, the UI uses larger double-size `font8x8` fallback glyphs. UI fonts do not participate in PDF page rendering.

This is a starting point, not yet a full Zathura replacement. In particular, PDFs that rely on unusual external fonts may benefit from enabling MuPDF's `system-fonts` feature later. MuPDF and the `mupdf` Rust wrapper are AGPL-3.0; check the licensing implications before distributing a binary or incorporating it into another project.

## Current limitations

- Password-protected PDFs are detected and rejected; password entry is not implemented yet.
- Renders synchronously on the event-loop thread. That keeps the implementation simple and avoids extra threads, but an exceptionally slow page can briefly delay input handling.
- Inversion is applied directly to the preconverted page cache with a single XOR pass when `i` is toggled. It does not rerender the PDF, and subsequent frames reuse the already inverted pixels. The surrounding background remains pure black.
- Auto-trimming renders a grayscale preview with a maximum side of 320 pixels when a page is first encountered with `c` enabled. It detects darker-than-background pixels, calculates a content rectangle, adds 8 PDF points of safety padding, and caches four coordinates per page. This is optimized for ordinary white-page digital textbooks; headers, footers, page numbers, and diagrams count as content and are retained. The source PDF is never modified.
- Text thickening uses MuPDF's native `fake_bold` font flag. On FreeType-backed fonts, MuPDF emboldens glyph outlines during glyph rasterization using FreeType's outline-emboldening operation. This includes ordinary text and mathematical glyphs represented by those fonts. Type 3 fonts and text converted into vector paths do not necessarily use this mechanism.
- To avoid a Rust callback for every page drawing operation, `b` first asks MuPDF's native structured-text extractor to enumerate fonts used on the page. It marks those font objects, then renders via the normal `Page::to_pixmap()` path. The text-discovery pass is performed once per page during each activation of bold mode; revisiting a page does not repeat it. This trades one native text-extraction pass per newly visited page for a direct, callback-free rasterization path.
- The Rust `mupdf` 0.8.0 wrapper keeps its raw `Font` and `Context` pointers private. `src/synthetic_bold.rs` contains a small, isolated, version-pinned pointer bridge to the matching `mupdf-sys` API, guarded by size/alignment assertions. Keep `mupdf` and `mupdf-sys` pinned to exactly 0.8.0 unless this bridge is replaced with public raw-pointer accessors.
- MuPDF's glyph cache is purged when `b` is toggled so cached glyph bitmaps reflect the new `fake_bold` flag. Original per-font flags are restored when `b` is turned off. Font handles are retained while their flags are modified.
- In debug builds, set `MINIPDF_TIMING=1` when launching to print page-render timings to stderr, making it easier to compare `b` on and off. Release builds compile out diagnostic logging and the timing-measurement code itself.
- Crop detection is intentionally simple: full-page backgrounds, large shaded panels, or decorative page borders may be treated as content and reduce how much is trimmed. This is preferable to accidentally cutting textbook material.
- Link hints currently target internal PDF destinations only; external URLs are ignored.
- Text search uses MuPDF's native per-page search and retains match rectangles for highlighting. It searches selectable PDF text (not text embedded only in scanned page images), scans forward from the current page with document wraparound, and caps stored results to keep memory bounded (up to 4,096 matches per page and 250,000 total matches). A single expensive PDF page search can still take longer than one scan slice because MuPDF's native page-search call itself is synchronous.
- Following an internal link or outline entry navigates to its destination page. MuPDF destination coordinates and zoom parameters are retained in the resolved destination data but are not applied yet because the viewer currently fits the whole page and has no scrolling or zoom controls.
- The outline view has keyboard navigation and vertical selection scrolling, but no mouse interaction or scrollbar thumb.
- UI text uses the chosen system monospace font; when the 8x8 fallback is active, non-ASCII characters are shown as `?`. PDF page text is unaffected.
- No zoom, free scrolling, text selection, or page counter yet.

- The outline uses a pure black background with white text and metadata; the selected row uses a subtle dark-gray highlight to retain legibility without reducing text contrast.
