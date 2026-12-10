# Crab Code Architecture

Crab Code is a Rust workspace split into crates with one responsibility each. This document describes the layer model, the dependency rules, what each crate owns, and the mechanisms that cut across crates. It deliberately leaves out file layouts, type definitions, and dependency lists; `Cargo.toml` and the code are the source of truth for those.

---

## 1. Layer Model

The workspace has four layers. A crate may depend only on crates in lower layers, plus the same-layer exceptions in §2.

| Layer | Crate | Responsibility |
|-------|-------|----------------|
| **4 Entry** | `cli` | Binary entry point: argument parsing and dispatch to a front end or management subcommand |
| **3 Engine** | `engine` | The raw query loop: model request, streaming, tool execution, stop conditions |
| | `agents` | The session runtime shared by every front end, plus prompt assembly, bootstrap, and multi-agent orchestration |
| | `tui` | Interactive terminal front end |
| **2 Service** | `api` | LLM provider clients behind one backend type |
| | `tools` | Tool registry, the permission-gated executor, and the built-in tools |
| | `commands` | Slash command trait, registry, and built-in commands |
| | `hooks` | Lifecycle hook executor |
| | `mcp` | MCP client connections and an MCP server that exposes local tools |
| | `acp` | Agent Client Protocol server for editors |
| | `fs` | Glob, grep, and diff primitives |
| | `sandbox` | Process confinement for shell commands |
| | `session` | Conversation state, compaction, persistence, cost accounting, file history |
| | `skills` | Skill model, discovery, registry, and built-in skills |
| | `plugin` | Discovery of Claude Code–format plugin packages |
| | `memory` | File-based cross-session memory and project instruction files |
| | `team` | Domain-pure multi-agent primitives: roster, mailbox, bus, teammate backend |
| | `cron` | Scheduling primitives: one-shot, interval, and cron jobs |
| **1 Foundation** | `core` | Domain model: messages, events, the `Tool` trait, permission types and logic, work queue, job registry |
| | `utils` | Generic helpers: paths, text, ids, time, logging setup, subprocess spawning |
| | `config` | Layered configuration: load, merge, validate, write back; persisted permission rules |
| | `auth` | Credential resolution, OS keychain, OAuth tokens, cloud provider signing |

`xtask` holds build tooling and is not shipped.

---

## 2. Dependency Rules

1. **Downward only.** Upper layers depend on lower layers. Reverse dependencies are prohibited.

2. **Layer 1 has an internal order.** `core` and `utils` have no internal dependencies. `config` builds on them, and `auth` builds on `config`.

3. **Layer 2 splits into aggregators and leaves.**
   - Aggregators may depend on leaf services in the same layer: `tools` → `fs`, `sandbox`, `mcp`, `cron`, `hooks`; `session` → `memory`.
   - Every other Layer 2 crate is a leaf (`api`, `commands`, `hooks`, `mcp`, `acp`, `fs`, `sandbox`, `skills`, `plugin`, `memory`, `team`, `cron`). Leaves must not depend on each other.

4. **Layer 3 is a chain: `engine` → `agents` → `tui`.** `agents` wraps `engine`, and `tui` wraps `agents`. Skipping a link (`tui` → `engine`) is prohibited. Chain crates may use any Layer 2 or Layer 1 crate directly.

5. **Cross-layer coupling goes through traits defined in the lower crate.** `core` defines the `Tool` trait and `tools` implements it. `session` defines the client it needs for LLM-backed compaction, and `agents` implements it, so `session` never depends on `api`. `acp` defines a handler trait that the session runtime implements, so it embeds no agent. The MCP server serves whatever `Tool` objects it is handed, so `mcp` does not depend on `tools`.

6. **`cli` contains no business logic.** It parses arguments and dispatches. Assembly shared by front ends lives in `agents`.

---

## 3. Crates

### 3.1 Layer 1: Foundation

**utils.** Helpers with no domain knowledge: path handling, text utilities, id generation, time, logging initialization, and subprocess spawning. It has no internal dependencies and knows nothing about tools, sessions, or sandboxing.

**core.** The shared vocabulary of the workspace: messages and content blocks, model identifiers, the event type that runtimes emit to front ends, the `Tool` trait and tool context, hook trigger kinds, the work queue agents claim tasks from, and the registry of running background jobs. It also holds the permission model as pure logic: modes, user policies, rule grammar, path checks, and the decision type. `core` performs no I/O. Anything that reads files, the environment, or the network lives in a higher crate.

