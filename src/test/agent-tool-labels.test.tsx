import { render, screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { MessageView } from "../agent/MessageView";
import type { AgentMessage } from "../lib/agent";

const assistant = (tools: unknown[]): AgentMessage => ({
  id: "m1",
  role: "assistant",
  contentJson: JSON.stringify({ text: "Done.", tools }),
  createdAt: "2026-12-11T00:00:00Z",
});

it("shows what a saved tool call worked on instead of the privacy placeholder", () => {
  render(
    <MessageView
      message={assistant([
        {
          kind: "tool-call",
          callId: "c1",
          name: "write_file",
          args: "[arguments omitted from history]",
          result: "[output omitted from history]",
          label: "launch-checklist.md",
        },
      ])}
      branchable={false}
      onBranch={() => {}}
    />,
  );

  expect(screen.getByText("write_file")).toBeInTheDocument();
  expect(screen.getByText("launch-checklist.md")).toBeInTheDocument();
  expect(screen.queryByText(/omitted from history/)).toBeNull();
});

it("shows no placeholder for older calls saved without a label", () => {
  render(
    <MessageView
      message={assistant([
        {
          callId: "c1",
          name: "list_dir",
          args: "[arguments omitted from history]",
          result: "[output omitted from history]",
        },
        { callId: "c2", name: "read_file", args: { path: "report.md" }, result: "Read report.md" },
      ])}
      branchable={false}
      onBranch={() => {}}
    />,
  );

  expect(screen.getByText("list_dir")).toBeInTheDocument();
  expect(screen.queryByText(/omitted from history/)).toBeNull();
  expect(screen.getByText("Read report.md")).toBeInTheDocument();
});
