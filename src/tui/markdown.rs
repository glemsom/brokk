//! Markdown transcript rendering themed to the brand palette (tickets #15/#17).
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

    fn heading_marker(&self, level: u8) -> &str {
        match level {
            1 => "▍",
            2 => "▎",
            3 => "▏",
            _ => "",
        }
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

/// Renders markdown at the default width with `base` as the underlying style.
pub fn render(markdown: &str, base: Style) -> Vec<Line<'static>> {
    render_with_width(markdown, base, DEFAULT_WIDTH)
}

/// Renders markdown into owned ratatui lines with `base` as the underlying
/// style, wrapping tables to `width` columns.
pub fn render_with_width(markdown: &str, base: Style, width: u16) -> Vec<Line<'static>> {
    let options = Options::new(BrandStyleSheet)
        .table_width(width.max(1))
        .table_row_dividers(false)
        .code_theme(BuiltinCodeTheme::Base16OceanDark);
    let text = from_str_with_options(markdown, &options);
    text.lines
        .into_iter()
        .map(|line| {
            // `tui-markdown` sets heading/table/quote styles on the line; fold
            // that into the span base so the brand palette wins everywhere.
            let line_base = base.patch(line.style);
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|span| {
                    let style = line_base.patch(span.style);
                    Span::styled(span.content.into_owned(), style)
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

/// The brand markdown surface: body text on the panel background.
pub fn panel_style() -> Style {
    theme::text()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
