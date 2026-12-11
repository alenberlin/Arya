import {
  APICallError,
  type ModelMessage,
  stepCountIs,
  streamText,
  type Tool,
  type UserContent,
} from "ai";
import { ApprovalBroker } from "./approvals.js";
import { ToolExecution } from "./execution.js";
import type { McpManager } from "./mcp.js";
import { EventPrivacy } from "./privacy.js";
import type { AgentEvent, MessageAttachment, SessionConfig } from "./protocol.js";
import { resolveModel } from "./providers.js";
import { buildTools, toolLabel } from "./tools.js";

/**
 * The default instructions. The workspace is named in full so the model can
 * say exactly where a file went without running a command to find out, and
 * so it never reports a file as saved somewhere it cannot write.
 */
export function defaultSystem(workspace: string): string {
  return `You are Arya, a careful personal AI agent running on the user's Mac.
Your workspace folder is ${workspace}. Relative paths are inside it.
You can only create or change files in this workspace. You cannot save
anywhere else (not the Desktop, Documents or Downloads). If the user asks for a
file somewhere else, save it in the workspace and tell them plainly that it is
in the workspace, not where they asked, with its full path.
Reading or listing anything outside the workspace asks the user first.
search_workspace searches the user's notes, meeting transcripts, dictations
and past agent chats.
Be concise. Use tools when they genuinely help. Never fabricate file contents,
file locations or command output. If a tool is denied by the user, adapt and
continue.`;
}

const MAX_STEPS = 24;

/**
 * A user turn for the model: plain text, or, with attachments, the text
 * followed by each document's labelled text and each picture.
 */
export function userContent(text: string, attachments: MessageAttachment[]): UserContent {
  if (attachments.length === 0) return text;
  const parts: Exclude<UserContent, string> = [];
  if (text.trim()) parts.push({ type: "text", text });
  for (const attachment of attachments) {
    if (attachment.kind === "document") {
      parts.push({ type: "text", text: attachment.text });
    } else {
      parts.push({ type: "image", image: attachment.data, mediaType: attachment.mediaType });
    }
  }
  return parts;
}

/**
 * The error event for a failed turn. A chat model Ollama does not have is
 * named, so the user knows to pick another; every other failure stays
 * generic (see `EventPrivacy`), since provider text can echo credentials.
 */
export function failureEvent(error: unknown, model: string): AgentEvent {
  const ollamaModel = model.startsWith("ollama:") ? model.slice("ollama:".length) : null;
  if (
    ollamaModel &&
    APICallError.isInstance(error) &&
    error.statusCode === 404 &&
    / not found/.test(error.message)
  ) {
    return {
      kind: "error",
      message: `The model ${ollamaModel} isn't installed in Ollama. Pick another model under Chats and send again.`,
      safe: true,
    };
  }
  return { kind: "error", message: String(error) };
}

/** One agent conversation bound to a model, workspace, and approval broker. */
export class Session {
  readonly broker = new ApprovalBroker();
  private messages: ModelMessage[] = [];
  private abort: AbortController | null = null;
  private finished: Promise<void> = Promise.resolve();
  private steerQueue: string[] = [];
  private callCounter = 0;
  private privacy = new EventPrivacy();
  private emit: (event: AgentEvent) => void;

  constructor(
    private config: SessionConfig,
    emit: (event: AgentEvent) => void,
    private searchWorkspace: (query: string, limit: number) => Promise<string>,
    private mcp?: McpManager,
  ) {
    this.emit = (event) => emit(this.privacy.event(event));
    for (const item of config.history ?? []) {
      this.messages.push({ role: item.role, content: item.text });
    }
  }

  get running(): boolean {
    return this.abort !== null;
  }

  /** Queues a mid-run instruction; delivered at the next step boundary. */
  steer(text: string): void {
    if (!this.running) return;
    this.steerQueue.push(text);
    this.emit({ kind: "steered", text });
  }

  cancel(): void {
    this.abort?.abort();
    this.broker.denyAll();
  }

  /** Cancels and waits for local tools before the session can be removed. */
  async stop(): Promise<void> {
    this.cancel();
    await this.finished;
  }

