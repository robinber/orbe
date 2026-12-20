# Orbe

Orbe is a planned Rust app for macOS that lets you talk to coding agents with a keyboard shortcut. Start a task, close the microphone, and come back later to ask the same agent how it went.

**Status** · The macOS text client connects to a local Codex App Server. You can stream a reply, steer or interrupt work, review shell commands and reopen the same thread from the same directory. Orca is an optional tool for delegated work. Voice input is planned.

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

Send one message per line. Type `/detach` or press Ctrl-C to leave without interrupting the turn. After the first message, run the same command again from the same directory to resume the saved thread. Orbe shows an answer that arrived while you were away.

Use `--resume THREAD_ID` to attach to an existing Codex thread. Orbe verifies the directory and refuses to replace a different saved thread.

## While a turn is running

| Command | Effect |
| --- | --- |
| `/status` | Show the attached thread, active turn and pending decisions. Refresh the latest Orca receipt if available. |
| `/history` | Show the status and last assistant message of up to eight recent turns, oldest first. |
| `/steer TEXT` | Redirect the current turn. Orbe includes its expected ID and never starts a replacement. |
| `/interrupt` | Ask Codex to stop the current turn. Wait for the terminal status before sending more work. |
| `/detach` | Leave the conversation without stopping the turn or answering approvals. |

Orbe asks for a read-only sandbox with network access disabled and user review of untrusted commands. It checks the workspace and effective policy before sending input.

For a supported local shell request, inspect the quoted command and directory. Use `/approve ID` to allow that invocation once or `/decline ID` to refuse it when Codex offers that choice. Use the ID printed beside the current request. Reconnecting issues a new ID. Plain text, silence and stale IDs never grant permission. Orbe does not grant session-wide access or change approval rules.

Replies, including those requested with `/history`, go to stdout. Status, diagnostics, approval prompts and command previews go to stderr. End of input waits for the current turn to finish or request approval. Normal detach exits with status 0. Argument, connection and turn failures exit with status 1.

## Delegate to Orca

A normal conversation works without Orca. To delegate, make the `orca` executable available on Orbe’s PATH and open the project in local Orca. New Codex threads receive an `orbe_orca` tool. Opening Orbe never launches an Orca chat.

1. Ask “Have Orca run two independent reviews, one on the fix and one on test coverage.” Orbe shows the local host, workspace, target and quoted assignment. Check the full text before using `/approve ID` or `/decline ID`.
2. Approval allows one assignment to a dedicated Orca coordinator. Orbe records the chat and receipt. After the main turn finishes, ask “While they work, explain the original failure.”
3. Run `/status`, ask for an update or reopen the same project. A short wait can end while the coordinator is still working. A coordinator reply can acknowledge work that has yet to finish. Orbe labels the latest chat message as untrusted because it can cover several requests. It cannot verify individual worker outcomes.
4. Ask “Have the coverage reviewer reproduce the missing case.” Check the existing chat ID before approving the follow-up. If delivery was uncertain, Orbe never retries or switches chats automatically. Starting a replacement requires another explicit approval and may duplicate work.

Orca runs its own agents with their own permissions. The main Codex thread’s sandbox does not govern them. Keep secrets out of assignments. The local Orca CLI receives the approved text as a command-line argument.

## Local data and recovery

Orbe uses SQLx with SQLite at `$HOME/.orbe/orbe.sqlite3`. Keep this directory private and outside the workspace and Git repositories. The database holds canonical project paths, session and turn identifiers, request states, timestamps and the last displayed turn. Delegations add the parent request, tool call, host, chat, receipt and latest observed chat state. Codex and Orca keep their own transcripts. Orbe stores no prompts, replies, tool output or credentials.

Orbe records an intent before sending. If the connection drops before acknowledgement, reopen the same project. Orbe checks the exact thread for a matching client message ID and checks again when an active turn finishes. It never automatically resends a request. If the server cannot verify the thread, check the socket and reconnect.

If history has no matching receipt, Orbe blocks new messages. Check the thread before using the exact `/abandon REQUEST_ID` command shown by Orbe. This rechecks history, releases the unresolved local request and exits. It cannot cancel remote work. Sending the same request again could duplicate work.

**Live checks with Codex CLI 0.177.4** · With the same server running and Orca absent from the client’s PATH, Orbe rejoined an active turn and continued the thread. An unanswered approval reappeared after reconnect. Cutting the connection before delivery left the send blocked until explicit release. Cutting it after Codex accepted the message but before Orbe received the receipt recovered the answer once. A deliberate follow-up reached the same conversation.

In a local shell check, Orbe rejected a stale approval ID after reconnecting and accepted a single command with the current ID. The tested request offered `accept` and `cancel` with no `decline` option. Orbe used `/interrupt` to stop a separate pending command before execution. An offline socket test covers explicit refusal when Codex offers `decline`. Live checks also verified steering within one turn, interruption and history after relaunch.

## A conversation across two sessions

Imagine asking for a review before stepping away from your desk.

> **You** — Ask two agents to review this branch. One checks concurrency, the other checks test coverage. Keep the review read-only.
>
> **Orbe** — Codex started both reviews. You can close the microphone.

Later, after restarting Orbe, you press the shortcut again.

> **You** — What still needs my attention?
>
> **Orbe** — The coordinator reports that the coverage review is complete and the concurrency reviewer found a possible race during shutdown.
>
> **You** — Ask that reviewer for a minimal reproduction.

The last request should reach the original coordinator with its review context intact. Restarting Orbe should never launch a second review.

## How it fits together

```text
Text client → Orbe → Codex App Server → Terminal and tools
                ├── Local session references in SQLite
                └── Orca CLI → Coordinator chat (optional)
```

Orbe owns the conversation and tracks its workspace. Codex reasons about requests and runs tools. If a task calls for extra agents, Orbe can delegate it to Orca and keep the original conversation open. A single-agent conversation runs without Orca.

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

With Rust 1.100 or later, run the simulated conversation, SQLite and local socket tests.

```sh
cargo test --locked --workspace
```

These tests need no agent installation, network service or credentials.

## License

[Apache License 2.0](LICENSE)
