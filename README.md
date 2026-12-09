# minipdf

A minimal keyboard driven pdf viewer I use for my math degree.

## keybinds

## Normal viewer

| Key | Action | Behavior |
|---|---|---|
| `j` / `k` | Next / previous page | Moves by one spread when a two-page spread is visible; otherwise moves by one page. |
| `w` | Toggle Book View | Displays two independently maximized pages side by side only when both fit. Falls back to single-page view otherwise. Page pairs remain 1–2, 3–4, etc. |
| `gg` | First page | Two `g` presses within one second. |
| `G` | Last page | Vim-style navigation (`Shift+g`). |
| `/` | Search | Opens the minimal search prompt. |
| `n` / `N` | Next / previous match | Navigates search matches, wrapping around the document. |
| `f` | Follow internal link | Shows keyboard labels for internal PDF links on all visible pages. |
| `F` | Open link in new instance | Shows link labels and opens the selected destination in a new minipdf process. |
| `Ctrl+o` | Jump backward | Moves backward through jump history. |
| `Ctrl+i` | Jump forward | Moves forward through jump history. |
| `o` | Open outline | Opens the expandable document outline. |
| `i` | Invert colors | Toggles RGB color inversion. |
| `b` | Synthetic bold | Toggles MuPDF synthetic bold for PDF text. |
| `c` | Trim margins | Toggles automatic margin trimming. |
| `Esc` | Cancel / clear | Cancels hints, closes the outline or search prompt, or clears submitted search results and stops scanning. Otherwise does nothing. |
| `q` | Quit | Closes the viewer. |

## Outline controls

| Key | Action | Behavior |
|---|---|---|
| `j` / `k` | Next / previous entry | Moves through visible outline entries. |
| `l` | Expand / descend | Expands a collapsed entry or moves into the first child of an expanded entry. |
| `h` | Collapse / ascend | Collapses the selected expanded entry. From a child, moves to its parent and collapses it in the same keypress. |
| `Enter` | Navigate | Jumps to the selected entry's destination. |
| `gg` | First entry | Selects the first visible entry. |
| `G` | Last entry | Selects the last visible entry. |
| `f` | Follow outline label | Shows labels for visible navigable entries and follows the selected destination in the current instance. |
| `F` | Open in new instance | Shows outline labels and opens the selected destination in a new instance. |
| `Esc` / `o` | Close outline | Returns to the PDF viewer. |

## Search, hints and jump behavior

| Feature | Behavior |
|---|---|
| Search submission | Type a query after pressing `/` and press `Enter` to search. |
| Search editing | `Backspace` edits the query; `Esc` cancels the prompt. |
| Search order | Starts on the current page and continues through the document, wrapping to the beginning. |
| Search highlighting | All matches are highlighted, with a stronger highlight for the current match. |
| Search implementation | Uses MuPDF's native page text search in short event-loop slices to keep input responsive. |
| Single-character hints | Uses the key order `jfdksla;ghrueiwovmcnxtyqpzb` for both page links and outline entries. |
| Two-character hints | Favors easy-to-reach keys, hand alternation, and home-row rolls. |
| Hint capacity | Up to 729 targets per session. |
| Hint editing | `Backspace` removes the last typed hint character. |
| Hint cancellation | `Esc` cancels hints and returns to the originating view. |
| Outline hint placement | Labels occupy a fixed gutter immediately before titles, preventing title movement. |
| Jump history | Each window retains up to 32 page-changing jumps from page links and outline labels. |
| Forward history | A new `f` jump after going backward discards forward history. |
| Duplicate instance | Press `F` followed by `Space` before typing a label in the normal viewer to open a second instance at the current page, even on pages without links. |
| Instance inheritance | New instances inherit the PDF path and current `i`, `b`, `c`, and Book View settings. |
| Destination argument | New instances use the one-based `--page N` argument. |

## Rendering and implementation

