import { memo, useMemo } from "react";
import type { AgentMessage, ToolInfo } from "../lib/agent";
import { type AttachmentSummary, SentAttachments } from "../ui/attachments";
import { AgentIcon, CheckIcon } from "../ui/icons";

interface MessageViewProps {
  message: AgentMessage;
  branchable: boolean;
  onBranch: (messageId: string) => void;
}

/** The sidecar and shell replace full arguments and output with these, so
 * they never reach the screen or history. */
const PRIVACY_PLACEHOLDER = /^\[(arguments|output) omitted from history\]$/;

/** The short text beside a tool's name: its label, or for older history its
 * result or arguments, unless those were withheld. */
export function toolSummary(tool: ToolInfo): string {
  if (tool.label) return tool.label;
  if (tool.result && !PRIVACY_PLACEHOLDER.test(tool.result)) {
    return tool.result.replace(/\s+/g, " ").slice(0, 80);
  }
  if (typeof tool.args === "string" && PRIVACY_PLACEHOLDER.test(tool.args)) return "";
  const args = JSON.stringify(tool.args ?? {});
  return args === "{}" ? "" : args.slice(0, 80);
}

/**
 * A single settled message. Memoized so streaming token deltas (which only
 * change the separate live block) never re-render the whole history.
 * contentJson is parsed once here, not on every parent render.
 */
export const MessageView = memo(function MessageView({
  message,
  branchable,
  onBranch,
}: MessageViewProps) {
  const content = useMemo<{
    text?: string;
    reasoning?: string | null;
    tools?: ToolInfo[];
    finishReason?: string;
    attachments?: AttachmentSummary[];
  }>(() => {
    try {
      return JSON.parse(message.contentJson);
    } catch {
      return { text: message.contentJson };
    }
  }, [message.contentJson]);

  if (message.role === "user") {
    return (
      <div style={{ marginBottom: 22 }}>
        <div className="msg-user">
          <SentAttachments attachments={content.attachments ?? []} />
          {content.text}
        </div>
      </div>
    );
  }

  return (
    <div className="msg-assistant" style={{ marginBottom: 22 }}>
      <div className="agent-avatar">
        <AgentIcon />
      </div>
      <div style={{ flex: 1, minWidth: 0 }}>
        {content.finishReason && content.finishReason !== "stop" ? (
          <div className="muted" role="status">
            {content.finishReason === "aborted"
              ? "Cancelled"
              : content.finishReason === "interrupted"
                ? "Recovered after interruption"
                : `Incomplete: ${content.finishReason}`}
          </div>
        ) : null}
        {content.reasoning ? (
          <details className="reason">
            <summary>Reasoning</summary>
            <div className="reason-body" style={{ whiteSpace: "pre-wrap" }}>
              {content.reasoning}
            </div>
          </details>
        ) : null}
        {(content.tools ?? []).length > 0 ? (
          <div className="stack" style={{ gap: 8, marginBottom: 14 }}>
            {(content.tools ?? []).map((tool) => (
              <div key={tool.callId} className="tool-chip">
                <CheckIcon className="tool-check" />
                <span className="tool-name">{tool.name}</span>
                <span className="tool-args">{toolSummary(tool)}</span>
              </div>
            ))}
          </div>
        ) : null}
        {content.text ? (
          <div style={{ whiteSpace: "pre-wrap", fontSize: 14, lineHeight: 1.65 }}>
            {content.text}
          </div>
        ) : null}
        {branchable ? (
          <button
            type="button"
            className="btn-ghost btn-sm"
            style={{ marginTop: 6, color: "var(--text-muted)" }}
            onClick={() => onBranch(message.id)}
          >
            Branch here
          </button>
        ) : null}
      </div>
    </div>
  );
});
