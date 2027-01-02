//! Image attachments: validation, normalization, storage, and Kitty
//! clipboard packets.
//!
//! Contract: `docs/architecture/core-types.md` — attachment.rs section.

use std::io::Cursor;
use std::path::{Component, Path, PathBuf};

use base64::Engine as _;
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageFormat};
use url::Url;
use uuid::Uuid;

use crate::provider::ImagePart;
use crate::session::Session;

/// Maximum number of images attached to one user message.
pub const MAX_ATTACHMENTS: usize = 4;
/// Maximum raw image size accepted from the clipboard.
pub const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
/// Longest edge an accepted image may have after normalization.
pub const MAX_DIMENSION: u32 = 2048;
/// One-line summary of the documented attachment limits, used in composer
/// status errors so the fix is actionable.
pub const LIMITS_HINT: &str = "up to 4 images per message, 10.0 MiB each, 2048 px longest edge";

/// Where an attachment came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentOrigin {
    Paste,
    DragDrop,
    Markdown,
    Path,
}

impl AttachmentOrigin {
    /// Stable lowercase name used in the transcript.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paste => "paste",
            Self::DragDrop => "drag_drop",
            Self::Markdown => "markdown",
            Self::Path => "path",
        }
    }
}

/// The image types Brokk accepts. One value type owns every MIME/extension,
/// label, and support decision so matches cannot drift between call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mime {
    Png,
    /// `image/jpeg` (also accepts the `image/jpg` alias)
    Jpeg,
    Gif,
    WebP,
}

impl Mime {
    /// Normalizes a MIME hint (parameters, case, and the `jpg` alias).
    pub fn normalize(value: &str) -> Option<Self> {
        let lower = value
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match lower.as_str() {
            "image/png" => Some(Self::Png),
            "image/jpeg" | "image/jpg" => Some(Self::Jpeg),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::WebP),
            _ => None,
        }
    }

    pub fn from_format(format: ImageFormat) -> Option<Self> {
        match format {
            ImageFormat::Png => Some(Self::Png),
            ImageFormat::Jpeg => Some(Self::Jpeg),
            ImageFormat::Gif => Some(Self::Gif),
            ImageFormat::WebP => Some(Self::WebP),
            _ => None,
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "gif" => Some(Self::Gif),
            "webp" => Some(Self::WebP),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::WebP => "image/webp",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::WebP => "webp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Gif => "GIF",
            Self::WebP => "WebP",
        }
    }

    pub fn is_supported(self) -> bool {
        true
    }
}

/// A validated, normalized image stored in the session temp directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Stable attachment identifier (also the file stem).
    pub id: String,
    pub mime: String,
    pub bytes: usize,
    pub width: u32,
    pub height: u32,
    /// Stored path: `<session>/attachments/<id>.<ext>`.
    pub path: PathBuf,
    pub origin: AttachmentOrigin,
    /// Whether an animation was flattened to its first frame.
    pub animated: bool,
    /// Human-readable normalization note (flattened animation, downscale).
    pub note: Option<String>,
}

impl Attachment {
    /// Provider-facing image part, re-reading the stored bytes.
    pub fn image_part(&self) -> Result<ImagePart, String> {
        let data = std::fs::read(&self.path)
            .map_err(|error| format!("could not read attachment {}: {error}", self.id))?;
        Ok(ImagePart {
            mime: self.mime.clone(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(data),
        })
    }

    /// Short mime label for a composer chip, e.g. `PNG`.
    pub fn short_mime(&self) -> &'static str {
        Mime::normalize(&self.mime)
            .map(Mime::label)
            .unwrap_or("PNG")
    }

    pub fn mime_value(&self) -> Option<Mime> {
        Mime::normalize(&self.mime)
    }

    pub fn extension(&self) -> &'static str {
        self.mime_value().map(Mime::extension).unwrap_or("png")
    }

    /// Chip text: `PNG · 12.3 KiB`.
    pub fn chip_label(&self) -> String {
        format!("{} · {}", self.short_mime(), human_bytes(self.bytes as u64))
    }
}

