//! Embedded assets.

/// The face image shown in the TUI trust panel (`assets/face.png`).
pub const FACE_PNG: &[u8] = include_bytes!("../assets/face.png");

/// Intrinsic pixel width of [`FACE_PNG`], used to preserve its aspect ratio
/// when placing it on the cell grid.
pub const FACE_WIDTH: u32 = 795;
/// Intrinsic pixel height of [`FACE_PNG`].
pub const FACE_HEIGHT: u32 = 989;

/// Returns the raw PNG bytes of Brokk's face.
pub fn face_png_bytes() -> &'static [u8] {
    FACE_PNG
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_is_a_png() {
        assert!(face_png_bytes().starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(face_png_bytes().len() > 1024);
    }

    #[test]
    fn face_dimension_constants_match_the_asset() {
        let image = image::load_from_memory(face_png_bytes()).expect("face decodes");
        assert_eq!(image.width(), FACE_WIDTH);
        assert_eq!(image.height(), FACE_HEIGHT);
    }

    #[test]
    fn face_has_no_transparent_blue_matte() {
        let image = image::load_from_memory(face_png_bytes())
            .expect("face decodes")
            .to_rgba8();
        // The source art carried saturated blue RGB on near-transparent
        // pixels, which terminals rendered as a blue halo. The asset is
        // flattened onto the rail card background, so every pixel is opaque.
        for (x, y, pixel) in image.enumerate_pixels() {
            let [r, g, b, a] = pixel.0;
            assert_eq!(a, 255, "near-transparent halo pixel at ({x}, {y})");
            assert!(
                !(b > 200 && r < 64 && g < 64),
                "blue matte pixel at ({x}, {y}): {r},{g},{b}"
            );
        }

        let ratatui::style::Color::Rgb(r, g, b) = crate::tui::theme::PANEL else {
            panic!("rail background must be an RGB color");
        };
        let (width, height) = image.dimensions();
        for (x, y) in [
            (0, 0),
            (width - 1, 0),
            (0, height - 1),
            (width - 1, height - 1),
        ] {
            let pixel = image.get_pixel(x, y).0;
            assert_eq!(
                [pixel[0], pixel[1], pixel[2]],
                [r, g, b],
                "flattened background at ({x}, {y}) must match the rail"
            );
        }
    }
}
