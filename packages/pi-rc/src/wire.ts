// Wire types generated from crates/protocol (do not edit those files; run
// `cargo test -p pi-protocol` to regenerate), plus small helpers.

export type { AppRequest } from "./protocol/AppRequest.ts";
export type { AppResult } from "./protocol/AppResult.ts";
export type { BaseChoice } from "./protocol/BaseChoice.ts";
export type { CloseAction } from "./protocol/CloseAction.ts";
export type { CommandInfo } from "./protocol/CommandInfo.ts";
export type { Event } from "./protocol/Event.ts";
export type { EventKind } from "./protocol/EventKind.ts";
export type { Frame } from "./protocol/Frame.ts";
export type { HostStatus } from "./protocol/HostStatus.ts";
export type { HostUpdate } from "./protocol/HostUpdate.ts";
export type { KeyEnvelope } from "./protocol/KeyEnvelope.ts";
export type { PairRequest } from "./protocol/PairRequest.ts";
export type { Payload } from "./protocol/Payload.ts";
export type { ProjectInfo } from "./protocol/ProjectInfo.ts";
export type { SessionRole } from "./protocol/SessionRole.ts";
export type { SessionState } from "./protocol/SessionState.ts";
export type { SessionSummary } from "./protocol/SessionSummary.ts";
export type { SupervisorRecord } from "./protocol/SupervisorRecord.ts";

import type { EventKind } from "./protocol/EventKind.ts";
import type { Payload } from "./protocol/Payload.ts";

/** Must match `PROTOCOL_VERSION` in crates/protocol. */
export const PROTOCOL_VERSION = 2;

export function plain(data: unknown): Payload {
  return { alg: "plain", data: data as Payload["data"] };
}

/** Coarse kind of a pi RPC record or supervisor record, visible to the relay. */
export function kindOf(record: { type?: unknown }): EventKind {
  switch (record.type) {
    case "message_update":
      return "delta";
    case "message_start":
    case "message_end":
      return "message";
    case "tool_execution_start":
    case "tool_execution_update":
    case "tool_execution_end":
      return "tool";
    case "agent_settled":
      return "settled";
    case "extension_ui_request":
      return "ui";
    case "rc_session_state":
      return "state";
    default:
      return "other";
  }
}
