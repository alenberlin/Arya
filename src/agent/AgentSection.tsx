import { useEffect, useState } from "react";
import { AgentIcon, McpIcon, RoutinesIcon, ShieldIcon } from "../ui/icons";
import { useTabList } from "../ui/useTabList";
import { AgentPanel } from "./AgentPanel";
import { ApprovalTray } from "./ApprovalTray";
import { McpPanel } from "./McpPanel";
import { RoutinesPanel } from "./RoutinesPanel";
import { SecurityPanel } from "./SecurityPanel";

type AgentView = "chat" | "routines" | "mcp" | "security";

const VIEWS: {
  id: AgentView;
  label: string;
  icon: (p: { className?: string }) => React.JSX.Element;
}[] = [
  { id: "chat", label: "Chat", icon: AgentIcon },
  { id: "routines", label: "Routines", icon: RoutinesIcon },
  { id: "mcp", label: "MCP servers", icon: McpIcon },
  { id: "security", label: "Security", icon: ShieldIcon },
];
const VIEW_IDS = VIEWS.map((v) => v.id);

/**
 * The Agent hub: chat, scheduled routines, MCP servers, and the security
 * posture live here as sub-views rather than as separate sidebar pillars, so
 * the sidebar leads with the core surfaces (Notes, Dictation, …) and everything
 * agent-related is one click deep under a single "Agent" pillar (D5).
 */
export function AgentSection({
  openSessionId,
  onOpenConsumed,
  newChatRequested = false,
  onNewChatConsumed,
}: {
  /** A chat to open, from a Search or Galaxy result; cleared via `onOpenConsumed`. */
  openSessionId?: string | null;
  onOpenConsumed?: () => void;
  /** Start a new chat (the tray's "New agent session"); cleared via `onNewChatConsumed`. */
  newChatRequested?: boolean;
  onNewChatConsumed?: () => void;
} = {}) {
  const [view, setView] = useState<AgentView>("chat");
  const tabs = useTabList(VIEW_IDS, view, setView);

  // A chat result must land in the chat view whichever sub-view was open.
  useEffect(() => {
    if (openSessionId || newChatRequested) setView("chat");
  }, [openSessionId, newChatRequested]);

  return (
    <div className="agent-section">
      <div className="tabstrip agent-tabs" role="tablist" aria-label="agent sections">
        {VIEWS.map(({ id, label, icon: Icon }) => (
          <button
            key={id}
            type="button"
            className="tab"
            {...tabs.tabProps(id)}
            onClick={() => setView(id)}
          >
            <Icon />
            {label}
          </button>
        ))}
      </div>
      <ApprovalTray />
      <div className="agent-section-body" {...tabs.panelProps}>
        {view === "chat" ? (
          <AgentPanel
            openSessionId={openSessionId}
            onOpenConsumed={onOpenConsumed}
            newChatRequested={newChatRequested}
            onNewChatConsumed={onNewChatConsumed}
          />
        ) : null}
        {view === "routines" ? <RoutinesPanel /> : null}
        {view === "mcp" ? <McpPanel /> : null}
        {view === "security" ? <SecurityPanel /> : null}
      </div>
    </div>
  );
}