| Feature | Description |
|---|---|
| Single-page fitting | Fits the full page or trimmed content rectangle to the available window area and centers it. |
| Adaptive Book View | Fits each page independently to the same maximum size it would have in single-page mode, respecting cropped bounds when enabled. |
| Spread eligibility | Displays a spread only when both independently maximized pages plus the gutter fit side by side. |
| Spread scaling | Pages may have different scales. Neither page is reduced to force a spread. |
| Companion measurement | Measures the companion page before rasterization and renders it only if the spread fits. |
| Background | Pure black. |
| Padding | No intentional top/bottom page padding; a small horizontal gutter remains. |
| Minimal interface | No menus, toolbar, or status bar. |
| Dependencies | No GTK, egui, or wgpu. |
| Redraw model | No continuous redraw loop. |
| Page pixmaps | Each visible page retains MuPDF's RGB pixmap. |
| Window rendering | Packs RGB rows directly into Softbuffer's `0x00RRGGBB` window buffer. |
| Synthetic bold | MuPDF expands FreeType glyph outlines before rasterization through the ordinary native pixmap path. |
| Margin trimming | On first activation, analyzes each page once using a tiny grayscale preview and caches only its content rectangle. |
| Outline presentation | Opaque full-window view; the PDF page is not visible underneath. |
| Outline structure | A real expandable tree rather than a flattened table of contents. |
| Outline storage | Lazily extracted into a compact node arena with parent/child IDs. |
| Outline projection | Rebuilt only on expansion or collapse, without cloning titles or path vectors. |
| Outline initial selection | Selects the closest outline destination at or before the current page and expands its ancestors. |
| Outline selection redraw | Redraws only the previous and newly selected rows. |
| Outline structural redraw | Redraws the outline body when the tree structure changes. |
| Outline closing | Reuses the previously rendered PDF page. |
| Link caching | Page link annotations are loaded lazily and cached per page. |
| Process spawning | Starts another instance of the current executable when opening a destination in a new window. |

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
- `softbuffer` exposes a CPU-writable `u32` presentation buffer. On Wayland, presentation can use shared-memory buffers without a client-side image copy. Outline updates and page-link hints use buffer age to reconstruct stale buffers and submit changed regions. Page changes and link hints shown while a search is active use full-frame updates. No GPU rendering stack is used by this prototype.
- `fontdue` rasterizes and caches antialiased UI glyphs from an installed monospace TrueType font. `ttf-dejavu` provides the default Arch font path; `MINIPDF_FONT=/path/to/font.ttf` can select a different font. If no supported system font is found, the UI uses larger double-size `font8x8` fallback glyphs. UI fonts do not participate in PDF page rendering.

 In particular, PDFs that rely on unusual external fonts may benefit from enabling MuPDF's `system-fonts` feature later.

## Current limitations

- Password-protected PDFs are detected and rejected; password entry is not implemented yet.
- Renders synchronously on the event-loop thread. That keeps the implementation simple and avoids extra threads, but an exceptionally slow page can briefly delay input handling.
- Inversion is applied while packing the RGB rows into the window buffer. Toggling `i` reuses the same MuPDF render and leaves the surrounding background black.
- Auto-trimming renders a grayscale preview with a maximum side of 320 pixels when a page is first encountered with `c` enabled. It detects darker-than-background pixels, calculates a content rectangle, adds 8 PDF points of safety padding, and caches four coordinates per page. This is optimized for ordinary white-page digital textbooks; headers, footers, page numbers, and diagrams count as content and are retained. The source PDF is never modified.
- Text thickening uses MuPDF's native `fake_bold` font flag. On FreeType-backed fonts, MuPDF emboldens glyph outlines during glyph rasterization using FreeType's outline-emboldening operation. This includes ordinary text and mathematical glyphs represented by those fonts. Type 3 fonts and text converted into vector paths do not necessarily use this mechanism.
- To avoid a Rust callback for every page drawing operation, `b` first asks MuPDF's native structured-text extractor to enumerate fonts used on the page. It marks those font objects, then renders via the normal `Page::to_pixmap()` path. The text-discovery pass is performed once per page during each activation of bold mode; revisiting a page does not repeat it. This trades one native text-extraction pass per newly visited page for a direct, callback-free rasterization path.
- The Rust `mupdf` 0.8.0 wrapper keeps its raw `TextChar` and `Context` pointers private. `src/synthetic_bold.rs` contains a small, isolated, version-pinned pointer bridge to the matching `mupdf-sys` API, guarded by size/alignment assertions. Keep `mupdf` and `mupdf-sys` pinned to exactly 0.8.0 unless this bridge is replaced with public raw-pointer accessors.
- MuPDF's glyph cache is purged when `b` is toggled so cached glyph bitmaps reflect the new `fake_bold` flag. Original per-font flags are restored when `b` is turned off. Font handles are retained while their flags are modified.
- In debug builds, set `MINIPDF_TIMING=1` when launching to print page-render timings to stderr, making it easier to compare `b` on and off. Release builds compile out diagnostic logging and the timing-measurement code itself.
- Crop detection is intentionally simple: full-page backgrounds, large shaded panels, or decorative page borders may be treated as content and reduce how much is trimmed. This is preferable to accidentally cutting textbook material.
- Link hints currently target internal PDF destinations only; external URLs are ignored.
- Text search uses MuPDF's native per-page search and retains match rectangles for highlighting. It searches selectable PDF text (not text embedded only in scanned page images), scans forward from the current page with document wraparound, and caps stored results to keep memory bounded (up to 4,096 matches per page and 250,000 total matches). A single expensive PDF page search can still take longer than one scan slice because MuPDF's native page-search call itself is synchronous.
- Following an internal link or outline entry navigates to its destination page. MuPDF destination coordinates and zoom parameters are retained in the resolved destination data but are not applied yet because the viewer currently fits the whole page and has no scrolling or zoom controls.
- The outline view has keyboard navigation and vertical selection scrolling, but no mouse interaction or scrollbar thumb.
- UI text uses the chosen system monospace font; when the 8x8 fallback is active, non-ASCII characters are shown as `?`. PDF page text is unaffected.
