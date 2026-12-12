# Diagramon - Multi-format Diagram Editor

[中文文档](README.zh-CN.md)

A **local-first** multi-format diagram editor: **Mermaid**, **Graphviz DOT**, **D2**, **drawio**,
**Excalidraw** and **PlantUML** in one window — edit, live-preview and convert between them. The AI does not draw a
separate picture in another tab: it works on **the same source you are editing**, reads the diagram you
have open, writes back code you can diff, roll back and review, and gets the failing line and column back
to repair when a render breaks. Rendering, validation and conversion all run on your machine, and content
leaves it only when you use AI, only to the endpoint you chose.

**Desktop**: Windows 10/11 (x64) · macOS 12.3+ (Universal / Apple Silicon) · Linux (x64, AppImage or deb) — **Web**: <https://app.diagramon.com>

Download: <https://www.diagramon.com/download/> · Releases: <https://github.com/westsource/diagramon/releases>

## Problems it solves

Today's AI diagramming gets you **a picture quickly, and a diagram you can keep maintaining almost never.**

**1. AI hands you *a picture*, not *a picture you can change*.** You get a PNG in a chat, or an SVG nobody
wants to read; moving one node means describing the whole diagram again, and there is nothing to diff,
nothing to roll back, nothing to commit — review means sending a screenshot.

**2. The conversation and the diagram live in different places.** The diagram is a file on your machine,
the conversation is in some web page; the model cannot see the document you are editing and can only
redraw it from your description. Lose the context and dozens of turns of alignment are gone.

**3. Generated syntax often does not run — and nobody says which line.** Models remember outdated Mermaid
and DOT syntax: an arrow points the wrong way, a node name collides with a keyword, D2's stroke width is
out of range. The tool answers "render failed" and the investigation is yours.

**4. Once it is generated, collaborating is hard.** You cannot see what changed in this version, accept
half of it, change just one branch, or ask it to follow your colours, flow direction and naming habits —
every round feels like the first day of working together.

**5. You cannot see what went out, or where it went.** The whole document goes to one fixed service by
default, the key sits in a browser, and token spend cannot be attributed; an architecture diagram with real
service names and internal hostnames simply cannot be handed over.

## How we solve them

**1. What AI produces is source code, not a screenshot.** All six formats land on disk as text (`.mmd` /
`.dot` / `.d2` / `.puml` / mxfile XML / scene JSON), so what the AI wrote can be diffed, rolled back, committed and
reviewed — the precondition for a human and an AI maintaining the same diagram.

**2. The AI reads the diagram you are editing.** A document has exactly one chronological conversation,
shared by generate / vision / review / explain; review sends the complete current source and asks for the
complete modified source, and Apply takes the last non-empty fenced block — so Apply can never leave half a
diagram, and the conversation never lives apart from the file.

**3. Generated means validated, and errors go back to the model.** Problems are parsed and reported by the
graphics engines themselves, with the real line (and column, for Mermaid), and that same location is fed
back for repair; a failed render is auto-fixed once, up to 3 rounds, stopping early after two identical
errors. An unavailable engine or an oversized document is labelled **degraded** — "not checked" is never
reported as "passed".

**4. The human keeps the final say.** The AI only rewrites the version the AI itself wrote — syntax errors
you introduce by hand are never overwritten behind your back; apply, retry and edit-and-resend are explicit
actions; a lossy conversion lists what did not migrate and counts nodes and edges on both sides, telling you
how many went missing.

**5. Boundaries, cost and style are yours.** Members use the official gateway, or BYOK talks straight to your
own model (OpenAI-compatible / Ollama / self-hosted). Keys live inside the Rust process only (DPAPI on Windows, Keychain on macOS, Secret Service keyring on Linux)
and never reach the front end; content goes out only when you actively use AI and only to the
endpoint you chose, with the payload shown before the first send; usage counts only tokens the provider
actually reports. Want it to draw the way you do? Preferences go into long-term memory and only take effect
once you confirm them. Colours do not come from the model either: it only tags "this is the main path /
decision / data / external / failure", and the palette turns those tags into values — switching schemes never
rewrites a character of your source. And to end up with something draggable, AI output can land in any of the six
formats — drawio / Excalidraw are converted by the carrier page, so the result is an editable canvas, not a
static picture.

