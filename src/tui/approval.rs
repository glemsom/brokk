//! Modal confirmation for host-privileged control-plane requests originating
//! outside the host (sandbox-originated or unclassified peers).

use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use ratatui::Frame;

use crate::ctl::{ControlPlaneApprovalRequest, ControlPlaneDetail};
use crate::tui::theme;

/// One request waiting for a user decision.
pub struct PendingApproval {
    pub request: ControlPlaneApprovalRequest,
    /// Resolved tab name for the calling session.
    pub session_label: String,
}

/// FIFO queue of pending confirmations; the front entry is shown.
#[derive(Default)]
pub struct ApprovalPane {
    queue: VecDeque<PendingApproval>,
}

impl ApprovalPane {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self) -> bool {
        !self.queue.is_empty()
    }

    pub fn push(&mut self, request: ControlPlaneApprovalRequest, session_label: String) {
        if request.reply.is_closed() {
            return;
        }
        self.queue.push_back(PendingApproval {
            request,
            session_label,
        });
    }

    pub fn current(&self) -> Option<&PendingApproval> {
        self.queue.front()
    }

    /// Drops entries whose caller has disconnected.
    pub fn prune_closed(&mut self) {
        while self
            .queue
            .front()
            .is_some_and(|pending| pending.request.reply.is_closed())
        {
            self.queue.pop_front();
        }
    }

    /// Resolves the visible request; a closed reply is ignored cleanly.
    pub fn resolve(&mut self, approve: bool) {
        if let Some(pending) = self.queue.pop_front() {
            if !pending.request.reply.is_closed() {
                let _ = pending.request.reply.send(approve);
            }
        }
        self.prune_closed();
    }

    /// `Some(true)` approves, `Some(false)` denies, `None` ignores the key.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<bool> {
        if key.kind == KeyEventKind::Release || !self.is_open() {
            return None;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => Some(true),
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => Some(false),
            _ => None,
        }
    }

    pub fn popup_area(&self, area: Rect) -> Option<Rect> {
        if area.width < 24 || area.height < 8 || !self.is_open() {
            return None;
        }
        let width = area.width.saturating_sub(4).clamp(24, 88);
        let height = 12.min(area.height.saturating_sub(2)).max(8);
        Some(Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        ))
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect) {
        let Some(pending) = self.current() else {
            return;
        };
        let Some(popup) = self.popup_area(area) else {
            return;
        };
        frame.render_widget(Clear, popup);
        let title = Line::from(vec![
            Span::styled(" ⚠ host action request ", theme::accent_bold()),
            Span::styled("from outside the host ", theme::muted()),
        ]);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::WARN))
            .style(Style::default().bg(theme::PANEL))
            .title(title);
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let request = &pending.request;
        let label = |text: &str| Span::styled(text.to_string(), theme::muted());
        let value = |text: String| Span::styled(text, theme::text());
        let mut lines = vec![
            Line::from(vec![
                label("Session  "),
                value(pending.session_label.clone()),
                Span::styled(" · ", theme::muted()),
                value(request.session_id.clone()),
            ]),
            Line::from(vec![
                label("Origin   "),
                Span::styled(
                    request.origin.label().to_string(),
                    Style::default()
                        .fg(theme::WARN)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                label("Method   "),
                value(request.method.name().to_string()),
            ]),
        ];
        match &request.detail {
            ControlPlaneDetail::OpenInBrowser { target } => {
                lines.push(Line::from(vec![label("Target   "), value(target.clone())]));
            }
            ControlPlaneDetail::SubagentSpawn {
                name,
                prompt_preview,
            } => {
                lines.push(Line::from(vec![
                    label("Name     "),
                    value(name.clone().unwrap_or_else(|| "(from prompt)".to_string())),
                ]));
                lines.push(Line::from(vec![
                    label("Prompt   "),
                    value(prompt_preview.clone()),
                ]));
            }
            ControlPlaneDetail::McpCall { server, tool } => {
                lines.push(Line::from(vec![label("Server   "), value(server.clone())]));
                lines.push(Line::from(vec![label("Tool     "), value(tool.clone())]));
            }
            ControlPlaneDetail::McpList { server } => {
                lines.push(Line::from(vec![
                    label("Server   "),
                    value(
                        server
                            .clone()
                            .unwrap_or_else(|| "all configured".to_string()),
                    ),
                ]));
            }
            ControlPlaneDetail::McpDescribe { server, tool } => {
                lines.push(Line::from(vec![label("Server   "), value(server.clone())]));
                lines.push(Line::from(vec![
                    label("Tool     "),
                    value(tool.clone().unwrap_or_else(|| "all tools".to_string())),
                ]));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" / ", theme::muted()),
            Span::styled("y", theme::accent()),
            Span::styled(" approve   ", theme::muted()),
            Span::styled("Esc", theme::accent()),
            Span::styled(" / ", theme::muted()),
            Span::styled("n", theme::accent()),
            Span::styled(" deny", theme::muted()),
        ]));

        let footer_rows = if inner.height >= 2 { 2 } else { 1 };
        let body_height = inner.height.saturating_sub(footer_rows);
        let body = Rect::new(inner.x, inner.y, inner.width, body_height);
        frame.render_widget(
            Paragraph::new(lines)
                .style(Style::default().bg(theme::PANEL))
                .wrap(Wrap { trim: true }),
            body,
        );
        let footer = Rect::new(
            inner.x,
            inner.y + inner.height.saturating_sub(footer_rows),
            inner.width,
            footer_rows,
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Only approve when you expect this action ", theme::muted()),
                Span::styled("from the sandbox.", theme::muted()),
            ]))
            .style(Style::default().bg(theme::PANEL)),
            Rect::new(footer.x, footer.y, footer.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctl::{ControlPlaneDetail, Method, PeerOrigin};
    use crossterm::event::{KeyEvent, KeyModifiers};
    use tokio::sync::oneshot;

    fn request(reply: oneshot::Sender<bool>) -> ControlPlaneApprovalRequest {
        ControlPlaneApprovalRequest {
            session_id: "session-1".to_string(),
            origin: PeerOrigin::Sandbox,
            method: Method::OpenInBrowser,
            detail: ControlPlaneDetail::OpenInBrowser {
                target: "https://example.com".to_string(),
            },
            reply,
        }
    }

    #[test]
    fn keys_map_to_approve_and_deny() {
        let mut pane = ApprovalPane::new();
        let (tx, _rx) = oneshot::channel();
        pane.push(request(tx), "main".to_string());
        assert_eq!(
            pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(true)
        );
        assert_eq!(
            pane.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(false)
        );
        assert_eq!(
            pane.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            Some(true)
        );
        assert_eq!(
            pane.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
            Some(false)
        );
        assert_eq!(
            pane.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn closed_requests_are_pruned_and_late_decisions_are_ignored() {
        let mut pane = ApprovalPane::new();
        let (tx, rx) = oneshot::channel();
        pane.push(request(tx), "main".to_string());
        drop(rx);
        assert!(pane.is_open());
        pane.prune_closed();
        assert!(!pane.is_open());
    }
}
