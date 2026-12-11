import { invoke } from "@tauri-apps/api/core";
import type { ChatAttachment } from "./bindings";
import { commands, run } from "./ipc";

export interface AgentSession {
  id: string;
  title: string;
  model: string;
  mode: string;
  createdAt: string;
  updatedAt: string;
}

export interface AgentMessage {
  id: string;
  role: "user" | "assistant";
  contentJson: string;
  createdAt: string;
}

export interface ToolInfo {
  callId: string;
  name: string;
  args: unknown;
  result?: string;
  /** What the call works on (a path, search words, a command line), already
   * redacted by the sidecar; absent for MCP tools and older history. */
  label?: string;
}

export type AgentEvent =
  | { kind: "persistence-failed"; message: string; text: string; finished: boolean }
  | { kind: "turn-started" }
  | { kind: "text-delta"; delta: string }
  | { kind: "reasoning-delta"; delta: string }
  | { kind: "tool-call"; callId: string; name: string; args: unknown; label?: string }
  | {
      kind: "tool-approval-required";
      callId: string;
      name: string;
      args: unknown;
      description: string;
    }
  | { kind: "tool-result"; callId: string; name: string; result: string }
  | {
      kind: "turn-finished";
      inputTokens: number;
      outputTokens: number;
      finishReason: string;
      externalActionsMayContinue?: boolean;
    }
  | { kind: "steered"; text: string }
  | { kind: "error"; message: string };

export const agentListModels = () => run<string[]>(commands.agentListModels());
export const agentCreateSession = (model: string, mode?: string) =>
  invoke<AgentSession>("agent_create_session", { model, mode: mode ?? null });
export const agentListSessions = () => invoke<AgentSession[]>("agent_list_sessions");
export const agentGetMessages = (sessionId: string) =>
  invoke<AgentMessage[]>("agent_get_messages", { sessionId });
/** Sends a message, with any files attached to it, to an agent session. */
/**
 * Sends a message to a chat. `model`, when given, first moves the chat to that
 * model (used when the chat's own model is no longer available).
 */
export const agentSend = (
  sessionId: string,
  text: string,
  attachments?: ChatAttachment[],
  model?: string,
) =>
  invoke<void>("agent_send", {
    sessionId,
    text,
    attachments: attachments?.length ? attachments : null,
    ...(model ? { model } : {}),
  });
export const agentSteer = (sessionId: string, text: string) =>
  invoke<void>("agent_steer", { sessionId, text });
export const agentCancel = (sessionId: string) => invoke<void>("agent_cancel", { sessionId });
export const agentResolveApproval = (sessionId: string, callId: string, decision: string) =>
  invoke<void>("agent_resolve_approval", { sessionId, callId, decision });
export const agentDeleteSession = (sessionId: string) =>
  invoke<void>("agent_delete_session", { sessionId });
/** Converts an agent chat into a note (markdown transcript); returns the note id. */
export const convertSessionToNote = (sessionId: string) =>
  invoke<string>("convert_session_to_note", { sessionId });

/** Provider family for the picker; an Ollama endpoint can be local or remote. */
export function modelPrivacy(model: string): "local" | "cloud" {
  return model.startsWith("ollama:") ? "local" : "cloud";
}
