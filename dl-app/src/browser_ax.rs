//! Synchronous JSON-string-returning JavaScript IIFEs for `WebViewController::evaluate()`.
//!
//! All scripts execute with `IpcPolicy::Disabled` across WebKitGTK, WPE, WebView2, WKWebView,
//! and Android WebView without touching host IPC globals (`PlatformAssumptions.isolatedEvaluationEnvelope`),
//! never read raw password/secret characters (`sensitiveValueNeverLeaked`), and flush post-step
//! URL and title synchronously (`PlatformAssumptions.historyFlushSynchronous`).

use anyhow::{Context, Result};
use dl_backend::native_browser::{AxNode, EvalEnvelope, RefusalReason, ScrollViewport};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

/// Document-creation initialization script: installs bounded `window.__dlConsole` ring buffer
/// (`error` / `unhandledrejection` / `console.error`) and `_blank` anchor click capture helper.
pub const INIT_SCRIPT: &str = r#"(() => {
  try {
    if (window.__dlInitInstalled) return "ok";
    window.__dlInitInstalled = true;
    const MAX_LOGS = 24;
    const MAX_LEN = 360;
    if (!Array.isArray(window.__dlConsole)) {
      window.__dlConsole = [];
    }
    const pushLog = (tag, raw) => {
      try {
        const text = String(raw == null ? "" : raw).replace(/\s+/g, " ").trim().slice(0, MAX_LEN);
        if (!text) return;
        window.__dlConsole.push("[" + tag + "] " + text);
        if (window.__dlConsole.length > MAX_LOGS) {
          window.__dlConsole.splice(0, window.__dlConsole.length - MAX_LOGS);
        }
      } catch (_) {}
    };
    if (typeof console !== "undefined" && typeof console.error === "function") {
      const origError = console.error;
      console.error = function(...args) {
        try {
          const joined = args.map((a) => {
            if (a instanceof Error) return a.message || String(a);
            if (typeof a === "object" && a !== null) {
              try { return JSON.stringify(a); } catch (_) { return String(a); }
            }
            return String(a);
          }).join(" ");
          pushLog("console.error", joined);
        } catch (_) {}
        return origError.apply(this, args);
      };
    }
    window.addEventListener("error", (ev) => {
      const msg = (ev && (ev.message || (ev.error && ev.error.message))) || "Uncaught error";
      pushLog("error", msg);
    }, true);
    window.addEventListener("unhandledrejection", (ev) => {
      const reason = ev && ev.reason;
      const msg = (reason && (reason.message || String(reason))) || "Unhandled promise rejection";
      pushLog("rejection", msg);
    });
    document.addEventListener("click", (ev) => {
      try {
        const target = ev && ev.target && ev.target.closest ? ev.target.closest("a[href]") : null;
        if (!target) return;
        const t = (target.getAttribute("target") || "").toLowerCase();
        if (t === "_blank") {
          const href = target.href || "";
          if (/^https?:\/\//i.test(href)) {
            window.__dlLastBlankUrl = href;
          }
        }
      } catch (_) {}
    }, true);
    return "ok";
  } catch (e) {
    return String(e);
  }
})()"#;

