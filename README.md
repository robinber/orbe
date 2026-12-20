# Orbe

Orbe is a planned Rust app for macOS that lets you talk to coding agents with a keyboard shortcut. Start a task, close the microphone, and come back later to ask the same agent how it went.

**Status** · The Rust workspace tracks turns in a single conversation. Tests use a simulated runtime. The text client, persistence and voice interface are still planned.

## A conversation across two sessions

Imagine asking for a review before stepping away from your desk.

> **You** — Ask two agents to review this branch. One checks concurrency, the other checks test coverage. Keep the review read-only.
>
> **Orbe** — Codex started both reviews. You can close the microphone.

Later, after restarting Orbe, you press the shortcut again.

> **You** — What still needs my attention?
>
> **Orbe** — The coverage review is complete. The concurrency reviewer found a possible race during shutdown.
>
> **You** — Ask that reviewer for a minimal reproduction.

The last request should reach the original coordinator with its review context intact. Restarting Orbe should never launch a second review.

## How it fits together

```text
Text client → Orbe → Codex App Server
                │       ├── Terminal and tools
                │       └── Orca (optional delegation)
                └── Local session references
```

Orbe will own the conversation and track its workspace. Codex will reason about requests and run tools. If a task calls for extra agents, Orbe can delegate it to Orca and keep the original conversation open. A single-agent conversation will run without Orca.

A voice session, a coordinator turn, and a background task can all end at different times. Closing the microphone should leave work running. A completed turn might only acknowledge a request. Orbe should report completion only when the coordinator has a result.

## Roadmap

Each milestone has a concrete test.

| Milestone | Scope | How to verify it |
| --- | --- | --- |
| **V0 · Text** | Connect to a local Codex App Server. Store session and request references in SQLite through SQLx. Delegate to Orca when available. | Send a task, exit Orbe, reopen it, and follow up in the same chat without resending the task. |
| **V1 · Voice** | Add a macOS shortcut, a microphone indicator, and spoken replies through GPT-Live. | Ask for a review, close the voice session, and retrieve the result by voice later. |
| **V2 · Projects** | Keep separate conversations for multiple projects. | Switch between two active reviews. Ask for clarification when “continue” could refer to either. |
| **V3 · Routing** | Add Gemini Live as a second voice provider. Evaluate Gemini Decision 2 for choosing between existing sessions, a new task, and a clarification. | Replay ambiguous requests against known targets and measure wrong-session routing before enabling automatic selection. |
| **V4 · Context** | Add optional screen context and notifications for decisions that need attention. | Request help with the current window, revoke access, and continue by voice alone. |
| **V5 · Local voice** | Explore a locally hosted speech backend. | Compare response latency, interruption handling, and task accuracy on the same spoken requests. |

## Development

Clone the repository with its pinned [Rust Strict](https://github.com/robinber/agent-skills-rust) skill.

```sh
git clone --recurse-submodules https://github.com/robinber/orbe.git
cd orbe
```

For an existing checkout, run `git submodule update --init .agents/skills/rust-strict`. For Rust and Cargo work, follow the pinned skill in `.agents/skills/rust-strict/SKILL.md`.

With Rust 1.100 or later, run the simulated conversation tests locally.

```sh
cargo test --locked --workspace
```

These tests need no agent installation, network service or credentials.

## License

[Apache License 2.0](LICENSE)
