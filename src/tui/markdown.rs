//! Markdown transcript rendering themed to the brand palette.
//!
//! `tui-markdown` renders GFM to ratatui [`Text`] and, with the
//! `highlight-code` feature, highlights fenced code with syntect. There is no
//! incremental parser state, so the streaming path is cached and throttled by
//! the shell; callers own the accumulated string.
//!
//! A custom [`StyleSheet`] maps every markdown element onto the fixed brand
//! palette — headings and links use the cyan accent, blockquotes and inline
//! emphasis use violet, and tables/inline code sit on elevated surfaces. Spans
//! are copied into owned `'static` lines and the brand surface style is patched
//! underneath, so markdown inherits the panel background while keeping its own
//! colors and modifiers.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use tui_markdown::{from_str_with_options, BuiltinCodeTheme, Options, StyleSheet};
use unicode_width::UnicodeWidthStr;

use super::transcript::{LinkRange, LinkTarget};
use crate::tui::theme;

/// Default table/code wrap width when a caller does not know the pane width.
pub const DEFAULT_WIDTH: u16 = 80;

/// Brand style sheet passed to `tui-markdown`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BrandStyleSheet;

impl StyleSheet for BrandStyleSheet {
    fn heading(&self, level: u8) -> Style {
        match level {
            1 => theme::accent_bold(),
            2 => theme::accent(),
            _ => theme::accent().add_modifier(Modifier::BOLD | Modifier::ITALIC),
        }
    }

    fn code(&self) -> Style {
        Style::default().fg(theme::HEALTHY).bg(theme::ELEVATED)
    }

    fn link(&self) -> Style {
        theme::accent().add_modifier(Modifier::UNDERLINED)
    }

    fn blockquote(&self) -> Style {
        theme::faint().add_modifier(Modifier::ITALIC)
    }

    fn heading_meta(&self) -> Style {
        theme::muted()
    }

    fn metadata_block(&self) -> Style {
        theme::context()
    }

    fn heading_marker(&self, _level: u8) -> &str {
        ""
    }

    fn code_block_fence(&self) -> &str {
        ""
    }

    fn html(&self) -> Style {
        theme::muted()
    }

    fn math_inline(&self) -> Style {
        theme::context().add_modifier(Modifier::ITALIC)
    }

    fn math_display(&self) -> Style {
        theme::context()
    }

    fn footnote_ref(&self) -> Style {
        theme::muted().add_modifier(Modifier::ITALIC)
    }

    fn footnote_def(&self) -> Style {
        theme::muted()
    }

    fn definition_term(&self) -> Style {
        theme::accent_bold()
    }

    fn definition_description(&self) -> Style {
        theme::text()
    }

    fn table_header(&self) -> Style {
        theme::accent_bold()
    }

    fn table_cell(&self) -> Style {
        theme::text()
    }

    fn table_border(&self) -> Style {
        theme::border()
    }

    fn list_marker(&self) -> Style {
        theme::accent()
    }

    fn image_alt(&self) -> Style {
        theme::muted().add_modifier(Modifier::ITALIC)
    }
}

/// One markdown image reference found outside fenced code blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownImageRef {
    /// Alt text shown when the image cannot be rendered inline.
    pub alt: String,
    /// Raw target exactly as it appeared between the parentheses.
    pub target: String,
}

/// Extracts `![alt](target)` image references outside fenced code blocks.
///
/// The transcript resolves local targets through the attachment pipeline and
/// falls back to alt text otherwise. Remote URLs are returned too so the caller
/// can make an explicit no-fetch decision; rendering never fetches anything.
pub fn extract_markdown_images(markdown: &str) -> Vec<MarkdownImageRef> {
    let mut images = Vec::new();
    for segment in split_segments(markdown) {
        if let Segment::Markdown(text) = segment {
            images.extend(scan_images(text));
        }
    }
    images
}

fn scan_images(source: &str) -> Vec<MarkdownImageRef> {
    let mut images = Vec::new();
    let mut index = 0usize;
    while index < source.len() {
        let ch = source[index..].chars().next().unwrap_or('\0');
        if ch == '!' {
            if let Some((image, end)) = parse_image(source, index) {
                images.push(image);
                index = end;
                continue;
            }
        }
        index += ch.len_utf8();
    }
    images
}

/// Parses `![alt](target)` starting at `open`, returning the descriptor and the
/// byte offset just past the closing paren. Control characters in the target
/// still consume the image but yield no target.
fn parse_image(source: &str, open: usize) -> Option<(MarkdownImageRef, usize)> {
    if !source[open..].starts_with("![") {
        return None;
    }
    let after = &source[open + 2..];
    let label_end = after.find(']')?;
    let alt = after[..label_end].to_string();
    let close_bracket = open + 2 + label_end;
    if !source[close_bracket + 1..].starts_with('(') {
        return None;
    }
    let target_start = close_bracket + 2;
    let target_len = source[target_start..].find(')')?;
    let raw_target = &source[target_start..target_start + target_len];
    let end = target_start + target_len + 1;
    let target = if raw_target.trim_start().starts_with('<') {
        raw_target
            .split_once('<')
            .and_then(|(_, rest)| rest.split_once('>'))
            .map(|(inner, _)| inner)
            .unwrap_or(raw_target)
    } else {
        raw_target.split_whitespace().next().unwrap_or("")
    };
    let target = if target.chars().any(char::is_control) {
        String::new()
    } else {
        target.to_string()
    };
    Some((MarkdownImageRef { alt, target }, end))
}

