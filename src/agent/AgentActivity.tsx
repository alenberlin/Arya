import { listen } from "@tauri-apps/api/event";
import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { type AgentEvent, agentResolveApproval } from "../lib/agent";
import type { PendingApproval } from "./types";

/** Receives every `agent:event`, for any session. */
export type AgentEventHandler = (sessionId: string, event: AgentEvent) => void;

/** App-wide agent state that must outlive any one view. */
export interface AgentActivity {
  /** Tool approvals still waiting for a decision, across all sessions. */
  approvals: PendingApproval[];
  /** Whether `sessionId` has a turn in flight (sent and not yet finished). */
  isRunning: (sessionId: string) => boolean;
  /** Record a send before the backend's `turn-started` arrives, or undo it when the send fails. */
  setRunning: (sessionId: string, running: boolean) => void;
  /** Resolve an approval for its own session and drop it from the list. */
  decide: (callId: string, decision: string) => Promise<void>;
  /** Subscribe to the raw event stream; returns an unsubscribe. */
  subscribe: (handler: AgentEventHandler) => () => void;
}

const AgentActivityContext = createContext<AgentActivity | null>(null);

/**
 * Owns the single `agent:event` listener for the main window. It sits above the
 * tab shell because the backend cannot replay a missed approval: a listener that
 * lives inside a view stops hearing them as soon as that view unmounts, and the
 * tool then auto-denies after five minutes.
 */
export function AgentActivityProvider({ children }: { children: ReactNode }) {
  const [approvals, setApprovals] = useState<PendingApproval[]>([]);
  const [running, setRunningSet] = useState<ReadonlySet<string>>(() => new Set());
  const handlers = useRef(new Set<AgentEventHandler>());
  const approvalsRef = useRef(approvals);
  approvalsRef.current = approvals;

  const setRunning = useCallback((sessionId: string, value: boolean) => {
    setRunningSet((current) => {
      if (current.has(sessionId) === value) return current;
      const next = new Set(current);
      if (value) next.add(sessionId);
      else next.delete(sessionId);
      return next;
    });
  }, []);

  useEffect(() => {
    const unlisten = listen<{ sessionId: string; event: AgentEvent }>("agent:event", (raw) => {
      const { sessionId, event } = raw.payload;
      switch (event.kind) {
        case "tool-approval-required":
          setApprovals((list) => [
            ...list,
            { sessionId, callId: event.callId, name: event.name, description: event.description },
          ]);
          break;
        case "turn-started":
          setRunning(sessionId, true);
          break;
        case "turn-finished":
          setRunning(sessionId, false);
          setApprovals((list) => list.filter((a) => a.sessionId !== sessionId));
          break;
        case "persistence-failed":
          if (event.finished) setRunning(sessionId, false);
          break;
        default:
          break;
      }
      for (const handler of handlers.current) handler(sessionId, event);
    });
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, [setRunning]);

  const decide = useCallback(async (callId: string, decision: string) => {
    const approval = approvalsRef.current.find((a) => a.callId === callId);
    if (!approval) return;
    setApprovals((list) => list.filter((a) => a.callId !== callId));
    await agentResolveApproval(approval.sessionId, callId, decision);
  }, []);

  const subscribe = useCallback((handler: AgentEventHandler) => {
    handlers.current.add(handler);
    return () => {
      handlers.current.delete(handler);
    };
  }, []);

  const isRunning = useCallback((sessionId: string) => running.has(sessionId), [running]);

  const value = useMemo(
    () => ({ approvals, isRunning, setRunning, decide, subscribe }),
    [approvals, isRunning, setRunning, decide, subscribe],
  );
  return <AgentActivityContext.Provider value={value}>{children}</AgentActivityContext.Provider>;
}

/**
 * The app-wide agent state.
 *
 * @throws When rendered outside {@link AgentActivityProvider}: without it no
 * approval would ever be heard, so failing loudly beats a silent dead UI.
 */
export function useAgentActivity(): AgentActivity {
  const activity = useContext(AgentActivityContext);
  if (!activity) throw new Error("useAgentActivity must be used inside AgentActivityProvider");
  return activity;
}
