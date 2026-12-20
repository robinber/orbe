# Orbe

Orbe is a planned Rust app for macOS that lets you talk to coding agents with a keyboard shortcut. Start a task, close the microphone, and come back later to ask the same agent how it went.

**Status** · Roadmap only. There is no executable yet. The first milestone will test session recovery through a text interface.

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
Keyboard shortcut → Voice session → Orbe → Codex in Orca
                                      │        ├── Terminal and tools
                                      │        └── Worker agents
                                      └── Local session references
```

Orbe will keep track of which project, coordinator, and request belong together. Codex will plan the work and use its existing tools. Orca will manage the workers and deliver their results to the coordinator.

A voice session, a coordinator turn, and a background task can all end at different times. Closing the microphone should leave work running. A completed turn might only acknowledge a request. Orbe should report completion only when the coordinator has a result.

## Roadmap

Each milestone has a concrete test.

| Milestone | Scope | How to verify it |
| --- | --- | --- |
| **V0 · Text** | Start or attach to a Codex chat through the Orca CLI. Save the session and request IDs locally. | Send a task, exit Orbe, reopen it, and follow up in the same chat without resending the task. |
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

## License

[Apache License 2.0](LICENSE)