/// Top-to-bottom DOM/ARIA accessibility snapshot script body.
/// Deduplicates nested clickable descendants inside `<a>` / `<button>`, assigns unified
/// monotonic `data-dl-ax="e1".."eN"` + `window.__dlAxEpoch`, computes `inViewport`,
/// flags `sensitive: true` without reading password characters, and returns `ScrollViewport`,
/// `title`, `url`, and bounded `__dlConsole`.
pub const SNAPSHOT_SCRIPT: &str = r#"(() => {
  "use strict";
  const ipc = undefined;
  void ipc;
  try {
    const epoch = (typeof window.__dlNextEpoch === "number" && window.__dlNextEpoch > 0)
      ? window.__dlNextEpoch
      : ((typeof window.__dlAxEpoch === "number" ? window.__dlAxEpoch : 0) + 1);
    window.__dlAxEpoch = epoch;
    delete window.__dlNextEpoch;

    const oldStamped = document.querySelectorAll("[data-dl-ax]");
    for (let i = 0; i < oldStamped.length; i++) {
      oldStamped[i].removeAttribute("data-dl-ax");
    }

    const vw = Math.max(0, Math.round(window.innerWidth || (document.documentElement && document.documentElement.clientWidth) || 0));
    const vh = Math.max(0, Math.round(window.innerHeight || (document.documentElement && document.documentElement.clientHeight) || 0));
    const docEl = document.documentElement || document.body;
    const scrollX = Math.max(0, Math.round(window.scrollX || window.pageXOffset || (docEl && docEl.scrollLeft) || 0));
    const scrollY = Math.max(0, Math.round(window.scrollY || window.pageYOffset || (docEl && docEl.scrollTop) || 0));
    const scrollWidth = Math.max(vw, Math.round((docEl && docEl.scrollWidth) || (document.body && document.body.scrollWidth) || vw));
    const scrollHeight = Math.max(vh, Math.round((docEl && docEl.scrollHeight) || (document.body && document.body.scrollHeight) || vh));

    const COMPOSITE_PARENTS = new Set(["a", "button", "summary"]);
    const COMPOSITE_ROLES = new Set(["button", "link", "menuitem", "tab", "option", "switch", "checkbox", "radio"]);
    const INTERACTIVE_ROLES = new Set([
      "button", "link", "checkbox", "radio", "switch", "tab", "menuitem",
      "menuitemcheckbox", "menuitemradio", "option", "combobox", "searchbox",
      "textbox", "slider", "spinbutton", "treeitem"
    ]);
    const FORM_CONTROLS = new Set(["input", "textarea", "select"]);
    const SKIP_TAGS = new Set(["script", "style", "noscript", "template", "head", "meta", "link"]);
    const SENSITIVE_AUTOCOMPLETE = /(current-password|new-password|one-time-code|cc-number|cc-csc|cc-exp)/i;
    const SENSITIVE_ATTR = /(passw(or)?d|passwd|secret|api[-_]?key|access[-_]?token|auth[-_]?token|cvv|cvc|passcode|pin[-_]?code)/i;

    const cleanText = (s, maxLen) => {
      if (!s) return "";
      return String(s).replace(/\s+/g, " ").trim().slice(0, maxLen);
    };

    const isVisible = (el) => {
      if (!el || el.nodeType !== 1) return false;
      if (el.hidden || el.hasAttribute("inert") || el.getAttribute("aria-hidden") === "true") return false;
      const style = window.getComputedStyle(el);
      if (!style) return false;
      if (style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse") return false;
      if (parseFloat(style.opacity || "1") === 0 && style.pointerEvents === "none") return false;
      return true;
    };

    const inferRole = (el, tag) => {
      const explicit = cleanText(el.getAttribute("role"), 32).toLowerCase();
      if (explicit) return explicit;
      if (tag === "a" && el.hasAttribute("href")) return "link";
      if (tag === "button" || tag === "summary") return "button";
      if (tag === "textarea") return "textbox";
      if (tag === "select") return "combobox";
      if (tag === "input") {
        const t = (el.getAttribute("type") || "text").toLowerCase();
        if (t === "button" || t === "submit" || t === "reset" || t === "image") return "button";
        if (t === "checkbox") return "checkbox";
        if (t === "radio") return "radio";
        if (t === "search") return "searchbox";
        if (t === "range") return "slider";
        if (t === "number") return "spinbutton";
        return "textbox";
      }
      if (el.isContentEditable) return "textbox";
      return "";
    };

    const isActionable = (el, tag, role) => {
      if (tag === "input") {
        const t = (el.getAttribute("type") || "text").toLowerCase();
        if (t === "hidden") return false;
        return !el.disabled;
      }
      if (tag === "textarea" || tag === "select" || tag === "button") {
        return !el.disabled;
      }
      if (tag === "a" && el.hasAttribute("href")) return true;
      if (tag === "summary") return true;
      if (el.isContentEditable) return true;
      if (INTERACTIVE_ROLES.has(role) && el.getAttribute("aria-disabled") !== "true") return true;
      const tabIdx = el.getAttribute("tabindex");
      if (tabIdx !== null && parseInt(tabIdx, 10) >= 0 && (typeof el.onclick === "function" || el.hasAttribute("onclick"))) {
        return true;
      }
      return false;
    };

    const isSensitiveControl = (el, tag) => {
      if (tag !== "input" && tag !== "textarea" && !el.isContentEditable) return false;
      const type = (el.getAttribute("type") || "").toLowerCase();
      if (type === "password") return true;
      const ac = el.getAttribute("autocomplete") || "";
      if (SENSITIVE_AUTOCOMPLETE.test(ac)) return true;
      const meta = [
        el.getAttribute("name") || "",
        el.getAttribute("id") || "",
        el.getAttribute("aria-label") || "",
        el.getAttribute("placeholder") || ""
      ].join(" ");
      return SENSITIVE_ATTR.test(meta);
    };

    const computeLabel = (el, tag, sensitive) => {
      const aria = cleanText(el.getAttribute("aria-label"), 160);
      if (aria) return aria;
      const labelledBy = el.getAttribute("aria-labelledby");
      if (labelledBy) {
        const parts = labelledBy.split(/\s+/).map((id) => {
          const refEl = document.getElementById(id);
          return refEl ? cleanText(refEl.textContent, 120) : "";
        }).filter(Boolean);
        if (parts.length) return cleanText(parts.join(" "), 160);
      }
      if (FORM_CONTROLS.has(tag)) {
        if (el.labels && el.labels.length > 0) {
          const lbl = cleanText(el.labels[0].textContent, 160);
          if (lbl) return lbl;
        }
        const ph = cleanText(el.getAttribute("placeholder"), 160);
        if (ph) return ph;
        if (!sensitive && tag === "input") {
          const t = (el.getAttribute("type") || "").toLowerCase();
          if (t === "submit" || t === "button" || t === "reset") {
            const v = cleanText(el.value, 160);
            if (v) return v;
          }
        }
      }
      const title = cleanText(el.getAttribute("title"), 160);
      const alt = cleanText(el.getAttribute("alt"), 160);
      if (!FORM_CONTROLS.has(tag) && !sensitive) {
        const txt = cleanText(el.innerText || el.textContent, 160);
        if (txt) return txt;
      }
      if (title) return title;
      if (alt) return alt;
      const name = cleanText(el.getAttribute("name") || el.getAttribute("id"), 120);
      if (name) return name;
      if (tag === "a") return cleanText(el.getAttribute("href"), 160);
      return tag;
    };

    const readValue = (el, tag, role, sensitive) => {
      if (sensitive) {
        let nonEmpty = false;
        if (tag === "input" || tag === "textarea") {
          nonEmpty = Boolean(el.value && el.value.length > 0);
        } else if (el.isContentEditable) {
          nonEmpty = Boolean(el.textContent && el.textContent.length > 0);
        }
        return nonEmpty ? "[REDACTED]" : null;
      }
      if (tag === "input") {
        const t = (el.getAttribute("type") || "text").toLowerCase();
        if (t === "checkbox" || t === "radio") {
          return el.checked ? "checked" : "unchecked";
        }
        if (t === "submit" || t === "button" || t === "reset") {
          return null;
        }
        const val = el.value || "";
        return val.length > 0 ? val.slice(0, 240) : null;
      }
      if (tag === "textarea") {
        const val = el.value || "";
        return val.length > 0 ? val.slice(0, 240) : null;
      }
      if (tag === "select") {
        const opt = el.selectedOptions && el.selectedOptions[0];
        const val = opt ? cleanText(opt.textContent || el.value, 240) : cleanText(el.value, 240);
        return val.length > 0 ? val : null;
      }
      if (role === "checkbox" || role === "switch" || role === "radio") {
        const checked = el.getAttribute("aria-checked");
        if (checked) return checked;
      }
      if (el.isContentEditable) {
        const val = cleanText(el.textContent, 240);
        return val.length > 0 ? val : null;
      }
      return null;
    };

    const candidates = [];
    let domOrder = 0;

    const walk = (node, insideComposite) => {
      if (!node || node.nodeType !== 1) return;
      const tag = node.tagName.toLowerCase();
      if (SKIP_TAGS.has(tag)) return;
      if (!isVisible(node)) return;

      const role = inferRole(node, tag);
      const actionable = isActionable(node, tag, role);
      const isForm = FORM_CONTROLS.has(tag);
      let nextComposite = insideComposite;

      if (actionable && !(insideComposite && !isForm)) {
        const rect = node.getBoundingClientRect();
        if (rect && rect.width >= 1 && rect.height >= 1) {
          const inViewport = rect.bottom > 0 && rect.right > 0 && rect.top < vh && rect.left < vw;
          const sensitive = isSensitiveControl(node, tag);
          const effectiveRole = role || tag;
          const label = computeLabel(node, tag, sensitive);
          const rawValue = readValue(node, tag, effectiveRole, sensitive);
          candidates.push({
            el: node,
            top: Math.round(rect.top),
            left: Math.round(rect.left),
            order: domOrder++,
            role: effectiveRole,
            label,
            inViewport,
            sensitive,
            rawValue
          });
          if (COMPOSITE_PARENTS.has(tag) || COMPOSITE_ROLES.has(effectiveRole)) {
            nextComposite = true;
          }
        }
      }

      const children = node.children;
      if (children) {
        for (let i = 0; i < children.length; i++) {
          walk(children[i], nextComposite);
        }
      }
    };

    if (document.body) {
      walk(document.body, false);
    } else if (document.documentElement) {
      walk(document.documentElement, false);
    }

    candidates.sort((a, b) => {
      if (a.top !== b.top) return a.top - b.top;
      if (a.left !== b.left) return a.left - b.left;
      return a.order - b.order;
    });

    const nodes = candidates.map((item, idx) => {
      const ref = idx + 1;
      item.el.setAttribute("data-dl-ax", "e" + ref);
      return {
        ref,
        role: item.role,
        label: item.label,
        inViewport: item.inViewport,
        sensitive: item.sensitive,
        rawValue: item.rawValue
      };
    });

    return JSON.stringify({
      ok: true,
      epoch,
      url: String(location.href || ""),
      title: String(document.title || ""),
      scroll: {
        scrollX,
        scrollY,
        scrollWidth,
        scrollHeight,
        viewportWidth: vw,
        viewportHeight: vh
      },
      nodes,
      console: Array.isArray(window.__dlConsole) ? window.__dlConsole.slice(-10) : []
    });
  } catch (e) {
    return JSON.stringify({
      ok: false,
      error: String((e && e.message) || e)
    });
  }
})()"#;

