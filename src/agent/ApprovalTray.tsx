import { useState } from "react";
import { FileWriteIcon } from "../ui/icons";
import { useAgentActivity } from "./AgentActivity";

/**
 * Every pending tool approval, for any session (an open chat or a background
 * routine). Rendered above the Agent sub-views so a request stays answerable
 * whichever view is open and whether or not a chat is selected.
 */
export function ApprovalTray() {
  const { approvals, decide } = useAgentActivity();
  const [error, setError] = useState<string | null>(null);

  if (approvals.length === 0 && !error) return null;

  const onDecide = (callId: string, decision: string) => {
    setError(null);
    void decide(callId, decision).catch((e) => setError(String(e)));
  };

  return (
    <div className="approval-tray">
      {error ? (
        <div className="banner banner-danger" role="alert">
          <div className="spread hstack">
            <span>{error}</span>
            <button type="button" className="btn-sm" onClick={() => setError(null)}>
              Dismiss
            </button>
          </div>
        </div>
      ) : null}
      {approvals.map((approval) => (
        <div
          key={approval.callId}
          role="alertdialog"
          className="approval-card"
          aria-label={`approve ${approval.name}`}
        >
          <div className="approval-head">
            <span className="approval-icon">
              <FileWriteIcon />
            </span>
            <div style={{ flex: 1, minWidth: 0 }}>
              <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 3 }}>
                Allow Arya to run {approval.name}?
              </div>
              <div style={{ fontSize: 12.5, color: "var(--text-secondary)", lineHeight: 1.5 }}>
                {approval.description}
              </div>
            </div>
          </div>
          <div className="approval-actions">
            <button
              type="button"
              className="btn-primary"
              onClick={() => onDecide(approval.callId, "once")}
            >
              Allow once
            </button>
            <button type="button" onClick={() => onDecide(approval.callId, "session")}>
              Allow for session
            </button>
            <button
              type="button"
              className="deny"
              onClick={() => onDecide(approval.callId, "deny")}
            >
              Deny
            </button>
          </div>
        </div>
      ))}
    </div>
  );
}
