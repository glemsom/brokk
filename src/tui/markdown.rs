//! Markdown transcript rendering themed to the brand palette (ticket #15).
//!
//! `tui-markdown` renders GFM to ratatui [`Text`] and, with the
//! `highlight-code` feature, highlights fenced code with syntect. There is no
//! incremental parser state, so the streaming path re-renders the accumulated
//! markdown each frame; callers own the accumulated string.
//!
//! Spans are copied into owned `'static` lines and the brand surface style is
//! patched underneath the markdown styles, so markdown inherits the panel
//! background while keeping its own colors and modifiers.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::tui::theme;

/// Renders markdown into owned ratatui lines with `base` as the underlying
/// style.
pub fn render(markdown: &str, base: Style) -> Vec<Line<'static>> {
    let text = tui_markdown::from_str(markdown);
    text.lines
        .into_iter()
        .map(|line| {
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|span| {
                    let style = base.patch(span.style);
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
    use ratatui::style::Modifier;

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
}
