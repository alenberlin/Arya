import { listen } from "@tauri-apps/api/event";
import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import brand from "../brand.json";
import { AccountPanel } from "./account/AccountPanel";
import { AgentActivityProvider, useAgentActivity } from "./agent/AgentActivity";
import { AgentSection } from "./agent/AgentSection";
import { DictationPanel } from "./dictation/DictationPanel";
import { KnowledgeBasePanel } from "./knowledge/KnowledgeBasePanel";
import { disableAutostart, enableAutostart, isAutostartEnabled } from "./lib/autostart";
import { useFormFieldDictation } from "./lib/dictationInsert";
import { loadTheme, saveTheme, type Theme } from "./lib/theme";
import { NotesWorkspace } from "./notes/NotesWorkspace";
import { Onboarding, onboardingComplete } from "./onboarding/Onboarding";
import { SearchPanel } from "./search/SearchPanel";

// The Galaxy and Mind Map panes pull in d3-force / reactflow (xyflow) — both are
// multi-hundred-KB bundles that aren't needed until the user actually opens
// those tabs. We keep them out of the initial chunk so the Notes + Agent +
// Search first paint stays small.
const GalaxyPanel = lazy(() =>
  import("./galaxy/GalaxyPanel").then((m) => ({ default: m.GalaxyPanel })),
);
const MindMapPanel = lazy(() =>
  import("./mindmap/MindMapPanel").then((m) => ({ default: m.MindMapPanel })),
);

import { ConfirmDialog, Modal } from "./ui/dialogs";
import {
  AccountIcon,
  AgentIcon,
  ChevronDownIcon,
  DictationIcon,
  GalaxyIcon,
  KnowledgeIcon,
  LabsIcon,
  LockIcon,
  MindMapIcon,
  NotesIcon,
  PanelLeftIcon,
  SearchIcon,
  ThemeIcon,
} from "./ui/icons";
import { Logo } from "./ui/Logo";
import { PaneErrorBoundary } from "./ui/PaneErrorBoundary";
import { useMenuKeyboard } from "./ui/useMenuKeyboard";

type Tab =
  | "notes"
  | "agent"
  | "search"
  | "galaxy"
  | "knowledge"
  | "mindmap"
  | "dictation"
  | "account";

/** Items besides notes that can be asked for by a Search or Galaxy result:
 * `knowledge` is a document, `kbchat` a Knowledge chat. */
type OpenKind = "dictation" | "mindmap" | "agent" | "knowledge" | "kbchat";

/** A result waiting for its surface to show it; the surface clears it once shown. */
type OpenRequest = { kind: OpenKind; id: string };

/** The tab that shows each kind of item. */
const OPEN_TAB: Record<OpenKind, Tab> = {
  dictation: "dictation",
  mindmap: "mindmap",
  agent: "agent",
  knowledge: "knowledge",
  kbchat: "knowledge",
};
const isOpenKind = (kind: string): kind is OpenKind => Object.hasOwn(OPEN_TAB, kind);

type NavItem = { id: Tab; label: string; icon: (p: { className?: string }) => React.JSX.Element };

/** Remembers whether the sidebar is narrowed to icons, across launches. */
const SIDEBAR_COLLAPSED_KEY = "arya-sidebar-collapsed";

/**
 * Props that name a nav control when the sidebar shows icons only: its label
 * is hidden then, so the name comes from `aria-label` and shows as a tooltip.
 */
const iconOnlyName = (collapsed: boolean, label: string) =>
  collapsed ? { "aria-label": label, title: label } : {};

// The default surface is the five everyday pillars; the experimental visual
// surfaces (Galaxy, Mind Map) live behind "Labs" so a first-time user sees a
// short, legible sidebar.
const MAIN_NAV: NavItem[] = [
  { id: "notes", label: "Notes", icon: NotesIcon },
  { id: "agent", label: "Agent", icon: AgentIcon },
  { id: "dictation", label: "Dictation", icon: DictationIcon },
  { id: "search", label: "Search", icon: SearchIcon },
  { id: "knowledge", label: "Knowledge", icon: KnowledgeIcon },
];

const LABS_NAV: NavItem[] = [
  { id: "galaxy", label: "Galaxy", icon: GalaxyIcon },
  { id: "mindmap", label: "Mind Map", icon: MindMapIcon },
];

/**
 * Main-window shell: a tinted sidebar of pillars over a warm ground, with each
 * screen laid out as its own inset panel in the padded main region.
 */
/** The account menu mixes buttons with the theme select, so the arrow keys
 * move between all of its controls (the select keeps its own arrows). */
const USER_MENU_CONTROLS = "button:not([disabled]), select:not([disabled])";

