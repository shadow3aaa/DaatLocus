import DL.AgentDeployment

namespace DL.SuperAgent

/-- Feature-to-contract map:
    F01 Router decisions and tool visibility; F02 Worker reporting; F03 teams;
    F04 linked reads; F05 Threads and revision conflicts; F06 schema and
    Provider binding; F07 issue and receipt; F08 MCP; F09 stop and async receipt;
    F10 Trigger identity; F11 Gate; F12 Assessment; F13 direct mailbox delivery;
    F14 GitHub; F15 speculative effects; F16 batches; F17 preemption and stop;
    F18 notifications; F19 persistent scoped grants; F20 explicit review;
    F21 recovery and device placement; F22 fenced handoff; F23 Watchdog.
    This is a backend specification, not evidence that a Rust port or an
    external provider has been connected. -/
structure Contract : Prop where
  routing : AgentRouting.Contract
  tools : AgentTool.Contract
  mcp : AgentMcp.Contract
  github : AgentGithub.Contract
  deployment : AgentDeployment.Contract
  watchdog : AgentWatchdog.Contract
  terminal : ∀ port, Sandbox.FeatureSpec port → CommandRuntime.FeatureSpec → Terminal.FeatureSpec port

end DL.SuperAgent
