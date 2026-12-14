//! Embedded assets.

/// The face image shown in the TUI trust panel (`assets/face.png`).
pub const FACE_PNG: &[u8] = include_bytes!("../assets/face.png");

/// Intrinsic pixel width of [`FACE_PNG`], used to preserve its aspect ratio
/// when placing it on the cell grid.
pub const FACE_WIDTH: u32 = 682;
/// Intrinsic pixel height of [`FACE_PNG`].
pub const FACE_HEIGHT: u32 = 890;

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
    fn face_is_transparent_with_no_hidden_matte() {
        let image = image::load_from_memory(face_png_bytes())
            .expect("face decodes")
            .to_rgba8();
        // The face is a transparent portrait composited by the terminal over
        // the trust-rail card. Fully transparent pixels must carry zero RGB;
        // a hidden colour matte there bleeds out as a halo in some terminals.
        let (width, height) = image.dimensions();
        let mut transparent = 0usize;
        let mut opaque = 0usize;
        for (x, y, pixel) in image.enumerate_pixels() {
            let [r, g, b, a] = pixel.0;
            if a == 0 {
                transparent += 1;
                assert_eq!(
                    [r, g, b],
                    [0, 0, 0],
                    "hidden colour matte under transparent pixel at ({x}, {y})"
                );
            } else if a == 255 {
                opaque += 1;
            }
        }
        assert!(
            transparent > width as usize && opaque > width as usize,
            "face should combine transparent and opaque regions"
        );
        assert_eq!(
            image.get_pixel(0, 0).0[3],
            0,
            "cropped face corners are transparent"
        );
        assert_eq!(
            image.get_pixel(width - 1, 0).0[3],
            0,
            "cropped face corners are transparent"
        );
        assert_eq!(
            image.get_pixel(0, height - 1).0[3],
            0,
            "cropped face corners are transparent"
        );
        assert_eq!(
            image.get_pixel(width - 1, height - 1).0[3],
            0,
            "cropped face corners are transparent"
        );
    }
}
