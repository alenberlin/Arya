import { invoke } from "@tauri-apps/api/core";
import type { CSSProperties, ReactNode } from "react";

/**
 * Open `url` in the user's default browser through the opener plugin. The
 * main window's capability allows https URLs only.
 *
 * @throws When the plugin refuses the URL or the browser cannot be launched.
 */
export function openExternal(url: string): Promise<void> {
  return invoke<void>("plugin:opener|open_url", { url });
}

/**
 * A link to a web page outside the app. The webview cannot open new windows,
 * so a plain `target="_blank"` link does nothing; this hands the URL to the
 * system browser instead. A failure is left unhandled on purpose so the
 * window-level NoticeProvider shows it.
 */
export function ExternalLink({
  href,
  className,
  style,
  children,
}: {
  href: string;
  className?: string;
  style?: CSSProperties;
  children: ReactNode;
}) {
  return (
    <a
      href={href}
      className={className}
      style={style}
      rel="noreferrer"
      onClick={(e) => {
        e.preventDefault();
        void openExternal(href);
      }}
    >
      {children}
    </a>
  );
}