/// Builds a snapshot script pinned to a deterministic `epoch`.
pub fn snapshot_script(epoch: u64) -> String {
    format!("(() => {{ window.__dlNextEpoch = {epoch}; return {SNAPSHOT_SCRIPT}; }})()")
}

const HIGHLIGHT_HELPER_JS: &str = r#"
  const highlightTarget = (el) => {
    try {
      const prevOutline = el.style.outline;
      const prevOffset = el.style.outlineOffset;
      const prevShadow = el.style.boxShadow;
      el.style.outline = "2px solid #0B57D0";
      el.style.outlineOffset = "2px";
      el.style.boxShadow = "0 0 0 4px rgba(11, 87, 208, 0.24)";
      setTimeout(() => {
        try {
          el.style.outline = prevOutline;
          el.style.outlineOffset = prevOffset;
          el.style.boxShadow = prevShadow;
        } catch (_) {}
      }, 350);
    } catch (_) {}
  };
"#;

/// Namespace of synchronous JSON-returning DOM action scripts (`ACT_SCRIPT`).
pub struct ActScript;

impl ActScript {
    /// Epoch-fenced click on `[data-dl-ax="e<ref_id>"]` with 350ms target highlight ring.
    pub fn click(epoch: u64, ref_id: u64) -> String {
        click_script(epoch, ref_id)
    }

