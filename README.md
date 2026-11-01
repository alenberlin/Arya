# Arya

**A local-first AI workspace for the Mac.** Arya combines an AI chat assistant, a
system-wide voice dictation tool, a bot-free meeting notetaker, and a private
document knowledge base into one native desktop app — with a local AI agent that
can work across all of it.

**Website:** [alen-ai.com/arya](https://alen-ai.com/arya/)

![Arya's Notes workspace — record a meeting and get a structured note with an
expandable transcript, organized into folders](docs/screenshots/notes.png)

Arya stores notes, recordings, files and recovery drafts on your Mac. Speech
recognition runs on-device after model download. Model-generated cleanup,
translation, summaries, embeddings and chat follow your configured Ollama
endpoint or selected cloud provider. Ollama defaults to loopback; configuring a
remote server sends the relevant text to that server. Agent and MCP tools may
access external services with your approval.

> Status: early (v0.1.x), macOS only. This is a working desktop app under
> active development, released as open source.

## Features

- **Notes** — record a meeting (mic and/or system audio) with no bot joining,
  and get a clean, structured note with a timestamped, speaker-labeled
  transcript. Saved audio supports interrupted-session recovery.
- **Brain-dump → notes** — paste, dictate, or drop a jumble of unrelated ideas
  and Arya splits it into clean, single-topic notes, which you review before any
  are saved.
- **Dictation** — hands-free voice typing into compatible focused fields, with on-device
  streaming transcription and an optional AI "polish" pass (Raw / Clean /
  Polished), surfaced through a floating command pill.
- **Agent** — an AI chat that can also act: read files, run tools, and search
  your captured content, with explicit allow-once / allow-for-session / deny
  approval prompts for anything risky. Runs in a sandboxed sidecar.
- **Search** — semantic search across everything you've captured (notes,
  transcripts, dictations), backed by a local index.
- **Knowledge Base** — upload your own documents (PDF, Word, Excel, CSV, and
  images via on-device OCR) into collections and chat with them, grounded in
  citations. Text extraction and the index are local; embedding and answer
  requests use the configured Ollama endpoint. Weak evidence produces an abstention.
- **Galaxy & Mind Map** — see your notes, dictations, mind maps, and agent chats
  as a connected knowledge graph, or arrange them on a spatial canvas.
- **Routines** — scheduled agent tasks that run on an interval.
- **MCP servers** — connect external tools via the Model Context Protocol.
- **Local-first, cloud-optional** — free local models (via Ollama) are
  first-class; cloud providers are optional, called directly with your own key.

## Screenshots

**Agent** — a local model doing real work in a sandbox, with tool calls shown
inline; model and tool destinations depend on your configuration:

![Arya's Agent running a local model to write a file, sandboxed](docs/screenshots/agent.png)

**Dictation** — hold Right Shift, speak, release. Arya saves recognized text
before optional processing and delivery. If insertion is uncertain, the HUD and
history provide recovery text instead of assuming the target accepted it:

![Arya's Dictation settings](docs/screenshots/dictation.png)

## Architecture

| Component      | Path         | Stack                                              |
| -------------- | ------------ | -------------------------------------------------- |
| Desktop shell  | `src-tauri/` | Tauri 2 + Rust (audio, ASR, storage, agent host)   |
| Frontend       | `src/`       | React 18 + TypeScript + Vite                       |
| Agent sidecar  | `sidecar/`   | TypeScript on the AI SDK (spawned per write-mode)  |

On-device speech uses Whisper; LLM requests use the configured Ollama endpoint. Cloud models are
optional and use your own API key, called directly from your Mac — there is no
server in between.

## Building from source

Requires a recent Rust toolchain, Node.js, and [pnpm](https://pnpm.io).

```bash
pnpm install
pnpm tauri:dev          # run the app in development
pnpm package:mac        # build a distributable .app / .dmg
```

Verify the full workspace (frontend, Rust core, sidecar):

```bash
make verify
```

To use cloud models, paste your own OpenAI or Anthropic API key in
Account → Cloud API keys (stored in the macOS Keychain). **No secrets or
provider keys are committed to this repository.**

## License

[MIT](LICENSE) © 2026 Alen Mikic
