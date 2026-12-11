import { invoke } from "@tauri-apps/api/core";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { McpPanel } from "../agent/McpPanel";
import { RoutinesPanel } from "../agent/RoutinesPanel";

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

const fake = {
  models: ["ollama:llama3.2"] as string[],
  runs: null as null | Promise<unknown[]>,
};

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    switch (cmd) {
      case "agent_list_models":
        return fake.models;
      case "routine_runs":
        return fake.runs ?? [];
      case "routine_list":
        return [
          {
            id: "r1",
            title: "Morning brief",
            prompt: "Summarize",
            model: "ollama:llama3.2",
            mode: "default",
            intervalMinutes: 60,
            enabled: 1,
            lastRunAt: null,
            nextRunAt: "2026-12-11T10:00:00Z",
            createdAt: "2026-12-11T00:00:00Z",
          },
        ];
      case "routine_set_enabled":
        throw "The scheduler is not running.";
      case "mcp_list_servers":
        return [
          {
            id: "m1",
            name: "Filesystem",
            command: "npx fs-server",
            argsJson: "[]",
            envJson: "{}",
            enabled: 1,
            createdAt: "2026-12-11T00:00:00Z",
          },
        ];
      default:
        return null;
    }
  }),
}));

const calls = (cmd: string) => vi.mocked(invoke).mock.calls.filter(([c]) => c === cmd);

describe("destructive agent actions", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockClear();
    fake.models = ["ollama:llama3.2"];
    fake.runs = null;
  });

  // B10: deleting a routine used to happen on the first click.
  it("asks before deleting a routine", async () => {
    const user = userEvent.setup();
    render(<RoutinesPanel />);
    const card = (await screen.findByText("Morning brief")).closest("li") as HTMLElement;
    await user.click(within(card).getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("dialog", { name: /Delete “Morning brief”/ });
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(calls("routine_delete")).toHaveLength(0);

    await user.click(within(card).getByRole("button", { name: "Delete" }));
    await user.click(
      within(await screen.findByRole("dialog", { name: /Delete “Morning brief”/ })).getByRole(
        "button",
        { name: "Delete" },
      ),
    );
    await waitFor(() =>
      expect(calls("routine_delete")).toEqual([["routine_delete", { id: "r1" }]]),
    );
  });

  // B10: removing an MCP server used to happen on the first click.
  it("asks before removing an MCP server", async () => {
    const user = userEvent.setup();
    render(<McpPanel />);
    const card = (await screen.findByText("Filesystem")).closest("li") as HTMLElement;
    await user.click(within(card).getByRole("button", { name: "Remove" }));
    const dialog = await screen.findByRole("dialog", { name: /Remove “Filesystem”/ });
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(calls("mcp_remove_server")).toHaveLength(0);

    await user.click(within(card).getByRole("button", { name: "Remove" }));
    await user.click(
      within(await screen.findByRole("dialog", { name: /Remove “Filesystem”/ })).getByRole(
        "button",
        { name: "Remove" },
      ),
    );
    await waitFor(() =>
      expect(calls("mcp_remove_server")).toEqual([["mcp_remove_server", { id: "m1" }]]),
    );
  });

  // B11: pausing a routine dropped its failure, so the switch looked stuck.
  it("says why a routine could not be paused", async () => {
    const user = userEvent.setup();
    render(<RoutinesPanel />);
    await user.click(await screen.findByRole("switch", { name: "Pause Morning brief" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("The scheduler is not running.");
  });

  // B15: run history said "No runs yet." while it was still loading.
  it("shows run history as loading until it arrives", async () => {
    const user = userEvent.setup();
    let resolveRuns: (runs: unknown[]) => void = () => undefined;
    fake.runs = new Promise((resolve) => {
      resolveRuns = resolve;
    });
    render(<RoutinesPanel />);
    const card = (await screen.findByText("Morning brief")).closest("li") as HTMLElement;
    await user.click(within(card).getByRole("button", { name: "History" }));
    expect(within(card).getByText("Loading runs…")).toBeInTheDocument();
    expect(within(card).queryByText("No runs yet.")).not.toBeInTheDocument();
    resolveRuns([]);
    expect(await within(card).findByText("No runs yet.")).toBeInTheDocument();
  });

  // B15: with no chat model, "Add routine" did nothing and said nothing.
  it("explains why a routine cannot be added without a model", async () => {
    fake.models = [];
    render(<RoutinesPanel />);
    expect(await screen.findByText(/No chat model is available/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add routine" })).toBeDisabled();
  });
});
