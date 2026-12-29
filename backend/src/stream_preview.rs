//! DL.StreamPreview: host-memory previews of in-flight main-agent answers.
//! Nothing here is written to the store; the committed answer always comes
//! from the completed provider response.
use crate::Request;
use std::sync::{Arc, Mutex};

/// DL.StreamPreview.Key
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub request: Request,
    pub generation: u64,
    pub attempt: u64,
}

struct Preview {
    key: Key,
    text: String,
    thinking: String,
}

/// DL.StreamPreview.Host.previews, plus a change counter for the frontend.
#[derive(Default)]
pub(crate) struct Previews {
    rows: Vec<Preview>,
    revision: u64,
}

pub(crate) type Shared = Arc<Mutex<Previews>>;

impl Previews {
    /// DL.StreamPreview.begin
    pub(crate) fn begin(&mut self, key: Key) {
        self.rows.retain(|p| p.key.request != key.request);
        self.rows.push(Preview {
            key,
            text: String::new(),
            thinking: String::new(),
        });
        self.revision = self.revision.wrapping_add(1);
    }

    /// DL.StreamPreview.append (via grow). Reports whether the chunk was kept.
    pub(crate) fn append(&mut self, key: &Key, chunk: &str) -> bool {
        let mut kept = false;
        for p in &mut self.rows {
            if p.key == *key {
                p.text.push_str(chunk);
                kept = true;
            }
        }
        if kept {
            self.revision = self.revision.wrapping_add(1);
        }
        kept
    }

    /// DL.StreamPreview.appendThinking (via growThinking)
    pub(crate) fn append_thinking(&mut self, key: &Key, chunk: &str) -> bool {
        let mut kept = false;
        for p in &mut self.rows {
            if p.key == *key {
                p.thinking.push_str(chunk);
                kept = true;
            }
        }
        if kept {
            self.revision = self.revision.wrapping_add(1);
        }
        kept
    }

    /// DL.StreamPreview.finish
    pub(crate) fn finish(&mut self, key: &Key) {
        let before = self.rows.len();
        self.rows.retain(|p| p.key != *key);
        if self.rows.len() != before {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// DL.StreamPreview.visible, with the reasoning received so far.
    pub(crate) fn visible(&self, request: &Request) -> Option<(String, String)> {
        self.rows
            .iter()
            .find(|p| p.key.request == *request)
            .map(|p| (p.text.clone(), p.thinking.clone()))
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }
}

/// Appends one attempt's assistant text and reasoning deltas separately.
#[derive(Clone)]
pub(crate) struct Sink {
    shared: Shared,
    key: Key,
}

impl Sink {
    pub(crate) fn new(shared: Shared, key: Key) -> Self {
        Self { shared, key }
    }

    /// Feed reasoning text as it arrives.
    pub(crate) fn push_thinking(&self, delta: &str) {
        if let Ok(mut previews) = self.shared.lock() {
            previews.append_thinking(&self.key, delta);
        }
    }

    /// Feed assistant message text as it arrives.
    pub(crate) fn push(&self, delta: &str) {
        if let Ok(mut previews) = self.shared.lock() {
            previews.append(&self.key, delta);
        }
    }
}
