//! DL.Runtime.Fork: a branch copies transcript data, never execution state.

use crate::kernel::{Actor, Body, Kernel, Request};
use serde::{Deserialize, Serialize};

/// Disjoint transcript key partitioning inherited turns from local root keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "space", content = "key")]
pub enum TurnKey {
    Inherited(u64),
    Local(u64),
}

/// A visible message in a conversation. Owner ordinals start at the root input;
/// Agent ordinals start at the first reply. Both are zero-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "role")]
pub enum ForkPoint {
    Owner { key: TurnKey, ordinal: usize },
    Agent { key: TurnKey, ordinal: usize },
}

impl ForkPoint {
    pub const fn key(self) -> TurnKey {
        match self {
            Self::Owner { key, .. } | Self::Agent { key, .. } => key,
        }
    }
}

/// An inherited turn is not a live request. Installed inherited turns are
/// densely reindexed `0..M-1` and can themselves be forked again across hops.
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

pub(crate) fn reindex(mut turns: Vec<InheritedTurn>) -> Vec<InheritedTurn> {
    for (idx, turn) in turns.iter_mut().enumerate() {
        turn.key = idx as u64;
    }
    turns
}

/// `Fork.inheritedBody`: locate a displayed body inside `inherited` turns.
pub(crate) fn inherited_body(inherited: &[InheritedTurn], point: ForkPoint) -> Option<&Body> {
    match point {
        ForkPoint::Owner {
            key: TurnKey::Inherited(k),
            ordinal,
        } => {
            let turn = inherited.iter().find(|t| t.key == k)?;
            if ordinal == 0 {
                Some(&turn.input)
            } else {
                turn.followups.get(ordinal - 1)
            }
        }
        ForkPoint::Agent {
            key: TurnKey::Inherited(k),
            ordinal,
        } => {
            let turn = inherited.iter().find(|t| t.key == k)?;
            turn.answers.get(ordinal)
        }
        ForkPoint::Owner {
            key: TurnKey::Local(_),
            ..
        }
        | ForkPoint::Agent {
            key: TurnKey::Local(_),
            ..
        } => None,
    }
}

/// `Fork.transcript`, `Fork.through`, and `Fork.reindex` fused with the ordered
/// root index (`Fork.boundedRead`).
pub(crate) fn through(
    k: &Kernel,
    source: Actor,
    mut inherited: Vec<InheritedTurn>,
    point: ForkPoint,
) -> Option<Vec<InheritedTurn>> {
    match point.key() {
        TurnKey::Inherited(target_key) => {
            let pos = inherited.iter().position(|t| t.key == target_key)?;
            inherited.truncate(pos + 1);
            let last = inherited.last_mut()?;
            if !last.cut(point) {
                return None;
            }
            Some(reindex(inherited))
        }
        TurnKey::Local(target_key) => {
            let mut found_local = false;
            for (r, job) in k
                .jobs
                .range(Request::root(source, 0)..=Request::root(source, target_key))
            {
                if !r.children.is_empty() || k.superseded(r) {
                    continue;
                }
                let is_target = r.key == target_key;
                let mut turn = InheritedTurn {
                    key: r.key,
                    input: k.effective(r, 0, &job.body).into_owned(),
                    followups: k
                        .inputs(r, job)
                        .skip(1)
                        .map(std::borrow::Cow::into_owned)
                        .collect(),
                    answers: job.answers.clone(),
                };
                if is_target {
                    if !turn.cut(point) {
                        return None;
                    }
                    found_local = true;
                }
                inherited.push(turn);
            }
            if !found_local {
                return None;
            }
            Some(reindex(inherited))
        }
    }
}