**config.** Resolves one effective configuration from layered sources. File layers (defaults, plugin contributions, user, project, local, an explicit config path) and runtime layers (environment, CLI flags) are merged as raw values in priority order, then deserialized once. It also writes settings back without losing formatting, and it owns persistence of permission rules and their audit trail. It does not interpret hooks, run plugins, or hold secrets resolved from outside the config files.

**auth.** Resolves the credential for the active provider through an ordered chain. The first non-empty source wins: environment variables, the config file, a user-supplied key helper script, the OS keychain, then stored OAuth tokens. Cloud provider authentication (request signing for Bedrock, token exchange for Vertex) sits behind cargo features. `auth` does not make model requests.

### 3.2 Layer 2: Services

**api.** Talks to LLM providers. Anthropic Messages and OpenAI-compatible Chat Completions are two independent clients with their own wire types. They are not forced behind one lowest-common-denominator trait. A single backend enum dispatches between them at compile time, so every provider is handled in an exhaustive match. Bedrock and Vertex reuse the Anthropic client with different auth and transport, behind cargo features. Both clients convert to provider-neutral request and stream-event types. The crate also owns retry classification, rate-limit handling, and model capability data. It knows nothing about conversations or tools beyond their wire shape.

**tools.** Owns the tool registry, the built-in tools, and the executor. Every tool call goes through the executor's single permission gate (§4.2), whichever entry point invokes it, streaming or not. MCP tools are adapted into the same `Tool` trait, so the gate and the loop treat them like built-ins. Shell tools derive a sandbox policy from the permission mode and run through `sandbox`. Oversized tool output is stored aside and replaced with a preview before it reaches the model. Registries can be filtered by name, which is how agent definitions and multi-agent roles restrict tools.

**commands.** Defines the slash command trait and registry, and the built-in commands. A command never mutates front-end state directly. It returns a message or a declarative effect, and the front end applies the effect. This keeps commands independent of any one front end and of the session runtime.

**hooks.** Runs user-defined hooks at lifecycle points (§4.3). It implements the Claude Code hook protocol: a hook is a shell command that receives a JSON payload on stdin and answers through its exit code or a JSON object on stdout. `hooks` executes hooks and merges their results. It does not decide where hooks fire. The engine, the tool executor, and the runtime call it at their own lifecycle points.

**mcp.** Connects to configured MCP servers, discovers their tools, prompts, and resources, and forwards calls. Stdio and HTTP connections use the `rmcp` SDK. A WebSocket transport is implemented in the crate. Dropped connections reconnect with backoff. The crate also contains an MCP server that exposes a set of tools to external MCP clients over stdio or SSE. It depends only on `core`: turning MCP tools into registry entries happens in `tools`, and turning MCP prompts into skills happens in `agents`.

**acp.** Implements the agent side of the Agent Client Protocol on the upstream ACP SDK, so editors can spawn `crab` as a child process and drive it over stdio. It owns the wire protocol, the per-session registry, cancellation, and translation of runtime events into ACP notifications. The agent itself is behind a handler trait implemented on top of the shared session runtime.

**fs.** Search and diff primitives used by the glob, grep, and edit tools. Each module is independent, and none of them spawns processes.

**sandbox.** Turns a policy plus a raw command invocation into a confined, spawnable process. The backend is chosen at compile time by target OS: Landlock on Linux and `sandbox-exec` profiles on macOS. Windows and other platforms run commands unconfined, and Windows logs a warning. The policy is derived from the permission mode, and sandboxing can be switched off globally. `sandbox` does not decide whether a command may run. The permission gate does.

**session.** Owns the state of one conversation: the message list, token and cost accounting, context-window tracking, compaction (§4.5), transcript persistence and resume, and per-file history snapshots taken before edits so changes can be rewound. Session-level permission grants are saved with the transcript and restored on resume. It does not call the model directly.

**skills.** Defines the skill model (a prompt template with triggers), parses skill files with frontmatter, and keeps the registry used for lookup and slash invocation. Built-in skills are compiled in. The crate does not depend on `mcp` or `hooks`. It accepts primitive inputs, and the bridge that turns MCP prompts into skills lives in `agents`.

