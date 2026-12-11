# Arya — quick start guide

Arya is a local-first AI workspace for your Mac. Workspace data and recovery
drafts are stored locally. Speech recognition runs on-device after model download.
Other model features use the configured Ollama endpoint or selected cloud provider;
a remote endpoint receives the relevant prompts, text and context.

The left sidebar has six pillars plus your account. Here's what each does.

---

## Notes — meeting notes & recording

Your capture-and-notes workspace.

- **Record** — starts a microphone recording. When you stop, Arya transcribes
  the audio on-device and stores a transcript for that recording. A configured
  model can generate a structured summary. Existing authored content is preserved;
  review saved recording results and create a separate summary note when needed.
  First use asks for **Microphone** permission.
- **Meeting** — records the microphone *plus* system audio (the other side of
  a call), without a bot joining. Needs the **Screen & System Audio Recording**
  permission. Check the recording status for capture errors or missing audio;
  permission and device failures can leave a recording incomplete.
- **Automatic meeting detection** — when Zoom, Teams, Meet, or a browser starts
  using your mic, a banner offers to record. A calendar event that overlaps
  auto-titles the note and lists attendees (needs **Calendar** access).
- **Live preview** — while recording, a rolling transcript preview appears in
  the note (it's ephemeral; the real transcript is written when you stop).
- **The note** — each note has a title, a "Manual notes" box (type your own
  notes during the meeting; they're folded into the generated note), the
  AI-generated body, and an expandable **Transcript** with timestamps and
  speaker labels.
- **Speaker names** — turns are labeled by voice. Enroll voices under
  **Dictation → Voice profiles** and Arya uses real names instead of "Speaker 1".
- **Folders** — group notes. Use "All notes" or a folder to filter; "+ Folder"
  to make one.
- **Recovery** — if the app is killed mid-recording, a banner offers to
  **Recover** valid saved audio or **Discard** it. Recovery includes recordings
  interrupted during finalization. Bytes never written, incomplete final frames,
  disk failures and hardware capture gaps cannot be reconstructed.
- **Retry** — if a note fails to process, open it and press Retry; it re-runs
  from the saved audio.

---

## Agent — chat and a local AI agent

A conversational AI that can also *do* things on your Mac.

- **New session** — pick a model from the dropdown. Ollama models use your
  configured endpoint; they run locally only when that endpoint is on your Mac.
  Cloud models appear when their provider is configured.
- **Chat** — type and send. Completed text segments appear after privacy
  filtering. Raw provider reasoning and raw tool payloads are not retained in
  the conversation log.
- **Tools** — the agent can read and write files in its own workspace, run
  shell commands, generate images, and **search your workspace** (your notes,
  transcripts, and dictations). Tool activity shows inline.
- **Approvals** — risky actions (running a command, writing outside the safe
  area) pause and ask you: **Allow once**, **Allow for session**, or **Deny**.
  Review the requested operation before granting access.
- **Sandbox** — by default the agent runs in a kernel-enforced write-jail: it
  restricts built-in tool writes to its workspace. External MCP servers have
  their own capabilities and may affect external systems.
- **Steer / Stop** — while it's working you can type a nudge and press Steer to
  redirect it, or Stop to cancel. Built-in subprocess groups are terminated;
  an external MCP action may continue after cancellation, which Arya reports.
- **Branch** — "Branch here" on any message forks the conversation from that
  point so you can explore an alternative.
- **/image** — type `/image a red bicycle` in the composer to generate an
  image directly (needs a cloud image model configured).

---

## Search — ask across your whole workspace

Semantic search over everything you've captured.

- **Reindex** — build (or rebuild) the local search index over your notes,
  meeting transcripts, dictation history, and agent sessions. Run this once,
  and again after you've added a lot of new content.
- **Search** — type a natural-language question ("when's the budget meeting?",
  "what did we decide about the launch?"). It finds passages by *meaning*, not
  just keywords, and ranks them with the source they came from.
- The index stays on your Mac. Embedding requests send text to the configured
  Ollama endpoint, which may be remote. The agent uses this index through its
  search_workspace tool.

---

## Knowledge — chat with your books

Collections of your own documents (PDF, EPUB, Word, Markdown, spreadsheets,
images, pasted text) that you ask questions of. Answers come from those documents
only, with a citation on every statement.

- **Add documents** — use **Add documents**, **Paste text**, or drop files anywhere
  in the window. Each one shows its progress: *Queued → Reading → Indexing n%*.
  Once it reads *Searchable* you can ask about it. Arya then writes summaries of
  its chapters and of the whole book in the background (*Summarizing n/m*); **Stop**
  ends that early, and the document stays searchable. A damaged file shows why it
  failed and keeps its original, so **Reindex** can try again.
- **Ask** — type a question. The answer streams in as the model writes it. When it
  finishes, Arya checks every statement against the passages it cites and removes
  any that cite nothing or a passage that doesn't exist. Click a citation such as
  `D2` to see the exact passage, its pages and its section. If your documents don't
  contain the answer, Arya says so instead of guessing.
- **Mode** — *Lookup* answers only with what your documents say. *Apply* builds
  something new from them (a menu, a plan, a routine) and keeps three parts apart:
  **From your books** (cited facts), **Applied by Arya** (its own choices, each
  naming the principle it applies; not from your books), and **Not covered by your
  books** (what the request needs that your documents don't contain). *Auto* lets
  Arya pick per question.
- **Model** — the local Ollama model that answers; each collection remembers the last
  one used. Knowledge needs Ollama running, with an embedding model and a chat model
  installed (the default chat model is `gemma4:26b-a4b`).
- **Documents** — in a narrow window, the documents open in a drawer over the chat.
  Press Escape or click beside the drawer to close it.
- The index, summaries and chats stay on your Mac. Questions and passages go to the
  configured Ollama endpoint. The first search downloads a reranking model (about
  1 GB) once; until it finishes, results use the basic ranking.

---

## Routines — scheduled agent tasks

Have the agent run something on a repeating schedule.

- **Add a routine** — give it a title, the prompt you want the agent to run, a
  model, and an interval ("every 60 minutes").
- Arya runs it automatically on that interval, starting a fresh agent session
  each time.
- **History** shows each run and its result. **Pause/Resume** to toggle it,
  **Delete** to remove it.
- Example: "Every morning, summarize yesterday's meeting notes" (on a local
  model, this does not incur a cloud provider charge).

---

## MCP servers — connect external tools

MCP (Model Context Protocol) servers are external programs that give the agent
extra tools — a filesystem browser, a web API, a database, etc.

- **Add a server** — enter a name, the command to launch it, and any arguments
  (for example `npx` with the args for a published MCP server). Arya asks you
  to confirm before launching it, since it's an external process that gains
  tool access to the agent.
- Once connected, its tools appear to the agent (namespaced), and — like the
  built-in tools — calling them pauses for your approval.
- **Remove** disconnects and forgets the server.
- Only add servers you trust; their tools can act on your behalf.

---

## Dictation — talk, and it types for you

System-wide voice-to-text for compatible text fields.

- **Preparation** — download the selected speech model in **Account → Models**
  before dictating. A missing model is reported before capture begins. Downloads
  show progress and can be cancelled and retried.
- **How** — hold **Right Shift**, speak, then release. A quick double-tap starts
  hands-free capture; press again or use Stop to finish. Custom shortcuts and
  push-to-talk/toggle modes are configurable. Keep the original field focused.
- **Permissions** — microphone access captures audio. **Input Monitoring** is
  needed for Right Shift; **Accessibility** is needed for external insertion.
  A grant does not establish that every target app supports reliable readback.
- **Polish** — Raw keeps recognized wording, Clean applies mechanical rules,
  and Polished uses your configured model and may rewrite text. Translation
  follows its selected local/remote/cloud provider.
- **Dictionary** — add “heard as → replace with” entries for names and jargon.
- **History and recovery** — recognized text is checkpointed before optional
  processing and paste. Delivery is labelled confirmed, unconfirmed, or failed.
  If a database write fails, Arya uses a local recovery file and retries when
  history is loaded or the app restarts. If both stores fail, the HUD keeps the
  transcript visible: copy it before dismissing or quitting. No storage system
  can promise recovery after an unsaved process/hardware failure.
- **Unconfirmed insertion** — first inspect the original field. Copy from the
  HUD/history and paste manually only if needed; retrying blindly can duplicate
  text already accepted by an app that offers no reliable acknowledgement.
  When the transcript is safely saved in history, this notice closes after
  eight seconds. Delivery failures, capture-limit warnings and storage problems
  remain visible until dismissed.
- **Capture limit** — dictation stops explicitly at five minutes or its raw
  memory bound (whichever comes first). It preserves the beginning and reports
  the limit. Start another dictation to continue; recordings use the separate
  meeting workflow.
- **Older history** — use Load older to page beyond the most recent 200 rows.
  History refresh is independent of model/dictionary/settings availability.
- **Kept audio and re-transcribe** — so a wrong or undelivered transcript is not
  lost for good, Arya keeps the audio of a dictation on this Mac (never uploaded)
  in the app data folder, in `dictation-audio`. It keeps the audio of dictations
  that were not confirmed as inserted, plus your 10 most recent dictations, and
  deletes the rest. Deleting a dictation, or **Clear all**, deletes its audio.
  A row that still has audio shows **Re-transcribe**, which replaces the row's text
  with a fresh transcript (nothing is pasted). A dictation that was cut short by a
  crash comes back as a failed entry you can re-transcribe.
- **Voice profiles** — enroll speakers for meeting transcript labels.
- **Offline** — installed speech models and mechanical cleanup work offline.
  Ollama must be running on this Mac with installed models for local model
  processing; a remote endpoint, cloud translation, or network tools need a connection.

---

## Account & appearance

- **Account** — manage speech models, Ollama connectivity and optional cloud
  provider keys. Cloud requests are billed by the selected provider; Arya does
  not provide a separate credit balance.
- **Theme** (sidebar footer) — System, Light, or Dark. "System" follows macOS.

---

## Permissions Arya may ask for

Grant only the permissions for features you use. A missing permission can prevent capture or external insertion; inspect the reported status instead of assuming success.

| Permission | Enables | When asked |
|---|---|---|
| Microphone | Recording & dictation | First recording/dictation |
| Input Monitoring | Right Shift dictation trigger | System Settings → Privacy & Security → Input Monitoring |
| Accessibility | Dictation pasting into apps | Dictation settings → Open System Settings |
| Screen & System Audio Recording | Meeting mode (system audio) | First meeting recording |
| Calendar | Meeting titles & attendees | Calendar prompt |

## What's local vs. cloud

- **On this Mac:** audio capture, speech recognition, document extraction, stored
  notes/history and the search index. Local text and recovery files rely on your
  macOS account/storage protections; they are not an application-encrypted vault.
- **Ollama:** prompts, document chunks for embeddings, summaries and chat context
  go to the configured URL. The default loopback URL stays on this Mac; a remote
  host receives that data. The Account screen shows the endpoint.
- **Cloud:** when selected, prompts and relevant context go directly to the
  selected provider using your key. Keys are stored through macOS Keychain.
- **Agent/MCP tools:** may access files or networks according to their approval
  and sandbox rules. A local model does not make a network tool offline.

## Durable editing and recording results

Notes and mind maps keep unsaved drafts per document and serialize their writes.
A revision conflict preserves your draft for review/recovery instead of overwriting
newer content. Malformed saved mind maps are shown as errors and are not autosaved
as blank maps.

Each recording session has its own transcript and generated result. Existing
authored notes and edits made during processing are preserved. Review a generated
result and create a separate summary note when automatic insertion would overwrite
content. Interrupted recordings are reconciled using the actual audio artifacts,
including sessions whose WAV files were finalized before their database update.

## Imports and document limits

Notion imports report failures per page and distinguish already imported pages;
cancellation stops between atomic pages, so the export can be retried. Symlinked
paths are skipped. Document parsing runs in a bounded worker with explicit file,
expanded-content, text, page and cell limits. A rejected/failed document remains
visible with an error; it is not counted as a successful empty import.
