import { render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { SafetyCard } from "../agent/SafetyCard";
import { SecurityPanel } from "../agent/SecurityPanel";

// The agent's real limits (sidecar tools.ts and the Seatbelt profile in
// agent/sidecar.rs): writes only inside its workspace, never elsewhere, with
// no prompt that could allow it; programs, MCP tools and reads outside the
// workspace ask first; work inside the workspace and notes search do not.

beforeEach(() => localStorage.clear());

describe("agent safety card", () => {
  it("says writes are confined to the workspace with no override", () => {
    const { container } = render(<SafetyCard tier="local" />);
    const text = container.textContent ?? "";

    expect(text).toMatch(/write only inside its own workspace/i);
    expect(text).toMatch(/no prompt can allow it/i);
    expect(text).not.toMatch(/notes folder/i);
  });

  it("says which actions ask first, and which do not", () => {
    const { container } = render(<SafetyCard tier="local" />);
    const text = container.textContent ?? "";

    expect(text).toMatch(/running a program, using an MCP tool, or reading a file outside/i);
    expect(text).toMatch(/inside the workspace[^.]*don.t ask/i);
    expect(text).not.toMatch(/nothing runs without/i);
  });

  it("does not promise everything stays on this Mac for an Ollama endpoint", () => {
    const { container } = render(<SafetyCard tier="local" />);
    expect(container.textContent).not.toMatch(/everything runs on this mac/i);
  });

  it("describes what a cloud model can see without promising edits or a closed desktop", () => {
    const { container } = render(<SafetyCard tier="cloud" />);
    const text = container.textContent ?? "";

    expect(text).toMatch(/search your notes/i);
    expect(text).toMatch(/can.t edit your notes/i);
    expect(text).not.toMatch(/propose edits/i);
    expect(text).not.toMatch(/cannot read other apps, your desktop/i);
  });
});

describe("agent security panel", () => {
  it("states that writing outside the workspace is blocked, not approvable", () => {
    render(<SecurityPanel />);

    expect(screen.getByText(/Writing anywhere else is blocked outright/)).toBeInTheDocument();
    expect(screen.queryByText(/Reading or writing anywhere else has to be approved/)).toBeNull();
  });

  it("lists what asks first without claiming that writing a file does", () => {
    render(<SecurityPanel />);
    const item = screen.getByText(/Every risky tool asks first/).closest("li");

    expect(item?.textContent).toMatch(/running a program, using an MCP tool, or reading outside/i);
    expect(item?.textContent).toMatch(/inside the workspace[^.]*doesn.t ask/i);
    expect(item?.textContent).not.toMatch(/writing a file/i);
  });
});