## Screenshots

![Main window](screenshots/01-main-light.png)

![AI image recognition](screenshots/02-ai-vision.png)

![drawio canvas](screenshots/03-drawio-canvas.png)

![Excalidraw canvas](screenshots/04-excalidraw-canvas.png)

![Dark theme](screenshots/05-dark-preview.png)

![Cloud documents](screenshots/06-cloud-docs.png)

![Account and AI credits](screenshots/07-cloud-account.png)

![D2 preview](screenshots/08-d2-preview.png)

## Features

### Editing
- **Six formats, many tabs** — `Mermaid` (`.mmd` / `.mermaid`), `Graphviz DOT` (`.dot` / `.gv`), `D2`
  (`.d2`), `drawio` (`.drawio`), `Excalidraw` (`.excalidraw`) and `PlantUML` (`.puml` / `.plantuml` / `.iuml`) side by side; overflowing tabs scroll into
  view, respond to the wheel and fade at both ends, and `Ctrl+Tab` / `Ctrl+PgUp` cycle through them
- **Swimlanes** — Mermaid 12's `swimlane-beta` header works as-is: each top-level `subgraph` is a lane and
  nodes/edges keep flowchart syntax. Swimlane diagrams use the fixed `swimlane` layout (no top-bar layout
  button that could not change anything) and convert to DOT / D2 / Excalidraw, where lanes become clusters /
  containers. drawio's bundled importer does not recognise the header — the conversion dialog says so instead
  of failing silently
- **Engine-level syntax checking** — problems are parsed and reported by the graphics engines themselves,
  with the real line (and column, for Mermaid); clicking a problem jumps the caret to that spot and marks
  the line. D2 is really compiled by its bundled wasm; drawio / Excalidraw get structural validation. An
  unavailable engine or an oversized document is labelled **degraded** — "not checked" is never reported as
  "passed"
- **Outline and current scope** — nodes and the `subgraph` / `cluster` / D2 container tree are derived from
  the body; clicking scrolls the source there. Canvas documents get a group/node outline that selects and
  centres the item. The status bar shows the enclosing container at the caret
- **Colours are visible in the source too** — a node that will be coloured gets a swatch on the left of the
  line where it first appears, in exactly the colour it will render with; nodes with hand-written colours
  (skipped by design) get a dashed frame, and hovering shows the role and the value. The optional "row tint"
  washes the whole line in a faint role colour (off by default; switchable from the source toolbar or Settings)
- **Find & replace, undo/redo, context menu, command palette** (`Ctrl+Shift+P` / `F1`)
- **Tab behaves like mainstream editors** — spaces to the next tab stop, block indent for a selection,
  `Shift+Tab` outdents, one key press is one undo step
- **Large-document guard rails** — opening, saving or rendering a diagram beyond 400 KB / 5,000 lines asks
  once instead of silently dragging the engine down

### Preview and export
- **Source / split / preview** (`Ctrl+1/2/3`), with the source pane hideable
- **One gesture vocabulary** — wheel to pan, `Shift+wheel` horizontally, `Ctrl+wheel` zooms anchored at the
  cursor, drag to pan, double-click to fit
- **Overview map** — a whole-diagram overview plus the current viewport frame in the lower-right of the
  preview; click or drag to navigate. It hides itself while the whole diagram fits and returns as soon as
  anything is outside. It only moves the viewport, never the source, and never appears in exports
- **Unified diagram font size** — Settings can set one render-time size (px; 0 = follow the document) for
  Mermaid / DOT / D2. It affects preview and exports only, never the source; the source pane's own font
  size is a separate setting
- **"Fit" means content** — fitting uses the diagram's own bounding box in both dimensions (drawio's page
  frame is deliberately ignored); the view refits when panels, splitters or the window resize (can be
  turned off); the status bar shows the active view's zoom only
