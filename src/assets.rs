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
}