/// Validates, normalizes, and stores `data` under the session's attachment
/// directory.
///
/// Unsupported MIME types, oversized input, and undecodable bytes return a
/// clear error and write nothing.
pub fn store(
    session: &Session,
    data: &[u8],
    mime_hint: Option<&str>,
    origin: AttachmentOrigin,
) -> Result<Attachment, String> {
    if data.is_empty() {
        return Err("the image is empty".to_string());
    }
    if data.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "image is too large ({}); the limit is {}",
            human_bytes(data.len() as u64),
            human_bytes(MAX_ATTACHMENT_BYTES)
        ));
    }
    if let Some(hint) = mime_hint {
        if Mime::normalize(hint).is_none() {
            return Err(format!(
                "unsupported image type: {hint} (use PNG, JPEG, GIF, or WebP)"
            ));
        }
    }

    let format = image::guess_format(data)
        .map_err(|error| format!("could not recognize the image format: {error}"))?;
    let source_mime = Mime::from_format(format).ok_or_else(|| {
        format!("unsupported image type: {format:?} (use PNG, JPEG, GIF, or WebP)")
    })?;

    let (image, animated) = decode(data, format)?;
    let (source_width, source_height) = (image.width(), image.height());
    if source_width == 0 || source_height == 0 {
        return Err("the image has no pixels".to_string());
    }

    let needs_downscale = source_width > MAX_DIMENSION || source_height > MAX_DIMENSION;
    let mut mime = source_mime.as_str().to_string();
    let mut bytes = data.to_vec();
    let mut note = None;

    if animated || needs_downscale {
        let normalized = if needs_downscale {
            image.resize(
                MAX_DIMENSION,
                MAX_DIMENSION,
                image::imageops::FilterType::Lanczos3,
            )
        } else {
            image
        };
        bytes = encode_png(&normalized)?;
        mime = "image/png".to_string();

        let mut notes = Vec::new();
        if animated {
            notes.push("GIF flattened to first frame; motion is not preserved".to_string());
        }
        if needs_downscale {
            notes.push(format!(
                "downscaled from {source_width}x{source_height} to {}x{}",
                normalized.width(),
                normalized.height()
            ));
        }
        note = Some(notes.join("; "));
    }

    // Decode the exact bytes we will store so the recorded dimensions always
    // match what the provider receives.
    let stored = image::load_from_memory_with_format(
        &bytes,
        if animated || needs_downscale {
            ImageFormat::Png
        } else {
            format
        },
    )
    .map_err(|error| format!("could not read the normalized image: {error}"))?;

    let dir = attachments_dir(session);
    crate::state_file::ensure_private_dir(&dir)
        .map_err(|error| format!("could not create {}: {error}", dir.display()))?;

    let id = Uuid::now_v7().to_string();
    let path = dir.join(format!(
        "{id}.{}",
        Mime::normalize(&mime).map(Mime::extension).unwrap_or("png")
    ));
    if !path.starts_with(&dir) {
        return Err("refusing to write an attachment outside the session".to_string());
    }
    crate::state_file::atomic_write(&path, &bytes)
        .map_err(|error| format!("could not store attachment {}: {error}", path.display()))?;

    Ok(Attachment {
        id,
        mime,
        bytes: bytes.len(),
        width: stored.width(),
        height: stored.height(),
        path,
        origin,
        animated,
        note,
    })
}

pub fn attachments_dir(session: &Session) -> PathBuf {
    session.dir().join("attachments")
}

pub fn is_supported_image_path(path: &Path) -> bool {
    Mime::from_path(path).is_some()
}

/// Reads and stores a local image path through the same validation/normalization
/// path as a clipboard paste.
pub fn store_path(
    session: &Session,
    path: &Path,
    origin: AttachmentOrigin,
) -> Result<Attachment, String> {
    if !path.is_file() {
        return Err(format!("no such image file: {}", path.display()));
    }
    let data = std::fs::read(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let mime = mime_hint_for_path(path);
    store(session, &data, mime, origin)
}

/// Resolves a markdown image target to a safe local image path inside
/// `allowed_roots`.
///
/// Relative plain paths resolve against `base` (normally the workspace).
/// Absolute local paths and `file://` URLs are accepted only when their
/// canonical target stays inside an allowed workspace, session, or attachment
/// root. Other URL schemes (including remote `http(s)`), parent-directory
/// traversal, symlink escapes, missing files, directories, control characters,
/// and unsupported extensions return `None`, so markdown can never trigger a
/// network fetch or read arbitrary host files; callers fall back to alt text.
pub fn resolve_local_image_path(
    raw: &str,
    base: &Path,
    allowed_roots: &[PathBuf],
) -> Option<PathBuf> {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(raw)
        .trim();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let path = if let Ok(url) = Url::parse(raw) {
        if url.scheme() != "file" {
            return None;
        }
        url.to_file_path().ok()?
    } else {
        let raw_path = Path::new(raw);
        if raw_path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return None;
        }
        if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            base.join(raw_path)
        }
    };
    let resolved = std::fs::canonicalize(&path).ok()?;
    if !resolved.is_file() || !is_supported_image_path(&resolved) {
        return None;
    }
    let within_allowed = allowed_roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .ok()
            .is_some_and(|canonical_root| resolved.starts_with(canonical_root))
    });
    within_allowed.then_some(resolved)
}