/// Replaces image syntax with its alt text before the markdown renderer runs,
/// so no renderer ever tries to load or show a remote image. Local images are
/// rendered inline by the transcript from the same source.
fn rewrite_images_with_alt(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut index = 0usize;
    while index < source.len() {
        let ch = source[index..].chars().next().unwrap_or('\0');
        if ch == '!' {
            if let Some((image, end)) = parse_image(source, index) {
                if image.alt.is_empty() {
                    out.push_str("[image]");
                } else {
                    out.push_str(&image.alt);
                }
                index = end;
                continue;
            }
        }
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// Private-use sentinel used internally to identify heading rows after
/// rendering without exposing a visible marker.
const HEADING_SENTINEL: char = '\u{f8ff}';

/// Internal style sheet that mirrors [`BrandStyleSheet`] but tags heading rows
/// with [`HEADING_SENTINEL`] so spacing logic can recognize them reliably.
#[derive(Debug, Clone, Copy, Default)]
struct HeadingTaggingStyleSheet;

impl StyleSheet for HeadingTaggingStyleSheet {
    fn heading(&self, level: u8) -> Style {
        BrandStyleSheet.heading(level)
    }

    fn code(&self) -> Style {
        BrandStyleSheet.code()
    }

    fn link(&self) -> Style {
        BrandStyleSheet.link()
    }

    fn blockquote(&self) -> Style {
        BrandStyleSheet.blockquote()
    }

    fn heading_meta(&self) -> Style {
        BrandStyleSheet.heading_meta()
    }

    fn metadata_block(&self) -> Style {
        BrandStyleSheet.metadata_block()
    }

    fn heading_marker(&self, _level: u8) -> &str {
        const SENTINEL: &str = "\u{f8ff}";
        SENTINEL
    }

    fn code_block_fence(&self) -> &str {
        BrandStyleSheet.code_block_fence()
    }

    fn html(&self) -> Style {
        BrandStyleSheet.html()
    }

    fn math_inline(&self) -> Style {
        BrandStyleSheet.math_inline()
    }

    fn math_display(&self) -> Style {
        BrandStyleSheet.math_display()
    }

    fn footnote_ref(&self) -> Style {
        BrandStyleSheet.footnote_ref()
    }

    fn footnote_def(&self) -> Style {
        BrandStyleSheet.footnote_def()
    }

    fn definition_term(&self) -> Style {
        BrandStyleSheet.definition_term()
    }

    fn definition_description(&self) -> Style {
        BrandStyleSheet.definition_description()
    }

    fn table_header(&self) -> Style {
        BrandStyleSheet.table_header()
    }

    fn table_cell(&self) -> Style {
        BrandStyleSheet.table_cell()
    }

    fn table_border(&self) -> Style {
        BrandStyleSheet.table_border()
    }

    fn list_marker(&self) -> Style {
        BrandStyleSheet.list_marker()
    }

    fn image_alt(&self) -> Style {
        BrandStyleSheet.image_alt()
    }
}

/// Removes the internal heading sentinel from a rendered span's content.
fn strip_heading_sentinel(content: &str) -> (String, bool) {
    if !content.contains(HEADING_SENTINEL) {
        return (content.to_string(), false);
    }
    let mut out = String::with_capacity(content.len());
    let mut chars = content.chars().peekable();
    let mut found = false;
    while let Some(ch) = chars.next() {
        if ch == HEADING_SENTINEL {
            found = true;
            // The renderer adds one separating space after a non-empty marker.
            if chars.peek() == Some(&' ') {
                chars.next();
            }
        } else {
            out.push(ch);
        }
    }
    (out, found)
}

fn render_tagged_lines(markdown: &str, base: Style, width: u16) -> Vec<(Line<'static>, bool)> {
    let options = Options::new(HeadingTaggingStyleSheet)
        .table_width(width.max(1))
        .table_row_dividers(true)
        .code_theme(BuiltinCodeTheme::Base16OceanDark);
    let text = from_str_with_options(markdown, &options);
    text.lines
        .into_iter()
        .map(|line| {
            // `tui-markdown` sets heading/table/quote styles on the line; fold
            // that into the span base so the brand palette wins everywhere.
            let line_base = base.patch(line.style);
            let mut heading = false;
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|span| {
                    let style = line_base.patch(span.style);
                    let (content, had_sentinel) = strip_heading_sentinel(&span.content);
                    heading |= had_sentinel;
                    Span::styled(content, style)
                })
                .collect();
            (Line::from(spans), heading)
        })
        .collect()
}

/// Renders markdown at the default width with `base` as the underlying style.
pub fn render(markdown: &str, base: Style) -> Vec<Line<'static>> {
    render_with_width(markdown, base, DEFAULT_WIDTH)
}

/// Renders markdown into owned ratatui lines with `base` as the underlying
/// style, wrapping tables to `width` columns.
pub fn render_with_width(markdown: &str, base: Style, width: u16) -> Vec<Line<'static>> {
    render_tagged_lines(markdown, base, width)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

/// One rendered markdown row with an optional exact-copy region.
///
/// `copy` is set on a code card's header row: the region marks the `[copy]`
/// affordance and carries the exact source text (never the fence or card
/// chrome). Rows without a copy region are ordinary markdown rows and may be
/// wrapped by the transcript.
#[derive(Debug, Clone)]
pub struct MarkdownRow {
    /// Styled spans making up the row.
    pub spans: Vec<Span<'static>>,
    /// Optional exact-copy region on this row.
    pub copy: Option<CopyRegion>,
    /// Rich link metadata for safe inline links and bare URLs.
    pub links: Vec<LinkRange>,
    /// Whether the transcript may wrap this row to the pane width. Code card
    /// rows stay on one source line so their text remains exact.
    pub wrappable: bool,
}

/// An exact-copy hitbox inside one rendered row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyRegion {
    /// Starting display column (inclusive).
    pub start: usize,
    /// Display width of the affordance.
    pub width: usize,
    /// Exact plain text copied by activating the affordance.
    pub text: String,
}

struct CodeBlock {
    language: String,
    filename: Option<String>,
    code: String,
    lines: Vec<String>,
}

enum Segment<'a> {
    Markdown(&'a str),
    Code(CodeBlock),
}

