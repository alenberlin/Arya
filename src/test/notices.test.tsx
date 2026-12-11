import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { NoticeProvider, useReportError } from "../ui/Notices";

function Thrower() {
  const report = useReportError();
  return (
    <button type="button" onClick={() => report(new Error("disk full"))}>
      fail
    </button>
  );
}

describe("shared error notices", () => {
  it("shows a reported error until it is dismissed", async () => {
    const user = userEvent.setup();
    render(
      <NoticeProvider>
        <Thrower />
      </NoticeProvider>,
    );
    await user.click(screen.getByRole("button", { name: "fail" }));
    expect(screen.getByRole("alert")).toHaveTextContent("disk full");
    await user.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  // B11: about twenty user actions dropped their failures. Any rejection no
  // handler claimed now reaches the user instead of vanishing.
  it("surfaces an unhandled promise rejection", () => {
    render(
      <NoticeProvider>
        <span />
      </NoticeProvider>,
    );
    const event = new Event("unhandledrejection", { cancelable: true });
    Object.assign(event, { reason: new Error("Could not save the API key") });
    act(() => {
      window.dispatchEvent(event);
    });
    expect(screen.getByRole("alert")).toHaveTextContent("Could not save the API key");
    // Handled here, so the webview does not also log it as uncaught.
    expect(event.defaultPrevented).toBe(true);
  });

  it("shows the same message once while it is still on screen", () => {
    render(
      <NoticeProvider>
        <span />
      </NoticeProvider>,
    );
    for (let i = 0; i < 3; i += 1) {
      const event = new Event("unhandledrejection", { cancelable: true });
      Object.assign(event, { reason: "offline" });
      act(() => {
        window.dispatchEvent(event);
      });
    }
    expect(screen.getAllByRole("alert")).toHaveLength(1);
  });
});
