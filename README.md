# Orbe

Orbe is a planned Rust app for macOS that lets you talk to coding agents with a keyboard shortcut. Start a task, close the microphone, and come back later to ask the same agent how it went.

**Status** · The macOS text client connects to a local Codex App Server. You can stream a reply, detach during work and resume with the exact thread ID. Automatic session lookup, approval decisions, Orca delegation and voice input are planned.

## Try the text client

In one terminal, start an authenticated Codex App Server and leave it running. Use a private socket directory.

```sh
mkdir -p -m 700 "$HOME/.orbe"
codex app-server --listen "unix://$HOME/.orbe/codex.sock"
```

In another terminal, build Orbe from this checkout and run it in the project you want to discuss.

```sh
cargo build --locked -p orbe-cli
orbe="$PWD/target/debug/orbe"
cd /path/to/project
"$orbe" --socket "$HOME/.orbe/codex.sock"
```

Save the thread ID printed on startup. Send one message per line. Type `/detach` or press Ctrl-C to leave without interrupting the turn. Reconnect in the same project with the ID you saved.

```sh
"$orbe" --socket "$HOME/.orbe/codex.sock" --resume THREAD_ID
```

Orbe asks for a read-only sandbox with network access disabled and user review of untrusted commands. It checks the workspace and effective policy before sending input. This version displays pending approvals and leaves them unanswered. It never retries a request automatically. If the connection drops, resume and inspect the latest turn before sending another message.

Replies go to stdout. Thread IDs, turn status and diagnostics go to stderr. End of input waits for the current turn to finish or request approval. Normal detach exits with status 0. Argument, connection and turn failures exit with status 1.

**Live check with Codex CLI 0.177.4** · With Orca absent from the client’s PATH, the same server kept an active turn running after detach. Orbe rejoined it, recovered the answer and continued the conversation. A separate approval request was still pending after disconnect and reappeared on resume. These checks cover a client restart while the server stays up.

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

With Rust 1.100 or later, run the simulated conversation and local socket tests.

```sh
cargo test --locked --workspace
```

These tests need no agent installation, network service or credentials.

## License

[Apache License 2.0](LICENSE)
