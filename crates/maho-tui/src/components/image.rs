//! Port of senpi `packages/tui/src/components/image.ts`.

use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use crate::bounded_cache::{BoundedCache, BoundedCacheOptions, utf16_bytes};
use crate::terminal_image::{
    ImageRenderOptions, TerminalCapabilities, allocate_image_id, get_capabilities,
    get_cell_dimensions, get_image_dimensions, image_fallback, render_image,
};
use crate::terminal_text::ImageDimensions;
use crate::tui::Component;
use crate::utils::truncate_to_width;

struct CachedImageRender {
    width: usize,
    capabilities: TerminalCapabilities,
    lines: Vec<String>,
}

/// Every image's rendered lines share one byte-bounded cache charged to the TUI's process budget: an
/// iTerm2 or Kitty line carries the whole encoded payload, so lines kept per instance grow with the
/// transcript (senpi#9310). An image whose lines were evicted or refused renders them again.
static RENDERED_IMAGES: LazyLock<Mutex<BoundedCache<u64, CachedImageRender>>> =
    LazyLock::new(|| {
        Mutex::new(BoundedCache::new(BoundedCacheOptions {
            name: "image.rendered-lines".into(),
            max_entries: 16,
            max_bytes: 8 * 1024 * 1024,
            max_entry_bytes: Some(4 * 1024 * 1024),
            ttl: None,
            size_of: |_, cached| cached.lines.iter().map(|line| utf16_bytes(line)).sum(),
            same_value: |_, _| false,
            on_evict: None,
        }))
    });
static NEXT_IMAGE_CACHE_KEY: AtomicU64 = AtomicU64::new(0);

fn rendered_images() -> MutexGuard<'static, BoundedCache<u64, CachedImageRender>> {
    RENDERED_IMAGES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

pub type FallbackColorFn = Rc<dyn Fn(&str) -> String>;

pub struct ImageTheme {
    pub fallback_color: FallbackColorFn,
}

#[derive(Clone, Default)]
pub struct ImageOptions {
    pub max_width_cells: Option<u32>,
    pub max_height_cells: Option<u32>,
    pub filename: Option<String>,
    /// Kitty image ID. If provided, reuses this ID (for animations/updates).
    pub image_id: Option<u32>,
}

pub struct Image {
    base64_data: Rc<str>,
    mime_type: String,
    dimensions: ImageDimensions,
    theme: ImageTheme,
    options: ImageOptions,
    image_id: Option<u32>,
    cache_key: u64,
}

impl Image {
    pub fn new(
        base64_data: impl Into<String>,
        mime_type: impl Into<String>,
        theme: ImageTheme,
        options: ImageOptions,
        dimensions: Option<ImageDimensions>,
    ) -> Self {
        let owned: String = base64_data.into();
        let base64_data: Rc<str> = Rc::from(owned);
        Self::new_shared(base64_data, mime_type, theme, options, dimensions)
    }

