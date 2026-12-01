# Native rendering checks

See [verification commands](README.md#verification). These checks cover the
crate's own filtering, projection, layout and integration; they do not rerun
upstream parsers' conformance suites.

| Area | What the check observes |
| --- | --- |
| `tests/html_policy.rs` and the AST unit test | No raw HTML events or native HTML nodes; literal code, inline content, and the original source survive. |
| `tests/headings.rs` | Native heading roles and levels; a link stays actionable inside its heading; raw HTML doesn't add a heading. |
| `checks/render.py` | 640px and 345px layout and pixels for lists, block quotes, code, emphasis, breaks, rules, linked images, bidi text, scripts and math fallback. Separate scroll checks exercise headings and footnotes. |
| `examples/markdown_email.rs` | Opt-in email autolinks deliver only the recipient via keyboard and pointer activation. |
| `tests/latex.rs` | Project paths are checked before compilation. A staged chapter flows through the linked Tectonic engine and Hayro to a visible, labeled Tessera page. |
| `dl-app/src/conversation.rs` | The production agent-message component renders a fixture reply as native Markdown without HTML. |