fn info_tokens(info: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in info.chars() {
        match quote {
            Some(opening) if ch == opening => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn parse_code_info(info: &str) -> (String, Option<String>) {
    let mut language = None;
    let mut filename = None;
    for token in info_tokens(info) {
        match token.split_once('=') {
            Some((key, value))
                if matches!(key, "title" | "filename" | "file") && !value.is_empty() =>
            {
                filename = Some(value.to_string());
            }
            Some(_) => {}
            None if language.is_none() => language = Some(token),
            None => {}
        }
    }
    (language.unwrap_or_default(), filename)
}

/// Parses an opening fence: up to three leading spaces, at least three
/// backticks or tildes, and the remaining info string.
fn parse_opening_fence(line: &str) -> Option<(char, usize, String)> {
    let spaces = line.len() - line.trim_start_matches(' ').len();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let marker = rest.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let count = rest.chars().take_while(|ch| *ch == marker).count();
    if count < 3 {
        return None;
    }
    let info = rest[count..].trim().to_string();
    Some((marker, count, info))
}

fn is_closing_fence(line: &str, marker: char, count: usize) -> bool {
    let spaces = line.len() - line.trim_start_matches(' ').len();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let run = rest.chars().take_while(|ch| *ch == marker).count();
    run >= count && rest[run..].trim().is_empty()
}

fn split_segments(markdown: &str) -> Vec<Segment<'_>> {
    let mut segments = Vec::new();
    let mut markdown_start = 0usize;
    let mut position = 0usize;
    let mut open: Option<(char, usize, usize, String)> = None;

    while position < markdown.len() {
        let line_end = markdown[position..]
            .find('\n')
            .map(|offset| position + offset + 1)
            .unwrap_or(markdown.len());
        let raw = &markdown[position..line_end];
        let line = raw.trim_end_matches(['\n', '\r']);

        match &open {
            None => {
                if let Some((marker, count, info)) = parse_opening_fence(line) {
                    if position > markdown_start {
                        segments.push(Segment::Markdown(&markdown[markdown_start..position]));
                    }
                    open = Some((marker, count, line_end, info));
                }
            }
            Some((marker, count, content_start, info)) => {
                if is_closing_fence(line, *marker, *count) {
                    segments.push(Segment::Code(make_code_block(
                        info,
                        &markdown[*content_start..position],
                    )));
                    markdown_start = line_end;
                    open = None;
                }
            }
        }
        position = line_end;
    }

    if let Some((_, _, content_start, info)) = open {
        // An unclosed fence is normal while streaming: keep rendering it as a
        // live card rather than falling back to raw markdown.
        segments.push(Segment::Code(make_code_block(
            &info,
            &markdown[content_start..],
        )));
        markdown_start = markdown.len();
    }
    if markdown_start < markdown.len() {
        segments.push(Segment::Markdown(&markdown[markdown_start..]));
    }
    segments
}

fn make_code_block(info: &str, content: &str) -> CodeBlock {
    let (language, filename) = parse_code_info(info);
    let code = content.strip_suffix('\n').unwrap_or(content).to_string();
    let lines = if code.is_empty() {
        Vec::new()
    } else {
        code.split('\n').map(str::to_string).collect()
    };
    CodeBlock {
        language,
        filename,
        code,
        lines,
    }
}

fn card_border() -> Style {
    Style::default().fg(theme::BORDER).bg(theme::ELEVATED)
}

fn code_surface() -> Style {
    Style::default().fg(theme::TEXT).bg(theme::ELEVATED)
}

/// Empty columns kept on either side of every framed card.
pub(crate) const CARD_INSET: usize = 2;

/// Display width available for body text inside a card drawn at `width`.
///
/// Accounts for the left inset, both borders, the space after the left border,
/// and the right inset.
pub(crate) fn card_body_width(width: usize) -> usize {
    width.saturating_sub(CARD_INSET * 2 + 3)
}

/// First display column of card body content (the inset plus the left gutter).
pub(crate) fn card_body_origin() -> usize {
    CARD_INSET + 2
}

/// One styled run on a card border or body row.
///
/// A `tag` names the run so callers can register a hitbox over exactly that
/// text without re-deriving column offsets from the rendered spans.
#[derive(Debug, Clone)]
pub(crate) struct CardPiece {
    text: String,
    style: Style,
    tag: Option<&'static str>,
}

impl CardPiece {
    /// A plain card run, painted on the elevated card surface.
    pub(crate) fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
            tag: None,
        }
    }

    /// A card run that callers can address by `tag`.
    pub(crate) fn tagged(text: impl Into<String>, style: Style, tag: &'static str) -> Self {
        Self {
            text: text.into(),
            style,
            tag: Some(tag),
        }
    }
}

/// A tagged, clickable run inside a [`CardLine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardSlot {
    /// The piece's tag.
    pub tag: &'static str,
    /// Starting display column, measured from the row's first column.
    pub start: usize,
    /// Display width of the piece.
    pub width: usize,
}

/// One rendered card row plus the column ranges of its tagged pieces.
#[derive(Debug, Clone)]
pub(crate) struct CardLine {
    /// Styled spans making up the row.
    pub spans: Vec<Span<'static>>,
    /// Tagged runs, in render order.
    pub slots: Vec<CardSlot>,
}

impl CardLine {
    /// Returns the slot registered for `tag`.
    pub(crate) fn slot(&self, tag: &str) -> Option<&CardSlot> {
        self.slots.iter().find(|slot| slot.tag == tag)
    }
}

fn push_card_span(spans: &mut Vec<Span<'static>>, span: Span<'static>, col: &mut usize) {
    *col += span.content.width();
    spans.push(span);
}

fn push_card_piece(
    spans: &mut Vec<Span<'static>>,
    slots: &mut Vec<CardSlot>,
    col: &mut usize,
    piece: CardPiece,
) {
    let width = piece.text.width();
    if let Some(tag) = piece.tag {
        if width > 0 {
            slots.push(CardSlot {
                tag,
                start: *col,
                width,
            });
        }
    }
    let style = piece.style.patch(Style::default().bg(theme::ELEVATED));
    push_card_span(spans, Span::styled(piece.text, style), col);
}

/// Truncates a run of pieces to `max_width`, dropping any pieces past it.
fn truncate_pieces(pieces: Vec<CardPiece>, max_width: usize) -> Vec<CardPiece> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for piece in pieces {
        let width = piece.text.width();
        let remaining = max_width.saturating_sub(used);
        if width <= remaining {
            used += width;
            out.push(piece);
            continue;
        }
        if remaining > 0 {
            let text = clip_to_width(&piece.text, remaining);
            out.push(CardPiece {
                text,
                style: piece.style,
                tag: piece.tag,
            });
        }
        break;
    }
    out
}

fn pieces_width(pieces: &[CardPiece]) -> usize {
    pieces.iter().map(|piece| piece.text.width()).sum()
}

/// Display width available to a border's left content for a given right slot.
pub(crate) fn card_left_width(width: usize, right: &[CardPiece]) -> usize {
    let card_width = width.saturating_sub(CARD_INSET * 2).max(4);
    let right_width = if right.is_empty() {
        0
    } else {
        pieces_width(right) + right.len() + 2
    };
    card_width.saturating_sub(3 + 1 + right_width + 1)
}

