import DL.AgentNativeTimer
import DL.AgentTrace
import DL.StreamPreview
import DL.AgentDeployment
import DL.AgentDeviceDaemon
import DL.AgentPump
import DL.AgentIdle
import DL.AgentIdleDispatch
import DL.AgentWatchdogRecovery
import DL.AgentTeam
import DL.AgentTeamDevice
import DL.AgentNativeNote
import DL.AgentNativePermission
import DL.AgentNativeRead
import DL.AgentNativeTerminal
import DL.AgentNativeDelegate
import DL.AgentNativeParallel
import DL.AgentRouterNative
import DL.AgentDispatchRoute
import DL.AgentRouterRead
import DL.AgentReadOutbox
import DL.AgentAssessment
import DL.AgentMailbox
import DL.AgentDispatchOutbox
import DL.AgentNoticeOutbox
import DL.AgentEmailNotice
import DL.AgentPullComment
import DL.AgentGithubRead
import DL.AgentGithubWrite
import DL.AgentPermission
import DL.AgentAutoReview
import DL.AgentWorkerDeletion
import DL.AgentTimer
import DL.AgentGroupChat
import DL.AgentInboundMail
import DL.AgentCalendar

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
  streamPreview : StreamPreview.Contract
  trace : AgentTrace.Contract
  nativeTimer : AgentNativeTimer.Contract
  team : AgentTeam.Contract
  teamDevice : AgentTeamDevice.Contract
  nativeNote : AgentNativeNote.Contract
  nativePermission : AgentNativePermission.Contract
  nativeRead : AgentNativeRead.Contract
  nativeTerminal : AgentNativeTerminal.Contract
  nativeDelegate : AgentNativeDelegate.Contract
  nativeParallel : AgentNativeParallel.Contract
  routerNative : AgentRouterNative.Contract
  dispatchRoute : AgentDispatchRoute.Contract
  routerRead : AgentRouterRead.Contract
  timer : AgentTimer.Contract
  groupChat : AgentGroupChat.Contract
  inboundMail : AgentInboundMail.Contract
  calendar : AgentCalendar.Contract
  pump : AgentPump.Contract
  idle : AgentIdle.Contract
  idleDispatch : AgentIdleDispatch.Contract
  readOutbox : AgentReadOutbox.Contract
  assessment : AgentAssessment.Contract
  mailbox : AgentMailbox.Contract
  dispatchOutbox : AgentDispatchOutbox.Contract
  noticeOutbox : AgentNoticeOutbox.Contract
  emailNotice : AgentEmailNotice.Contract
  pullComment : AgentPullComment.Contract
  permission : AgentPermission.Contract
  autoReview : AgentAutoReview.Contract
  workerDeletion : AgentWorkerDeletion.Contract
  tools : AgentTool.Contract
  mcp : AgentMcp.Contract
  mcpStdioHost : AgentMcp.StdioHost.Contract
  mcpStreamableHttp : AgentMcp.StreamableHttp.Contract
  mcpWorkerNative : AgentMcp.WorkerNative.Contract
  github : AgentGithub.Contract
  githubIngress : AgentGithub.NativeIngress.Contract
  githubRead : AgentGithubRead.Contract
  githubWrite : AgentGithubWrite.Contract
  deployment : AgentDeployment.Contract
  workspaceHandoff : AgentDeployment.WorkspaceHandoff.Contract
  remoteAuthority : AgentDeployment.RemoteAuthority.Contract
  deviceDaemon : AgentDeviceDaemon.Contract
  deviceScheduling : AgentDeviceDaemon.Scheduling.Contract
  watchdog : AgentWatchdog.Contract
  watchdogProduction : AgentWatchdog.Production.Contract
  watchdogRecovery : AgentWatchdog.Recovery.Contract
  portableExecution : AgentDeployment.PortableExecution.Contract
  terminal : ∀ port, Sandbox.FeatureSpec port → CommandRuntime.FeatureSpec → Terminal.FeatureSpec port

end DL.SuperAgent
