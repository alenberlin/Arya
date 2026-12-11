import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
} from "react";

/** Records an error so the user sees it. */
export type ReportError = (error: unknown) => void;

const NoticeContext = createContext<ReportError | null>(null);

/** Readable text for anything thrown: Tauri command errors arrive as strings. */
function messageOf(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  return String(error);
}

/**
 * The shared error presentation for the main window. Screens report failures
 * they handle through {@link useReportError}; any promise rejection nobody
 * handled is caught at the window, so a failed action can never vanish
 * silently. Errors stay until dismissed: they describe work that did not happen.
 */
export function NoticeProvider({ children }: { children: ReactNode }) {
  const [errors, setErrors] = useState<{ id: number; message: string }[]>([]);
  const nextId = useRef(0);

  const report = useCallback<ReportError>((error) => {
    const message = messageOf(error);
    setErrors((list) =>
      // A retry loop or a burst of identical failures should not stack up.
      list.some((e) => e.message === message) ? list : [...list, { id: nextId.current++, message }],
    );
  }, []);

  useEffect(() => {
    const onRejection = (event: PromiseRejectionEvent) => {
      event.preventDefault();
      report(event.reason);
    };
    window.addEventListener("unhandledrejection", onRejection);
    return () => window.removeEventListener("unhandledrejection", onRejection);
  }, [report]);

  return (
    <NoticeContext.Provider value={report}>
      {children}
      {errors.length > 0 ? (
        <div className="notice-stack">
          {errors.map((e) => (
            <div key={e.id} className="banner banner-danger notice" role="alert">
              <span>{e.message}</span>
              <button
                type="button"
                className="btn-sm"
                onClick={() => setErrors((list) => list.filter((x) => x.id !== e.id))}
              >
                Dismiss
              </button>
            </div>
          ))}
        </div>
      ) : null}
    </NoticeContext.Provider>
  );
}

/**
 * Report a failure to the user through the shared presentation.
 *
 * @throws When rendered outside {@link NoticeProvider}, so a missing provider
 * fails loudly instead of swallowing every error.
 */
export function useReportError(): ReportError {
  const report = useContext(NoticeContext);
  if (!report) throw new Error("useReportError must be used inside NoticeProvider");
  return report;
}
