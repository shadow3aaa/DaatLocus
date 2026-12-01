# DL backend

`dl-backend` is the Rust translation boundary for the Lean backend contract.
The Lean project is in `backend/lean/`. Run `lake build` there, then run
`cargo test --locked -p dl-backend` from the workspace root.

The crate owns persistence, event application, Actor scheduling, recovery,
Provider configuration and model transport. It does not own page layout,
focus, animation, Fluent catalogs, or other frontend semantics.

Sessions are Core-Actor-backed records with a title, optional project, and
active/archived state. Project/session metadata changes are append-only events;
new-session, rename, move, archive, restore, project-create, and project-rename
commands dispatch their corresponding Lean events individually. Archived
sessions remain runnable and can be restored.
