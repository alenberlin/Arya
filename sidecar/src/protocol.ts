/**
 * Shell <-> sidecar protocol: JSON-RPC 2.0, newline-delimited over stdio.
 *
 * Shell -> sidecar requests:
 *   session.start   { sessionId, model, mode, workspace, system? }
 *   session.message { sessionId, text, attachments? }
 *   session.steer   { sessionId, text }
 *   session.cancel  { sessionId }
 *   approval.resolve{ sessionId, callId, decision: "once"|"session"|"deny" }
 *   models.list     {}
 *   runtime.ping    {}
 *
 * Sidecar -> shell notifications (method "event"):
 *   { sessionId, event: AgentEvent }
 */

export interface RpcRequest {
  jsonrpc: "2.0";
  id?: number | string;
  method: string;
  params?: Record<string, unknown>;
}

/** Reverse call: sidecar -> shell request for workspace context. */
export interface ContextSearchRequest {
  jsonrpc: "2.0";
  id: number;
  method: "context.search";
  params: { query: string; limit: number };
}

export interface RpcResponse {
  jsonrpc: "2.0";
  id: number | string;
  result?: unknown;
  error?: { code: number; message: string };
}

export type ApprovalDecision = "once" | "session" | "deny";

export type AgentEvent =
  | { kind: "command-process"; pid: number; active: boolean }
  | { kind: "turn-started" }
  | { kind: "text-delta"; delta: string }
  | { kind: "reasoning-delta"; delta: string }
  | {
      kind: "tool-call";
      callId: string;
      name: string;
      args: unknown;
      /** What the call works on, for display; see `toolLabel`. */
      label?: string;
    }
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
  | {
      kind: "error";
      message: string;
      /** The message names only a known cause and the user's own settings, so
       * it may be shown as is; any other error text is replaced. */
      safe?: boolean;
    };

export interface SessionConfig {
  sessionId: string;
  /** Provider-qualified model id, e.g. "anthropic:claude-sonnet-5". */
  model: string;
  mode: "sandboxed";
  workspace: string;
  system?: string;
  /** Restore point: prior conversation as (role, text) pairs. */
  history?: Array<{ role: "user" | "assistant"; text: string }>;
}

/** Most attachments one message may carry; the shell enforces the same. */
export const MAX_ATTACHMENTS = 6;
/** Longest base64 image accepted (the shell caps images at 12 MiB). */
const MAX_IMAGE_BASE64 = 17 * 1024 * 1024;
/** Longest document text accepted (the shell sends at most 40,000 characters plus a label). */
const MAX_DOCUMENT_TEXT = 41_000;

/**
 * A file attached to a user message, already checked and read by the shell:
 * a picture for the model to look at, or a document's labelled text.
 */
export type MessageAttachment =
  | { kind: "image"; name: string; mediaType: "image/png" | "image/jpeg"; data: string }
  | { kind: "document"; name: string; text: string };

/**
 * Reads `session.message`'s attachments. The shell already validated them;
 * this re-checks the shape so a malformed request fails loudly instead of
 * reaching the model.
 *
 * @throws Error when the value is not a list of well-formed attachments.
 */
export function parseAttachments(raw: unknown): MessageAttachment[] {
  if (raw === undefined || raw === null) return [];
  if (!Array.isArray(raw) || raw.length > MAX_ATTACHMENTS) {
    throw new Error("attachments must be a list of at most 6 files");
  }
  return raw.map((item: unknown) => {
    const a = (item ?? {}) as Record<string, unknown>;
    const name = typeof a.name === "string" ? a.name : "";
    if (!name) throw new Error("an attachment has no name");
    if (a.kind === "image") {
      if (a.mediaType !== "image/png" && a.mediaType !== "image/jpeg") {
        throw new Error(`${name}: unsupported picture type`);
      }
      if (typeof a.data !== "string" || !a.data || a.data.length > MAX_IMAGE_BASE64) {
        throw new Error(`${name}: picture data missing or too large`);
      }
      return { kind: "image", name, mediaType: a.mediaType, data: a.data };
    }
    if (a.kind === "document") {
      if (typeof a.text !== "string" || !a.text || a.text.length > MAX_DOCUMENT_TEXT) {
        throw new Error(`${name}: document text missing or too long`);
      }
      return { kind: "document", name, text: a.text };
    }
    throw new Error(`${name}: unknown attachment kind`);
  });
}