- **Layout and look on the fly** — DOT offers six layouts, D2 offers `dagre` / `elk` / `tala`, Mermaid
  offers `dagre` and `elk` (ELK is the default); Mermaid look is `classic` / `neo` / `handDrawn`. The
  controls sit in the
  preview top bar, the choice is **remembered per file**, and the diagram re-renders immediately
- **Automatic colouring (the AI tags roles, the app picks the values)** — six schemes (Pine / Indigo / Lotus /
  Olive / Ochre / Tungsten) across seven roles (main / entry / decision / data / external / failure / note).
  The AI writes roles, never hex values, so the same sentence never yields two different palettes twice;
  edges follow the scheme too (switchable in Settings). Colours are a **preview-time** effect — changing the
  scheme or the theme never touches the source; use 「Bake into source」 to make them part of the file
- **Picked on open** — when a file has no remembered scheme, one is chosen locally from the role mix and the
  labels (lots of data/storage → Indigo, several failures → Ochre, many external calls → Olive, UI wording →
  Lotus, otherwise Pine); new documents start with **None**
- **「None」 clears** — removes the generated colours from the source; with a model configured it also strips
  hand-written colours (colours only — if the structure changes, the cleanup is discarded)
- **Export** — PNG at a selectable scale or straight to the clipboard; bitmaps carry the same background
  as the preview, and a diagram past Chromium's canvas limit has its scale reduced with a note instead of
  producing an empty image
- **Render output is sanitized before mounting**, and the shell document ships a CSP that allows no inline
  script

### Canvas editing (drawio / Excalidraw)
- **The canvas *is* the editor** — drag and connect directly; neither format offers the source triple
- **Edits write back automatically** into the tab body and raise the dirty flag; saving first asks the
  canvas for its latest body, so edits inside its autosave debounce are never lost
- **Undo history survives** — switching tabs never destroys the carrier page
- **Offline by construction** — both runtimes ship inside the installer and make zero external requests

### Format conversion
- **Directions** — `Mermaid → DOT` / `Mermaid → D2` / `DOT → D2` / `Mermaid → drawio` /
  `Mermaid → Excalidraw` / `D2 → drawio` (geometry preserved, and the result stays draggable and editable)
- **One-way semantics** — the product opens in a new tab and the original file's bytes never change
- **Lossy is spelled out** — the result carries `notes` listing exactly what did not migrate, shown in the
  dialog
- **Post-conversion reconciliation** — nodes and edges are counted on both sides; a shortfall is reported as
  "N nodes / M edges missing", and when a side cannot be counted the app says exactly that
- **AI-enhanced conversion** (optional, off by default) — offered when the result is lossy or fails
  validation; one initial fix plus up to 3 correction rounds, stops early after two identical errors, and
  shows what will be sent on first use
- **`Mermaid → drawio` can re-layout with ELK**; unavailable directions are still listed, with a reason
- **The details that used to break output are handled** — edge endpoint markers, nodes named like DOT
  keywords, D2's stroke-width range, parentheses inside rounded labels, and more

### Workspace and files
- **Open a folder** — explorer tree (only extensions this app knows; `.git` / `node_modules` / `target` are
  skipped), sortable by name or last-modified time in either direction, folders-first option; Chinese names
  sort by pinyin and numbers compare numerically ("diagram 2" before "diagram 10")
- **Whole-workspace search** (`Ctrl+Shift+H` / `Alt+2`) — results stream in with line/column, click to jump,
  cancellable
- **File watching** — external changes are picked up; a collision with unsaved local edits raises a banner
  to choose "use disk version / keep mine"
- **Single instance + file associations** — double-clicking a diagram file opens it in the running window
- **Drag to open** — drop a diagram file on the window and it opens as a tab (a full-window hint while
  dragging; unsupported extensions are rejected with a message). Dropping on the AI panel still attaches
  the file as conversation context — the drop target decides
- **Autosave is off by default**, switchable in Settings (500–60000 ms); unsaved documents have a draft
  store where one corrupt file cannot take down the others
- **Path guarding** — create/rename/delete inside a workspace are root-validated and reject `..` and
  absolute paths; an optional mode limits all reads and writes to the workspace

