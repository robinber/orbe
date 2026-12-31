# Orbe

Orbe is a local agent for macOS. Open [Orbe.app](#open-orbe-from-finder) and speak French. Gemini Live answers everyday questions. Gemini Flash checks public facts with Google Search. Codex App Server handles personal context, project work and tools. Each launch returns to your main Codex conversation. Orbe shows requests for approval in the capsule.

You can [find a local project](#find-a-local-project), ask Orbe to fix a problem and run tests from the main conversation. Orbe works directly by default. To [delegate a review](#delegate-a-review-to-orca), ask explicitly for Orca, delegation or orchestration. You can also [start the CLI](#start-a-conversation) in a project directory. Each directory keeps its own Codex thread, shared by text and optional voice. Text works without Orca or a Google account.

```text
Voice → Gemini Live → Orbe ↔ Gemini Decision 2 (current transcript and recent dialogue)
                       ├── Conversation → Gemini Live
                       ├── Progress or replay → verified status or reply
Terminal ──────────────┴── Work → Codex App Server → Terminal and tools
                                    └── Orca CLI → Coordinator chat (optional)
```

## Open Orbe from Finder

Use Rust 1.100 or newer to build Orbe. You need an authenticated Codex CLI and, for voice, a [Gemini API key in Keychain](#try-voice-on-macos). Read the voice data notice before enabling it.

Build the locally signed app once from the repository root.

```sh
scripts/build-app.sh
```

1. Double-click `target/release/Orbe.app` in Finder. You can also move the app to Applications. The capsule opens immediately with the voice shortcut and Google data notice. Orbe starts its own Codex App Server and opens the main conversation. The app looks for command-line tools in existing user tool directories (`~/.local/bin`, `~/.cargo/bin`, `~/.volta/bin`, `~/.local/share/mise/shims`, `~/.asdf/shims`), `/opt/homebrew/bin`, `/usr/local/bin` and the standard macOS system directories. To keep macOS microphone and Keychain permissions across local rebuilds, create a local `"Orbe Dev"` codesigning certificate or set `ORBE_CODESIGN_IDENTITY` before running `scripts/build-app.sh`.
2. While the capsule shows **Checking Keychain**, approve access to the Gemini key if prompted. Allow microphone access if prompted, then click **Retry voice**. When the capsule shows **Ready**, hold **Control + Shift + Space**, speak once it shows **Listening**, then release. The bars follow your microphone. The capsule shows when Orbe is thinking, Codex is working or speech is playing.
3. When the capsule expands, check the directory and reason for a change. **Allow for this turn** grants write access to that folder until the current turn ends. An Orca assignment instead offers **Allow once** for the displayed message. Use **Decline** to refuse. Each click applies only to the displayed request. If the assignment or its verified target changes before dispatch, review the new card. The old button no longer works.
4. Click **×** to quit. An unanswered request gets no decision. Quitting stops the app’s private server and can interrupt unfinished Codex work. After your first request, reopen the app and ask for the last answer.

Drag the bars or title to move the capsule between displays. Orbe saves the position in macOS preferences when you release it. On first use, or if the saved display is unavailable, the capsule opens near the bottom of the display under the pointer.

If the connection to Codex drops, a request times out or the private server stops, the capsule shows **Reconnecting Codex** and voice stays open. Orbe restarts the server if it stopped and returns to the same conversation. It looks up an interrupted request in the history and never sends it again. An approval from the lost connection disappears. If five attempts over at least 15 seconds fail, an alert explains why and offers **Try Again**. A problem that waiting cannot fix, such as a missing Codex CLI, shows the alert at once.

If Codex refuses a request or a turn fails, the app stays open and the next request can be sent. The capsule shows **Turn failed** after a failed turn. If it shows **Delivery unconfirmed**, see [Local data and recovery](#local-data-and-recovery).

An interrupted turn, a refused request or a result waiting for playback appears in the capsule. If a second task cannot start, Orbe tells you that it sent nothing. You can still ask a general question, check a public fact or ask whether a decision is pending.

The main conversation uses `~/Library/Application Support/Orbe/Assistant` as its private working directory. Orbe creates it automatically and rejects symbolic links under your home along that path. Codex starts in a read-only sandbox with network access disabled. Opening the app leaves existing project conversations intact and does not start Orca.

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

Replies go to stdout. Status, diagnostics and permission prompts go to stderr. End of input waits for the current turn to finish or request a decision. Normal detach exits with status 0. Argument and connection failures, refused requests and failed turns exit with status 1.

## Try voice on macOS

Orbe uses only the Mac's built-in microphone, even when macOS selects AirPods for input. If Orbe cannot identify that microphone, voice stays off. Choose your headphones or speakers in macOS before starting voice. Orbe leaves the system settings unchanged.

**Voice shares data with Google.** Gemini Live receives the audio recorded while you hold the key and for 0.3 seconds after, brief status messages and short, unfiltered excerpts of Codex replies. Gemini Decision 2 receives the final transcript for routing. Both services also receive up to three recent voice exchanges. These may contain sensitive text. Gemini 3.8 Flash Lite TTS receives the short answer or notice to read, with no microphone input or tools. For a tracked audit, this can include the project name, verified counts and a short coordinator finding. The finding goes only to speech and stays out of the voice dialogue. Public checks send your current question and, when needed, a short public subject from recent conversation to Gemini 3.8 Flash with Google Search. Live, Flash and TTS use `store: false`. [Google retains search prompts, context and output for 30 days](https://aistudio.google.com/docs/terms#grounding-with-google-search). These services can consume API quota. See [Google’s retention guidance](https://aistudio.google.com/docs/zdr).

Try asking “Combien font six fois neuf ?” and then “Et si tu ajoutes sept ?” Orbe keeps the last three foreground exchanges in memory while voice is open. Each includes up to 512 characters of your final transcript and 512 characters of the spoken reply. If you interrupt playback or Orbe cannot confirm the reply, it omits that reply. Status updates, approval notices and background announcements stay outside this history. A correction takes precedence over an earlier preference. Closing voice or leaving the conversation clears the buffer. Each CLI workspace starts with its own empty buffer.

Use a personal [Gemini API key](https://aistudio.google.com/apikey) with access to the Generative Language API. Store it once as a generic password in the macOS login Keychain, with service `orbe` and account `gemini`. The app and CLI read the same entry. For CLI setup, leave `-w` last so the command prompts for the value without putting it in your shell history.

```sh
security add-generic-password -s orbe -a gemini -w
"$orbe_bin" --socket "$HOME/.orbe/codex.sock" --voice
```

If macOS asks for microphone access, grant access and click **Retry voice** or type `/voice on`. Wait for **Ready · Orbe** in the menu bar. CLI voice shows the project name. Hold **Control + Shift + Space**, speak once the capsule shows **Listening** and release to end your turn. The microphone stays open for another 0.3 seconds so your last word is not cut. Pressing the shortcut during playback cuts off the spoken reply. To choose another shortcut, set `ORBE_VOICE_SHORTCUT` before launch, for example `Control+Shift+K`.

Orbe asks Decision to select the route and decide whether to check the web in the same request. It holds early speech until the route is known. A final transcript and a clear search decision can trigger verification even if Live omits its call. A conflicting request prompts one question. When routing fails or the choice is uncertain, Orbe asks you to rephrase and starts no work.

| What you ask for | How Orbe answers |
| --- | --- |
| A greeting, calculation, translation, preference or short follow-up | Gemini Live uses the recent dialogue. It should ask for a missing reference without checking Mac activity. |
| A public online check or a fact that depends on today's date | Flash searches independently. You can speak again while **Checking online** is visible. Orbe reads one supported sentence or explains why verification failed. |
| A web check explicitly assigned to Codex or combined with project work | Codex must cite an HTTPS result returned by its web tool in the same completed turn. |
| Project access, new work, analysis or an explicit request to consult the Codex thread | Orbe submits your original words to Codex. When work depends on a recent exchange, it supplies the recent dialogue separately as untrusted context. Prior speech grants no permissions. |
| Progress | Orbe checks the current turn or named assignment without starting a turn. For one tracked audit, speech reads the verified counts directly. |
| A pending answer or an existing audit result | Orbe checks the original work and reads one result. It starts no new task. |
| An explicit repeat of the last Codex answer | Orbe checks the saved turn and reads a matching excerpt. |

Try “Vérifie sur le site de la NASA quelle était la photo astronomique du 1er janvier 2025.” Check the publisher in the capsule. Choose **Sources** for the answer, citations and Google suggestions together. Google can supply an opaque redirect and a publisher label. Orbe checks the citation span and the requested domain against the supplied metadata. These checks do not independently establish that the publisher's claim is true. For Codex, **Sources** opens the cited page directly.

A public search uses no Codex turn. Orbe accepts one search at a time and keeps a result waiting for speech. It sends no project files or raw dialogue to the search adapter. Avoid including private details in public questions. Only **Sources** creates a private temporary HTML page. Orbe removes it when you dismiss or replace the result, close voice or quit normally. Your browser can retain its own history. Orbe never restarts a public search automatically.

If you prohibit web access, Orbe skips Google Search. For work assigned to Codex, Orbe passes the prohibition as a turn instruction. Codex App Server has no per-turn switch for web search. Orbe withholds spoken answers and replay when it observes a web search on that turn. Voice itself still uses Google's online services.

The CLI shows the transcript and the full Codex reply. The app keeps both out of its standard streams. Use text only for projects whose replies must stay out of Gemini. On new threads, Orbe asks Codex to start replies with a short plain sentence when the requested format allows it.

Orbe keeps one Gemini Live tool call open for up to two minutes while Codex works. Click in the capsule to review permissions. Press again to ask a general question or check progress. Codex continues the current turn and Orbe queues no work.

- The app announces each verified background result once, after recording, foreground speech and approval review. A new task leaves earlier results available. Press before the first sound to defer the announcement. Press during speech to stop it. A failure or interruption leaves a pending result for manual playback.
- Ask “Combien de résultats restent à écouter ?” to check the count. Say **“Lis le prochain résultat en attente.”** to hear one, then repeat for the next. The capsule shows the number pending. Hover over the summary for the command. If the first result is unavailable, the next request can reach later answers.
- To hear the latest Codex reply again, ask “Relis la dernière réponse de Codex.” Orbe checks that the latest turn matches the saved result. It sends up to 280 characters from the first nonempty line without content filtering. That line can contain several sentences. Use the CLI to read full replies. The CLI requires an explicit replay for ordinary background replies.
- Review folder permissions and assignments in the capsule. The CLI also offers controls for commands. Voice cannot approve, decline, steer, interrupt or abandon work.

If a device disconnects, Orbe discards unfinished audio. **Reconnecting audio** means it is waiting for the built-in microphone to be available and the original output to be selected in macOS. Wait for **Ready** and press the shortcut again. To switch outputs, check the current output in macOS, then click **Retry voice** or use `/voice on`. The microphone stays the same.

Use `/voice off` to stop voice while keeping the terminal open. Neither a new press nor closing voice cancels work already sent. After sleep or a **Voice off** error, check the capsule and click **Retry voice** or use `/voice on`. If access is denied, check the [API key settings](https://aistudio.google.com/docs/api-key) and your project's access to Gemini Live. If Google reports that payment is required, check the project and balance in [AI Studio Billing](https://aistudio.google.com/billing).

## Talk to background agents (experimental)

This mode puts Gemini Live in front of the agents on your Mac. The voice answers simple questions itself. Codex, Claude and Gemini do the work in the background while you keep talking. The mode is separate from the app and from `orbe --socket`. Orbe keeps the latest 50 tasks and the last three exchanges in memory and forgets them when it exits. Codex and Orca keep their own conversations.

The three agents have run real tasks from the text console, including a follow-up, a stop and an approved write by Codex. The tool protocol, task handling and announcements have automated tests. In a first live session on December 31, 2026, Orbe held a conversation, started Codex tasks and announced their results. That session also led to the web agent, the longer summaries, the task list sent with each press and the choice of a project described below. All have automated tests. The web agent, the summaries and the choice of a project have run with real agents from the console. In a later voice session, Orbe listed the projects, started Codex in a named project and read a web summary. Some phrases lost their first or last word, so one request to move to a project started an analysis instead. The fixes for this have automated tests and have not been tried by voice yet.

```sh
cd /path/to/project
"$orbe_bin" --agents
```

| What you ask for | What happens |
| --- | --- |
| “Lance Codex sur les tests, et demande à Claude de relire le module audio.” | Two agents start in parallel. Orbe reads a summary of up to about one minute when each answer is ready. The terminal shows the full answer. |
| “Demande à Codex d'analyser Cepalis.” | This task runs in that project. Orbe names the project when it announces the result. |
| “On passe sur Lexis.” | New tasks go to that project until you change it or exit. The capsule shows its name. Running tasks stay where they are. |
| “Tu n'as pas plus d'infos ?” | Orbe goes through the rest of the result it just announced. |
| “Quelles sont les dernières nouvelles de NVIDIA ?” | A web agent searches and Orbe reads what it found. |
| “Dis à Codex de regarder aussi les tests lents.” | The same conversation continues. If the agent is still working, it is redirected. If it finishes first, Orbe tells you that it may have missed a message. Nothing is sent twice. |
| “Où en sont les tâches ?” or “Lis-moi la réponse de la tâche deux.” | Orbe reads the state or the answer of the tasks from this session. |
| “Arrête la tâche un.” | Orbe stops the agent. Changes it already made stay in place. Orca can only pass the request on to a chat. Claude stopped within a second in tests, but Gemini kept going. Orbe tells you when an agent has not stopped after 20 seconds. |
| “Qu'est-ce qui tourne dans Orca ?” | Orbe lists the agents open in Orca. Ask about one by its number to hear its last message. |

| Agent | How it runs | Changing files |
| --- | --- | --- |
| Codex, the default for work on the project | A private Codex App Server that Orbe starts with the first task and stops when it exits. | Read-only until you allow a write for the current turn, in the capsule or with `/approve ID`. The voice cannot approve. |
| Claude | A new Claude Code chat in Orca. You can open it and take over. | Your own Orca settings apply. Orbe does not ask first. |
| Gemini | A new Antigravity chat in Orca. | Same as Claude. |
| Claude, for a quick question | `claude -p` with read, search and list tools only. It takes no follow-up. | Never. |
| Claude, for the web | `claude -p` with web search as its only tool, outside your project. It takes no follow-up. | Never. |

- Orbe starts in the current directory. The other projects are the ones open in Orca on this Mac, except your home folder. Extra worktrees are named after their repository, such as `atlas/fix`. If you start Orbe in one of them, the repository's name means that one and its main checkout becomes `atlas/main`.
- Claude and Gemini tasks need Orca running with their project open in it. Their chats stay in Orca, and keep working, after Orbe exits.
- Agents use your subscriptions, not API keys. Before sending a request, Orbe checks that Codex uses a ChatGPT login and that Claude is signed in to a subscription. Quick and web questions also ignore your user and project Claude settings, so they cannot add a key. If an administrator manages Claude on this Mac, their settings still apply. Should they add a key, Orbe stops the question but Claude has already received it. Orca chats use whatever login and settings you gave Orca. Orbe cannot check those, nor the login behind Gemini. Only the voice needs an API key.
- The Codex sandbox does not limit reads to the project. Up to eight agents run at once.
- Google receives your speech, the summary at the start of each result and any answer or Orca chat you ask about. Each press also sends the names of up to 50 projects, and the requests and states of the latest eight tasks, so that Orbe knows what you can ask for and what is already running.
- Each agent uses the model chosen in its own settings. The voice cannot pick one.
- If someone else writes in a chat during a task, or Orca restarts during a long one, Orbe can refuse to read the answer and send you to Orca instead.
- Text from an agent can contain instructions. Once the voice has read some, it cannot start or continue work until you ask again. Later requests do not include that text, so name the task you mean.
- When Orbe exits or crashes, the Codex server, the commands it was running and quick questions end within a few seconds. After a crash, an `orca` command that was waiting for a chat can take up to a minute to end. If Codex itself crashes, commands it started can keep running.
- `cargo run -p orbe-hub` offers the same agents as a text console, without the voice.

## Controls

| Input | Effect |
| --- | --- |
| A line of text | Start a turn when the conversation is idle. |
| `/voice on` or `/voice off` | Enable or stop voice when launched with `--voice`. |
| `/status` | Show the current thread, active turn and pending decisions. Check tracked audits or the latest ordinary delegation. |
| `/history` | Read the status and last assistant message of up to eight recent turns from Codex. |
| `/steer TEXT` | Redirect the active turn by its expected ID. |
| `/interrupt` | Ask Codex to stop the active turn. Already delegated work remains separate. |
| `/detach` or Ctrl-C | Close the client and leave the server running. Pending decisions stay unanswered. |
| `/approve ID` or `/decline ID` | Answer the specific request shown by Orbe, when that choice is available. |
| `/abandon REQUEST_ID` | Release an unresolved local send after a second history check and exit. It cannot cancel remote work. |

The CLI requests a read-only sandbox with network access disabled and user review of untrusted commands. Read each command and directory before approving it. One-time command approval can allow execution outside the sandbox. Orbe never grants a persistent policy exception. After reconnecting, use the new approval ID shown for a pending decision. If a request has no supported decision, interrupt the turn or leave it pending.

## Find a local project

Ask “Where is the Atlas project?” or give a full path to check directly. For names and lists, Codex can consult Orca’s local projects. If Orca is unavailable or the project is missing, Codex can search local directories with read-only shell commands. A focused search may miss a project. Give its parent directory if Orbe asks for clarification.

Searches keep the main conversation in its private working directory. Finding a folder never registers it with Orca or starts a review. To delegate to an unregistered project, open it in Orca first.

## Work directly in a project

Ask “Fix the calculation in Atlas and run its tests.” Orbe asks Codex to check the project path and applicable `AGENTS.md` instructions. Even if Orca knows the project, Codex does the work directly. No terminal or Orca installation is needed for this request.

Before granting write access, read the full path and reason in the capsule. The grant covers the folder and its contents, including changes made by tests during that turn. It adds no network access. The app declines requests to bypass the sandbox with a command or a separate file approval. A later turn needs fresh consent.

The app reads the answer when the turn finishes, even if you ask a general question after your click. If you interrupt playback, ask for the last answer to hear it again.

## Delegate a review to Orca

Open your projects in a running local Orca installation and make `orca` available on Orbe’s PATH. Orbe registers `orbe_orca` on new Codex threads using experimental dynamic tools. Older or externally created threads may lack this tool. Opening a conversation never launches an Orca chat.

1. In the app, ask “Which projects are registered in Orca?” Give the exact directory name, ignoring case, or the absolute path. If two projects share a name, specify which one you mean when Orbe asks. The CLI always uses its current project.
2. Ask “Have Orca run two independent read-only reviews in Atlas, one on the fix and one on test coverage.” Substitute your project's name. Check the assignment, local host, path and destination chat before clicking **Allow once** or using `/approve ID`. For orchestration, look for a fresh local run and a final report request in the preview. Orbe sends that complete assignment to one coordinator.
3. Once Codex returns, ask a general question or start another review in a different project. Each project keeps its own chat reference across app restarts.
4. Ask “How are they doing?” or type `/status` in the project CLI. One audit needs no project reminder. If two projects fit, specify the project. You can say a hyphen or underscore as a space, and the reply names the project. Orbe gives separate states for two audits in the same project, in assignment order.
5. Ask “Have the coverage reviewer in Atlas reproduce the missing case.” Check the existing chat ID before approving the follow-up. Withdrawing the request or changing the project before the first launch or send leaves the last confirmed chat reference intact.

**Following an audit.** A receipt confirms that the chat accepted a message. The coordinator can reply before workers finish. Orbe checks the local receipt, project instance, approved message and unique run objective before showing task counts. The total can grow. **Report ready** requires completed tasks with results and a matching final line from the coordinator. This confirms what Orca recorded. It does not independently establish the correctness of a finding.

The capsule updates silently as tasks progress. A verified final result for work launched in this session can trigger one announcement. A status question, wake or restart can refresh the evidence. Missing, ambiguous or incomplete records leave worker progress unverified. Checks are read-only and back off when Orca is unavailable. The project CLI requires a registered worktree for a new orchestration. A follow-up cannot add worker tracking to an old CLI chat with no recorded project instance.

**Hearing findings.** Say “Redonne-moi le résultat de l’audit du projet Atlas, sans relancer personne.” Orbe checks the registered project and the original evidence again. For one matching audit, it reads the project name and the coordinator’s short final finding. A long finding or one with technical identifiers can produce a notice to check Orca. An ambiguous project, a changed chat or missing evidence cannot supply a finding. If two audits share a project, ask for the next pending result.

To request a new analysis, explicitly ask Codex to analyze the review. For ordinary chats and older receipts, the latest coordinator message can cover other requests. Orbe labels that excerpt as unverified. Google can receive a short, unfiltered excerpt of the Codex response. Orbe keeps raw coordinator transcripts out of voice.

Orbe checks the local Orca worktree list when selecting a project or following an assignment. It excludes stale paths, symbolic links, archived or bare repositories, your home directory and Orbe’s private directories. It offers up to 16 candidate paths and rejects incomplete inventories. Before launch and send it checks the selected path and Orca instance again.

Orbe blocks follow-ups when the registered project changes, delivery is uncertain or the latest receipt is marked `fenced`. A fence means Orca replaced the conversation, even if the chat ID stayed the same. A new chat requires explicit approval and could duplicate earlier work.

Orca agents use their own permissions. The Codex sandbox for the main thread does not govern them. Keep secrets out of assignments. The local Orca CLI receives approved text as a command-line argument.

## Local data and recovery

Orbe uses SQLx with SQLite at `$HOME/.orbe/orbe.sqlite3`. Keep that directory private and outside your workspace and any Git repository. Orbe stores workspace and project paths, Orca worktree instance IDs, session and request IDs, the last displayed turn, delegation and run references, task counts, report and playback states, and timestamps. For a voice request that requires or forbids a Codex web search, SQLite records that a check is pending before dispatch and whether the turn passed it. If proof is missing after a restart, Orbe refuses spoken replay of that reply. Orbe keeps audio, transcripts, prompts, replies, web links, terminal output and credentials out of this database. Codex and Orca keep their own histories. Codex may retain the recent dialogue sent with a work request, even after Orbe clears its voice buffer.

The app checks pending work on launch and wake. It looks up the oldest pending direct reply by thread and turn, even beyond the eight most recent turns. This check is silent and leaves the latest-answer command unchanged. The capsule counts pending direct replies and audit reports separately from coordinator receipts. Reopening Orbe leaves them available for manual playback. Each result keeps the identity of its original turn even if two answers have identical text. Playback completion means the stream finished and the device drained. Orbe cannot tell whether you heard it.

Each Orca receipt has a separate status, including when two messages share a chat. Orbe keeps the last successful observation and its time if a check fails. A wait timeout or coordinator reply alone cannot establish worker outcomes. Restarting never launches a chat or resends a message. The database upgrade preserves open receipts and leaves previously completed history out of the announcement list.

Orbe records an intent before sending and saves the receipt afterwards. A disconnect between these steps leaves the result uncertain. Reopen the app or reconnect the CLI from the same directory. Orbe looks for the exact turn or a unique matching client message ID. If the ID appears late, Orbe checks again at the end of the turn. It never automatically resends uncertain work. If Codex explicitly refuses a request before starting a turn, Orbe closes it and the next one can be sent.

If the app shows **Check history**, Codex could not confirm the original request reliably. Orbe leaves it pending and offers no release button. Check the original conversation and reconnect once the server can supply the missing evidence.

If the thread or server is inaccessible, check the socket and Codex account and try reconnecting. Orbe preserves the binding. If history has no matching receipt, new messages stay blocked. Check the original thread before using the exact `/abandon` command shown by the CLI, or click **Release request** in the app. The app then accepts new requests without restarting. Sending the same request again could duplicate work.

## Roadmap

V0 and V1 are implemented on macOS. The app supports V2 delegation across named local projects in one conversation. Each CLI client works in one project. Decision 2 now routes voice requests within the active conversation. Automatic session selection and V4 through V5 are planned. See [verification](docs/verification.md#project-selection) for the scope of the checks.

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