    /// Build an image from an already-shared base64 payload, avoiding a copy of the source.
    pub fn new_shared(
        base64_data: Rc<str>,
        mime_type: impl Into<String>,
        theme: ImageTheme,
        options: ImageOptions,
        dimensions: Option<ImageDimensions>,
    ) -> Self {
        let mime_type = mime_type.into();
        let dimensions = dimensions
            .or_else(|| get_image_dimensions(&base64_data, &mime_type))
            .unwrap_or(ImageDimensions {
                width_px: 800,
                height_px: 600,
            });
        let image_id = options.image_id;
        Self {
            base64_data,
            mime_type,
            dimensions,
            theme,
            options,
            image_id,
            cache_key: NEXT_IMAGE_CACHE_KEY.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Get the Kitty image ID used by this image (if any).
    pub fn get_image_id(&self) -> Option<u32> {
        self.image_id
    }

    pub fn invalidate(&mut self) {
        rendered_images().delete(&self.cache_key);
    }

    fn fallback_line(&self, width: usize) -> String {
        let fallback = image_fallback(
            &self.mime_type,
            Some(self.dimensions),
            self.options.filename.as_deref(),
        );
        truncate_to_width(&(self.theme.fallback_color)(&fallback), width, "", false)
    }
}

impl Component for Image {
    fn render(&mut self, width: usize) -> Vec<String> {
        let caps = get_capabilities();
        if let Some(cached) = rendered_images().get(&self.cache_key)
            && cached.width == width
            && cached.capabilities == caps
        {
            return cached.lines.clone();
        }

        let max_width = width
            .saturating_sub(2)
            .min(self.options.max_width_cells.unwrap_or(60) as usize)
            .max(1);
        let cell_dimensions = get_cell_dimensions();
        let default_max_height = ((max_width as f64 * f64::from(cell_dimensions.width_px))
            / f64::from(cell_dimensions.height_px))
        .ceil()
        .max(1.0) as u32;
        let max_height = self.options.max_height_cells.unwrap_or(default_max_height);

        let lines: Vec<String> = match caps.images {
            Some(protocol) => {
                let kitty = protocol == crate::terminal_capabilities::ImageProtocol::Kitty;
                if kitty && self.image_id.is_none() {
                    self.image_id = Some(allocate_image_id());
                }
                let result = render_image(
                    &self.base64_data,
                    self.dimensions,
                    &ImageRenderOptions {
                        max_width_cells: Some(max_width as u32),
                        max_height_cells: Some(max_height),
                        preserve_aspect_ratio: true,
                        image_id: self.image_id,
                        move_cursor: false,
                    },
                );

                match result {
                    Some(result) => {
                        // Store the image ID for later cleanup.
                        if let Some(image_id) = result.image_id {
                            self.image_id = Some(image_id);
                        }

                        if kitty && result.lines.is_some() {
                            // Unicode placeholder placement: each row is a real text line of
                            // placeholder cells; the first row also carries the virtual-placement
                            // transmission.
                            result.lines.unwrap_or_default()
                        } else if kitty {
                            // For Kitty: C=1 prevents cursor movement.
                            // Don't need the cursor movement.
                            let mut lines = vec![result.sequence];

                            // Return `rows` lines so TUI accounts for image height.
                            for _ in 0..result.rows.saturating_sub(1) {
                                lines.push(String::new());
                            }
                            lines
                        } else {
                            // Return `rows` lines so TUI accounts for image height.
                            // First (rows-1) lines are empty and cleared before the image is drawn.
                            // Last line: move cursor back up, draw the image, then move back down
                            // so TUI cursor accounting stays inside the scroll area.
                            let mut lines: Vec<String> = Vec::new();
                            for _ in 0..result.rows.saturating_sub(1) {
                                lines.push(String::new());
                            }
                            let row_offset = result.rows.saturating_sub(1);
                            let move_up = if row_offset > 0 {
                                format!("\x1b[{row_offset}A")
                            } else {
                                String::new()
                            };
                            lines.push(format!("{move_up}{}", result.sequence));
                            lines
                        }
                    }
                    None => vec![self.fallback_line(width)],
                }
            }
            None => vec![self.fallback_line(width)],
        };

        rendered_images().set(
            self.cache_key,
            CachedImageRender {
                width,
                capabilities: caps,
                lines: lines.clone(),
            },
        );

        lines
    }

    fn dispose(&mut self) {
        rendered_images().delete(&self.cache_key);
        self.base64_data = Rc::from("");
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        rendered_images().delete(&self.cache_key);
    }
}

#[cfg(test)]
mod tests {
    use super::{Image, ImageOptions, ImageTheme, rendered_images};
    use crate::terminal_text::ImageDimensions;
    use crate::tui::Component;
    use std::rc::Rc;

    fn theme() -> ImageTheme {
        ImageTheme {
            fallback_color: Rc::new(str::to_string),
        }
    }

    #[test]
    fn new_shared_matches_new_base64_data() {
        let owned = Image::new(
            "AAAA".to_string(),
            "image/png",
            theme(),
            ImageOptions::default(),
            Some(ImageDimensions {
                width_px: 10,
                height_px: 10,
            }),
        );
        let shared = Image::new_shared(
            Rc::from("AAAA"),
            "image/png",
            theme(),
            ImageOptions::default(),
            Some(ImageDimensions {
                width_px: 10,
                height_px: 10,
            }),
        );
        assert_eq!(&*owned.base64_data, &*shared.base64_data);
        assert_eq!(&*owned.base64_data, "AAAA");
    }

    /// senpi#9310: a disposed or dropped image holds neither its payload nor its rendered lines.
    #[test]
    fn disposing_or_dropping_an_image_releases_its_payload_and_cached_lines() {
        let source: Rc<str> = Rc::from("AAAA");
        let image = || {
            let mut image = Image::new_shared(
                Rc::clone(&source),
                "image/png",
                theme(),
                ImageOptions::default(),
                Some(ImageDimensions {
                    width_px: 10,
                    height_px: 10,
                }),
            );
            let first = image.render(40);
            assert_eq!(image.render(40), first);
            assert!(rendered_images().has(&image.cache_key));
            image
        };

        let mut disposed = image();
        disposed.dispose();
        assert_eq!(Rc::strong_count(&source), 1);
        assert!(!rendered_images().has(&disposed.cache_key));

        let dropped = image();
        let key = dropped.cache_key;
        drop(dropped);
        assert!(!rendered_images().has(&key));
    }

    #[test]
    fn cloning_the_rc_shares_the_same_allocation() {
        let source: Rc<str> = Rc::from("AAAA");
        let image = Image::new_shared(
            Rc::clone(&source),
            "image/png",
            theme(),
            ImageOptions::default(),
            Some(ImageDimensions {
                width_px: 10,
                height_px: 10,
            }),
        );
        let before = Rc::strong_count(&source);
        let cloned = Rc::clone(&image.base64_data);
        assert_eq!(Rc::strong_count(&source), before + 1);
        assert!(Rc::ptr_eq(&source, &cloned));
        assert!(Rc::ptr_eq(&source, &image.base64_data));
    }

    #[test]
    fn render_cache_is_keyed_by_terminal_capabilities() {
        use crate::terminal_capabilities::ImageProtocol;
        use crate::terminal_image::{TerminalCapabilities, with_capabilities};
        use crate::tui::Component;

        let kitty = TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: false,
            tmux_passthrough: false,
            kitty_unicode_placeholders: false,
            image_probe: None,
        };
        let plain = TerminalCapabilities {
            images: None,
            ..kitty
        };
        let mut image = Image::new(
            "AAAA".to_string(),
            "image/png",
            theme(),
            ImageOptions::default(),
            Some(ImageDimensions {
                width_px: 10,
                height_px: 10,
            }),
        );
        let kitty_lines = with_capabilities(kitty, || image.render(20));
        assert!(
            kitty_lines.iter().any(|line| line.contains("\x1b_G")),
            "{kitty_lines:?}"
        );
        // A cached Kitty frame must not leak when the capability changes.
        let fallback = with_capabilities(plain, || image.render(20));
        assert!(
            fallback.iter().all(|line| !line.contains("\x1b_G")),
            "{fallback:?}"
        );
        assert_ne!(fallback, kitty_lines);
        // Returning to Kitty renders (and caches) the image again rather than reusing fallback.
        let kitty_again = with_capabilities(kitty, || image.render(20));
        assert!(
            kitty_again.iter().any(|line| line.contains("\x1b_G")),
            "{kitty_again:?}"
        );
    }
}