    /// Epoch-fenced React/Vue prototype-setter fill + `input`/`change` + optional submit + 350ms highlight ring.
    pub fn fill(epoch: u64, ref_id: u64, text: &str, submit: bool) -> String {
        fill_script(epoch, ref_id, text, submit)
    }

    /// Dispatches keyboard press events on the active element or document body.
    pub fn press(key: &str) -> String {
        press_script(key)
    }

    /// Scrolls the viewport or a specific `[data-dl-ax="e<ref_id>"]` element/container.
    pub fn scroll(dy: i64, ref_id: Option<u64>) -> String {
        scroll_script(dy, ref_id)
    }

    /// Extracts clean bounded Markdown for `@page` Attach-to-Chat.
    pub fn extract_markdown() -> String {
        extract_markdown_script()
    }

    /// Synchronously reads post-step URL, title, `readyState`, scroll telemetry, and console buffer.
    pub fn flush_state() -> String {
        flush_state_script()
    }

    /// Evaluates a script inside an isolated JS envelope without touching host IPC globals.
    pub fn evaluate(script: &str) -> String {
        user_evaluate_script(script)
    }

    /// Blurs `document.activeElement` inside the WebView when host UI inputs claim focus.
    pub fn blur_active() -> String {
        blur_active_script()
    }
}

pub fn click_script(epoch: u64, ref_id: u64) -> String {
    format!(
        r#"(() => {{
  "use strict";
  const ipc = undefined;
  void ipc;
  {HIGHLIGHT_HELPER_JS}
  try {{
    const expectedEpoch = {epoch};
    const currentEpoch = typeof window.__dlAxEpoch === "number" ? window.__dlAxEpoch : 0;
    if (currentEpoch !== expectedEpoch) {{
      return JSON.stringify({{ ok: false, reason: "stale_snapshot_epoch", domEpoch: currentEpoch }});
    }}
    const el = document.querySelector('[data-dl-ax="e{ref_id}"]');
    if (!el) {{
      return JSON.stringify({{ ok: false, reason: "invalid_ref" }});
    }}
    try {{ el.scrollIntoView({{ block: "center", inline: "nearest", behavior: "instant" }}); }} catch (_) {{
      try {{ el.scrollIntoView(false); }} catch (_) {{}}
    }}
    highlightTarget(el);
    let blankUrl = null;
    const anchor = el.tagName && el.tagName.toLowerCase() === "a" ? el : (el.closest ? el.closest("a[href]") : null);
    if (anchor && (anchor.getAttribute("target") || "").toLowerCase() === "_blank") {{
      const href = anchor.href || "";
      if (/^https?:\/\//i.test(href)) {{
        blankUrl = href;
      }}
    }}
    const rect = el.getBoundingClientRect();
    const cx = rect.left + rect.width / 2;
    const cy = rect.top + rect.height / 2;
    const opts = {{ bubbles: true, cancelable: true, view: window, clientX: cx, clientY: cy, button: 0 }};
    try {{
      if (typeof PointerEvent === "function") {{
        el.dispatchEvent(new PointerEvent("pointerdown", opts));
      }}
      el.dispatchEvent(new MouseEvent("mousedown", opts));
      if (typeof PointerEvent === "function") {{
        el.dispatchEvent(new PointerEvent("pointerup", opts));
      }}
      el.dispatchEvent(new MouseEvent("mouseup", opts));
    }} catch (_) {{}}
    if (typeof el.click === "function") {{
      el.click();
    }} else {{
      el.dispatchEvent(new MouseEvent("click", opts));
    }}
    return JSON.stringify({{
      ok: true,
      url: String(location.href || ""),
      title: String(document.title || ""),
      domMutated: true,
      blankUrl
    }});
  }} catch (e) {{
    return JSON.stringify({{ ok: false, error: String((e && e.message) || e) }});
  }}
}})()"#
    )
}

