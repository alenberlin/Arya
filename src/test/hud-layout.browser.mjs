/** Real Chromium geometry check. Start Vite on port 1421, then run with PLAYWRIGHT_MODULE pointing to an installed Playwright package. */
import assert from "node:assert/strict";
import { mkdir } from "node:fs/promises";
import { createRequire } from "node:module";
import { resolve } from "node:path";

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || "playwright");
const browser = await chromium.launch({
  headless: true,
  channel: process.env.PLAYWRIGHT_CHANNEL || "chrome",
});
const evidence = resolve("src-tauri/target/remediation-audit");
await mkdir(evidence, { recursive: true });
try {
  for (const width of [320, 360, 492]) {
    const page = await browser.newPage({ viewport: { width, height: 600 } });
    await page.addInitScript(() => {
      const callbacks = new Map();
      const listeners = new Map();
      let nextId = 0;
      window.hudResizes = [];
      window.__TAURI_INTERNALS__ = {
        metadata: { currentWindow: { label: "hud" }, currentWebview: { label: "hud" } },
        transformCallback: (callback) => {
          const id = ++nextId;
          callbacks.set(id, callback);
          return id;
        },
        invoke: async (command, args) => {
          if (command === "hud_resize") window.hudResizes.push(args);
          if (command === "plugin:event|listen") {
            const id = ++nextId;
            listeners.set(id, args);
            return id;
          }
          return undefined;
        },
      };
      window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
        unregisterListener: (_event, id) => listeners.delete(id),
      };
      window.sendHudState = (payload) => {
        for (const { event, handler } of listeners.values())
          if (event === "dictation:state") callbacks.get(handler)({ payload });
      };
    });
    await page.goto(process.env.HUD_TEST_URL || "http://127.0.0.1:1421");
    await page.getByText("Done", { exact: true }).waitFor();
    await page.evaluate(() =>
      window.sendHudState({
        state: "error",
        message:
          "Saved in history. Check the target before pasting again; insertion could not be confirmed. ".repeat(
            12,
          ) +
          "long-token-" +
          "x".repeat(240),
        text: "Retained transcript. ".repeat(200),
      }),
    );
    await page.getByRole("button", { name: "Copy transcript" }).waitFor();
    await page.waitForFunction(
      () =>
        window.hudResizes.at(-1)?.height ===
        Math.ceil(document.querySelector(".hud-wrap").offsetHeight),
    );
    const requested = await page.evaluate(() => window.hudResizes.at(-1));
    await page.setViewportSize({ width: requested.width, height: requested.height });
    await page.evaluate(
      () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
    );
    const geometry = await page.evaluate(() => {
      const card = document.querySelector(".hud-card");
      const bounds = card.getBoundingClientRect();
      const escaped = [...card.querySelectorAll("*")]
        .filter((node) => {
          const rect = node.getBoundingClientRect();
          return rect.width > 0 && (rect.left < bounds.left - 1 || rect.right > bounds.right + 1);
        })
        .map((node) => node.className);
      return {
        escaped,
        width: bounds.width,
        height: bounds.height,
        bottom: bounds.bottom,
        right: bounds.right,
        detailScrollable:
          document.querySelector(".hud-message")?.scrollHeight >
          document.querySelector(".hud-message")?.clientHeight,
        transcriptScrollable:
          document.querySelector(".hud-text").scrollHeight >
          document.querySelector(".hud-text").clientHeight,
      };
    });
    await page.screenshot({ path: resolve(evidence, `hud-layout-${width}.png`) });
    assert.deepEqual(geometry.escaped, [], `Content escaped the card at ${width}px`);
    assert.ok(geometry.right <= requested.width, "Card must fit the requested native width");
    assert.ok(
      geometry.bottom <= requested.height,
      "Recovery buttons must fit the requested native height",
    );
    assert.ok(geometry.height <= 440, "Long recovery content must retain compact bounded height");
    assert.ok(geometry.detailScrollable, "Long detail must be available by scrolling");
    assert.ok(geometry.transcriptScrollable, "Full transcript must remain available by scrolling");
    await page.getByRole("alert").focus();
    await page.keyboard.press("End");
    await page.waitForFunction(() => document.querySelector(".hud-message").scrollTop > 0);
    await page.getByRole("region", { name: "Transcript to recover" }).focus();
    await page.keyboard.press("End");
    await page.waitForFunction(() => document.querySelector(".hud-text").scrollTop > 0);
    await page.getByRole("button", { name: "Copy transcript" }).click();
    await page.getByRole("status").filter({ hasText: "Transcript copied" }).waitFor();
    assert.equal(
      await page.getByRole("region", { name: "Transcript to recover" }).textContent(),
      "Retained transcript. ".repeat(200),
    );
    console.log(
      `PASS ${width}px: no horizontal overflow, bounded card, full scrollable recovery text, copy feedback`,
    );
    await page.close();
  }
} finally {
  await browser.close();
}