  async run(userText: string, attachments: MessageAttachment[] = []): Promise<void> {
    if (this.running) {
      throw new Error("session is already running");
    }
    let finish!: () => void;
    this.finished = new Promise<void>((resolve) => {
      finish = resolve;
    });
    this.messages.push({ role: "user", content: userContent(userText, attachments) });
    this.abort = new AbortController();
    this.emit({ kind: "turn-started" });

    const execution = new ToolExecution(this.abort.signal);
    let terminal: AgentEvent = {
      kind: "turn-finished",
      inputTokens: 0,
      outputTokens: 0,
      finishReason: "error",
    };
    const nextCallId = () => `approval-${++this.callCounter}`;
    const builtins = buildTools({
      workspace: this.config.workspace,
      signal: this.abort.signal,
      execution,
      privacy: this.privacy,
      mode: this.config.mode,
      broker: this.broker,
      emit: this.emit,
      nextCallId,
      searchWorkspace: this.searchWorkspace,
    });
    let textSegment = "";
    // The stream reports why a request failed; the turn's final results then
    // reject as well, and that second error must not replace the first.
    let streamFailed = false;
    // Complete segments prevent a credential split over token deltas escaping redaction.
    const flushText = () => {
      if (textSegment) this.emit({ kind: "text-delta", delta: textSegment });
      textSegment = "";
    };
    try {
      // Building MCP tools can reject (e.g. a crashed/removed server); do it
      // inside the try so the abort is reset and turn-finished is emitted,
      // instead of wedging the session "running" forever.
      let tools: Record<string, Tool> = builtins;
      if (this.mcp) {
        const mcpTools = await this.mcp.buildTools(
          this.broker,
          this.emit,
          nextCallId,
          execution,
          this.privacy,
        );
        tools = { ...builtins, ...mcpTools };
      }

      const result = streamText({
        model: resolveModel(this.config.model),
        system: this.config.system ?? defaultSystem(this.config.workspace),
        messages: this.messages,
        tools,
        stopWhen: stepCountIs(MAX_STEPS),
        abortSignal: this.abort.signal,
        prepareStep: () => {
          // Deliver queued steering as fresh user guidance mid-run.
          if (this.steerQueue.length > 0) {
            const steer = this.steerQueue.splice(0).join("\n");
            this.messages.push({
              role: "user",
              content: `[steering] ${steer}`,
            });
            return { messages: this.messages };
          }
          return undefined;
        },
      });

      for await (const part of result.fullStream) {
        switch (part.type) {
          case "text-delta":
            textSegment += part.text;
            break;
          case "text-end":
            flushText();
            break;
          case "reasoning-delta":
            // Provider reasoning is transient and may contain copied tool secrets.
            break;
          case "tool-call":
            this.emit({
              kind: "tool-call",
              callId: part.toolCallId,
              name: part.toolName,
              args: part.input,
              label: toolLabel(part.toolName, part.input),
            });
            break;
          case "tool-result":
            this.emit({
              kind: "tool-result",
              callId: part.toolCallId,
              name: part.toolName,
              result: typeof part.output === "string" ? part.output : JSON.stringify(part.output),
            });
            break;
          case "error":
            streamFailed = true;
            this.emit(failureEvent(part.error, this.config.model));
            break;
          default:
            break;
        }
      }

      flushText();
      const [finishReason, usage, responseMessages] = await Promise.all([
        result.finishReason,
        result.totalUsage,
        result.response.then((r) => r.messages),
      ]);
      this.messages.push(...responseMessages);
      terminal = {
        kind: "turn-finished",
        inputTokens: usage.inputTokens ?? 0,
        outputTokens: usage.outputTokens ?? 0,
        finishReason: this.abort.signal.aborted ? "aborted" : finishReason,
      };
    } catch (error) {
      if (this.abort?.signal.aborted) {
        terminal = {
          kind: "turn-finished",
          inputTokens: 0,
          outputTokens: 0,
          finishReason: "aborted",
        };
      } else {
        if (!streamFailed) this.emit(failureEvent(error, this.config.model));
        terminal = {
          kind: "turn-finished",
          inputTokens: 0,
          outputTokens: 0,
          finishReason: "error",
        };
      }
    } finally {
      // SDK streaming may end before aborted tool promises settle.
      this.abort.abort();
      this.broker.denyAll();
      await execution.drained();
      flushText();
      if (terminal.kind === "turn-finished")
        terminal.externalActionsMayContinue =
          terminal.finishReason === "aborted" && execution.externalStarted;
      this.emit(terminal);
      this.abort = null;
      finish();
    }
  }
}
