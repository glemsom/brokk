//! Pending composer attachments for the next user message.
//!
//! This module owns the draft list and its capacity policy. Callers validate
//! image bytes and store them before calling here; the draft guarantees order,
//! capacity, and atomic hand-off to a turn.

use std::ops::Index;

use crate::attachment::{self, Attachment};

pub struct AttachmentDraft {
    items: Vec<Attachment>,
}

impl AttachmentDraft {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn as_slice(&self) -> &[Attachment] {
        &self.items
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Attachment> {
        self.items.iter()
    }

    /// Rejects an insertion once the composer holds the maximum number of
    /// pending images, returning the user-facing message.
    pub fn ensure_capacity(&self) -> Result<(), String> {
        if self.items.len() >= attachment::MAX_ATTACHMENTS {
            return Err(format!(
                "attachment limit reached ({} images) — remove one before adding another · {}",
                attachment::MAX_ATTACHMENTS,
                attachment::LIMITS_HINT
            ));
        }
        Ok(())
    }

    /// Appends one attachment and returns the new count.
    pub fn push(&mut self, attachment: Attachment) -> usize {
        self.items.push(attachment);
        self.items.len()
    }

    pub fn pop(&mut self) -> Option<Attachment> {
        self.items.pop()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// Hands the pending attachments to a submitted turn.
    pub fn take_all(&mut self) -> Vec<Attachment> {
        std::mem::take(&mut self.items)
    }

    /// Restores a previously taken hand-off when the turn could not start.
    pub fn restore(&mut self, items: Vec<Attachment>) {
        self.items = items;
    }
}

impl Default for AttachmentDraft {
    fn default() -> Self {
        Self::new()
    }
}

impl Index<usize> for AttachmentDraft {
    type Output = Attachment;

    fn index(&self, index: usize) -> &Self::Output {
        &self.items[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn attachment(id: &str) -> Attachment {
        Attachment {
            id: id.to_string(),
            mime: "image/png".to_string(),
            bytes: 1,
            width: 1,
            height: 1,
            path: PathBuf::from("/tmp/unused"),
            origin: crate::attachment::AttachmentOrigin::Paste,
            animated: false,
            note: None,
        }
    }

    #[test]
    fn capacity_rejects_the_next_image_at_the_limit() {
        let mut draft = AttachmentDraft::new();
        for index in 0..attachment::MAX_ATTACHMENTS {
            assert!(draft.ensure_capacity().is_ok());
            assert_eq!(draft.push(attachment(&format!("img-{index}"))), index + 1);
        }
        let error = draft.ensure_capacity().unwrap_err();
        assert!(error.contains(&attachment::MAX_ATTACHMENTS.to_string()));
    }

    #[test]
    fn hand_off_and_restore_preserve_order() {
        let mut draft = AttachmentDraft::new();
        draft.push(attachment("a"));
        draft.push(attachment("b"));
        let taken = draft.take_all();
        assert!(draft.is_empty());
        assert_eq!(taken[0].id, "a");
        assert_eq!(taken[1].id, "b");

        draft.restore(taken);
        assert_eq!(draft.len(), 2);
        assert_eq!(draft.pop().unwrap().id, "b");
        assert_eq!(draft.pop().unwrap().id, "a");
    }
}
