//! MuPDF-native synthetic bold for digitally generated PDF text.
//!
//! Instead of intercepting every drawing operation with a Rust `NativeDevice`,
//! this module asks MuPDF's native structured-text extractor to enumerate the
//! fonts used on a page. It sets MuPDF's `fake_bold` flag on those fonts, then
//! the application renders the page through the ordinary `Page::to_pixmap()`
//! path. FreeType expands glyph outlines during normal glyph rasterization.

use std::{
    collections::{HashMap, HashSet},
    mem::{align_of, size_of},
    ptr,
    sync::Once,
};

use mupdf::{Context, Font, Page, TextPageFlags};
use mupdf_sys::{fz_context, fz_font, fz_font_flags, fz_purge_glyph_cache};

/// Tracks original font flags while bold mode is enabled. Keeping a `Font`
/// handle in each entry keeps the underlying MuPDF font alive.
#[derive(Default)]
pub(crate) struct FontRegistry {
    enabled: bool,
    fonts: HashMap<usize, TrackedFont>,
    prepared_pages: HashSet<usize>,
}

struct TrackedFont {
    font: Font,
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
        for (address, tracked) in &self.fonts {
            let raw = raw_font_ptr(&tracked.font);
            debug_assert_eq!(*address, raw as usize);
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
        for block in text_page.blocks() {
            for line in block.lines() {
                for character in line.chars() {
                    if let Some(font) = character.font() {
                        self.enable_font(font);
                    }
                }
            }
        }

        self.prepared_pages.insert(page_index);
        Ok(())
    }

    fn enable_font(&mut self, font: Font) {
        let raw = raw_font_ptr(&font);
        let address = raw as usize;
        if self.fonts.contains_key(&address) {
            return;
        }

        let flags = unsafe { fz_font_flags(raw) };
        if flags.is_null() {
            return;
        }

        let original_fake_bold = unsafe { (*flags).fake_bold() };
        // Force synthetic bold even if the PDF's font metadata already labels
        // the font bold: this is an additional reading-weight toggle.
        unsafe { (*flags).set_fake_bold(1) };
        self.fonts.insert(
            address,
            TrackedFont {
                font,
                original_fake_bold,
            },
        );
    }
}

/// Clear MuPDF's glyph cache after changing any `fake_bold` flags. The flag is
/// part of the font object, but already-rasterized glyph masks are cached.
fn purge_glyph_cache() {
    let context = Context::get();
    let raw = raw_context_ptr(&context);
    unsafe { fz_purge_glyph_cache(raw) };
}

// The high-level MuPDF 0.8.0 wrapper keeps Font/Context raw pointers private.
// This narrowly-scoped bridge is audited against that exact version:
//   Font   { inner: *mut fz_font }
//   Context { inner: *mut fz_context }
// Cargo.toml pins both mupdf and mupdf-sys to 0.8.0. Do not loosen those pins
// without replacing these accessors with public raw-pointer APIs.
fn assert_wrapper_layout() {
    static CHECK: Once = Once::new();
    CHECK.call_once(|| {
        assert_eq!(size_of::<Font>(), size_of::<*mut fz_font>());
        assert_eq!(align_of::<Font>(), align_of::<*mut fz_font>());
        assert_eq!(size_of::<Context>(), size_of::<*mut fz_context>());
        assert_eq!(align_of::<Context>(), align_of::<*mut fz_context>());
    });
}

fn raw_font_ptr(font: &Font) -> *mut fz_font {
    assert_wrapper_layout();
    // SAFETY: mupdf 0.8.0 defines Font with exactly one pointer field at offset 0;
    // size/alignment checks above fail fast if that representation changes.
    unsafe { ptr::read_unaligned((font as *const Font).cast::<*mut fz_font>()) }
}

fn raw_context_ptr(context: &Context) -> *mut fz_context {
    assert_wrapper_layout();
    // SAFETY: mupdf 0.8.0 defines Context with exactly one pointer field at offset 0;
    // size/alignment checks above fail fast if that representation changes.
    unsafe { ptr::read_unaligned((context as *const Context).cast::<*mut fz_context>()) }
}