pub fn fill_script(epoch: u64, ref_id: u64, text: &str, submit: bool) -> String {
    let encoded_text = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    let encoded_text = encoded_text
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!(
        r#"(() => {{
  "use strict";
  const ipc = undefined;
  void ipc;
  {HIGHLIGHT_HELPER_JS}
  try {{
    const expectedEpoch = {epoch};
    const currentEpoch = typeof window.__dlAxEpoch === "number" ? window.__dlAxEpoch : 0;
    if (currentEpoch !== expectedEpoch) {{
      return JSON.stringify({{ ok: false, reason: "stale_snapshot_epoch", domEpoch: currentEpoch }});
    }}
    const el = document.querySelector('[data-dl-ax="e{ref_id}"]');
    if (!el) {{
      return JSON.stringify({{ ok: false, reason: "invalid_ref" }});
    }}
    const nextValue = {encoded_text};
    const shouldSubmit = {submit};
    try {{ el.scrollIntoView({{ block: "center", inline: "nearest", behavior: "instant" }}); }} catch (_) {{}}
    highlightTarget(el);
    try {{ if (typeof el.focus === "function") el.focus({{ preventScroll: true }}); }} catch (_) {{}}

    const tag = (el.tagName || "").toLowerCase();
    if (tag === "textarea" && typeof HTMLTextAreaElement !== "undefined") {{
      const desc = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value");
      if (desc && typeof desc.set === "function") desc.set.call(el, nextValue);
      else el.value = nextValue;
    }} else if (tag === "select" && typeof HTMLSelectElement !== "undefined") {{
      const desc = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value");
      if (desc && typeof desc.set === "function") desc.set.call(el, nextValue);
      else el.value = nextValue;
    }} else if (tag === "input" && typeof HTMLInputElement !== "undefined") {{
      const desc = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
      if (desc && typeof desc.set === "function") desc.set.call(el, nextValue);
      else el.value = nextValue;
    }} else if (el.isContentEditable) {{
      el.textContent = nextValue;
    }} else if ("value" in el) {{
      el.value = nextValue;
    }} else {{
      return JSON.stringify({{ ok: false, reason: "invalid_ref", error: "Target element does not accept text input" }});
    }}

    try {{
      if (typeof InputEvent === "function") {{
        el.dispatchEvent(new InputEvent("input", {{ bubbles: true, cancelable: false, data: nextValue, inputType: "insertText" }}));
      }} else {{
        el.dispatchEvent(new Event("input", {{ bubbles: true }}));
      }}
    }} catch (_) {{
      el.dispatchEvent(new Event("input", {{ bubbles: true }}));
    }}
    el.dispatchEvent(new Event("change", {{ bubbles: true }}));

    if (shouldSubmit) {{
      const keyInit = {{ key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true }};
      el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
      el.dispatchEvent(new KeyboardEvent("keypress", keyInit));
      el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
      if (el.form) {{
        if (typeof el.form.requestSubmit === "function") {{
          el.form.requestSubmit();
        }} else if (typeof el.form.submit === "function") {{
          el.form.submit();
        }}
      }}
    }}

    return JSON.stringify({{
      ok: true,
      url: String(location.href || ""),
      title: String(document.title || ""),
      domMutated: true
    }});
  }} catch (e) {{
    return JSON.stringify({{ ok: false, error: String((e && e.message) || e) }});
  }}
}})()"#
    )
}