/// Builds a card border row (`╭─ … ─╮` or `╰─ … ─╯`).
fn card_border_line(
    open: char,
    close: char,
    left: Vec<CardPiece>,
    right: Vec<CardPiece>,
    width: usize,
) -> CardLine {
    let card_width = width.saturating_sub(CARD_INSET * 2).max(4);
    let mut spans = vec![Span::raw(" ".repeat(CARD_INSET))];
    let mut slots = Vec::new();
    let mut col = CARD_INSET;

    // A plain divider with no slots has no need for the label gutter.
    if left.is_empty() && right.is_empty() {
        let fill = card_width.saturating_sub(2);
        push_card_span(
            &mut spans,
            Span::styled(format!("{open}{}{close}", "─".repeat(fill)), card_border()),
            &mut col,
        );
        push_card_span(&mut spans, Span::raw(" ".repeat(CARD_INSET)), &mut col);
        return CardLine { spans, slots };
    }

    let prefix = format!("{open}─ ");
    let prefix_width = 3;
    let right_width = if right.is_empty() {
        0
    } else {
        // leading space + joined pieces + " ─"
        pieces_width(&right) + right.len() + 2
    };
    let gap_width = 1;
    // With no right slot the closing run is just `─╯`; with one it starts with
    // an extra space and ends in ` ─╯`, so the fill differs by one column.
    let closing_width = if right.is_empty() { 2 } else { 1 };
    let available_left =
        card_width.saturating_sub(prefix_width + gap_width + right_width + closing_width);
    let left = truncate_pieces(left, available_left);
    let left_width = pieces_width(&left);
    let fill = card_width
        .saturating_sub(prefix_width + left_width + gap_width + right_width + closing_width);

    push_card_span(&mut spans, Span::styled(prefix, card_border()), &mut col);
    for piece in left {
        push_card_piece(&mut spans, &mut slots, &mut col, piece);
    }
    push_card_span(
        &mut spans,
        Span::styled(" ".to_string(), card_border()),
        &mut col,
    );
    if fill > 0 {
        push_card_span(
            &mut spans,
            Span::styled("─".repeat(fill), card_border()),
            &mut col,
        );
    }
    if right.is_empty() {
        push_card_span(
            &mut spans,
            Span::styled(format!("─{close}"), card_border()),
            &mut col,
        );
    } else {
        push_card_span(
            &mut spans,
            Span::styled(" ".to_string(), card_border()),
            &mut col,
        );
        let last = right.len().saturating_sub(1);
        for (index, piece) in right.into_iter().enumerate() {
            push_card_piece(&mut spans, &mut slots, &mut col, piece);
            if index < last {
                push_card_span(
                    &mut spans,
                    Span::styled(" ".to_string(), card_border()),
                    &mut col,
                );
            }
        }
        push_card_span(
            &mut spans,
            Span::styled(format!(" ─{close}"), card_border()),
            &mut col,
        );
    }
    push_card_span(&mut spans, Span::raw(" ".repeat(CARD_INSET)), &mut col);
    CardLine { spans, slots }
}

/// Builds the top border of a framed card.
pub(crate) fn card_top_border(
    left: Vec<CardPiece>,
    right: Vec<CardPiece>,
    width: usize,
) -> CardLine {
    card_border_line('╭', '╮', left, right, width)
}

/// Builds the bottom border of a framed card.
pub(crate) fn card_bottom_border(
    left: Vec<CardPiece>,
    right: Vec<CardPiece>,
    width: usize,
) -> CardLine {
    card_border_line('╰', '╯', left, right, width)
}

/// Builds one body row, padding or truncating `content` to the card's inner
/// width so the right border never breaks.
pub(crate) fn card_body_line(content: Vec<CardPiece>, width: usize) -> CardLine {
    let inner = card_body_width(width);
    let content = truncate_pieces(content, inner);
    let used = pieces_width(&content);
    let pad = inner.saturating_sub(used);

    let mut spans = vec![
        Span::raw(" ".repeat(CARD_INSET)),
        Span::styled("│ ".to_string(), card_border()),
    ];
    let mut slots = Vec::new();
    let mut col = CARD_INSET + 2;
    for piece in content {
        push_card_piece(&mut spans, &mut slots, &mut col, piece);
    }
    if pad > 0 {
        push_card_span(
            &mut spans,
            Span::styled(" ".repeat(pad), Style::default().bg(theme::ELEVATED)),
            &mut col,
        );
    }
    push_card_span(
        &mut spans,
        Span::styled("│".to_string(), card_border()),
        &mut col,
    );
    push_card_span(&mut spans, Span::raw(" ".repeat(CARD_INSET)), &mut col);
    CardLine { spans, slots }
}

/// Clips text to `width` display columns, ending in an ellipsis when shortened.
///
/// The ellipsis itself takes one column, so `width == 1` yields just `…`.
pub(crate) fn clip_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_width > width - 1 {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    out
}

fn code_label(block: &CodeBlock) -> String {
    let language = if block.language.is_empty() {
        "code"
    } else {
        block.language.as_str()
    };
    let count = block.lines.len();
    let noun = if count == 1 { "line" } else { "lines" };
    match &block.filename {
        Some(filename) => format!("{language} · {filename} · {count} {noun}"),
        None => format!("{language} · {count} {noun}"),
    }
}

fn code_header(block: &CodeBlock, width: usize) -> MarkdownRow {
    let line = card_top_border(
        vec![CardPiece::new(code_label(block), theme::accent_bold())],
        vec![CardPiece::tagged("[copy]", theme::accent(), "copy")],
        width,
    );
    let copy = line.slot("copy").map(|slot| CopyRegion {
        start: slot.start,
        width: slot.width,
        text: block.code.clone(),
    });
    MarkdownRow {
        spans: line.spans,
        copy,
        links: Vec::new(),
        wrappable: false,
    }
}

fn diff_line_style(line: &str) -> Style {
    let color = if line.starts_with("+++")
        || line.starts_with("---")
        || line.starts_with("diff ")
        || line.starts_with("index ")
        || line.starts_with("new file ")
        || line.starts_with("deleted file ")
        || line.starts_with("similarity ")
    {
        theme::MUTED
    } else if line.starts_with("@@") {
        theme::ACCENT_DIM
    } else if line.starts_with('+') {
        theme::HEALTHY
    } else if line.starts_with('-') {
        theme::ERROR
    } else {
        theme::TEXT
    };
    Style::default().fg(color).bg(theme::ELEVATED)
}

fn code_line_row(line: &str, is_diff: bool, width: usize) -> MarkdownRow {
    let mut content = Vec::new();
    if is_diff {
        let style = diff_line_style(line);
        if let Some((gutter, rest)) = line.split_at_checked(1) {
            content.push(CardPiece::new(
                gutter.to_string(),
                style.add_modifier(Modifier::BOLD),
            ));
            content.push(CardPiece::new(rest.to_string(), style));
        } else {
            content.push(CardPiece::new(line.to_string(), style));
        }
    } else {
        content.push(CardPiece::new(line.to_string(), code_surface()));
    }
    let line = card_body_line(content, width);
    MarkdownRow {
        spans: line.spans,
        copy: None,
        links: Vec::new(),
        wrappable: false,
    }
}

fn code_card_rows(block: &CodeBlock, width: usize) -> Vec<MarkdownRow> {
    let is_diff = matches!(block.language.as_str(), "diff" | "patch");
    let mut rows = vec![code_header(block, width)];
    for line in &block.lines {
        rows.push(code_line_row(line, is_diff, width));
    }
    let bottom = card_bottom_border(Vec::new(), Vec::new(), width);
    rows.push(MarkdownRow {
        spans: bottom.spans,
        copy: None,
        links: Vec::new(),
        wrappable: false,
    });
    rows
}