export function App() {
  const [tab, setTab] = useState<Tab>("notes");
  const [onboarded, setOnboarded] = useState(onboardingComplete);
  const [theme, setThemeState] = useState<Theme>(loadTheme);
  const [autostart, setAutostart] = useState(false);
  const [autostartPrompt, setAutostartPrompt] = useState(false);
  const [pendingNote, setPendingNote] = useState<string | null>(null);
  const [pendingOpen, setPendingOpen] = useState<OpenRequest | null>(null);
  const [newChatRequested, setNewChatRequested] = useState(false);
  const [labsOpen, setLabsOpen] = useState(() => localStorage.getItem("arya-labs-open") === "true");
  const [sidebarCollapsed, setSidebarCollapsed] = useState(
    () => localStorage.getItem(SIDEBAR_COLLAPSED_KEY) === "true",
  );
  const [userMenuOpen, setUserMenuOpen] = useState(false);
  const userMenuRef = useRef<HTMLDivElement>(null);
  useMenuKeyboard(userMenuRef, userMenuOpen, () => setUserMenuOpen(false), USER_MENU_CONTROLS);
  const [cheatSheetOpen, setCheatSheetOpen] = useState(false);
  const gTimer = useRef<number | null>(null);

  const clearPendingNote = useCallback(() => setPendingNote(null), []);
  const clearPendingOpen = useCallback(() => setPendingOpen(null), []);
  const clearNewChat = useCallback(() => setNewChatRequested(false), []);
  const openIdFor = (kind: OpenKind) => (pendingOpen?.kind === kind ? pendingOpen.id : null);

  const toggleSidebar = () => {
    const next = !sidebarCollapsed;
    setSidebarCollapsed(next);
    localStorage.setItem(SIDEBAR_COLLAPSED_KEY, String(next));
  };

  const toggleLabs = () => {
    const next = !labsOpen;
    setLabsOpen(next);
    localStorage.setItem("arya-labs-open", String(next));
  };

  // Keyboard map: `?` opens the cheat sheet; a `g` prefix then a letter jumps
  // straight to a surface (g n = Notes, g d = Dictation, …). Ignored while
  // typing in a field so normal input is never swallowed.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      const target = e.target as HTMLElement | null;
      const typing =
        target?.tagName === "INPUT" ||
        target?.tagName === "TEXTAREA" ||
        target?.tagName === "SELECT" ||
        target?.isContentEditable;
      if (typing) return;

      if (e.key === "?") {
        e.preventDefault();
        setCheatSheetOpen((v) => !v);
        return;
      }
      // A pending prefix is checked first: otherwise the second `g` of `g g`
      // would just restart the prefix and Galaxy could never be reached.
      if (gTimer.current === null) {
        if (e.key.toLowerCase() === "g") {
          gTimer.current = window.setTimeout(() => {
            gTimer.current = null;
          }, 800);
        }
        return;
      }
      window.clearTimeout(gTimer.current);
      gTimer.current = null;
      const jump: Record<string, Tab> = {
        n: "notes",
        d: "dictation",
        a: "agent",
        s: "search",
        k: "knowledge",
        g: "galaxy",
        m: "mindmap",
      };
      const to = jump[e.key.toLowerCase()];
      if (to) {
        e.preventDefault();
        setTab(to);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // In-app dictation lands in whatever form field is focused (title, composer,
  // search); the note body is handled by BlockEditor itself.
  useFormFieldDictation();

  const setTheme = (next: Theme) => {
    saveTheme(next);
    setThemeState(next);
  };

  const toggleAutostart = async (next: boolean) => {
    // Reflect the real state; if the OS call fails, a later read corrects it.
    try {
      await (next ? enableAutostart() : disableAutostart());
      setAutostart(next);
    } catch {
      void isAutostartEnabled()
        .then(setAutostart)
        .catch(() => {});
    }
    localStorage.setItem("arya-autostart-decided", "true");
  };

  // Cross-surface deep-links (e.g. Galaxy's "Open"): switch to the owning tab,
  // and hand a note request to the workspace so it opens even on fresh mount.
  useEffect(() => {
    const handler = (e: Event) => {
      const detail = (e as CustomEvent<{ kind: string; id: string }>).detail;
      if (!detail) return;
      if (detail.kind === "note") {
        setPendingNote(detail.id);
        setTab("notes");
        return;
      }
      const kind = detail.kind;
      if (!isOpenKind(kind)) return;
      // The tab switch alone left the user hunting for the item; the surface
      // opens it from the request once mounted.
      setPendingOpen({ kind, id: detail.id });
      setTab(OPEN_TAB[kind]);
    };
    window.addEventListener("arya:open-node", handler);
    return () => window.removeEventListener("arya:open-node", handler);
  }, []);

  useEffect(() => {
    const unlisten = listen("tray:new-session", () => {
      setNewChatRequested(true);
      setTab("agent");
    });
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    // Reflect the current launch-at-login state, and offer it once on first run.
    void isAutostartEnabled()
      .then((on) => {
        setAutostart(on);
        if (!on && localStorage.getItem("arya-autostart-decided") !== "true") {
          setAutostartPrompt(true);
        }
      })
      .catch(() => {});
  }, []);

  // Tabs are lazily mounted on first visit and kept mounted (hidden) after, so
  // switching tabs preserves each workspace's state without paying for every
  // panel's data fetch + render on startup.
  const [mountedTabs, setMountedTabs] = useState<Partial<Record<Tab, boolean>>>({ notes: true });
  useEffect(() => {
    setMountedTabs((m) => (m[tab] ? m : { ...m, [tab]: true }));
  }, [tab]);

  if (!onboarded) {
    return <Onboarding onFinish={() => setOnboarded(true)} />;
  }

  const panels: { id: Tab; name: string; node: React.JSX.Element }[] = [
    {
      id: "notes",
      name: "Notes",
      node: (
        <NotesWorkspace
          openNoteId={pendingNote}
          onOpenConsumed={clearPendingNote}
          active={tab === "notes"}
        />
      ),
    },
    {
      id: "agent",
      name: "Agent",
      node: (
        <AgentSection
          openSessionId={openIdFor("agent")}
          onOpenConsumed={clearPendingOpen}
          newChatRequested={newChatRequested}
          onNewChatConsumed={clearNewChat}
        />
      ),
    },
    { id: "search", name: "Search", node: <SearchPanel /> },
    { id: "galaxy", name: "Galaxy", node: <GalaxyPanel active={tab === "galaxy"} /> },
    {
      id: "knowledge",
      name: "Knowledge",
      node: (
        <KnowledgeBasePanel
          openDocumentId={openIdFor("knowledge")}
          openChatId={openIdFor("kbchat")}
          onOpenConsumed={clearPendingOpen}
        />
      ),
    },
    {
      id: "mindmap",
      name: "Mind Map",
      node: <MindMapPanel openId={openIdFor("mindmap")} onOpenConsumed={clearPendingOpen} />,
    },
    {
      id: "dictation",
      name: "Dictation",
      node: (
        <DictationPanel
          active={tab === "dictation"}
          openId={openIdFor("dictation")}
          onOpenConsumed={clearPendingOpen}
        />
      ),
    },
    { id: "account", name: "Account", node: <AccountPanel /> },
  ];

  return (
    <AgentActivityProvider>
      <div className={`app${sidebarCollapsed ? " sidebar-collapsed" : ""}`}>
        <aside className="sidebar">
          <div className="sidebar-brand">
            <span className="brand-logo" aria-hidden="true">
              <Logo size={24} />
            </span>
            <span className="brand-name">{brand.name}</span>
            <button
              type="button"
              className="btn-icon sidebar-toggle"
              aria-expanded={!sidebarCollapsed}
              aria-label={sidebarCollapsed ? "Expand sidebar" : "Collapse sidebar"}
              title={sidebarCollapsed ? "Expand sidebar" : "Collapse sidebar"}
              onClick={toggleSidebar}
            >
              <PanelLeftIcon />
            </button>
          </div>

          {MAIN_NAV.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              className="nav-item"
              aria-current={tab === id ? "page" : undefined}
              onClick={() => setTab(id)}
              {...iconOnlyName(sidebarCollapsed, label)}
            >
              <Icon />
              <span className="nav-label">{label}</span>
              {id === "agent" ? <PendingApprovalsBadge /> : null}
            </button>
          ))}

          <button
            type="button"
            className="nav-item labs-toggle"
            aria-expanded={labsOpen}
            onClick={toggleLabs}
            {...iconOnlyName(sidebarCollapsed, "Labs")}
          >
            <LabsIcon />
            <span className="nav-label">Labs</span>
            <ChevronDownIcon className={`labs-chevron${labsOpen ? " open" : ""}`} />
          </button>
          {labsOpen
            ? LABS_NAV.map(({ id, label, icon: Icon }) => (
                <button
                  key={id}
                  type="button"
                  className="nav-item nav-item-nested"
                  aria-current={tab === id ? "page" : undefined}
                  onClick={() => setTab(id)}
                  {...iconOnlyName(sidebarCollapsed, label)}
                >
                  <Icon />
                  <span className="nav-label">{label}</span>
                </button>
              ))
            : null}

          <div className="sidebar-spacer" />

          <div
            className="sidebar-privacy"
            title={sidebarCollapsed ? "Local-first · cloud optional" : undefined}
          >
            <LockIcon />
            <span className="sidebar-privacy-text">Local-first · cloud optional</span>
          </div>

          <div className="sidebar-account-wrap">
            <button
              type="button"
              className="sidebar-account"
              aria-current={tab === "account" ? "page" : undefined}
              aria-expanded={userMenuOpen}
              onClick={() => setUserMenuOpen((v) => !v)}
              {...iconOnlyName(sidebarCollapsed, "Account")}
            >
              <span className="avatar">
                <AccountIcon />
              </span>
              <span className="sidebar-account-text">
                <span className="account-name">Account</span>
                <span className="account-sub">Local-first · your keys</span>
              </span>
            </button>

            {userMenuOpen ? (
              <>
                <button
                  type="button"
                  className="menu-backdrop bare"
                  aria-label="Close menu"
                  onClick={() => setUserMenuOpen(false)}
                />
                <div ref={userMenuRef} className="context-menu user-menu">
                  <button
                    type="button"
                    onClick={() => {
                      setTab("account");
                      setUserMenuOpen(false);
                    }}
                  >
                    <AccountIcon />
                    Account &amp; models
                  </button>
                  <div className="context-menu-sep" />
                  <div className="context-menu-label">Theme</div>
                  <div className="user-menu-row">
                    <ThemeIcon />
                    <select
                      aria-label="theme"
                      value={theme}
                      onChange={(e) => setTheme(e.target.value as Theme)}
                    >
                      <option value="system">System</option>
                      <option value="light">Light</option>
                      <option value="dark">Dark</option>
                    </select>
                  </div>
                  <div className="context-menu-sep" />
                  <button type="button" onClick={() => void toggleAutostart(!autostart)}>
                    <StartupIcon />
                    <span style={{ flex: 1 }}>Start at login</span>
                    <span className={`menu-check${autostart ? " on" : ""}`}>
                      {autostart ? "On" : "Off"}
                    </span>
                  </button>
                </div>
              </>
            ) : null}
          </div>
        </aside>
        <main className="content">
          {panels
            .filter(({ id }) => mountedTabs[id])
            .map(({ id, name, node }) => (
              <div key={id} style={{ display: tab === id ? "contents" : "none" }}>
                <PaneErrorBoundary paneKey={id} paneName={name}>
                  <Suspense
                    fallback={
                      <div
                        className="pane-loading"
                        aria-busy="true"
                        style={{
                          padding: "20px 24px",
                          color: "var(--text-muted)",
                          fontSize: 13,
                        }}
                      >
                        Loading {name}…
                      </div>
                    }
                  >
                    {node}
                  </Suspense>
                </PaneErrorBoundary>
              </div>
            ))}
        </main>
      </div>
      <ConfirmDialog
        open={autostartPrompt}
        title="Launch Arya at login?"
        message="Arya will start automatically when you log in and wait in your menu bar, ready for dictation. You can change this anytime from the sidebar."
        confirmLabel="Start at login"
        cancelLabel="Not now"
        onConfirm={() => {
          setAutostartPrompt(false);
          void toggleAutostart(true);
        }}
        onCancel={() => {
          setAutostartPrompt(false);
          localStorage.setItem("arya-autostart-decided", "true");
        }}
      />
      <Modal
        open={cheatSheetOpen}
        onClose={() => setCheatSheetOpen(false)}
        labelledBy="cheat-title"
      >
        <h3 id="cheat-title" className="modal-title">
          Keyboard shortcuts
        </h3>
        <div className="cheat-grid">
          <Shortcut keys="g n" label="Notes" />
          <Shortcut keys="g d" label="Dictation" />
          <Shortcut keys="g a" label="Agent" />
          <Shortcut keys="g s" label="Search" />
          <Shortcut keys="g k" label="Knowledge" />
          <Shortcut keys="g g" label="Galaxy" />
          <Shortcut keys="g m" label="Mind Map" />
          <Shortcut keys="?" label="Toggle this sheet" />
        </div>
      </Modal>
    </AgentActivityProvider>
  );
}

function Shortcut({ keys, label }: { keys: string; label: string }) {
  return (
    <div className="cheat-row">
      <span className="cheat-keys">{keys}</span>
      <span className="cheat-label">{label}</span>
    </div>
  );
}

/** A "power" glyph for the launch-at-login toggle. */
function StartupIcon() {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.7}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M12 3v8" />
      <path d="M7.5 6.6a7 7 0 1 0 9 0" />
    </svg>
  );
}

/** Count of tool approvals waiting on the user, shown on the Agent nav item so a
 * routine's request is noticed from any tab. */
function PendingApprovalsBadge() {
  const { approvals } = useAgentActivity();
  if (approvals.length === 0) return null;
  const label = `${approvals.length} pending approval${approvals.length === 1 ? "" : "s"}`;
  return (
    <>
      <span className="nav-count" aria-hidden="true" title={label}>
        {approvals.length}
      </span>
      <span className="sr-only">{label}</span>
    </>
  );
}