**plugin.** Discovers installed plugins in the Claude Code package layout and collects their components (commands, agent definitions, skills, hooks, MCP server configs) for registration at startup. It only reads packages. It executes nothing.

**memory.** File-based memory that persists across sessions, stored as markdown files with frontmatter. It guards memory paths against traversal and discovers project instruction files (`AGENTS.md` and rule files) at global, user, project, and nested-directory levels. `agents` injects both into the system prompt.

**team.** Multi-agent primitives with no engine, API, or session coupling: the team roster and its topology, the mailbox router, the message bus, retry policies, and the teammate backend abstraction. The backend owns the roster, so every spawned agent is a roster member. The agent loop that a teammate runs lives in `agents`.

**cron.** A scheduler for one-shot, interval, and cron-expression jobs with a queryable snapshot of pending work. It holds no tool or session logic. The cron tool in `tools` is its consumer.

### 3.3 Layer 3: Engine

**engine.** The raw loop that turns a conversation, a backend, and a tool executor into a stream of events. It sends the request, streams the response, starts concurrency-safe tool calls as soon as their input is complete, runs the rest after the stream ends, appends results, and repeats until a stop condition holds. Stop conditions include the model finishing without tool calls, turn limits, and an optional spend cap checked before each model request. It fires the tool, stop, and compaction hooks, and it triggers automatic compaction when the context fills. It does no system prompt assembly, holds no front-end state, and does not orchestrate teams.

**agents.** The single session runtime that every front end drives: the TUI, print mode, and ACP. The runtime owns the conversation, the executor, cost tracking, file history, the session's team, and the permission handler, and it reports progress to the front end as `core` events. `agents` also holds the shared bootstrap. That bootstrap resolves configuration, merges hooks, connects MCP servers, builds the tool and skill registries (including MCP prompts as skills), and restores resumed sessions. Other parts: system prompt assembly (instructions, memories, git and PR context), agent definitions (built-in, user, plugin), the LLM-backed compaction client, the teammate runtime, and Coordinator Mode (§4.4).

**tui.** The interactive front end, built on ratatui and crossterm. It renders the conversation inline (§4.6), handles input, keybindings (with user overrides and a vim mode), themes, markdown and syntax highlighting, overlays, and permission prompts. Slash commands come from `commands`, and the TUI applies their effects. It drives the session through `agents` and never reaches into `engine`.

### 3.4 Layer 4: Entry

**cli.** The `crab` binary. It parses arguments and dispatches to the interactive TUI (the default, behind the `tui` feature), print mode for a single non-interactive prompt, ACP mode, MCP server mode, or a management subcommand (sessions, config, auth, plugins, permissions, and others). Each path calls into library crates. Assembly and session behavior live in `agents`.

---

## 4. Cross-Cutting Mechanisms

### 4.1 Query Loop and Front Ends

All front ends share one path: front end → `agents` session runtime → `engine` query loop → `api` and `tools`. Front ends differ only in how they present events and how they answer permission prompts. A behavior added to the runtime therefore applies to every front end.

### 4.2 Permission Model

- Every tool call passes through one permission gate in the tool executor. No entry point bypasses it, including streaming execution and the dedicated shell path.
- The decision is pure logic in `core`. The deny list wins first. Read-only and explicitly allowed tools pass. Everything else is decided by the permission mode. The default mode prompts. The more trusting modes auto-allow in-project edits or operations, and the most permissive allows everything not deny-listed. Plan mode denies every mutation, and the non-interactive mode turns every prompt into a deny.
- When the decision is "ask", permission-request hooks run first and may allow or deny. Otherwise the front end's permission handler asks the user. With no handler installed, the gate fails closed unless the caller explicitly marked the session as unattended.
- A rejection becomes a tool error that the model sees. It does not abort the turn.
- "Always allow" grants are session-scoped and travel with the transcript. Permanent rules are persisted by `config`.
- Sandboxing is a second, independent layer: it confines commands that the gate already allowed.

### 4.3 Hook Model