/// Extracts a safe link target from raw markdown link text.
///
/// Only `http`, `https`, `file`, and existing local paths survive. Unsafe
/// schemes, control characters, and malformed targets return `None` and are
/// never handed to the host opener.
fn link_target(raw: &str) -> Option<LinkTarget> {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(raw)
        .trim();
    if raw.is_empty() {
        return None;
    }
    let safe = crate::ctl::methods::safe_target(raw)?;
    match url::Url::parse(&safe) {
        Ok(_) => Some(LinkTarget::Url(safe)),
        Err(_) => Some(LinkTarget::File(std::path::PathBuf::from(safe))),
    }
}

/// Parses `[label](target)` starting at `open`, returning the safe descriptor
/// (if any) and the byte offset just past the closing paren.
fn parse_inline_link(source: &str, open: usize) -> Option<(Option<(String, LinkTarget)>, usize)> {
    let after = &source[open + 1..];
    let label_end = after.find(']')?;
    let label = &after[..label_end];
    let close_bracket = open + 1 + label_end;
    if !source[close_bracket + 1..].starts_with('(') {
        return None;
    }
    let target_start = close_bracket + 2;
    let target_len = source[target_start..].find(')')?;
    let raw_target = &source[target_start..target_start + target_len];
    let end = target_start + target_len + 1;
    if raw_target.chars().any(char::is_control) {
        return Some((None, end));
    }
    // An optional markdown title follows the target in quotes; the target is
    // the first token unless the target itself was angle-bracketed.
    let target_text = if raw_target.trim_start().starts_with('<') {
        raw_target
            .split_once('<')
            .and_then(|(_, rest)| rest.split_once('>'))
            .map(|(inner, _)| inner)
            .unwrap_or(raw_target)
    } else {
        raw_target.split_whitespace().next().unwrap_or("")
    };
    Some((
        link_target(target_text).map(|target| (label.to_string(), target)),
        end,
    ))
}

fn strip_inline_markup(label: &str) -> String {
    label
        .chars()
        .filter(|ch| !matches!(ch, '*' | '_' | '`' | '~'))
        .collect()
}

fn is_url_boundary(source: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }
    source[..index]
        .chars()
        .next_back()
        .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_')
}

fn bare_url_at(source: &str, index: usize) -> Option<(String, LinkTarget, usize)> {
    let rest = &source[index..];
    let lower = rest.to_ascii_lowercase();
    if !lower.starts_with("http://")
        && !lower.starts_with("https://")
        && !lower.starts_with("file://")
    {
        return None;
    }
    if !is_url_boundary(source, index) {
        return None;
    }
    let end = rest
        .char_indices()
        .find(|(_, ch)| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '<' | '>' | '"' | '\'' | '`' | '[' | ']' | '{' | '}' | '|'
                )
        })
        .map(|(offset, _)| offset)
        .unwrap_or(rest.len());
    let mut candidate = &rest[..end];
    loop {
        let trimmed = candidate.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if trimmed.ends_with(')') && trimmed.matches(')').count() > trimmed.matches('(').count() {
            candidate = &trimmed[..trimmed.len() - 1];
            continue;
        }
        candidate = trimmed;
        break;
    }
    if candidate.is_empty() {
        return None;
    }
    let target = link_target(candidate)?;
    Some((candidate.to_string(), target, index + candidate.len()))
}

/// Finds safe inline markdown links and bare URLs in one markdown segment.
fn extract_inline_links(source: &str) -> Vec<(String, LinkTarget)> {
    let mut links = Vec::new();
    let mut index = 0;
    while index < source.len() {
        let ch = source[index..].chars().next().unwrap_or('\0');
        if ch == '[' {
            if let Some((descriptor, end)) = parse_inline_link(source, index) {
                if let Some(descriptor) = descriptor {
                    links.push(descriptor);
                }
                index = end;
                continue;
            }
        }
        if matches!(ch, 'h' | 'H' | 'f' | 'F') {
            if let Some((display, target, end)) = bare_url_at(source, index) {
                links.push((display, target));
                index = end;
                continue;
            }
        }
        index += ch.len_utf8();
    }
    links
}

fn row_plain_text(row: &MarkdownRow) -> String {
    row.spans.iter().map(|span| span.content.as_ref()).collect()
}

fn find_display_text(text: &str, from: usize, label: &str) -> Option<(usize, usize)> {
    if from > text.len() {
        return None;
    }
    let stripped = strip_inline_markup(label);
    for candidate in [label, stripped.as_str()] {
        if candidate.is_empty() {
            continue;
        }
        if let Some(offset) = text[from..].find(candidate) {
            return Some((from + offset, candidate.len()));
        }
    }
    None
}

/// Attaches link ranges to rendered rows by matching their display text in
/// source order. Blank lines and surrounding markup do not disturb the order.
fn attach_links(rows: &mut [MarkdownRow], descriptors: Vec<(String, LinkTarget)>) {
    use std::collections::HashMap;

    let plains: Vec<String> = rows.iter().map(row_plain_text).collect();
    let mut row_cursor = 0usize;
    let mut used: HashMap<usize, usize> = HashMap::new();
    for (label, target) in descriptors {
        for row_index in row_cursor..rows.len() {
            let from = used.get(&row_index).copied().unwrap_or(0);
            if let Some((start_byte, len)) = find_display_text(&plains[row_index], from, &label) {
                let before = &plains[row_index][..start_byte];
                let start = before.width();
                let end = start + plains[row_index][start_byte..start_byte + len].width();
                rows[row_index].links.push(LinkRange {
                    start,
                    end,
                    target: target.clone(),
                });
                used.insert(row_index, start_byte + len);
                row_cursor = row_index;
                break;
            }
        }
    }
}

