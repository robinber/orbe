# Orbe

Orbe is a local agent for macOS. Open [Orbe.app](#open-orbe-from-finder) and speak French using Gemini Live. Each launch returns to your main conversation. Codex App Server provides reasoning and local tools, and Orbe shows requests for approval in the capsule.

For project work, [start the CLI](#start-a-conversation) in a project directory. Each directory keeps its own Codex thread, shared by text and optional voice. The CLI can delegate work to Orca. Text works without Orca or a Google account.

```text
Terminal ─────────┐
macOS capsule ────┤
Gemini Live ──────┴─ Orbe → Codex App Server → Terminal and tools
(optional)            ├── Local session references in SQLite
                      └── Orca CLI → Coordinator chat (optional)
```

## Open Orbe from Finder

Use Rust 1.100 or newer to build Orbe. You need an authenticated Codex CLI and, for voice, a [Gemini API key in Keychain](#try-voice-on-macos). Read the voice data notice before enabling it.

Build the locally signed app once from the repository root.

```sh
scripts/build-app.sh
```

1. Double-click `target/release/Orbe.app` in Finder. You can also move the app to Applications. The capsule opens immediately with the voice shortcut and Google data notice. Orbe starts its own Codex App Server and opens the main conversation. The app looks for command-line tools in `/opt/homebrew/bin`, `/usr/local/bin` and the standard macOS system directories.
2. Allow microphone access if prompted, then click **Retry voice**. When the capsule shows **Ready**, hold **Control + Shift + Space** to speak, then release. The bars follow your microphone. The capsule shows when Orbe is thinking, Codex is working or speech is playing.
3. When the capsule expands for approval, check the directory and scroll through the entire command. Click **Allow once** or **Decline** when offered. **Stop turn** interrupts the entire Codex turn when a simple refusal is unavailable. Each click applies only to the displayed request. If another decision is pending, review it separately.
4. Click **×** to quit. An unanswered request gets no decision. Quitting stops the app’s private server and can interrupt unfinished Codex work. After your first request, reopen the app and ask for the last answer.

The main conversation uses `~/Library/Application Support/Orbe/Assistant` as its private working directory. Orbe creates it automatically, rejects symbolic links under your home along that path and keeps the read-only Codex sandbox. Opening the app leaves existing project conversations intact and does not start Orca.

## Start a conversation

The live checks used Codex CLI 0.177.4. The CLI connects to a separate server over a private Unix socket.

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

**Voice shares data with Google.** Orbe sends the audio captured during each press, brief status messages and short excerpts of Codex replies. Orbe does not filter the contents of these excerpts. They can include sensitive text. Each press starts a separate Gemini Live exchange and can consume API quota. Orbe requests `store: false` and keeps no separate recording or transcript. See [Google’s retention guidance](https://aistudio.google.com/docs/zdr). Codex receives submitted requests in the active conversation. On new threads, Orbe asks Codex to start replies with a short plain sentence when the requested format allows it.

Use a personal [Gemini API key](https://aistudio.google.com/apikey) with access to the Generative Language API. Store it once as a generic password in the macOS login Keychain, with service `orbe` and account `gemini`. The app and CLI read the same entry. For CLI setup, leave `-w` last so the command prompts for the value without putting it in your shell history.

```sh
security add-generic-password -s orbe -a gemini -w
"$orbe_bin" --socket "$HOME/.orbe/codex.sock" --voice
```

If macOS asks for microphone access, grant access and click **Retry voice** or type `/voice on`. Wait for **Ready · Orbe** in the menu bar. CLI voice shows the project name. Hold **Control + Shift + Space** to speak and release to end your turn. Pressing the shortcut during playback cuts off the spoken reply. To choose another shortcut, set `ORBE_VOICE_SHORTCUT` before launch, for example `Control+Shift+K`.

Try asking in French for a short explanation, then ask a follow-up after reopening Orbe. The CLI shows the submitted transcript and the full reply. The app keeps the transcript and reply out of its standard streams. While the exchange is open, Orbe can read a short excerpt or let you know a decision is needed. After a decision or a long wait, ask for the last answer. Use text only for projects whose replies must stay out of Gemini.

- Ask for progress while a turn is active. Orbe will not queue or redirect another request.
- To hear a reply again, reopen voice and ask for the last answer. Orbe checks that the latest turn matches the saved result. It sends up to 280 characters from the first nonempty line without content filtering. That line can contain several sentences. Use the CLI to read full replies.
- Review commands and assignments in the capsule or use the CLI controls. Voice cannot approve, decline, steer, interrupt or abandon work.

Use `/voice off` to stop voice while keeping the terminal open. Neither a new press nor closing voice cancels work already sent. After sleep, a device error or a voice connection failure, check the capsule and click **Retry voice** or use `/voice on`. Orbe discards unfinished audio. If access is denied, check the [API key settings](https://aistudio.google.com/docs/api-key) and your project's access to Gemini Live. If Google reports that payment is required, check the project and balance in [AI Studio Billing](https://aistudio.google.com/billing).

## Controls

| Input | Effect |
| --- | --- |
| A line of text | Start a turn when the conversation is idle. |
| `/voice on` or `/voice off` | Enable or stop voice when launched with `--voice`. |
| `/status` | Show the current thread, active turn and pending decisions. Refresh the latest delegation if one exists. |
| `/history` | Read the status and last assistant message of up to eight recent turns from Codex. |
| `/steer TEXT` | Redirect the active turn by its expected ID. |
| `/interrupt` | Ask Codex to stop the active turn. Already delegated work remains separate. |
| `/detach` or Ctrl-C | Close the client and leave the server running. Pending decisions stay unanswered. |
| `/approve ID` or `/decline ID` | Answer the specific request shown by Orbe, when that choice is available. |
| `/abandon REQUEST_ID` | Release an unresolved local send after a second history check and exit. It cannot cancel remote work. |

Orbe requests a read-only sandbox with network access disabled and user review of untrusted commands. Read each command and directory before approving it. One-time command approval can allow execution outside the sandbox. Orbe never grants a persistent policy exception. After reconnecting, use the new approval ID shown for a pending decision. If a request has no supported decision, interrupt the turn or leave it pending.

## Delegate a review to Orca

Use the CLI from a project already open in a running local Orca installation, with `orca` on the client’s PATH. The main conversation cannot send Orca assignments. Orbe registers `orbe_orca` on new Codex threads using experimental dynamic tools. Opening a conversation never launches an Orca chat. Older or externally created threads may lack this tool.

1. Ask “Have Orca run two independent read-only reviews, one on the fix and one on test coverage.” Orbe shows the proposed assignment, workspace and destination. Check them before clicking **Allow once** or using `/approve ID`. A single coordinator handles the combined assignment.
2. After Codex finishes that turn, ask “While they work, explain the original failure.” This stays in the original conversation. Closing the client leaves the delegation running.
3. Reopen the project, type `/status` or ask Orbe for an update. A receipt confirms acceptance by the chat. The coordinator can reply before the workers finish. Its latest message may cover several requests. Orbe identifies it as untrusted and cannot independently verify individual worker outcomes.
4. Ask “Have the coverage reviewer reproduce the missing case.” Check the existing chat ID before approving the follow-up. If Codex withdraws the request before Orbe starts the first Orca command, the last confirmed chat stays available. The same applies if the executable is missing or launch permission is denied.

**Checking a review by voice.** Ask for progress to refresh the latest Orca receipt. Orbe distinguishes acceptance from a coordinator reply. Neither proves which workers finished. Ask for the last answer to hear a matching Codex reply. If only a coordinator report is available, explicitly ask Orbe to analyze it. This starts a Codex turn in the same conversation. Orbe keeps the raw Orca report out of the voice connection.

Orbe blocks follow-ups when delivery is uncertain or the latest receipt is marked `fenced`. A fence means Orca replaced the conversation, even if the chat ID stayed the same. A new chat requires explicit approval and could duplicate earlier work.

Orca agents use their own permissions. The Codex sandbox for the main thread does not govern them. Keep secrets out of assignments. The local Orca CLI receives approved text as a command-line argument.

## Local data and recovery

Orbe uses SQLx with SQLite at `$HOME/.orbe/orbe.sqlite3`. Keep that directory private and outside your workspace and any Git repository. Orbe stores workspace paths, session and request IDs, the last displayed turn, delegation references, states and timestamps. It keeps prompts, replies, terminal output and credentials out of this database. Codex and Orca keep their own histories.

Orbe records an intent before sending and saves the receipt afterwards. A disconnect between these steps leaves the result uncertain. Reopen the app or reconnect the CLI from the same directory. Orbe looks for the exact turn or a unique matching client message ID. If the ID appears late, Orbe checks again at the end of the turn. It never automatically resends uncertain work.

If the thread or server is inaccessible, check the socket and Codex account and try reconnecting. Orbe preserves the binding. If history has no matching receipt, new messages stay blocked. Check the original thread before using the exact `/abandon` command shown by Orbe. Sending the same request again could duplicate work.

## Roadmap

V0 and V1 are implemented on macOS. The app opens the main conversation, and each CLI client works in one project. See [verification](docs/verification.md#french-voice) for the scope of the tests. V2 through V5 are planned.

| Milestone | Scope | How to verify it |
| --- | --- | --- |
| **V0 · Text** | Connect to a local Codex App Server. Store session and request references in SQLite through SQLx. Delegate to Orca when available. | Send a task, exit Orbe, reopen it, and follow up in the same chat without resending the task. |
| **V1 · Voice** | Ask in French through Gemini Live, hear a short reply and check delegated work in the same conversation. | Request a review, approve in the capsule, close voice and ask about that same assignment later. |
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
