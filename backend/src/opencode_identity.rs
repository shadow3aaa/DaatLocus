//! Translation of `ProviderAuth.openCodeClientIdentity`: the OpenCode Zen/Go
//! gateway only serves its free tier to requests shaped like the official CLI.
//! The identity is a provider preset, not a per-model option.
use crate::header_template::{self, Context};
use crate::time_port::{SystemTime, UNIX_EPOCH};
use anyhow::Result;
use std::sync::atomic::{AtomicI64, Ordering};

pub(crate) const AGENT: &str = "opencode/1.18.34 ai-sdk/provider-utils/4.0.40 runtime/bun/1.3.14";

pub(crate) const HEADERS: [(&str, &str); 5] = [
    ("user-agent", AGENT),
    ("x-opencode-client", "cli"),
    ("x-opencode-project", "global"),
    ("x-opencode-session", "{{session}}"),
    ("x-opencode-request", "{{request}}"),
];

static TIMESTAMP: AtomicI64 = AtomicI64::new(0);
static COUNTER: AtomicI64 = AtomicI64::new(0);

pub(crate) fn session_id() -> String {
    format!("ses_{}", identifier(true))
}

pub(crate) fn request_id() -> String {
    format!("msg_{}", identifier(false))
}

pub(crate) fn rendered(context: &Context<'_>) -> Result<Vec<(String, String)>> {
    HEADERS
        .iter()
        .map(|(name, value)| Ok(((*name).to_owned(), header_template::render(context, value)?)))
        .collect()
}

/// Reproduces the OpenCode CLI identifier algorithm: 48 bits of
/// `timestamp_ms * 0x1000 + counter` (bit-inverted for descending ids) followed
/// by 14 base62 characters. The gateway validates this shape.
fn identifier(descending: bool) -> String {
    use std::fmt::Write as _;

    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    let previous = TIMESTAMP.swap(timestamp, Ordering::Relaxed);
    let counter = if timestamp != previous {
        COUNTER.store(1, Ordering::Relaxed);
        1
    } else {
        COUNTER.fetch_add(1, Ordering::Relaxed) + 1
    };
    let mut value = (timestamp as u64)
        .wrapping_mul(0x1000)
        .wrapping_add(counter as u64);
    if descending {
        value = !value;
    }
    let mut id = String::with_capacity(26);
    for index in 0..6 {
        let byte = ((value >> (40 - 8 * index)) & 0xff) as u8;
        let _ = write!(id, "{byte:02x}");
    }
    let mut bytes = [0u8; 14];
    if getrandom::fill(&mut bytes).is_err() {
        // Shape is the gateway contract; keep a deterministic fallback rather
        // than failing the request when the OS entropy source is unavailable.
        let mut state = value ^ (counter as u64).rotate_left(17);
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
    }
    for byte in bytes {
        id.push(CHARS[usize::from(byte) % CHARS.len()] as char);
    }
    id
}
