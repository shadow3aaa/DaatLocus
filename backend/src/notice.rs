//! DL.AgentNoticeOutbox: durable in-conversation delivery.
use crate::{Actor, agent_routing::NoticePermit, store::Store};
use anyhow::Result;

#[derive(Default)]
pub(crate) struct NoticeRunner {
    after: Option<Actor>,
    local: Option<NoticePermit>,
}

impl NoticeRunner {
    pub(crate) fn needs_pump(&self, s: &Store) -> bool {
        self.local.is_some() || s.next_notice(None).is_ok_and(|action| action.is_some())
    }

    pub(crate) fn pump(&mut self, s: &mut Store) -> Result<()> {
        if self.local.is_none() {
            let key = match s.next_notice(self.after)? {
                None if self.after.is_some() => s.next_notice(None)?,
                key => key,
            };
            let Some(key) = key else {
                return Ok(());
            };
            let generation = s.generation;
            self.local = s
                .agent_router(key.core)
                .claim_conversation_notice(key, generation)?;
            if self.local.is_some() {
                self.after = Some(key.core);
            }
        }
        if let Some(permit) = &self.local {
            s.deliver_conversation_notice(permit)?;
            self.local = None;
        }
        Ok(())
    }
}
