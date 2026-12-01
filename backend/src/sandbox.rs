//! Backend process boundary, translated from `DL.Sandbox.verified`.
//! Callers provide authority; this module does not approve or dispatch calls.

pub use daat_locus_sandbox::{Access, Child, Exit, Grant, Invocation, Output, Policy};

pub fn spawn(policy: &Policy, invocation: Invocation) -> std::io::Result<Child> {
    Child::spawn(policy, invocation)
}