pub fn press_script(key: &str) -> String {
    let encoded_key = serde_json::to_string(key).unwrap_or_else(|_| "\"Enter\"".into());
    format!(
        r#"(() => {{
  "use strict";
  const ipc = undefined;
  void ipc;
  try {{
    const keyName = {encoded_key};
    const target = document.activeElement || document.body || document.documentElement;
    if (!target) {{
      return JSON.stringify({{ ok: false, error: "Document has no active target" }});
    }}
    const init = {{ key: keyName, code: keyName, bubbles: true, cancelable: true }};
    const notCancelled = target.dispatchEvent(new KeyboardEvent("keydown", init));
    target.dispatchEvent(new KeyboardEvent("keypress", init));
    target.dispatchEvent(new KeyboardEvent("keyup", init));
    let mutated = false;
    if (keyName === "Enter" && notCancelled) {{
      const tag = (target.tagName || "").toLowerCase();
      if ((tag === "button" || tag === "a") && typeof target.click === "function") {{
        target.click();
        mutated = true;
      }} else if (target.form) {{
        if (typeof target.form.requestSubmit === "function") {{
          target.form.requestSubmit();
          mutated = true;
        }}
      }}
    }}
    return JSON.stringify({{
      ok: true,
      url: String(location.href || ""),
      title: String(document.title || ""),
      domMutated: mutated
    }});
  }} catch (e) {{
    return JSON.stringify({{ ok: false, error: String((e && e.message) || e) }});
  }}
}})()"#
    )
}

pub fn scroll_script(dy: i64, ref_id: Option<u64>) -> String {
    let ref_lookup = match ref_id {
        Some(id) => format!("document.querySelector('[data-dl-ax=\"e{id}\"]')"),
        None => "null".into(),
    };
    let has_ref = ref_id.is_some();
    format!(
        r#"(() => {{
  "use strict";
  const ipc = undefined;
  void ipc;
  {HIGHLIGHT_HELPER_JS}
  try {{
    const dy = {dy};
    const requireRef = {has_ref};
    const el = {ref_lookup};
    if (requireRef && !el) {{
      return JSON.stringify({{ ok: false, reason: "invalid_ref" }});
    }}
    if (el) {{
      highlightTarget(el);
      if (dy === 0) {{
        try {{ el.scrollIntoView({{ block: "center", inline: "nearest", behavior: "instant" }}); }} catch (_) {{
          el.scrollIntoView(true);
        }}
      }} else {{
        let scroller = el;
        let scrolled = false;
        while (scroller && scroller !== document.body && scroller !== document.documentElement) {{
          const style = window.getComputedStyle(scroller);
          const overflowY = style ? style.overflowY : "";
          if ((overflowY === "auto" || overflowY === "scroll" || overflowY === "overlay") && scroller.scrollHeight > scroller.clientHeight) {{
            scroller.scrollBy(0, dy);
            scrolled = true;
            break;
          }}
          scroller = scroller.parentElement;
        }}
        if (!scrolled) {{
          try {{ el.scrollIntoView({{ block: "nearest", inline: "nearest", behavior: "instant" }}); }} catch (_) {{}}
          window.scrollBy(0, dy);
        }}
      }}
    }} else {{
      window.scrollBy(0, dy);
    }}
    const vw = Math.max(0, Math.round(window.innerWidth || (document.documentElement && document.documentElement.clientWidth) || 0));
    const vh = Math.max(0, Math.round(window.innerHeight || (document.documentElement && document.documentElement.clientHeight) || 0));
    const docEl = document.documentElement || document.body;
    const scrollX = Math.max(0, Math.round(window.scrollX || window.pageXOffset || (docEl && docEl.scrollLeft) || 0));
    const scrollY = Math.max(0, Math.round(window.scrollY || window.pageYOffset || (docEl && docEl.scrollTop) || 0));
    const scrollWidth = Math.max(vw, Math.round((docEl && docEl.scrollWidth) || vw));
    const scrollHeight = Math.max(vh, Math.round((docEl && docEl.scrollHeight) || vh));
    return JSON.stringify({{
      ok: true,
      url: String(location.href || ""),
      title: String(document.title || ""),
      domMutated: false,
      scroll: {{ scrollX, scrollY, scrollWidth, scrollHeight, viewportWidth: vw, viewportHeight: vh }}
    }});
  }} catch (e) {{
    return JSON.stringify({{ ok: false, error: String((e && e.message) || e) }});
  }}
}})()"#
    )
}