/// Renders markdown with fenced code blocks as cards.
///
/// Markdown segments keep the normal [`render_with_width`] pipeline (headings,
/// links, tables); fenced blocks become card rows with a header and a
/// `[copy]` region carrying the exact source. Rows that are not card rows stay
/// wrappable by the transcript.
pub fn render_code_aware(markdown: &str, base: Style, width: u16) -> Vec<MarkdownRow> {
    let width = width.max(1) as usize;
    let mut rows: Vec<(MarkdownRow, bool)> = Vec::new();
    let mut after_card = false;

    for segment in split_segments(markdown) {
        match segment {
            Segment::Markdown(text) => {
                let text = rewrite_images_with_alt(text);
                let text = text.as_str();
                if text.trim().is_empty() {
                    continue;
                }
                let mut headings = Vec::new();
                let mut segment_rows: Vec<MarkdownRow> = Vec::new();
                for (line, heading) in render_tagged_lines(text, base, width as u16) {
                    headings.push(heading);
                    segment_rows.push(MarkdownRow {
                        spans: line.spans,
                        copy: None,
                        links: Vec::new(),
                        wrappable: true,
                    });
                }
                attach_links(&mut segment_rows, extract_inline_links(text));
                for (row, heading) in segment_rows.into_iter().zip(headings) {
                    // `tui-markdown` may emit its own surrounding blank line;
                    // keep exactly one between a card and the next block.
                    let blank = is_blank_row(&row);
                    if blank
                        && (after_card || rows.last().is_some_and(|(row, _)| is_blank_row(row)))
                    {
                        continue;
                    }
                    rows.push((row, heading));
                }
                after_card = false;
            }
            Segment::Code(block) => {
                if !rows.is_empty() && !rows.last().is_some_and(|(row, _)| is_blank_row(row)) {
                    rows.push((blank_markdown_row(base), false));
                }
                rows.extend(
                    code_card_rows(&block, width)
                        .into_iter()
                        .map(|row| (row, false)),
                );
                rows.push((blank_markdown_row(base), false));
                after_card = true;
            }
        }
    }
    normalize_heading_spacing(rows, base)
}

fn is_blank_row(row: &MarkdownRow) -> bool {
    row.spans.iter().all(|span| span.content.is_empty())
}

fn blank_markdown_row(base: Style) -> MarkdownRow {
    MarkdownRow {
        spans: vec![Span::styled(String::new(), base)],
        copy: None,
        links: Vec::new(),
        wrappable: true,
    }
}

/// Ensures every heading is surrounded by exactly one blank row, with no
/// doubled blanks, while preserving the existing spacing around code cards.
fn normalize_heading_spacing(rows: Vec<(MarkdownRow, bool)>, base: Style) -> Vec<MarkdownRow> {
    let mut out: Vec<MarkdownRow> = Vec::new();
    let mut after_heading = false;

    for (row, heading) in rows {
        let blank = is_blank_row(&row);
        if heading {
            if !out.last().is_some_and(is_blank_row) {
                out.push(blank_markdown_row(base));
            }
            out.push(row);
            after_heading = true;
            continue;
        }
        if after_heading {
            if !blank {
                out.push(blank_markdown_row(base));
            }
            out.push(row);
            after_heading = false;
            continue;
        }
        if blank && out.last().is_some_and(is_blank_row) {
            continue;
        }
        out.push(row);
    }

    if after_heading {
        out.push(blank_markdown_row(base));
    }
    out
}