/// A normalized drag/drop payload extracted from a paste event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropPaths {
    /// Supported image paths in the order the terminal reported them.
    pub paths: Vec<PathBuf>,
    /// Whether the payload used an explicit `file://` URL. Callers use this to
    /// suppress the raw path text even when the file is not a supported image.
    pub explicit: bool,
}

/// Normalizes a bracketed-paste/drag-drop payload into local image paths.
///
/// Terminals that advertise drag-and-drop usually deliver a `file://` URL or a
/// plain path as a bracketed paste. Newline-separated paths keep their order.
/// Ordinary text and remote URLs return `None`, so they keep the normal text
/// paste path. A `file://` payload that is not a supported image still returns
/// `Some` (with no paths) so the caller can report an actionable status without
/// inserting the raw path.
pub fn normalize_drop_paths(text: &str) -> Option<DropPaths> {
    let mut paths = Vec::new();
    let mut explicit = false;
    let mut saw_any = false;

    for line in text.lines() {
        let line = unquote_path(line.trim());
        if line.is_empty() {
            continue;
        }
        saw_any = true;
        if line.starts_with("file://") {
            explicit = true;
            if let Some(path) = Url::parse(line)
                .ok()
                .and_then(|url| url.to_file_path().ok())
            {
                if is_supported_image_path(&path) {
                    paths.push(path);
                }
            }
        } else if Url::parse(line).is_ok() {
            // http(s) and other schemes are not local drops.
            continue;
        } else {
            let path = PathBuf::from(line);
            if path.is_file() && is_supported_image_path(&path) {
                paths.push(path);
            }
        }
    }

    if !saw_any || (!explicit && paths.is_empty()) {
        return None;
    }
    Some(DropPaths { paths, explicit })
}

fn unquote_path(path: &str) -> &str {
    for quote in ['\'', '"'] {
        if let Some(inner) = path
            .strip_prefix(quote)
            .and_then(|inner| inner.strip_suffix(quote))
        {
            return inner;
        }
    }
    path
}

fn mime_hint_for_path(path: &Path) -> Option<&'static str> {
    Mime::from_path(path).map(Mime::as_str)
}

/// One chunk of a Kitty clipboard reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyClipboard {
    /// Decoded MIME type, when the terminal supplied one.
    pub mime: Option<String>,
    pub data: Vec<u8>,
}

