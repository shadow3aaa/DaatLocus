# Sandbox translation boundary

Source: [`DL/Sandbox.lean`](../../backend/lean/DL/Sandbox.lean), SHA-256
`77f55db169ab278b6341450478881c3f3e1733dd51a813f5e7813b2988179b6f`.
`DL.Runtime.verified` includes `DL.Sandbox.verified`.

| Lean definitions | Rust translation |
| --- | --- |
| `covers`, `permits`, `effective`, `excludes`, `compile` | `src/lib.rs`: object coverage, typed policy and plan compilation |
| `engineFor`, `rules`, `Open` | `src/native.rs`, `namespace.rs`, `psec.rs`, `seatbelt.rs`: native dispatch, mount or profile construction; no fallback |
| `effect`, `advance`, `takePipe` | `src/lib.rs`: `Child` and its status, cancellation and stream ownership; `src/native.rs` and `psec.rs`: native handles |
| `FeatureSpec` | `backend/src/sandbox.rs`: backend-facing entry point |

This is a fresh translation, not a compatibility layer for the previous sandbox.
Callers supply absolute local paths to existing files or directories and explicit
grants for the executable, working directory and dependencies. An exclusion
overlapping any grant is refused, as are overlapping grants. No shared temporary
directory or full-disk grant is implicitly added. There is no approval workflow.

`PlatformAssumptions` concerns direct filesystem effects. The runtime test
observes actual output and host file contents from an invocation and its child:
leaking the outside fixture, or writing in the read-only case, refutes the
assumptions. A writable control prevents a broken workload from passing merely
by doing nothing. This does not prove OS or SDK behavior, filesystem identity
across aliases, complete process-tree termination, or network/IPC isolation.
The caller must supply trusted, stable, audited host bindings.