/// The brand markdown surface: body text on the panel background.
pub fn panel_style() -> Style {
    theme::text()
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthChar;

    fn plain_text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_headings_paragraphs_and_code_blocks() {
        let markdown = "# Title\n\nA paragraph with **bold** text.\n\n```rust\nfn main() {}\n```\n";
        let lines = render(markdown, panel_style());

        assert!(!lines.is_empty());
        let text = plain_text(&lines);
        assert!(text.contains("Title"), "{text}");
        assert!(text.contains("A paragraph"), "{text}");
        assert!(text.contains("fn main"), "{text}");
    }

    #[test]
    fn keeps_markdown_emphasis_and_code_styles() {
        let lines = render("**bold** and `code`", panel_style());
        let spans: Vec<&Span<'static>> = lines.iter().flat_map(|line| line.spans.iter()).collect();

        assert!(
            spans
                .iter()
                .any(|span| span.style.add_modifier.contains(Modifier::BOLD)),
            "expected a bold span: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|span| span.content.contains("code") && span.style.fg.is_some()),
            "expected a styled inline-code span: {spans:?}"
        );
    }

    #[test]
    fn applies_the_panel_background_to_every_span() {
        let lines = render("plain **bold**", panel_style());
        for span in lines.iter().flat_map(|line| line.spans.iter()) {
            assert_eq!(span.style.bg, Some(theme::PANEL));
        }
    }

    #[test]
    fn headings_use_the_brand_accent_and_hide_raw_hashes() {
        let lines = render("## Release notes", panel_style());
        let text = plain_text(&lines);
        assert!(text.contains("Release notes"), "{text}");
        assert!(!text.contains("##"), "raw markdown marker leaked: {text}");
        let heading = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains("Release notes"))
            .expect("heading span");
        assert_eq!(heading.style.fg, Some(theme::ACCENT));
    }

    #[test]
    fn heading_markers_are_empty_for_every_level() {
        for level in 1..=6 {
            assert_eq!(BrandStyleSheet.heading_marker(level), "");
            let markdown = format!("{} Heading {level}", "#".repeat(level as usize));
            let lines = render(&markdown, panel_style());
            let text = plain_text(&lines);
            assert_eq!(text.trim(), format!("Heading {level}"));
            for glyph in ["▍", "▎", "▏", "#"] {
                assert!(!text.contains(glyph), "unexpected marker {glyph}: {text:?}");
            }
        }
    }

    #[test]
    fn heading_levels_keep_typography_hierarchy_without_glyphs() {
        let lines = render("# One\n\n## Two\n\n### Three\n\n#### Four", panel_style());
        let heading_span = |label: &str| {
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .find(|span| span.content.contains(label))
                .unwrap_or_else(|| panic!("missing heading {label}"))
        };

        let h1 = heading_span("One");
        assert_eq!(h1.style.fg, Some(theme::ACCENT));
        assert!(h1.style.add_modifier.contains(Modifier::BOLD));
        assert!(!h1.style.add_modifier.contains(Modifier::ITALIC));

        let h2 = heading_span("Two");
        assert_eq!(h2.style.fg, Some(theme::ACCENT));

        for label in ["Three", "Four"] {
            let span = heading_span(label);
            assert_eq!(span.style.fg, Some(theme::ACCENT));
            assert!(span.style.add_modifier.contains(Modifier::BOLD));
            assert!(span.style.add_modifier.contains(Modifier::ITALIC));
        }
    }

    #[test]
    fn headings_have_exactly_one_blank_row_before_and_after() {
        let rows = render_code_aware(
            "# Title\n\nBody\n\n## Next\n### Nested\n\nTail",
            panel_style(),
            80,
        );
        let texts: Vec<String> = rows.iter().map(row_plain_text).collect();
        assert_eq!(
            texts,
            vec!["", "Title", "", "Body", "", "Next", "", "Nested", "", "Tail"]
        );

        let trailing = render_code_aware("Intro\n\n# End", panel_style(), 80);
        let trailing_texts: Vec<String> = trailing.iter().map(row_plain_text).collect();
        assert_eq!(trailing_texts, vec!["Intro", "", "End", ""]);
    }

    #[test]
    fn headings_around_code_cards_keep_single_blank_rows() {
        let markdown = "# Before\n```rust\nfn main() {}\n```\n## After\nBody";
        let rows = render_code_aware(markdown, panel_style(), 80);
        let texts: Vec<String> = rows.iter().map(row_plain_text).collect();

        assert!(
            !texts
                .windows(2)
                .any(|pair| pair[0].is_empty() && pair[1].is_empty()),
            "double blank row found: {texts:#?}"
        );
        let before = texts.iter().position(|row| row == "Before").unwrap();
        assert_eq!(texts[before - 1], "");
        assert_eq!(texts[before + 1], "");

        let after = texts.iter().position(|row| row == "After").unwrap();
        assert_eq!(texts[after - 1], "");
        assert_eq!(texts[after + 1], "");
        assert_eq!(texts[after + 2], "Body");
    }

    #[test]
    fn links_and_lists_are_themed() {
        let lines = render("- one\n- [docs](https://example.com)\n", panel_style());
        let spans: Vec<&Span<'static>> = lines.iter().flat_map(|line| line.spans.iter()).collect();
        assert!(
            spans.iter().any(|span| span.content.contains("docs")
                && span.style.add_modifier.contains(Modifier::UNDERLINED)),
            "expected an underlined link: {spans:?}"
        );
        let text = plain_text(&lines);
        assert!(text.contains("- one"), "expected a list item: {text}");
    }

    #[test]
    fn tables_fit_the_requested_width() {
        let table =
            "| Name | Description |\n| --- | --- |\n| alpha | a very long cell that must wrap |\n";
        let lines = render_with_width(table, panel_style(), 40);
        for line in &lines {
            let width: usize = line
                .spans
                .iter()
                .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
                .sum();
            assert!(width <= 40, "table line exceeded width: {width} ({line:?})");
        }
    }

    #[test]
    fn emoji_survive_rendering() {
        let lines = render("🚀 shipped ✅", panel_style());
        assert!(plain_text(&lines).contains("🚀"));
    }

    fn rendered_text(rows: &[MarkdownRow]) -> String {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn card_text(line: &CardLine) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn card_column_text(line: &CardLine, slot: &CardSlot) -> String {
        let mut out = String::new();
        let mut col = 0usize;
        for ch in line.spans.iter().flat_map(|span| span.content.chars()) {
            let width = ch.width().unwrap_or(0);
            if col >= slot.start && col < slot.start + slot.width {
                out.push(ch);
            }
            col += width;
        }
        out
    }

    #[test]
    fn card_frame_is_symmetric_and_tags_exact_slots() {
        let line = card_top_border(
            vec![CardPiece::new("rust · 3 lines", theme::accent_bold())],
            vec![CardPiece::tagged("[copy]", theme::accent(), "copy")],
            40,
        );
        let text = card_text(&line);
        assert_eq!(text.width(), 40);
        assert!(text.starts_with("  ╭─ rust · 3 lines "), "{text:?}");
        assert!(text.ends_with("╮  "), "{text:?}");

        let copy = line.slot("copy").expect("copy slot");
        assert_eq!(copy.width, 6);
        assert_eq!(card_column_text(&line, copy), "[copy]");
        assert_eq!(card_left_width(40, &[]), 31);
    }

    #[test]
    fn card_bottom_border_with_a_left_label_only_keeps_the_frame_width() {
        let line = card_bottom_border(
            vec![CardPiece::new("collapse", theme::accent_dim())],
            vec![],
            40,
        );
        let text = card_text(&line);
        assert_eq!(text.width(), 40, "{text:?}");
        assert!(text.ends_with("─╯  "), "{text:?}");
    }

    #[test]
    fn card_body_rows_fill_the_frame_and_show_a_clip_marker() {
        assert_eq!(card_body_width(40), 33);
        let line = card_body_line(vec![CardPiece::new("hello", theme::text())], 40);
        let text = card_text(&line);
        assert_eq!(text.width(), 40);
        assert!(text.starts_with("  │ hello"), "{text:?}");
        assert!(text.trim_end().ends_with('│'), "{text:?}");

        let clipped = card_body_line(vec![CardPiece::new("x".repeat(80), theme::text())], 40);
        let clipped_text = card_text(&clipped);
        assert_eq!(clipped_text.width(), 40);
        assert!(clipped_text.contains('…'), "{clipped_text:?}");
    }

    #[test]
    fn fenced_code_renders_as_a_card_with_language_filename_and_line_count() {
        let markdown = "```rust title=src/main.rs\nfn main() {\n    println!(\"hi\");\n}\n```\n";
        let rows = render_code_aware(markdown, panel_style(), 80);
        let text = rendered_text(&rows);

        assert!(text.contains("rust"), "card language missing: {text}");
        assert!(
            text.contains("src/main.rs"),
            "card filename missing: {text}"
        );
        assert!(text.contains("3 lines"), "card line count missing: {text}");
        assert!(text.contains("[copy]"), "copy affordance missing: {text}");
        assert!(!text.contains('\u{1b}'), "escape sequence leaked: {text:?}");
    }

    #[test]
    fn code_card_copy_is_exact_code_without_fence_or_chrome() {
        let code = "fn main() {\n    println!(\"hi\");\n}";
        let markdown = format!("```rust filename=src/main.rs\n{code}\n```\n");
        let rows = render_code_aware(&markdown, panel_style(), 80);

        let copy = rows
            .iter()
            .find_map(|row| row.copy.as_ref())
            .expect("code card copy region");
        assert_eq!(copy.text, code);
        assert!(!copy.text.contains("```"), "fence leaked into copy");
        assert!(!copy.text.contains("[copy]"), "chrome leaked into copy");
        assert!(!copy.text.contains('\u{1b}'), "escape sequence in copy");
    }

    #[test]
    fn diff_lines_get_added_removed_and_hunk_colors_with_gutters() {
        let patch =
            "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,2 @@\n-old();\n+new();\n context();";
        let markdown = format!("```diff\n{patch}\n```\n");
        let rows = render_code_aware(&markdown, panel_style(), 80);

        let added = rows
            .iter()
            .find(|row| rendered_text(std::slice::from_ref(row)).contains("+new();"))
            .expect("added line");
        let removed = rows
            .iter()
            .find(|row| rendered_text(std::slice::from_ref(row)).contains("-old();"))
            .expect("removed line");
        let added_color = added
            .spans
            .iter()
            .find(|span| span.content.contains("new();"))
            .and_then(|span| span.style.fg);
        let removed_color = removed
            .spans
            .iter()
            .find(|span| span.content.contains("old();"))
            .and_then(|span| span.style.fg);
        assert_eq!(added_color, Some(theme::HEALTHY));
        assert_eq!(removed_color, Some(theme::ERROR));

        let copy = rows
            .iter()
            .find_map(|row| row.copy.as_ref())
            .expect("diff copy region");
        assert_eq!(copy.text, patch, "copy must be the original patch");
    }

    #[test]
    fn links_inside_code_blocks_are_plain_text_not_rich_links() {
        let markdown = "```text\nhttps://example.com/?a=1&b=2\n```\n";
        let rows = render_code_aware(markdown, panel_style(), 80);
        for span in rows.iter().flat_map(|row| row.spans.iter()) {
            assert!(
                !span.style.add_modifier.contains(Modifier::UNDERLINED),
                "code must not become a clickable link: {span:?}"
            );
        }
        assert!(
            rows.iter().all(|row| row.links.is_empty()),
            "code rows must not carry link metadata"
        );
    }

    #[test]
    fn markdown_links_carry_safe_targets_and_display_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, b"notes").unwrap();
        let path = file.to_string_lossy().into_owned();
        let markdown = format!("See [docs](https://example.com) and [notes]({path}) here.");

        let rows = render_code_aware(&markdown, panel_style(), 80);
        let links: Vec<_> = rows.iter().flat_map(|row| row.links.iter()).collect();

        assert_eq!(links.len(), 2, "expected two rich links: {links:?}");
        assert_eq!(
            links[0].target,
            LinkTarget::Url("https://example.com".into())
        );
        assert_eq!(links[1].target, LinkTarget::File(file));

        let text = rendered_text(&rows);
        for link in links {
            let label = match &link.target {
                LinkTarget::Url(_) => "docs",
                LinkTarget::File(_) => "notes",
            };
            let start = text.find(label).expect("label in rendered text");
            assert_eq!(link.start, start);
            assert_eq!(link.end, start + label.len());
        }
        assert!(
            !text.contains('\u{1b}'),
            "escape sequence leaked into rows: {text:?}"
        );
    }

    #[test]
    fn bare_urls_become_links_and_unsafe_targets_are_ignored() {
        let markdown =
            "visit https://example.com/a?b=1. or [bad](javascript:alert(1)) or [bad2](vbscript:x)";
        let rows = render_code_aware(markdown, panel_style(), 80);
        let links: Vec<_> = rows.iter().flat_map(|row| row.links.iter()).collect();

        assert_eq!(links.len(), 1, "only the safe URL is a link: {links:?}");
        assert_eq!(
            links[0].target,
            LinkTarget::Url("https://example.com/a?b=1".into())
        );
        let text = rendered_text(&rows);
        let start = text.find("https://example.com/a?b=1").unwrap();
        assert_eq!(links[0].start, start);
        assert_eq!(links[0].end, start + "https://example.com/a?b=1".len());
        assert!(
            !links
                .iter()
                .any(|link| matches!(&link.target, LinkTarget::Url(url) if url.contains("javascript") || url.contains("vbscript"))),
            "unsafe schemes must not become links: {links:?}"
        );
    }

    #[test]
    fn malformed_or_control_character_targets_are_ignored() {
        let markdown = "[x](https://example.com\nnext) [y](<https://example.com/ok>)";
        let rows = render_code_aware(markdown, panel_style(), 80);
        let links: Vec<_> = rows.iter().flat_map(|row| row.links.iter()).collect();

        assert_eq!(
            links.len(),
            1,
            "only the well-formed target survives: {links:?}"
        );
        assert_eq!(
            links[0].target,
            LinkTarget::Url("https://example.com/ok".into())
        );
    }

    #[test]
    fn table_rows_are_separated_by_one_subtle_divider() {
        let table = "| Name | State |\n| :--- | ---: |\n| alpha | ready |\n| beta | waiting |\n";
        let lines = render_with_width(table, panel_style(), 60);
        let text = plain_text(&lines);

        assert!(text.contains("alpha"), "{text}");
        assert!(
            text.contains('├') && text.contains('┼'),
            "expected a single row divider: {text}"
        );
        // One divider under the header and exactly one between the two body
        // rows: a single quiet line, never a doubled rule.
        assert_eq!(
            text.matches('├').count(),
            2,
            "header plus one body-row divider: {text}"
        );
    }

    #[test]
    fn unclosed_streaming_fence_still_renders_as_a_card() {
        let rows = render_code_aware("```rust\nfn main() {", panel_style(), 80);
        let text = rendered_text(&rows);
        assert!(text.contains("rust"), "{text}");
        assert!(text.contains("fn main() {"), "{text}");
        let copy = rows
            .iter()
            .find_map(|row| row.copy.as_ref())
            .expect("streaming code copy region");
        assert_eq!(copy.text, "fn main() {");
    }

    #[test]
    fn blockquotes_use_the_violet_context_family() {
        let lines = render("> quoted", panel_style());
        let quote = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains("quoted"))
            .expect("quote span");
        assert!(quote.style.fg.is_some());
    }

    #[test]
    fn extracts_local_and_remote_image_references_outside_code() {
        let markdown = "Before\n\n![diagram](/tmp/diagram.png)\n\n```text\n![code](/tmp/code.png)\n```\n![remote](https://example.com/x.png)\n";
        let images = extract_markdown_images(markdown);

        assert_eq!(images.len(), 2, "{images:?}");
        assert_eq!(images[0].alt, "diagram");
        assert_eq!(images[0].target, "/tmp/diagram.png");
        assert_eq!(images[1].target, "https://example.com/x.png");
    }

    #[test]
    fn image_syntax_renders_as_alt_text_and_never_as_a_remote_fetch() {
        let rows = render_code_aware(
            "See ![diagram](https://example.com/x.png) and ![local](/tmp/x.png).",
            panel_style(),
            80,
        );
        let text = rendered_text(&rows);

        assert!(text.contains("diagram"), "{text}");
        assert!(text.contains("local"), "{text}");
        assert!(!text.contains("!["), "image syntax leaked: {text}");
        assert!(
            rows.iter().all(|row| row.links.is_empty()),
            "image targets must not become links"
        );
    }

    #[test]
    fn unsupported_image_target_falls_back_to_alt_text() {
        let markdown = "![bad](javascript:alert(1)) and ![](missing.png)";
        let images = extract_markdown_images(markdown);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].target, "javascript:alert(1");
        assert_eq!(images[1].alt, "");

        let rows = render_code_aware(markdown, panel_style(), 80);
        let text = rendered_text(&rows);
        assert!(text.contains("bad"), "{text}");
        assert!(text.contains("[image]"), "empty alt fallback: {text}");
    }
}