### AI assistant
- **One timeline, four intents** — generate, vision, review and explain share one chronological
  conversation per document; each message carries an intent, shown before sending on a four-stop slider
  that you can override
- **Optional intent classification** — `Auto / Official / Custom / Off`; failures, signed-out state and low
  confidence fall back to local rules and never block sending; send is locked while a verdict is in flight,
  so a double-click cannot bill twice
- **Output format selector** — Follow current / Mermaid / DOT / D2 / drawio / Excalidraw; a different target
  opens a new tab in that format
- **Two kinds of credentials, kept separate** — the membership gateway (credential = login token) and local
  BYOK (OpenAI-compatible / Ollama / custom)
- **Vision has four entry points** — pick a file, paste with `Ctrl+V`, drop a file into the dialog, or drag
  out a region of the screen; up to two images, compressed to ≤1568 px in memory only, never written to
  disk or into the conversation record
- **External files work as context** — up to 8 files of 256 KiB each, UTF-8 text only; reference files and
  the current diagram source are worded separately in the prompt
- **Review works on the whole document** — the full source goes up and the complete modified source comes
  back, so Apply can never leave half a diagram; the last non-empty fenced block is used
- **The AI only fixes what the AI wrote** — auto-repair fires only while the body is still exactly the
  version the AI applied
- **Explain stays read-only and rendered** — Markdown with streaming, preview/source toggle; model output is
  treated as plain text, so inline HTML/scripts never run and `javascript:` links are not clickable
- **Message-level operations** — retry, edit-and-resend, delete and copy, without clearing the conversation
- **It actually remembers the conversation** — previous turns are carried into the next request
  (auto-trimmed, newest turn always kept)
- **History is persisted per document** — the "All" tab lists every conversation on this machine under three
  ownerships (document / draft / unlinked), searchable, exportable as Markdown, with 30-day pruning for
  unlinked ones; drafts and unlinked conversations are never removed automatically
- **The reasoning is visible — and collapsible** — thinking models stream their chain of thought above the
  bubble, it folds away at the end, and it is stored with the conversation
- **Long-term memory (optional)** — the AI proposes preferences and terminology as **pending** entries that
  only take effect once you confirm them, stored locally
- **Controlled tool loop (experimental)** — up to 5 steps of read document → check grammar → validate → list
  palettes, on the
  in-memory document model only; it never touches the filesystem, shell or network
- **Usage is labelled with its source** — only tokens the provider reports are accumulated; unreported
  values show `—`, never `0`, never a local estimate
- **Keys never reach the front end** — they live inside the Rust process (DPAPI on Windows, Keychain on macOS, Secret Service keyring on Linux); the
  front end only ever sees `has_key` and a mask

### Cloud
- **Login tokens go into the credential store** (DPAPI / Keychain / Secret Service) and refresh silently, so a restart does not ask you
  to sign in again
- **Account view** — email, display name, plan, role, storage usage, plus AI entitlement and credit balance
- **Cloud documents** — folder tree (empty folders included), filter, open; the save dialog lets you pick a
  target folder and create a subfolder
- **Gateway `auto` tier** — the server routes by capability and image-input needs
- **An empty `base_url` switches the cloud off entirely**; everything keeps working offline
- **No fake data, ever** — "not configured" means exactly that, "not signed in" means exactly that, and a
  balance is never invented

### Settings and updates
- **Light and dark themes** plus several accent colours, all read from CSS variables
- **Panel state is remembered** — sidebar / AI / bottom panel visibility and widths, source-pane ratio and
  recent files are restored on restart
- **Bilingual UI** — `zh-CN` and `en-US` with exactly the same key set on both sides
- **Built-in auto-update** — minisign signature verification; "up to date", "new version available" and
  "error" stay three distinct outcomes, and a failed check is never reported as "up to date"
- **Close to tray (opt-in)** — ✕ only hides the window; the tray icon brings it back or quits
- **Default Mermaid look** — a global fallback used when a document has no look of its own

## Get Diagramon