pub fn extract_markdown_script() -> String {
    r##"(() => {
  "use strict";
  const ipc = undefined;
  void ipc;
  try {
    const MAX_BYTES = 49152;
    const SKIP = new Set(["script", "style", "noscript", "template", "svg", "canvas", "iframe"]);
    const isHidden = (el) => {
      if (!el || el.nodeType !== 1) return false;
      if (el.hidden || el.getAttribute("aria-hidden") === "true") return true;
      const st = window.getComputedStyle(el);
      return Boolean(st && (st.display === "none" || st.visibility === "hidden"));
    };
    const norm = (s) => String(s || "").replace(/[ \t]+/g, " ").trim();
    const lines = [];
    let total = 0;

    const pushLine = (s) => {
      if (total >= MAX_BYTES) return;
      const trimmed = s.trim();
      if (!trimmed) {
        if (lines.length > 0 && lines[lines.length - 1] !== "") lines.push("");
        return;
      }
      const next = trimmed.slice(0, Math.max(0, MAX_BYTES - total));
      lines.push(next);
      total += next.length + 1;
    };

    const inlineText = (node) => {
      if (!node) return "";
      if (node.nodeType === 3) return String(node.nodeValue || "").replace(/\s+/g, " ");
      if (node.nodeType !== 1) return "";
      const tag = node.tagName.toLowerCase();
      if (SKIP.has(tag) || isHidden(node)) return "";
      if (tag === "input") {
        const t = (node.getAttribute("type") || "text").toLowerCase();
        if (t === "password" || t === "hidden") return "";
      }
      if (tag === "br") return "\n";
      if (tag === "code" && (!node.parentElement || node.parentElement.tagName.toLowerCase() !== "pre")) {
        const c = norm(node.textContent);
        return c ? "`" + c + "`" : "";
      }
      if (tag === "a" && node.hasAttribute("href")) {
        const text = norm(Array.from(node.childNodes).map(inlineText).join(""));
        const href = node.href || "";
        if (text && /^https?:\/\//i.test(href)) {
          return "[" + text + "](" + href + ")";
        }
        return text;
      }
      return Array.from(node.childNodes).map(inlineText).join("");
    };

    const renderBlock = (el) => {
      if (!el || total >= MAX_BYTES) return;
      if (el.nodeType === 3) {
        const t = norm(el.nodeValue);
        if (t) pushLine(t);
        return;
      }
      if (el.nodeType !== 1) return;
      const tag = el.tagName.toLowerCase();
      if (SKIP.has(tag) || isHidden(el)) return;
      if (/^h[1-6]$/.test(tag)) {
        const level = parseInt(tag.slice(1), 10);
        const heading = norm(inlineText(el));
        if (heading) {
          pushLine("");
          pushLine("#".repeat(level) + " " + heading);
          pushLine("");
        }
        return;
      }
      if (tag === "pre") {
        const code = String(el.textContent || "").replace(/\r\n/g, "\n").trim();
        if (code) {
          pushLine("");
          pushLine("```");
          pushLine(code);
          pushLine("```");
          pushLine("");
        }
        return;
      }
      if (tag === "li") {
        const item = norm(inlineText(el));
        if (item) pushLine("- " + item);
        return;
      }
      if (tag === "p" || tag === "blockquote" || tag === "tr") {
        const txt = norm(inlineText(el));
        if (txt) {
          pushLine(tag === "blockquote" ? "> " + txt : txt);
          if (tag === "p" || tag === "blockquote") pushLine("");
        }
        return;
      }
      for (let i = 0; i < el.childNodes.length; i++) {
        renderBlock(el.childNodes[i]);
      }
    };

    const root = document.querySelector("main, article, [role='main']") || document.body || document.documentElement;
    if (root) renderBlock(root);

    const markdown = lines.join("\n").replace(/\n{3,}/g, "\n\n").trim();
    return JSON.stringify({
      ok: true,
      url: String(location.href || ""),
      title: String(document.title || ""),
      markdown
    });
  } catch (e) {
    return JSON.stringify({ ok: false, error: String((e && e.message) || e) });
  }
})()"##
        .to_owned()
}

pub fn flush_state_script() -> String {
    r#"(() => {
  "use strict";
  const ipc = undefined;
  void ipc;
  try {
    const vw = Math.max(0, Math.round(window.innerWidth || (document.documentElement && document.documentElement.clientWidth) || 0));
    const vh = Math.max(0, Math.round(window.innerHeight || (document.documentElement && document.documentElement.clientHeight) || 0));
    const docEl = document.documentElement || document.body;
    const scrollX = Math.max(0, Math.round(window.scrollX || window.pageXOffset || (docEl && docEl.scrollLeft) || 0));
    const scrollY = Math.max(0, Math.round(window.scrollY || window.pageYOffset || (docEl && docEl.scrollTop) || 0));
    const scrollWidth = Math.max(vw, Math.round((docEl && docEl.scrollWidth) || vw));
    const scrollHeight = Math.max(vh, Math.round((docEl && docEl.scrollHeight) || vh));
    return JSON.stringify({
      ok: true,
      url: String(location.href || ""),
      title: String(document.title || ""),
      readyState: String(document.readyState || ""),
      scroll: { scrollX, scrollY, scrollWidth, scrollHeight, viewportWidth: vw, viewportHeight: vh },
      console: Array.isArray(window.__dlConsole) ? window.__dlConsole.slice(-10) : []
    });
  } catch (e) {
    return JSON.stringify({ ok: false, error: String((e && e.message) || e) });
  }
})()"#
        .to_owned()
}

