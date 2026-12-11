import type { AgentEvent } from "./protocol.js";

const SENSITIVE =
  /(api[_-]?key|secret|token|passw(or)?d|authorization|private[_-]?key|cookie|credential)/i;

/** Per-session privacy boundary. Raw tool payloads are execution-only, never history. */
export class EventPrivacy {
  private secrets = new Set<string>();

  constructor() {
    for (const [key, value] of Object.entries(process.env)) {
      if (SENSITIVE.test(key) && value) this.secrets.add(value);
    }
  }

  /** Learns structured credentials before execution, without modifying the arguments. */
  observe(value: unknown, sensitive = false, depth = 0): void {
    if (depth > 32) return;
    if (typeof value === "string") {
      if (sensitive && value) this.secrets.add(value);
      try {
        this.observe(JSON.parse(value), false, depth + 1);
      } catch {
        /* not JSON */
      }
      for (const match of value.matchAll(
        /(?:api[_-]?key|token|secret|password|authorization)\s*[=:]\s*["']?([^\s"',;]+)/gi,
      )) {
        this.secrets.add(match[1]);
      }
    } else if (Array.isArray(value)) {
      value.forEach((item, index) => {
        this.observe(
          item,
          sensitive ||
            (index > 0 &&
              typeof value[index - 1] === "string" &&
              /^--?/.test(value[index - 1]) &&
              SENSITIVE.test(value[index - 1])),
          depth + 1,
        );
      });
    } else if (value && typeof value === "object") {
      for (const [key, item] of Object.entries(value))
        this.observe(item, sensitive || SENSITIVE.test(key), depth + 1);
    }
  }

  /** Removes observed credentials from generated prose. Apply to complete text segments. */
  text(value: string): string {
    this.observe(value);
    for (const secret of [...this.secrets].sort((a, b) => b.length - a.length))
      value = value.split(secret).join("[redacted]");
    return value;
  }

  /** Redacts observed credentials in approval metadata while retaining safe structure. */
  value(value: unknown): unknown {
    if (typeof value === "string") return this.text(value);
    if (Array.isArray(value)) return value.map((item) => this.value(item));
    if (value && typeof value === "object")
      return Object.fromEntries(
        Object.entries(value).map(([key, item]) => [
          key,
          SENSITIVE.test(key) ? "[redacted]" : this.value(item),
        ]),
      );
    return value;
  }

  /** Serializes display/persistence events with explicit minimal tool retention. */
  event(event: AgentEvent): AgentEvent {
    if (event.kind === "tool-approval-required") {
      this.observe(event.args);
      return { ...event, args: this.value(event.args), description: this.text(event.description) };
    }
    if (event.kind === "tool-call") {
      // Learn the arguments' credentials first, so the label is redacted with them.
      this.observe(event.args);
      const { label, ...rest } = event;
      return {
        ...rest,
        args: "[arguments omitted from history]",
        ...(label === undefined ? {} : { label: this.text(label) }),
      };
    }
    if (event.kind === "tool-result") {
      this.observe(event.result);
      return { ...event, result: "[output omitted from history]" };
    }
    if (event.kind === "error")
      return {
        kind: "error",
        message: event.safe
          ? this.text(event.message)
          : "Agent operation failed. Check the provider or tool configuration and retry.",
      };
    if (event.kind === "text-delta" || event.kind === "reasoning-delta")
      return { ...event, delta: this.text(event.delta) };
    if (event.kind === "steered") return { ...event, text: this.text(event.text) };
    return event;
  }
}
