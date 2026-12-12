//! Embedded assets.

/// The face image shown in the TUI trust panel (`assets/face.png`).
pub const FACE_PNG: &[u8] = include_bytes!("../assets/face.png");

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
    fn face_has_no_transparent_blue_matte() {
        let image = image::load_from_memory(face_png_bytes())
            .expect("face decodes")
            .to_rgba8();
        // The source art carried saturated blue RGB on near-transparent
        // pixels, which terminals rendered as a blue halo. The asset is
        // flattened onto the rail background, so every pixel is opaque.
        for (x, y, pixel) in image.enumerate_pixels() {
            let [r, g, b, a] = pixel.0;
            assert_eq!(a, 255, "near-transparent halo pixel at ({x}, {y})");
            assert!(
                !(b > 200 && r < 64 && g < 64),
                "blue matte pixel at ({x}, {y}): {r},{g},{b}"
            );
        }
    }
}
