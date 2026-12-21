# Orbe

Orbe is a local text agent for macOS. Ask a question in a project directory, leave while work continues and reopen the same conversation later. Codex App Server provides reasoning and local tools. Orbe remembers the thread, asks for your approval and tracks assignments sent to Orca.

Text works without Orca or a Google account. The optional [voice check](#try-voice-on-macos) exercises the microphone, shortcut and Gemini Live connection separately from project work.

```text
Text client → Orbe → Codex App Server → Terminal and tools
                ├── Local session references in SQLite
                └── Orca CLI → Coordinator chat (optional)
```

## Start a conversation

Use Rust 1.100 or newer and an authenticated Codex CLI. The live checks used Codex CLI 0.177.4. Orbe connects to a separate server over a private Unix socket.

In one terminal, start the server and leave it running.

```sh
mkdir -p -m 700 "$HOME/.orbe"
codex app-server --listen "unix://$HOME/.orbe/codex.sock"
```

In another terminal, build the client and run it inside the project you want to inspect.

```sh
git clone --recurse-submodules https://github.com/robinber/orbe.git
cd orbe
cargo build --locked -p orbe-cli
orbe_bin="$PWD/target/debug/orbe"
cd /path/to/project
"$orbe_bin" --socket "$HOME/.orbe/codex.sock"
```

Try asking “Which change introduced this regression?” Review any command prompts. Type `/detach` to leave, then run the last command again from the same directory. After the first message, Orbe uses the saved thread automatically. Ask a follow-up in the same conversation.

To attach to an existing Codex thread, pass `--resume THREAD_ID`. Orbe checks the canonical working directory, thread ID and effective permissions. It refuses to replace a different saved thread.

Replies go to stdout. Status, diagnostics and permission prompts go to stderr. End of input waits for the current turn to finish or request a decision. Normal detach exits with status 0. Argument, connection and turn failures exit with status 1.

## Try voice on macOS

The first voice check lets you speak French to Gemini Live and hear its reply. The only function it can call tests the connection locally. Continue to type project requests and approvals in the terminal.

Orbe sends the audio captured during each press to Google. Each press starts a separate voice exchange and can consume API quota. Use a personal [Gemini API key](https://aistudio.google.com/apikey) with access to the Generative Language API. Add it to the macOS login Keychain once. Leave `-w` last so the command prompts for the value without putting it in your shell history.

```sh
security add-generic-password -s orbe -a gemini -w
"$orbe_bin" --socket "$HOME/.orbe/codex.sock" --voice
```

If macOS asks for microphone access, grant access and type `/voice on`. Wait for **Ready** and the project name in the menu bar. Hold **Control + Shift + Space** to speak and release to end your turn. Pressing the shortcut during playback cuts off the spoken reply. To choose another shortcut, set `ORBE_VOICE_SHORTCUT` before launch, for example `Control+Shift+K`.

Use `/voice off` to stop voice while keeping the terminal open. After sleep, a device error or a connection failure, check the terminal and use `/voice on` to try again. Orbe discards unfinished audio. If access is denied, check the [API key settings](https://aistudio.google.com/docs/api-key) and your project's access to Gemini Live.

## Controls

| Input | Effect |
| --- | --- |
| A line of text | Start a turn when the conversation is idle. |
| `/status` | Show the current thread, active turn and pending decisions. Refresh the latest delegation if one exists. |
| `/history` | Read the status and last assistant message of up to eight recent turns from Codex. |
| `/steer TEXT` | Redirect the active turn by its expected ID. |
| `/interrupt` | Ask Codex to stop the active turn. Already delegated work remains separate. |
| `/detach` or Ctrl-C | Close the client and leave the server running. Pending decisions stay unanswered. |
| `/approve ID` or `/decline ID` | Answer the specific request shown by Orbe, when that choice is available. |
| `/abandon REQUEST_ID` | Release an unresolved local send after a second history check and exit. It cannot cancel remote work. |

Orbe requests a read-only sandbox with network access disabled and user review of untrusted commands. Read each command and directory before approving it. One-time command approval can allow execution outside the sandbox. Orbe never grants a persistent policy exception. After reconnecting, use the new approval ID shown for a pending decision. If a request has no supported decision, interrupt the turn or leave it pending.

## Delegate a review to Orca

Use a running local Orca installation with this project already open as a workspace and `orca` on the client’s PATH. Orbe registers `orbe_orca` on new Codex threads using experimental dynamic tools. Opening a conversation never launches an Orca chat. Older or externally created threads may lack this tool.

1. Ask “Have Orca run two independent read-only reviews, one on the fix and one on test coverage.” Orbe shows the proposed assignment, workspace and destination. Check them before using `/approve ID`. A single coordinator handles the combined assignment.
2. After Codex finishes that turn, ask “While they work, explain the original failure.” This stays in the original conversation. Closing the client leaves the delegation running.
3. Reopen the project, type `/status` or ask Orbe for an update. A receipt confirms acceptance by the chat. The coordinator can reply before the workers finish. Its latest message may cover several requests. Orbe identifies it as untrusted and cannot independently verify individual worker outcomes.
4. Ask “Have the coverage reviewer reproduce the missing case.” Check the existing chat ID before approving the follow-up. If Codex withdraws the request before Orbe starts the first Orca command, the last confirmed chat stays available. The same applies if the executable is missing or launch permission is denied.

Orbe blocks follow-ups when delivery is uncertain or the latest receipt is marked `fenced`. A fence means Orca replaced the conversation, even if the chat ID stayed the same. A new chat requires explicit approval and could duplicate earlier work.

Orca agents use their own permissions. The Codex sandbox for the main thread does not govern them. Keep secrets out of assignments. The local Orca CLI receives approved text as a command-line argument.

## Local data and recovery

Orbe uses SQLx with SQLite at `$HOME/.orbe/orbe.sqlite3`. Keep that directory private and outside your workspace and any Git repository. Orbe stores workspace paths, session and request IDs, the last displayed turn, delegation references, states and timestamps. It keeps prompts, replies, terminal output and credentials out of this database. Codex and Orca keep their own histories.

Orbe records an intent before sending and saves the receipt afterwards. A disconnect between these steps leaves the result uncertain. Reopen the same directory and socket. Orbe looks for the exact turn or a unique matching client message ID. If the ID appears late, Orbe checks again at the end of the turn. It never automatically resends uncertain work.

If the thread or server is inaccessible, check the socket and Codex account and try reconnecting. Orbe preserves the binding. If history has no matching receipt, new messages stay blocked. Check the original thread before using the exact `/abandon` command shown by Orbe. Sending the same request again could duplicate work.

## Roadmap

V0 is available. The [voice check](#try-voice-on-macos) is the first part of V1. V2 through V5 are planned.

| Milestone | Scope | How to verify it |
| --- | --- | --- |
| **V0 · Text** | Connect to a local Codex App Server. Store session and request references in SQLite through SQLx. Delegate to Orca when available. | Send a task, exit Orbe, reopen it, and follow up in the same chat without resending the task. |
| **V1 · Voice** | Connect the macOS shortcut, microphone indicator and spoken replies through Gemini Live to the current project. | Ask for a review, close the voice session, and retrieve the result by voice later. |
| **V2 · Projects** | Switch between projects in one client. | Switch between two active reviews. Ask for clarification when “continue” could refer to either. |
| **V3 · Routing** | Evaluate Gemini Decision 2 for choosing between existing sessions, a new task, and a clarification. | Replay ambiguous requests against known targets and measure wrong-session routing before enabling automatic selection. |
| **V4 · Context** | Add optional screen context and notifications for decisions that need attention. | Request help with the current window, revoke access, and continue by voice alone. |
| **V5 · Local voice** | Explore a locally hosted speech backend. | Compare response latency, interruption handling, and task accuracy on the same spoken requests. |

## Development

For an existing checkout, run `git submodule update --init .agents/skills/rust-strict`. Follow the pinned [Rust Strict](.agents/skills/rust-strict) skill for Rust and Cargo work.

```sh
cargo test --locked --workspace
```

The tests use local fixtures. They require no agent installation or credentials. See [verification](docs/verification.md) for all checks, live scenarios and known limits.

## License

[Apache License 2.0](LICENSE)
