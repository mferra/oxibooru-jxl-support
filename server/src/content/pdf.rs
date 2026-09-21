use crate::api::error::{ApiError, ApiResult};
use crate::content;
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::hayro_syntax::page::Page;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::color::{AlphaColor, PremulRgba8, Srgb};
use hayro::{RenderCache, RenderSettings};
use image::error::LimitErrorKind;
use image::{DynamicImage, RgbaImage};
use std::path::Path;

pub fn preview_image(file_path: &Path) -> ApiResult<DynamicImage> {
    let pdf = {
        let file_contents = content::map_read_result(std::fs::read(file_path))?;
        Pdf::new(file_contents)
    }?;
    let page = pdf.pages().first().ok_or(ApiError::EmptyPdf)?; // The preview image will be the first page

    let dimensions = PdfRenderDimensions::from_page(page)?;
    let pixmap =
        hayro::render(page, &RenderCache::new(), &InterpreterSettings::default(), &dimensions.render_settings(WHITE));

    let width = u32::from(pixmap.width());
    let height = u32::from(pixmap.height());

    // NOTE: Using the premultipied RGBA8 pixels here for the image buffer is only correct because the
    //       the background color is opaque. If this changes, `take_unpremultiplied` should be used instead.
    let rgba_buffer = into_bytes(pixmap.take());
    let buffer_size = rgba_buffer.len();
    RgbaImage::from_raw(width, height, rgba_buffer)
        .ok_or(ApiError::FrameBufferMismatch(width, height, buffer_size))
        .map(DynamicImage::ImageRgba8)
}

struct PdfRenderDimensions {
    width: u16,  // Width (in pixels) of the rendered PDF page.
    height: u16, // Height (in pixels) of the rendered PDF page.
    scale: f32,  // Scale applied to the original PDF page dimensions to fit within width/height.
}

impl PdfRenderDimensions {
    /// Calculates the dimensions to render a PDF page at, given the config limits and the page's original dimensions.
    fn from_page(page: &Page<'_>) -> ApiResult<Self> {
        // These values are not for rejecting large PDFs but for clamping the size of the preview image.
        const MAX_PDF_PREVIEW_WIDTH: u16 = 1200;
        const MAX_PDF_PREVIEW_HEIGHT: u16 = 1200;

        let (width, height) = page.render_dimensions();

        // Find the min ratio to scale down the image while maintaining aspect ratio
        let scale = {
            let max_width = f32::from(MAX_PDF_PREVIEW_WIDTH);
            let max_height = f32::from(MAX_PDF_PREVIEW_HEIGHT);
            f32::min(max_width / width, max_height / height)
        };
        let scale = f32::min(1.0, scale); // Ensure scale is at most 1.0. We only want to downscale, not upscale.

        // Very thin pages can round down to 0 pixels, which can't be rendered or made into a thumbnail.
        let width = num_traits::cast(f32::max(1.0, width * scale)).ok_or(LimitErrorKind::DimensionError)?;
        let height = num_traits::cast(f32::max(1.0, height * scale)).ok_or(LimitErrorKind::DimensionError)?;
        Ok(Self { width, height, scale })
    }

    /// Returns the render settings for rendering a PDF page at the dimensions specified by this struct.
    fn render_settings(&self, background_color: AlphaColor<Srgb>) -> RenderSettings {
        RenderSettings {
            x_scale: self.scale,
            y_scale: self.scale,
            width: Some(self.width),
            height: Some(self.height),
            bg_color: background_color,
        }
    }
}

/// Converts a `Vec<PremulRgba8>` to `Vec<u8>` without copying.
fn into_bytes(rgba_buffer: Vec<PremulRgba8>) -> Vec<u8> {
    const _: () = assert!(size_of::<PremulRgba8>() == 4 * size_of::<u8>(), "PremulRgba8 must be 4 bytes");
    const _: () = assert!(align_of::<PremulRgba8>() == align_of::<u8>(), "PremulRgba8 must have same alignment as u8");
    const _: () = assert!(!std::mem::needs_drop::<PremulRgba8>(), "PremulRgba8 must be trivially destructible");

    let (ptr, len, capacity) = rgba_buffer.into_raw_parts();
    // SAFETY: PremulRgba8 is repr(C), size 4, align 1, and has no padding,
    //         so the transmuted buffer is safe to read and deallocate.
    unsafe { Vec::from_raw_parts(ptr.cast::<u8>(), 4 * len, 4 * capacity) }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::api::error::PdfLoadError;
    use crate::test::media_path;
    use hayro::hayro_syntax::LoadPdfError;
    use image::GenericImageView;

    /// Returns the test document after replacing `from` with `to`. Both must have the
    /// same length so that the offsets in the cross-reference table stay valid.
    fn preview_modified(name: &str, from: &str, to: &str) -> ApiResult<DynamicImage> {
        assert_eq!(from.len(), to.len());
        let contents = String::from_utf8(std::fs::read(media_path("document.pdf"))?).unwrap();
        assert!(contents.contains(from));

        let path = std::env::temp_dir().join(format!("oxibooru_{}_{name}.pdf", std::process::id()));
        std::fs::write(&path, contents.replace(from, to))?;
        let result = preview_image(&path);
        std::fs::remove_file(&path)?;
        result
    }

    #[test]
    fn renders_first_page() -> ApiResult<()> {
        let image = preview_image(&media_path("document.pdf"))?;
        assert_eq!(image.dimensions(), (600, 800));
        assert_eq!(image.get_pixel(5, 5).0, [255, 255, 255, 255], "background is white");
        assert_eq!(image.get_pixel(200, 150).0, [255, 0, 0, 255], "rectangle is red");

        let text_is_rendered = (300..360).any(|y| (100..400).any(|x| image.get_pixel(x, y).0[0] < 64));
        assert!(text_is_rendered, "text is drawn with the embedded standard fonts");
        Ok(())
    }

    #[test]
    fn page_dimensions_are_clamped() -> ApiResult<()> {
        let large = preview_modified("large", "[0 0 600 800]", "[0 0 6000 99]")?;
        assert_eq!(large.width(), 1200);

        let thin = preview_modified("thin", "[0 0 600 800]", "[0 0 90000 1]")?;
        assert_eq!(thin.dimensions(), (1200, 1));
        Ok(())
    }

    #[test]
    fn invalid_documents_are_rejected() {
        let not_a_pdf = preview_image(&media_path("png.png"));
        assert!(matches!(not_a_pdf, Err(ApiError::PdfLoadError(PdfLoadError(LoadPdfError::Invalid)))));
    }
}
