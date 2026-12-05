//! DL.StreamPreview: host-memory previews of in-flight main-agent answers.
//! Nothing here is written to the store; the committed answer always comes
//! from the completed provider response.
use crate::Request;
use std::sync::{Arc, Mutex};

/// DL.StreamPreview.maxBytes
pub(crate) const MAX_BYTES: usize = 65536;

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
            if p.key == *key && p.text.len() + chunk.len() <= MAX_BYTES {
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
            if p.key == *key && p.thinking.len() + chunk.len() <= MAX_BYTES {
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

/// Decodes one attempt's streamed answer and appends the visible part of its
/// `text` field to the preview.
pub(crate) struct Sink {
    shared: Shared,
    key: Key,
    state: Mutex<(String, usize)>,
    /// Set once a reasoning chunk is rejected, so the preview stays a prefix.
    thinking_full: Mutex<bool>,
}

impl Sink {
    pub(crate) fn new(shared: Shared, key: Key) -> Self {
        Self {
            shared,
            key,
            state: Mutex::new((String::new(), 0)),
            thinking_full: Mutex::new(false),
        }
    }

    /// Feed reasoning text as it arrives.
    pub(crate) fn push_thinking(&self, delta: &str) {
        let Ok(mut full) = self.thinking_full.lock() else {
            return;
        };
        if !*full
            && let Ok(mut previews) = self.shared.lock()
            && !previews.append_thinking(&self.key, delta)
        {
            *full = true;
        }
    }

    /// Feed raw model output text as it arrives.
    pub(crate) fn push(&self, delta: &str) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let (raw, shown) = &mut *state;
        if raw.len() + delta.len() > 4 * MAX_BYTES {
            return;
        }
        raw.push_str(delta);
        let Some(text) = answer_text(raw) else {
            return;
        };
        if text.len() > *shown
            && let Some(chunk) = text.get(*shown..)
            && let Ok(mut previews) = self.shared.lock()
            // A rejected chunk stops growth, so the preview stays a prefix.
            && previews.append(&self.key, chunk)
        {
            *shown = text.len();
        }
    }
}

/// The decoded prefix of the top-level `"text"` string in a possibly
/// incomplete JSON object such as `{"kind":"finish","text":"Hel`. Grows
/// monotonically as more input arrives; an incomplete escape stops early.
fn answer_text(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut expect_key = false;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                depth += 1;
                expect_key = depth == 1;
                i += 1;
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' => {
                expect_key = depth == 1;
                i += 1;
            }
            b'"' => {
                let (value, end) = decode_string(raw, i + 1);
                let Some(end) = end else {
                    return None;
                };
                i = end;
                if depth == 1 && expect_key {
                    expect_key = false;
                    if value == "text" {
                        let mut j = i;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j >= bytes.len() || bytes[j] != b':' {
                            return None;
                        }
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j >= bytes.len() || bytes[j] != b'"' {
                            return None;
                        }
                        return Some(decode_string(raw, j + 1).0);
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Decode a JSON string body starting after its opening quote. Returns the
/// decoded prefix and, when closed, the index after the closing quote.
fn decode_string(raw: &str, start: usize) -> (String, Option<usize>) {
    let mut out = String::new();
    let mut chars = raw[start..].char_indices();
    while let Some((offset, c)) = chars.next() {
        match c {
            '"' => return (out, Some(start + offset + 1)),
            '\\' => {
                let Some((_, escape)) = chars.next() else {
                    return (out, None);
                };
                match escape {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                        let Ok(unit) = u16::from_str_radix(&hex, 16)
                            .map_err(drop)
                            .and_then(|u| if hex.len() == 4 { Ok(u) } else { Err(()) })
                        else {
                            return (out, None);
                        };
                        if (0xD800..0xDC00).contains(&unit) {
                            // A surrogate pair: wait for the low half.
                            let rest: String = chars.by_ref().take(6).map(|(_, c)| c).collect();
                            let low = rest
                                .strip_prefix("\\u")
                                .filter(|h| h.len() == 4)
                                .and_then(|h| u16::from_str_radix(h, 16).ok());
                            let Some(low) = low else {
                                return (out, None);
                            };
                            out.extend(char::decode_utf16([unit, low]).flatten());
                        } else if let Some(c) = char::from_u32(unit.into()) {
                            out.push(c);
                        }
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    (out, None)
}