- Hooks are shell commands that follow the Claude Code hook protocol: JSON on stdin, a reply through the exit code or JSON on stdout. All matching hooks for an event run concurrently, and their results merge into one action.
- Hooks fire at lifecycle points owned by different crates: tool use (before, after, on failure) and compaction in `engine`, permission requests in `tools`, prompt submission, session start and end, file and config changes, and subagent and task events in `agents` and the front end.
- Results act on the operation that triggered them. A pre-tool hook may block or modify the input. A permission-request hook may resolve the prompt. A stop hook may send the loop around again.
- Hook definitions come from layered settings and from plugins, and the bootstrap merges them into one executor per session.

### 4.4 Multi-Agent Model

- Every session has one implicit team and one runner that owns it. There is no separate team lifecycle.
- Ephemeral and resident teammates share one spawn path, so registry filters, model overrides, permission limits, and turn limits apply the same way. An ephemeral teammate's result is folded into the parent conversation when it finishes. A resident teammate keeps running and reports later.
- Teammates run in-process as async tasks. A teammate that exits without a result produces a synthesized failure, so a turn never blocks on a teammate that will not report.
- Messages route through the team mailbox. The topology decides which pairs may talk: leader-worker by default (teammates answer only the main agent), or peer-to-peer when enabled.
- Teammates cannot spawn teammates. The agent tool is removed from every teammate registry, because nothing else bounds the recursion.
- A teammate's permission mode is capped at its parent's. Its prompts go through the session's permission handler, so they appear in the main front end. Concurrent requests for the same tool are coalesced into one prompt.
- One work queue per session is shared by every registry the runtime builds. Claiming a task checks and takes ownership atomically.
- Coordinator Mode is an opt-in overlay. The coordinator keeps only delegation and queue tools and receives a coordination prompt, and workers run with a restricted tool set.

### 4.5 Context Management

- The engine tracks context usage against the model's window and compacts automatically past a threshold. The user can also compact on demand.
- The strategy escalates with context usage: trimming old tool output first, then summarizing earlier history with the model, and truncation as the last resort. Summaries are injected as marked messages, so resume can recognize and render them as a boundary.
- Compaction fires pre- and post-compaction hooks.

### 4.6 TUI Rendering Model

- The TUI uses an inline viewport by default. It does not enter the alternate screen and occupies only the bottom rows of the terminal.
- Finalized history is written into the terminal's native scrollback, so scrolling, selection, and search are the terminal's own. Terminals without reliable scroll-region support get a newline-based fallback, chosen by probing at startup.
- Streaming assistant output is committed to scrollback line by line. Lines inside an unclosed code block are held until the closing fence arrives, so scrollback never contains half-rendered markup.
- Thinking output is hidden from the transcript by default and only updates the status indicator. Setting `CRAB_SHOW_THINKING` shows it.
- The alternate screen is used only for overlays that need a full-screen takeover.

---

## 5. Design Principles

| # | Principle | Description | Rationale |
|---|-----------|-------------|-----------|
| 1 | **core has no I/O** | `core` holds pure data structures, traits, and logic. File, network, environment, and process access live in higher crates. | Any front end can reuse it, and its tests need no mocking. |
| 2 | **One concept, one name, one path** | Each domain type has one name and one canonical import path. | Prevents parallel vocabularies and drift between copies. |
| 3 | **tools is its own crate** | Built-in tools carry most of the compile cost and churn. | Changing one tool does not recompile unrelated crates. |
| 4 | **fs and sandbox are separate** | `fs` handles file content, and `sandbox` handles command confinement. | Search tools need no process machinery, and shell tools need no glob engine. |
| 5 | **api and session are layered** | `api` only talks to providers, and `session` owns conversation state. | Swapping or adding a provider does not touch session logic. |
| 6 | **The TUI is optional** | `cli` compiles `tui` behind a feature. Print mode and ACP work without it. | Other front ends can reuse everything below Layer 3's presentation link. |
| 7 | **Feature flags gate optional dependencies** | Cloud providers compile only when enabled. | Smaller default builds and faster compiles. |
| 8 | **Workspace dependencies unify versions** | All crates take third-party versions from the workspace manifest. | Avoids version conflicts and duplicate compilation. |
| 9 | **Binaries only assemble** | `cli` parses and dispatches, and all behavior lives in library crates. | New entry points reuse the same runtime instead of re-implementing it. |
| 10 | **Upstream references stay in docs, not code** | Architecture docs may cite reference implementations. Code comments, identifiers, and test names must not. | Keeps research material separate from shipping code. |
