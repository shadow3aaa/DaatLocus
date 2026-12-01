//! DL.Runtime.Fork: a branch copies transcript data, never execution state.

use crate::kernel::{Actor, Body, Kernel, Request};
use serde::{Deserialize, Serialize};

/// A visible message in a conversation. Owner ordinals start at the root input;
/// Agent ordinals start at the first reply. Both are zero-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForkPoint {
    Owner { key: u64, ordinal: usize },
    Agent { key: u64, ordinal: usize },
}

impl ForkPoint {
    pub(crate) fn key(self) -> u64 {
        match self {
            Self::Owner { key, .. } | Self::Agent { key, .. } => key,
        }
    }
}

/// An inherited turn is not a live request. Its key still identifies its messages
/// within this transcript and can be used to fork again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritedTurn {
    pub key: u64,
    pub input: Body,
    pub followups: Vec<Body>,
    pub answers: Vec<Body>,
}

impl InheritedTurn {
    fn cut(&mut self, point: ForkPoint) -> bool {
        match point {
            ForkPoint::Owner { ordinal, .. } if ordinal <= self.followups.len() => {
                self.followups.truncate(ordinal);
                self.answers.clear();
            }
            ForkPoint::Agent { ordinal, .. } if ordinal < self.answers.len() => {
                self.answers.truncate(ordinal + 1);
            }
            _ => return false,
        }
        true
    }
}

/// `Fork.transcript` and `Fork.through` fused with the ordered root index.
/// The inherited slice already ends at or before the requested root key.
pub(crate) fn through(
    k: &Kernel,
    source: Actor,
    mut inherited: Vec<InheritedTurn>,
    point: ForkPoint,
) -> Option<Vec<InheritedTurn>> {
    let key = point.key();
    if !inherited.last().is_some_and(|t| t.key == key) {
        for (r, job) in k
            .jobs
            .range(Request::root(source, 0)..=Request::root(source, key))
        {
            if !r.children.is_empty() || k.superseded(r) {
                continue;
            }
            inherited.push(InheritedTurn {
                key: r.key,
                input: k.effective(r, 0, &job.body).into_owned(),
                followups: k
                    .inputs(r, job)
                    .skip(1)
                    .map(std::borrow::Cow::into_owned)
                    .collect(),
                answers: job.answers.clone(),
            });
        }
    }
    let last = inherited.last_mut().filter(|t| t.key == key)?;
    last.cut(point).then_some(inherited)
}
