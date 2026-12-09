//! MuPDF-native synthetic bold for digitally generated PDF text.
//!
//! Instead of intercepting every drawing operation with a Rust `NativeDevice`,
//! this module asks MuPDF's native structured-text extractor to enumerate the
//! fonts used on a page. It sets MuPDF's `fake_bold` flag on those fonts, then
//! the application renders the page through the ordinary `Page::to_pixmap()`
//! path. FreeType expands glyph outlines during normal glyph rasterization.

use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    mem::{align_of, size_of},
    ptr,
    sync::Once,
};

use mupdf::{Context, Font, Page, TextChar, TextPageFlags};
use mupdf_sys::{fz_context, fz_font, fz_font_flags, fz_purge_glyph_cache, fz_stext_char};

/// Tracks original font flags while bold mode is enabled. Keeping a `Font`
/// handle in each entry keeps the underlying MuPDF font alive.
#[derive(Default)]
pub(crate) struct FontRegistry {
    enabled: bool,
    fonts: HashMap<*mut fz_font, TrackedFont>,
    prepared_pages: HashSet<usize>,
}

struct TrackedFont {
    _font: Font,
    original_fake_bold: u32,
}

impl FontRegistry {
    /// Enable/disable synthetic bold and invalidate glyph bitmaps generated
    /// under the previous setting.
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }

        if enabled {
            purge_glyph_cache();
            self.enabled = true;
            self.prepared_pages.clear();
            return;
        }

        // Restore flags before releasing our retained Font references.
        for (&raw, tracked) in &self.fonts {
            let flags = unsafe { fz_font_flags(raw) };
            if !flags.is_null() {
                unsafe { (*flags).set_fake_bold(tracked.original_fake_bold) };
            }
        }

        purge_glyph_cache();
        self.fonts.clear();
        self.prepared_pages.clear();
        self.enabled = false;
    }

    /// Find a page's fonts with MuPDF's own structured-text device and mark
    /// them before the normal page renderer runs. A page is scanned once per
    /// activation of bold mode; revisiting it does not repeat text extraction.
    pub(crate) fn prepare_page(
        &mut self,
        page_index: usize,
        page: &Page,
    ) -> Result<(), mupdf::Error> {
        if !self.enabled || self.prepared_pages.contains(&page_index) {
            return Ok(());
        }

        // This is a MuPDF-native text-extraction pass, not a Rust drawing
        // callback. It walks the page once and exposes the font associated
        // with each extracted character.
        let text_page = page.to_text_page(TextPageFlags::empty())?;
        assert_wrapper_layout();
        let mut previous = ptr::null_mut();
        for block in text_page.blocks() {
            for line in block.lines() {
                for character in line.chars() {
                    let raw = borrowed_font_ptr(&character);
                    if raw.is_null() || raw == previous {
                        continue;
                    }
                    previous = raw;
                    if let Entry::Vacant(entry) = self.fonts.entry(raw) {
                        // Only acquire an owned MuPDF reference for a newly
                        // encountered font. The text page owns the borrowed one.
                        let Some(font) = character.font() else {
                            continue;
                        };
                        let flags = unsafe { fz_font_flags(raw) };
                        if !flags.is_null() {
                            let original_fake_bold = unsafe { (*flags).fake_bold() };
                            unsafe { (*flags).set_fake_bold(1) };
                            entry.insert(TrackedFont {
                                _font: font,
                                original_fake_bold,
                            });
                        }
                    }
                }
            }
        }

        self.prepared_pages.insert(page_index);
        Ok(())
    }
}

/// Clear MuPDF's glyph cache after changing any `fake_bold` flags. The flag is
/// part of the font object, but already-rasterized glyph masks are cached.
fn purge_glyph_cache() {
    let context = Context::get();
    let raw = raw_context_ptr(&context);
    unsafe { fz_purge_glyph_cache(raw) };
}

// The high-level MuPDF 0.8.0 wrapper keeps TextChar/Context raw pointers private.
// This narrowly-scoped bridge is audited against that exact version:
//   TextChar { inner: &fz_stext_char }
//   Context  { inner: *mut fz_context }
// Cargo.toml pins both mupdf and mupdf-sys to 0.8.0. Do not loosen those pins
// without replacing these accessors with public raw-pointer APIs.
fn assert_wrapper_layout() {
    static CHECK: Once = Once::new();
    CHECK.call_once(|| {
        assert_eq!(size_of::<TextChar<'_>>(), size_of::<&fz_stext_char>());
        assert_eq!(align_of::<TextChar<'_>>(), align_of::<&fz_stext_char>());
        assert_eq!(size_of::<Context>(), size_of::<*mut fz_context>());
        assert_eq!(align_of::<Context>(), align_of::<*mut fz_context>());
    });
}

fn borrowed_font_ptr(character: &TextChar<'_>) -> *mut fz_font {
    // SAFETY: TextChar contains only a shared reference to the character.
    // Its font is valid while the text page is alive.
    unsafe { (*ptr::read((character as *const TextChar<'_>).cast::<&fz_stext_char>())).font }
}

fn raw_context_ptr(context: &Context) -> *mut fz_context {
    assert_wrapper_layout();
    // SAFETY: mupdf 0.8.0 defines Context with exactly one pointer field at offset 0;
    // size/alignment checks above fail fast if that representation changes.
    unsafe { ptr::read_unaligned((context as *const Context).cast::<*mut fz_context>()) }
}