/// Outcome of feeding one packet to [`KittyClipboardAssembler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPush {
    /// Not a Kitty clipboard packet; treat it as ordinary text.
    Ignored,
    /// A data chunk arrived; more chunks or a `DONE` may follow.
    Pending,
    /// The `DONE` packet completed the clipboard payload.
    Complete(KittyClipboard),
    /// The terminal reported an error.
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PacketStatus {
    Data,
    Done,
    Ok,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KittyPacket {
    status: PacketStatus,
    mime: Option<String>,
    data: Vec<u8>,
}

/// Parses one Kitty `OSC 5522` data packet.
///
/// Accepts the raw payload (`5522;type=read:status=DATA:mime=...;...`) as well
/// as a full `ESC ] 5522;... ST` / `ESC ] 5522;... BEL` escape. Only `DATA`
/// packets return a value; status/error packets are handled by the assembler.
pub fn parse_kitty_clipboard_packet(packet: &str) -> Option<KittyClipboard> {
    let packet = parse_packet(packet)?;
    match packet.status {
        PacketStatus::Data => Some(KittyClipboard {
            mime: packet.mime,
            data: packet.data,
        }),
        _ => None,
    }
}

/// Reassembles the per-chunk Kitty clipboard reply into one payload.
///
/// Kitty base64-encodes each chunk independently (max 4096 bytes per chunk),
/// so decoded chunks are concatenated in arrival order. Chunks for one MIME
/// type arrive sequentially; a new type resets the buffer.
#[derive(Debug, Default)]
pub struct KittyClipboardAssembler {
    mime: Option<String>,
    data: Vec<u8>,
    active: bool,
}

impl KittyClipboardAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether chunks are buffered and waiting for `DONE`.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Feeds one packet. Unrecognized packets are ignored so the caller can
    /// fall back to a normal text paste.
    pub fn push(&mut self, packet: &str) -> ClipboardPush {
        let Some(packet) = parse_packet(packet) else {
            return ClipboardPush::Ignored;
        };
        match packet.status {
            PacketStatus::Data => {
                if let Some(mime) = packet.mime {
                    if self.mime.as_deref() != Some(mime.as_str()) {
                        self.mime = Some(mime);
                        self.data.clear();
                    }
                }
                self.data.extend_from_slice(&packet.data);
                self.active = true;
                ClipboardPush::Pending
            }
            PacketStatus::Done => {
                if !self.active {
                    return ClipboardPush::Ignored;
                }
                self.active = false;
                let data = std::mem::take(&mut self.data);
                let mime = self.mime.take();
                if data.is_empty() {
                    ClipboardPush::Error("clipboard returned no image data".to_string())
                } else {
                    ClipboardPush::Complete(KittyClipboard { mime, data })
                }
            }
            PacketStatus::Ok => ClipboardPush::Ignored,
            PacketStatus::Error(code) => {
                self.active = false;
                self.mime = None;
                self.data.clear();
                ClipboardPush::Error(format!("clipboard read failed: {code}"))
            }
        }
    }
}

fn parse_packet(packet: &str) -> Option<KittyPacket> {
    let trimmed = packet.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut text = trimmed;
    if let Some(rest) = text.strip_prefix("\u{1b}]") {
        text = rest;
    } else if let Some(rest) = text.strip_prefix('\u{9d}') {
        text = rest;
    }
    let text = text.strip_prefix("5522;").unwrap_or(text);
    let text = text
        .strip_suffix("\u{1b}\\")
        .or_else(|| text.strip_suffix('\u{7}'))
        .unwrap_or(text);

    let (header, payload) = text.split_once(';').unwrap_or((text, ""));
    let mut status = None;
    let mut mime = None;
    let mut is_read = false;
    for field in header.split(':') {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        match key {
            "type" if value == "read" => is_read = true,
            "status" => status = Some(value),
            "mime" => mime = decode_mime(value),
            _ => {}
        }
    }

    let status = match status? {
        "DATA" => PacketStatus::Data,
        "DONE" => PacketStatus::Done,
        "OK" => PacketStatus::Ok,
        code => PacketStatus::Error(code.to_string()),
    };
    if !is_read && status != PacketStatus::Data {
        // A bare `status=DATA:mime=...;...` payload is accepted for tests and
        // for terminals that omit `type=read`; other statuses require the type.
        return None;
    }

    let data = match status {
        PacketStatus::Data => decode_base64(payload)?,
        _ => Vec::new(),
    };

    Some(KittyPacket { status, mime, data })
}

fn decode_mime(value: &str) -> Option<String> {
    if value.is_empty() || value == "." {
        return None;
    }
    match decode_base64(value) {
        Some(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        None => Some(value.to_string()),
    }
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    if value.is_empty() {
        return Some(Vec::new());
    }
    let engine = base64::engine::general_purpose::STANDARD;
    engine
        .decode(value)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(value))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(value))
        .ok()
}