| Way | What you get | Notes |
|---|---|---|
| **Windows** | installer (`Diagramon_<version>_x64-setup.exe`) or portable ZIP | built-in auto-update; needs the WebView2 runtime (pre-installed on Win 10/11) |
| **macOS** | universal dmg (`Diagramon_<version>_universal.dmg`) or native Apple Silicon dmg (`Diagramon_<version>_aarch64.dmg`) | requires macOS 12.3+; the universal build covers Intel and Apple Silicon, the native one is smaller; in-app auto-update |
| **Linux** | AppImage (single file, self-updating) or deb | needs WebKitGTK 4.1 (Ubuntu 22.04+ / Debian 12+); the deb has no in-app updater — download the new package to upgrade |
| **Web** | <https://app.diagramon.com> | nothing to install; same account as the desktop app, sign in once in the browser |

Every release ships Windows, macOS and Linux builds side by side; downloads, checksums and release notes are on
<https://www.diagramon.com/download/>. Both macOS builds (Universal and native Apple Silicon) are attached to the GitHub and Gitee releases; the Gitee mirror is the easier path from mainland China. On Wayland the in-app screenshot is off by default (desktop
compositors lack the screencopy protocol); X11 is unaffected.

## Tech Stack

- **Language / framework**: Rust (edition 2021) + Tauri 2, running in the system WebView (WebView2 on
  Windows, WKWebView on macOS, WebKitGTK on Linux)
- **Front end**: no framework, no build chain, no CDN; the editor is a bundled CodeMirror 6
- **Rendering**: Mermaid (packaged JS) · Graphviz (WASM) · D2 (official wasm build) · PlantUML (official
  TeaVM JS build + Graphviz WASM layout) · drawio (pruned runtime) · Excalidraw (locally bundled) — all shipped in the installer and run locally
- **AI**: `reqwest` + SSE streaming in Rust; credentials in DPAPI (Windows), Keychain (macOS) or the
  Secret Service keyring (Linux)
- **Packaging**: NSIS installer (Windows), universal dmg (macOS) and AppImage / deb (Linux), with the
  rendering runtimes and front-end assets bundled

Architecture and design decisions (same-origin carriers and the custom protocol, the Rust/WebView split,
where the thresholds come from, conversion semantics, AI architecture, release discipline) are not
expanded here; they live with the internal design documents and the repository's rules file.

## Requirements

- **Windows**: 10 / 11 64-bit with the WebView2 runtime (normally pre-installed); no VC++ redistributable
  (the release build statically links the CRT)
- **macOS**: 12.3+, with universal and native Apple Silicon builds; if the system blocks the first launch, allow it in System Settings → Privacy & Security
- **Linux**: x64 with WebKitGTK 4.1 (Ubuntu 22.04+ / Debian 12+); AppImage needs nothing installed, the
  deb pulls its dependencies through the package manager
- The rendering / canvas runtimes (about 110 MB) and the front-end assets are inside the package —
  nothing extra to download

## License

Apache-2.0, see [`LICENSE`](LICENSE); third-party components and licences are listed in
[`NOTICE`](NOTICE).

## Acknowledgments

- [Tauri](https://tauri.app/) - desktop application framework (Rust + system WebView)
- [CodeMirror](https://codemirror.net/) - code editor
- [Mermaid](https://mermaid.js.org/) - Mermaid diagram rendering engine
- [Graphviz](https://graphviz.org/) / [@hpcc-js/wasm-graphviz](https://github.com/hpcc-systems/wasm-graphviz) - DOT rendering (WASM)
- [D2](https://d2lang.com/) - `.d2` diagrams (official browser wasm build shipped in the installer, MPL-2.0)
- [drawio](https://github.com/jgraph/drawio) - the `.drawio` canvas (pruned runtime shipped in the installer, Apache-2.0)
- [Excalidraw](https://github.com/excalidraw/excalidraw) - the `.excalidraw` hand-drawn canvas (MIT)
- [OpenAI-compatible API](https://platform.openai.com/docs/api-reference) - the chat protocol used by BYOK and the cloud gateway
- [Ollama](https://ollama.com/) - local large language models