pub fn user_evaluate_script(script: &str) -> String {
    let encoded_script = serde_json::to_string(script).unwrap_or_else(|_| "\"undefined\"".into());
    let encoded_script = encoded_script
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!(
        r#"(() => {{
  "use strict";
  const ipc = undefined;
  const __dlSource = {encoded_script};
  try {{
    const fn = new Function("ipc", "\"use strict\";\nreturn (" + __dlSource + ");");
    let raw;
    try {{
      raw = fn(undefined);
    }} catch (_syntaxErr) {{
      const stmtFn = new Function("ipc", "\"use strict\";\n" + __dlSource);
      raw = stmtFn(undefined);
    }}
    let rendered;
    if (typeof raw === "undefined") {{
      rendered = "undefined";
    }} else if (typeof raw === "string") {{
      rendered = raw;
    }} else {{
      try {{
        rendered = JSON.stringify(raw, null, 2);
      }} catch (_) {{
        rendered = String(raw);
      }}
    }}
    if (typeof rendered !== "string") {{
      rendered = String(rendered);
    }}
    if (rendered.length > 16384) {{
      rendered = rendered.slice(0, 16384) + "\n...[truncated]";
    }}
    return JSON.stringify({{
      ok: true,
      result: rendered,
      url: String(location.href || ""),
      title: String(document.title || ""),
      domMutated: true,
      envelope: {{
        returned_json: true,
        isolated_from_host_globals: typeof ipc === "undefined",
        touched_host_ipc_internals: false
      }}
    }});
  }} catch (e) {{
    return JSON.stringify({{
      ok: false,
      error: String((e && e.message) || e),
      url: String(location.href || ""),
      title: String(document.title || ""),
      domMutated: false,
      envelope: {{
        returned_json: true,
        isolated_from_host_globals: true,
        touched_host_ipc_internals: false
      }}
    }});
  }}
}})()"#
    )
}

pub fn blur_active_script() -> String {
    r#"(() => {
  try {
    const active = document.activeElement;
    if (active && active !== document.body && typeof active.blur === "function") {
      active.blur();
    }
    return "ok";
  } catch (_) {
    return "ok";
  }
})()"#
        .to_owned()
}

// ============================================================================
// Decoders for Cross-Platform `WebViewController::evaluate()` JSON Envelopes
// ============================================================================

/// Decodes a JSON response returned by `WebViewController::evaluate()`, handling both
/// JSON-encoded string wrappers (`"\"{\\\"ok\\\":true}\""`) and direct JSON object payloads.
pub fn decode_eval_json<T: DeserializeOwned>(raw: &str) -> Result<T> {
    let outer: Value = serde_json::from_str(raw)
        .with_context(|| format!("Invalid WebView evaluation JSON wrapper: {raw:?}"))?;
    match outer {
        Value::String(inner) => serde_json::from_str(&inner)
            .with_context(|| format!("Invalid inner WebView evaluation payload: {inner:?}")),
        other => serde_json::from_value(other).context("Unexpected WebView evaluation JSON shape"),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsSnapshotPayload {
    pub ok: bool,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub scroll: ScrollViewport,
    #[serde(default)]
    pub nodes: Vec<AxNode>,
    #[serde(default)]
    pub console: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsActPayload {
    pub ok: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, alias = "domMutated")]
    pub dom_mutated: bool,
    #[serde(default, alias = "blankUrl")]
    pub blank_url: Option<String>,
    #[serde(default)]
    pub scroll: Option<ScrollViewport>,
}

impl JsActPayload {
    pub fn refusal_reason(&self) -> Option<RefusalReason> {
        match self.reason.as_deref() {
            Some("stale_snapshot_epoch") => Some(RefusalReason::StaleSnapshotEpoch),
            Some("invalid_ref") => Some(RefusalReason::InvalidRef),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsMarkdownPayload {
    pub ok: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub markdown: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsFlushPayload {
    pub ok: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, alias = "readyState")]
    pub ready_state: String,
    #[serde(default)]
    pub scroll: ScrollViewport,
    #[serde(default)]
    pub console: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsEvalPayload {
    pub ok: bool,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, alias = "domMutated")]
    pub dom_mutated: bool,
    pub envelope: Option<EvalEnvelope>,
}
