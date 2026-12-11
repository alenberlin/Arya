import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Onboarding, onboardingComplete } from "../onboarding/Onboarding";

const dictationStatus = { inputMonitoringGranted: true };

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    if (cmd === "dictation_status") {
      return {
        accessibilityTrusted: true,
        inputMonitoringGranted: dictationStatus.inputMonitoringGranted,
        recording: false,
        inputDevices: ["Mic"],
      };
    }
    if (cmd === "speech_models_status") {
      return [
        {
          id: "whisper-base.en",
          fileName: "ggml-base.en.bin",
          approxBytes: 148_000_000,
          downloaded: false,
        },
      ];
    }
    return null;
  }),
}));

describe("onboarding", () => {
  afterEach(() => {
    localStorage.clear();
    dictationStatus.inputMonitoringGranted = true;
  });

  // U3: the Input Monitoring row only described System Settings; there was no
  // control to get there.
  it("offers a button to Input Monitoring settings until it is granted", async () => {
    const user = userEvent.setup();
    dictationStatus.inputMonitoringGranted = false;
    localStorage.setItem("arya-onboarding-step", "permissions");
    render(<Onboarding onFinish={() => {}} />);
    const open = await screen.findByRole(
      "button",
      { name: "Open Input Monitoring" },
      { timeout: 2500 },
    );
    await user.click(open);
    expect(invoke).toHaveBeenCalledWith("open_input_monitoring_settings");
  });

  it("shows Input Monitoring as granted without a button once it is", async () => {
    localStorage.setItem("arya-onboarding-step", "permissions");
    render(<Onboarding onFinish={() => {}} />);
    await waitFor(
      () => expect(screen.getByTestId("ob-input-monitoring")).toHaveTextContent("✓"),
      { timeout: 2500 },
    );
    expect(screen.queryByRole("button", { name: "Open Input Monitoring" })).not.toBeInTheDocument();
  });

  it("walks welcome → done and marks complete on finish", async () => {
    const user = userEvent.setup();
    const onFinish = vi.fn();
    render(<Onboarding onFinish={onFinish} />);

    expect(screen.getByRole("heading", { name: /Welcome to Arya/ })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Get started" }));
    expect(screen.getByRole("heading", { name: /What's local, what's cloud/ })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Continue" }));
    // Permissions step reflects granted state from the mocked status.
    await waitFor(() =>
      expect(screen.getByRole("heading", { name: /Dictation permissions/ })).toBeInTheDocument(),
    );
    await user.click(screen.getByRole("button", { name: "Continue" }));
    expect(screen.getByRole("heading", { name: /Try dictation/ })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /Skip for now/ }));
    expect(screen.getByRole("heading", { name: /You're set/ })).toBeInTheDocument();

    expect(onboardingComplete()).toBe(false);
    await user.click(screen.getByRole("button", { name: /Open Arya/ }));
    expect(onFinish).toHaveBeenCalled();
    expect(onboardingComplete()).toBe(true);
  });

  it("skip onboarding finishes immediately", async () => {
    const user = userEvent.setup();
    const onFinish = vi.fn();
    render(<Onboarding onFinish={onFinish} />);
    await user.click(screen.getByRole("button", { name: "Skip onboarding" }));
    expect(onFinish).toHaveBeenCalled();
  });

  // B6: the step used to send you to "Account → Models", which cannot be
  // opened until onboarding ends. The download now happens in the step itself.
  it("offers the speech model download inside the Try dictation step", async () => {
    localStorage.setItem("arya-onboarding-step", "dictation");
    render(<Onboarding onFinish={vi.fn()} />);
    expect(screen.getByRole("heading", { name: /Try dictation/ })).toBeInTheDocument();
    expect(screen.queryByText(/Account → Models/)).not.toBeInTheDocument();
    expect(await screen.findByText("Fast · English only")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Download" })).toBeEnabled();
  });
});