fn decode(data: &[u8], format: ImageFormat) -> Result<(DynamicImage, bool), String> {
    if format == ImageFormat::Gif {
        let decoder = GifDecoder::new(Cursor::new(data))
            .map_err(|error| format!("could not read the GIF: {error}"))?;
        let frames = decoder
            .into_frames()
            .collect_frames()
            .map_err(|error| format!("could not decode the GIF: {error}"))?;
        let animated = frames.len() > 1;
        let first = frames
            .into_iter()
            .next()
            .ok_or_else(|| "the GIF has no frames".to_string())?;
        Ok((DynamicImage::ImageRgba8(first.into_buffer()), animated))
    } else {
        image::load_from_memory_with_format(data, format)
            .map(|image| (image, false))
            .map_err(|error| format!("could not decode the image: {error}"))
    }
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut cursor = Cursor::new(Vec::new());
    image
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|error| format!("could not encode the normalized image: {error}"))?;
    Ok(cursor.into_inner())
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn is_attachment_path(session: &Session, path: &Path) -> bool {
    path.starts_with(attachments_dir(session))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifEncoder;
    use image::{Frame, Rgba, RgbaImage};

    fn session() -> (tempfile::TempDir, Session) {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        (root, session)
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, Rgba([10, 20, 30, 255]));
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn animated_gif() -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut encoder = GifEncoder::new(&mut cursor);
            for red in [255u8, 0] {
                let frame = RgbaImage::from_pixel(8, 8, Rgba([red, 0, 0, 255]));
                encoder
                    .encode_frame(Frame::new(frame))
                    .expect("encode GIF frame");
            }
        }
        cursor.into_inner()
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn mime_value_owns_aliases_labels_and_extensions() {
        assert_eq!(Mime::normalize(" IMAGE/JPG "), Some(Mime::Jpeg));
        assert_eq!(
            Mime::normalize("image/png; charset=binary"),
            Some(Mime::Png)
        );
        assert_eq!(Mime::normalize("text/plain"), None);
        assert_eq!(Mime::from_path(Path::new("a.JPEG")), Some(Mime::Jpeg));
        assert_eq!(Mime::from_path(Path::new("a.txt")), None);
        assert_eq!(Mime::from_format(ImageFormat::WebP), Some(Mime::WebP));
        assert_eq!(Mime::Jpeg.as_str(), "image/jpeg");
        assert_eq!(Mime::Jpeg.extension(), "jpg");
        assert_eq!(Mime::Jpeg.label(), "JPEG");
        assert!(Mime::Gif.is_supported());

        let attachment = Attachment {
            id: "x".to_string(),
            mime: "image/jpg".to_string(),
            bytes: 1,
            width: 1,
            height: 1,
            path: PathBuf::from("/tmp/x.jpg"),
            origin: AttachmentOrigin::Path,
            animated: false,
            note: None,
        };
        assert_eq!(attachment.short_mime(), "JPEG");
        assert_eq!(attachment.extension(), "jpg");
    }

    #[test]
    fn stores_a_valid_png_under_the_session_attachment_dir() {
        let (_root, session) = session();
        let data = png(40, 20);

        let attachment =
            store(&session, &data, Some("image/png"), AttachmentOrigin::Paste).unwrap();

        assert_eq!(attachment.mime, "image/png");
        assert_eq!((attachment.width, attachment.height), (40, 20));
        assert_eq!(attachment.bytes, data.len());
        assert_eq!(attachment.origin, AttachmentOrigin::Paste);
        assert!(attachment.path.starts_with(attachments_dir(&session)));
        assert!(is_attachment_path(&session, &attachment.path));
        assert_eq!(
            attachment.path.file_name().unwrap().to_str().unwrap(),
            format!("{}.png", attachment.id)
        );
        assert_eq!(std::fs::read(&attachment.path).unwrap(), data);
        assert!(!attachment.animated);
        assert!(attachment.note.is_none());
    }

    #[test]
    fn stored_attachments_are_owner_only_and_symlinked_roots_are_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let attachment = store(&session, &png(4, 4), None, AttachmentOrigin::Paste).unwrap();
        let mode = std::fs::symlink_metadata(&attachment.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(attachments_dir(&session)).unwrap();
        symlink(&outside, attachments_dir(&session)).unwrap();
        let error = store(&session, &png(4, 4), None, AttachmentOrigin::Paste).unwrap_err();
        assert!(
            error.contains("symlink") || error.contains("refusing"),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn rejects_oversized_input_before_decoding() {
        let (_root, session) = session();
        let data = vec![0u8; MAX_ATTACHMENT_BYTES as usize + 1];

        let error = store(&session, &data, Some("image/png"), AttachmentOrigin::Paste).unwrap_err();

        assert!(error.contains("too large"), "{error}");
        assert!(!attachments_dir(&session).exists());
    }

    #[test]
    fn rejects_unsupported_mime_hints_and_garbage() {
        let (_root, session) = session();

        let error = store(
            &session,
            b"text",
            Some("text/plain"),
            AttachmentOrigin::Paste,
        )
        .unwrap_err();
        assert!(error.contains("unsupported image type"), "{error}");

        let error = store(
            &session,
            b"not an image",
            Some("image/png"),
            AttachmentOrigin::Paste,
        )
        .unwrap_err();
        assert!(error.contains("recognize the image"), "{error}");

        assert!(!attachments_dir(&session).exists());
    }

    #[test]
    fn downscales_large_images_to_the_documented_maximum() {
        let (_root, session) = session();
        let data = png(2052, 513);

        let attachment =
            store(&session, &data, Some("image/png"), AttachmentOrigin::Paste).unwrap();

        assert_eq!(attachment.width, MAX_DIMENSION);
        assert_eq!(attachment.height, MAX_DIMENSION / 4);
        assert_eq!(attachment.mime, "image/png");
        let note = attachment.note.as_deref().unwrap_or_default();
        assert!(note.contains("downscaled from 2052x513"), "{note}");
        assert!(attachment.bytes < data.len());
    }

    #[test]
    fn flattens_an_animated_gif_to_its_first_frame() {
        let (_root, session) = session();
        let data = animated_gif();

        let attachment =
            store(&session, &data, Some("image/gif"), AttachmentOrigin::Paste).unwrap();

        assert!(attachment.animated);
        assert_eq!(attachment.mime, "image/png");
        assert_eq!((attachment.width, attachment.height), (8, 8));
        assert!(
            attachment
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("flattened"),
            "{:?}",
            attachment.note
        );
        let stored = image::open(&attachment.path).unwrap().to_rgba8();
        // The first frame is pure red.
        assert_eq!(stored.get_pixel(0, 0).0[0], 255);
        assert_eq!(stored.get_pixel(0, 0).0[1], 0);
    }

    #[test]
    fn image_part_reads_stored_bytes_and_base64_encodes_them() {
        let (_root, session) = session();
        let data = png(4, 4);
        let attachment = store(&session, &data, None, AttachmentOrigin::Path).unwrap();

        let part = attachment.image_part().unwrap();

        assert_eq!(part.mime, "image/png");
        assert_eq!(part.data_base64, b64(&data));
    }

    #[test]
    fn parses_a_single_kitty_data_packet() {
        let data = png(2, 2);
        let packet = format!(
            "5522;type=read:status=DATA:mime={};{}",
            b64(b"image/png"),
            b64(&data)
        );

        let parsed = parse_kitty_clipboard_packet(&packet).unwrap();

        assert_eq!(parsed.mime.as_deref(), Some("image/png"));
        assert_eq!(parsed.data, data);
    }

    #[test]
    fn parses_a_full_escape_wrapped_packet() {
        let packet = format!(
            "\u{1b}]5522;type=read:status=DATA:mime={};{}\u{1b}\\",
            b64(b"image/jpeg"),
            b64(b"jpeg-bytes")
        );

        let parsed = parse_kitty_clipboard_packet(&packet).unwrap();

        assert_eq!(parsed.mime.as_deref(), Some("image/jpeg"));
        assert_eq!(parsed.data, b"jpeg-bytes");
    }

    #[test]
    fn status_packets_are_not_data_packets() {
        assert!(parse_kitty_clipboard_packet("5522;type=read:status=OK").is_none());
        assert!(parse_kitty_clipboard_packet("5522;type=read:status=DONE").is_none());
        assert!(parse_kitty_clipboard_packet("plain text").is_none());
    }

    #[test]
    fn assembles_chunks_until_done() {
        let data = (0..10_000u32)
            .flat_map(|n| n.to_le_bytes())
            .collect::<Vec<u8>>();
        let (first, second) = data.split_at(4096);
        let mut assembler = KittyClipboardAssembler::new();

        let push = assembler.push(&format!(
            "5522;type=read:status=DATA:mime={};{}",
            b64(b"image/png"),
            b64(first)
        ));
        assert_eq!(push, ClipboardPush::Pending);
        assert!(assembler.is_active());

        let push = assembler.push(&format!(
            "5522;type=read:status=DATA:mime={};{}",
            b64(b"image/png"),
            b64(second)
        ));
        assert_eq!(push, ClipboardPush::Pending);

        let push = assembler.push("5522;type=read:status=DONE");
        let ClipboardPush::Complete(clipboard) = push else {
            panic!("expected completion, got {push:?}");
        };
        assert_eq!(clipboard.mime.as_deref(), Some("image/png"));
        assert_eq!(clipboard.data, data);
        assert!(!assembler.is_active());
    }

    #[test]
    fn assembler_ignores_text_and_reports_terminal_errors() {
        let mut assembler = KittyClipboardAssembler::new();

        assert_eq!(assembler.push("hello"), ClipboardPush::Ignored);
        assert_eq!(
            assembler.push("5522;type=read:status=EPERM"),
            ClipboardPush::Error("clipboard read failed: EPERM".to_string())
        );
    }

    #[test]
    fn assembler_does_not_complete_without_chunks() {
        let mut assembler = KittyClipboardAssembler::new();
        assert_eq!(
            assembler.push("5522;type=read:status=DONE"),
            ClipboardPush::Ignored
        );
    }

    #[test]
    fn human_bytes_uses_binary_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(10 * 1024 * 1024), "10.0 MiB");
    }

    #[test]
    fn every_origin_has_a_stable_transcript_name() {
        assert_eq!(AttachmentOrigin::Paste.as_str(), "paste");
        assert_eq!(AttachmentOrigin::DragDrop.as_str(), "drag_drop");
        assert_eq!(AttachmentOrigin::Markdown.as_str(), "markdown");
        assert_eq!(AttachmentOrigin::Path.as_str(), "path");
    }

    #[test]
    fn normalizes_plain_paths_file_urls_and_quoted_names() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first image.png");
        let second = dir.path().join("second.jpg");
        std::fs::write(&first, b"png").unwrap();
        std::fs::write(&second, b"jpg").unwrap();

        let plain = normalize_drop_paths(&format!("\"{}\"", first.display())).unwrap();
        assert_eq!(plain.paths, vec![first.clone()]);
        assert!(!plain.explicit);

        let url = format!("file://{}", second.display());
        let parsed = normalize_drop_paths(&url).unwrap();
        assert_eq!(parsed.paths, vec![second.clone()]);
        assert!(parsed.explicit);

        let both = normalize_drop_paths(&format!("{}\n{}\n", first.display(), url)).unwrap();
        assert_eq!(both.paths, vec![first, second]);
        assert!(both.explicit);
    }

    #[test]
    fn drag_drop_normalization_ignores_text_remote_urls_and_non_images() {
        assert!(normalize_drop_paths("hello from the clipboard").is_none());
        assert!(normalize_drop_paths("https://example.com/a.png").is_none());
        assert!(normalize_drop_paths("/tmp/notes.txt").is_none());

        let explicit = normalize_drop_paths("file:///tmp/notes.txt").unwrap();
        assert!(explicit.explicit);
        assert!(explicit.paths.is_empty());
    }

    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn resolves_markdown_images_only_within_allowed_roots() {
        let outer = tempfile::tempdir().unwrap();
        let workspace = outer.path().join("workspace");
        let session = Session::create_in(&outer.path().join("sessions")).unwrap();
        let session_dir = session.dir().to_path_buf();
        let attachments = attachments_dir(&session);
        let output = session_dir.join("output");
        let mcp = session_dir.join("mcp");
        let outside = outer.path().join("outside");
        for dir in [
            &workspace,
            &session_dir,
            &attachments,
            &output,
            &mcp,
            &outside,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let workspace_image = workspace.join("diagram.png");
        let nested_dir = workspace.join("nested");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let nested_image = nested_dir.join("chart.png");
        let output_image = output.join("out.png");
        let mcp_image = mcp.join("blob.png");
        let attachment_image = attachments.join("attached.png");
        let outside_image = outside.join("secret.png");
        for file in [
            &workspace_image,
            &nested_image,
            &output_image,
            &mcp_image,
            &attachment_image,
            &outside_image,
        ] {
            std::fs::write(file, b"png").unwrap();
        }
        let roots = vec![workspace.clone(), session_dir.clone(), attachments.clone()];

        assert_eq!(
            resolve_local_image_path("diagram.png", &workspace, &roots),
            Some(canonical(&workspace_image))
        );
        assert_eq!(
            resolve_local_image_path("nested/chart.png", &workspace, &roots),
            Some(canonical(&nested_image))
        );
        assert_eq!(
            resolve_local_image_path(workspace_image.to_str().unwrap(), &workspace, &roots),
            Some(canonical(&workspace_image))
        );
        assert_eq!(
            resolve_local_image_path(output_image.to_str().unwrap(), &workspace, &roots),
            Some(canonical(&output_image)),
            "session output artifacts remain readable"
        );
        assert_eq!(
            resolve_local_image_path(mcp_image.to_str().unwrap(), &workspace, &roots),
            Some(canonical(&mcp_image)),
            "session MCP artifacts remain readable"
        );
        assert_eq!(
            resolve_local_image_path(attachment_image.to_str().unwrap(), &workspace, &roots),
            Some(canonical(&attachment_image)),
            "attachment artifacts remain readable"
        );

        assert!(
            resolve_local_image_path(outside_image.to_str().unwrap(), &workspace, &roots).is_none(),
            "absolute host paths outside allowed roots are rejected"
        );
        assert!(
            resolve_local_image_path("../outside/secret.png", &workspace, &roots).is_none(),
            "parent traversal is rejected"
        );
        assert!(
            resolve_local_image_path("nested/../../outside/secret.png", &workspace, &roots)
                .is_none(),
            "nested parent traversal is rejected"
        );
        assert_eq!(
            resolve_local_image_path(
                &format!("file://{}", workspace_image.display()),
                &workspace,
                &roots
            ),
            Some(canonical(&workspace_image)),
            "file URLs inside an allowed root are accepted"
        );
        assert!(
            resolve_local_image_path(
                &format!("file://{}", outside_image.display()),
                &workspace,
                &roots
            )
            .is_none(),
            "file URLs outside allowed roots are rejected"
        );
        assert!(
            resolve_local_image_path(
                &format!("file://remote-host{}", workspace_image.display()),
                &workspace,
                &roots
            )
            .is_none(),
            "file URLs with a remote host are rejected"
        );
        assert!(
            resolve_local_image_path("https://example.com/x.png", &workspace, &roots).is_none(),
            "remote images are never fetched"
        );
        assert!(
            resolve_local_image_path("javascript:alert(1)", &workspace, &roots).is_none(),
            "unsafe schemes are rejected"
        );
        assert!(resolve_local_image_path("missing.png", &workspace, &roots).is_none());
        std::fs::write(workspace.join("notes.txt"), b"text").unwrap();
        assert!(resolve_local_image_path("notes.txt", &workspace, &roots).is_none());

        std::os::unix::fs::symlink(&outside_image, workspace.join("escape.png")).unwrap();
        assert!(
            resolve_local_image_path("escape.png", &workspace, &roots).is_none(),
            "symlink escapes outside allowed roots are rejected"
        );
        std::os::unix::fs::symlink(&outside, workspace.join("linked-dir")).unwrap();
        assert!(
            resolve_local_image_path("linked-dir/secret.png", &workspace, &roots).is_none(),
            "symlinked directory escapes are rejected"
        );
    }

    #[test]
    fn stores_a_local_path_through_the_same_validation_path_with_its_origin() {
        let (_root, session) = session();
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("dropped.png");
        std::fs::write(&path, png(12, 6)).unwrap();

        let attachment = store_path(&session, &path, AttachmentOrigin::DragDrop).unwrap();

        assert_eq!(attachment.origin, AttachmentOrigin::DragDrop);
        assert_eq!((attachment.width, attachment.height), (12, 6));
        assert!(attachment.path.starts_with(attachments_dir(&session)));
    }

    #[test]
    fn animated_note_explicitly_says_motion_is_not_preserved() {
        let (_root, session) = session();
        let data = animated_gif();

        let attachment =
            store(&session, &data, Some("image/gif"), AttachmentOrigin::Paste).unwrap();

        let note = attachment.note.as_deref().unwrap_or_default();
        assert!(note.contains("motion is not preserved"), "{note}");
    }
}
