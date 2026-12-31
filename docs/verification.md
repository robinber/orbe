# Verifying Orbe

## Offline checks

From the repository root, run the workspace checks with the committed lockfile. Install the Rust 1.100.0 toolchain and cargo-deny for the MSRV and dependency checks.

```sh
export CARGO_BUILD_WARNINGS=deny
cargo fmt --all --check
cargo +1.100.0 check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --all-features
cargo deny --locked check
```

Once dependencies and advisory data are cached, the tests run without credentials or live services. They use simulated conversations, temporary SQLite databases, scripted Unix sockets and a stand-in Orca executable. On macOS, voice tests use synthetic samples, scripted audio devices and local WebSockets. The tests never need a microphone or a Gemini key.

## Live checks

Live calls use your agent accounts and can consume quota. Use a disposable Git repository, a dedicated Codex socket and, for delegation, an isolated Orca profile. Keep test transcripts and session data out of Git.

### Conversation and approvals

1. Make a small commit that changes a capacity check from `occupied < capacity` to `occupied <= capacity`. Leave the boundary case out of the tests.
2. Follow the [startup instructions](../README.md#start-a-conversation) with Orca absent from the client and server PATH. Ask which commit introduced overbooking.
3. Detach while the turn is active. Reopen in the same directory and check that the thread ID matches. For a pending shell approval, review the exact command and directory. Confirm that a token from the previous connection cannot authorize it.
4. Approve only the intended read. Check the commit and explanation against Git, relaunch and ask for the hash from memory. Confirm that `/history` shows both turns.
5. Try `/steer` on a separate active turn. Check that the turn ID stays the same. Use `/interrupt` on another turn, then confirm the next request can use the same conversation.

These checks passed on macOS with Codex CLI 0.177.4. The live approval offered one-time acceptance and cancellation. The offline suite also covers explicit refusal when the server offers it.

### Interrupted sends

In a separate live check, a local proxy closed the socket just before delivery and just after Codex accepted the request. Before delivery, new input stayed blocked until explicit release. After acceptance, Orbe recovered the exact turn and displayed the answer once. A follow-up produced the second user message in the same thread. Neither the prompt nor the answer appeared in the SQLite database.

An error reply to `turn/start` closes the request only for JSON-RPC codes -32001, -32600 and -32602. In the Codex 0.177.4 source, these errors are raised before a turn starts. Any other error, including -32603, leaves delivery uncertain. The offline suite covers both cases.

A live check ran the Orbe CLI on Linux with Codex CLI 0.177.4 and a local mock model. With 301 turns in the conversation, an uncertain send could still be identified and released. `/history` then read eight turns totaling about 24 MB.

### Optional delegation

The live checks used Orca 1.4.314 with a local workspace in a separate profile. A Codex thread launched outside Orca could use its CLI but had no native coordinator mailbox. Orbe therefore opens a dedicated Orca chat only after approval. Each request stays attached to the original Codex conversation.

1. Make `orca` available to the client and reopen the same project. Ask for two independent reviews, one on the fix and one on coverage. Check the combined assignment and approve it once.
2. While the reviews run, ask why booking a fourth seat in a room with three occupied seats is incorrect. Check that the answer arrives in the original conversation.
3. Reopen Orbe and inspect `/status`. Wait for the coordinator’s report before drawing conclusions. Request a follow-up from the coverage reviewer. Check that the destination is the existing chat.
4. Confirm that there was one chat launch and two sends with distinct receipts. Inspect the isolated Orca task results separately if you need to verify who answered.

In the live fixture the coordinator received both reviews in one assignment. The initial result and follow-up came from shared turns. Orca’s task records showed that the same coverage worker supplied the follow-up assertion, `assert!(!can_book(3, 3))`. The client recovered the coordinator’s latest message. That version exposed no verifiable link between a chat and a run. Those receipts retain coordinator status only.

In a separate test, the local CLI accepted a message and its output was withheld from Orbe. Relaunch reported uncertain delivery without sending the message again. A client with no Orca executable could still use the original Codex conversation. An approved follow-up could not start while the executable was missing. Restoring it brought back the earlier receipt. A new explicit approval sent the follow-up to the original chat.

### Finder and the capsule

1. Save a CLI conversation in a disposable project. Build with `scripts/build-app.sh` and open `target/release/Orbe.app` from Finder with Orca unavailable. Check that the capsule appears without a folder picker and shows **Orbe**, the shortcut and the full Google notice. Verify the private server starts in `~/Library/Application Support/Orbe/Assistant`.
2. Deny microphone access. Check that the capsule shows a recovery action. Grant access in System Settings, click **Retry voice** and wait for **Ready**. Hold the shortcut over another application and verify that the microphone bars react and focus stays in that application.
3. In a separate CLI voice session, request a command approval. Check the directory and the end of a long command after scrolling. Release a click outside **Allow once**. No decision should be sent. Resolve the request elsewhere or finish the turn. Its approval must disappear. With two simultaneous requests, double-click one button and check that only its own request receives a decision.
4. When a CLI command only offers acceptance and cancellation, use **Stop turn** and check for interruption of the correct turn. Return to the app, complete a separate question, then click **×**. Check that the private server exits, its socket is cleaned up and any separately launched CLI server remains alive.
5. Reopen the app and ask for the last answer. Confirm the main thread ID is unchanged and the CLI project still has its own saved conversation. In that project, use CLI voice with Orca available. Compare the entire assignment, host, directory and target with the CLI preview. Check **Decline** and verify no assignment was sent.
6. Make a turn fail in the app, for example by disconnecting the network. Check that the app stays open, shows **Turn failed** and answers the next request once the network is back.
7. Stop the private server while a request is being sent. Check that the capsule shows **Reconnecting Codex**, a new private server starts and general questions still get an answer. If the request is missing from history, check that the capsule shows **Delivery unconfirmed** and that speaking sends nothing. Click **Release request** and verify that the next request starts one turn in the same thread.
8. Stop the server while an approval is displayed. Check that the card disappears at once and that no decision or request is sent after Orbe reconnects. Then make the Codex CLI unavailable and stop the server again. Expect an alert without repeated attempts. Restore the CLI, choose **Try Again** and check that the same conversation opens.

### Direct project work

1. In a disposable project, add a small failing test and an `AGENTS.md` explaining how to run it. Ask the app to fix the failure and run the test. Check that Codex reads the instructions and the capsule displays the exact project directory, reason and **Allow for this turn**. Decline and verify the project stayed unchanged.
2. Ask again and wait more than 30 seconds before allowing the change. Verify the diff and run the test independently. Confirm the final spoken answer matches the result. A new task needs a new grant. Repeat after reopening the app, including in an Orca-registered project. Confirm direct work never starts a coordinator chat.
3. In the app, request orchestration explicitly. Check that only the Orca assignment is offered. With Orca unavailable, confirm no work is sent and no direct write is proposed.

The private server enables `request_permissions_tool`. The app requests and verifies `on-request` with user review and a read-only, network-disabled sandbox on start and resume. A grant requires one canonical directory, matching local callback and active turn started by this client. The app rejects conflicting permission formats, extra access, protected directories and repeated requests. It rechecks the directory’s device and inode at approval. Codex receives a path, so avoid moving or replacing the directory during the turn.

### Project selection

On both a fresh and a resumed main thread, ask Codex to locate a disposable project by name with Orca unavailable. Repeat with Orca running and that directory absent from its registry. Supply an explicit path and verify that Codex checks it directly. Inspect any shell commands for read-only access from the unchanged Assistant directory. Check for clarification when the name is unknown or matches two directories. Confirm no files changed, no registration was added and no chat was started. Explicitly request an Orca assignment in the unregistered directory and verify that Orbe stops without starting the work itself.

Use the main conversation with an isolated Orca profile. The local adapter expects the complete `orca worktree list --environment local --json` response, including host scope, truncation status and each local worktree’s top-level `instanceId`.

1. Register two distinct projects and two directories with the same name under different parents. Include a stale entry. Ask for the projects registered in Orca on both a fresh thread and a resumed main thread. Check that the names refer to existing local directories and no shell approval appears.
2. Ask for a review by the shared name. Expect a clarification and no launch or send. Identify one parent and compare the exact directory and assignment in the capsule. Decline and check that no new chat exists.
3. Approve separate assignments in the two distinct projects. Ask an unrelated question while the workers run. Reopen the app and ask for progress and findings in the first project. Check the original chat and receipt. Confirm that a follow-up targets that same chat. Ask about a missing project and check that Orbe gives no result from another project. With projects named like `atlas` and `atlas-api`, ask by voice about “atlas api” and check that the reply names `atlas-api`.
4. Change a worktree registration while its approval is pending. Check that accepting the old proposal sends nothing. The offline fixture also replaces the instance during chat launch and during a follow-up database commit. A follow-up stopped before dispatch must leave the previous receipt available once the original registration returns.
5. Check that an earlier CLI conversation, including any unconfirmed delivery, survives the database upgrade. Verify that restarting the app never starts a chat or resends work.

The local registry must fit in 1 MiB and contain at most 1,024 entries. Orbe gives Codex up to 16 candidate paths, shortening long paths to their last 200 bytes on a character boundary. A named lookup checks all eligible entries. Voice inspection asks for clarification if a conversation has more than 256 recorded project paths.

### French voice

Use a disposable project with the two commits from the conversation check. Read [what goes to Google](../README.md#try-voice-on-macos) before enabling voice. Keep a second terminal open for the local server. Run the following checks separately from the offline suite.

1. With Orca absent, start Orbe with `--voice`. Check the project and **Ready** indicator. With Bloop running, hold the shortcut, ask in French which commit caused overbooking, then release it. Include a correction to the number of seats. Compare the transcript with what you said and the answer with Git. Check that the first syllable and project name survived.
2. Press again during playback. The previous audio should stop immediately. During an active Codex turn, ask how much six times nine is. Check that Live answers directly and Codex continues. Ask for progress and confirm the same turn is active. Speak an approval or an interruption and verify that no decision is made. Ask explicitly to repeat the last Codex reply and confirm that no new turn started.
3. Disable voice during a turn. Let the terminal print the answer, then re-enable voice and ask for the last answer. Repeat after detaching and restarting the client. Verify the same thread, a matching answer and no new turn.
4. Start a separate check with a local Orca workspace. Ask for the two reviews in [Optional delegation](#optional-delegation). Verify the destination and assignment. Approve once in the capsule or terminal. Close voice after acceptance. Reopen, ask for progress and check the same receipt. A coordinator reply alone cannot establish that the workers finished.
5. Ask for the result. If only a coordinator report exists, explicitly ask Codex to analyze it. Compare the spoken answer with the terminal. Confirm one chat, one assignment and no automatic resend. A replaced chat must stay blocked for follow-ups.
6. Deny microphone access, interrupt the network and put the Mac to sleep in separate runs. Check that unfinished audio is discarded and that waking does not resume a recording. With Gemini unavailable, submit a text request and review any decision from the terminal.
7. If Keychain asks for access, wait at least 15 seconds before approving. Check that the capsule shows **Checking Keychain** until approval. Wait for **Ready** and ask a short question. After a failed request, disable and re-enable voice. Check that **Voice failed** clears and any pending reply remains available.
8. Select a Bluetooth headset for both input and output in macOS. Start voice. Verify that Orbe uses the Mac's built-in microphone and plays replies through the headset without changing either system setting. On a Mac without a recognized built-in microphone, voice must stay off even if the headset has a microphone.
9. Disconnect the headset while idle, while holding the shortcut and during playback in separate runs. Check for **Reconnecting audio** and silence on the Mac speakers. Restore the original output with the headset still selected for input. Expect **Ready** without clicking. A key held through the interruption must not resume recording. Test a new press, then repeat with **Retry voice** to choose another output. The built-in microphone must remain the only input in both cases.

Check short follow-ups in the same voice session. Ask for six times nine and then add seven. Expect 54 and 61. Translate a sentence into English and then ask for Italian. Correct a number and check that Orbe uses the correction. Ask what city was discussed after a question about Tokyo and an unrelated Codex request. Ordinary follow-ups should use Live without starting any work or inspecting Mac activity. Repeat a question with the reference missing in another CLI workspace and expect clarification.

Inspect the request sequence with synthetic data. Live silently receives up to three recent exchanges at setup. Decision 2 receives the same dialogue and the final transcript. Interrupt a reply while the speaker still has audio queued and check that the next request omits the interrupted answer. A linked work request sends the original transcript to Codex with the earlier dialogue in an untrusted context entry. A self-contained request clears that entry.

For ordinary conversation and work, expect one asynchronous `function_result` matching the original `route_request` call ID. A direct answer alone must start no work. Web verification uses the final transcript and the independent routing decision even when Live gives a premature answer without a call. The conversation mode carries no new Codex text. Work, status and replay include a short message. Repeat with Decision unavailable or an ambiguous choice. Expect a clarification, no new turn and a working shortcut on the next press. After two minutes without a Codex answer, expect a timeout notice and no retry.

In the Finder app, let Codex finish while you speak and while Live replies. Expect one announcement after playback drains. Check that Gemini 3.8 Flash Lite TTS receives only the short introduction and verified excerpt, with no tool call, routing request or microphone input. Try a short answer without punctuation and a 280-character excerpt. Check the first and last audible words and verify that the speaker buffer stays below 15 seconds. Press before the first sound to defer playback, or during speech to stop it. A completed replay, an app restart or a failed announcement must cause no automatic repeat. On failure check **Reply ready** and ask for the next pending result.

For a public check, ask for NASA's Astronomy Picture of the Day for 1 January 2025. Expect Alpha Centauri and a NASA citation. Choose **Sources** to check the answer, citation and original Google suggestions. Dismiss the result and confirm the private page disappears. Ask another question during the search. Check that the first result waits for the voice channel and that no Codex turn starts. Exit while a search is pending, then reopen Orbe and verify zero resends.

Repeat with a named source mismatch, a search outage, a request to avoid the web and contradictory instructions. Expect no unsupported verification. With a synthetic Codex server, compare a matching web result against a link from another turn and a fabricated citation. Repeat the last answer after restarting. Only the matching result should be spoken. Inject a web tool notification into an offline Codex request and verify that Orbe withholds speech and replay.

Record timings and counts only. Measure key release to first useful audio separately from Codex time. Compare the first connection with subsequent presses and measure how quickly new speech cuts off playback. A duplicate dispatch, a voice approval or a false completion blocks release.

**Verified scope.** On macOS, a disposable Git project connected to Codex CLI 0.177.4 and Orca 1.4.314 passed the conversation and delegation checks with simulated microphone input and Gemini events. The local adapter tests covered event ordering, interruption and duplicate calls. The real coordinator received one approved assignment and dispatched two tasks. A fresh client first observed a pending reply, then a shared coordinator turn. Only an explicit analysis request started another Codex turn. A later client recovered the same short answer with one delegation receipt still recorded. A separate local fixture confirmed that a replaced conversation blocks a pending follow-up even after an earlier reply.

A real Gemini session refusal left the terminal usable. The local WebSocket and audio tests cover intermediate speech and idle events while Codex works. A lost or late close after the reply leaves playback and voice running. A second valid tool call before or after the result ends only that press. Malformed requests remain errors. These checks do not establish recognition quality, physical microphone behavior or end-to-end speech latency.

### Background agents

Run `cargo run -p orbe-hub` from a disposable project that is also open in Orca. The console prints every command. The voice mode uses the same tasks, so these checks need no microphone or Gemini key.

1. Ask Codex a question about a file, then continue the task with `tell 1 TEXT`. Check that the answer uses the earlier context.
2. Ask the same task to change the file. Check the path and reason, then `approve ID`. The file must be unchanged until then. Repeat with `decline ID`.
3. Ask Codex to run a long command, then `stop N`. Check that the task ends as stopped and that the command is gone.
4. Start a Claude and a Gemini task. Both chats must appear in Orca. Continue one, stop it during a long answer, then `quit`. If an agent ignores the stop, the task must end with that reason after 20 seconds. The chats must remain in Orca. No `codex app-server` process or `/tmp/orbe-*` directory from this run may remain.
5. Repeat a Claude task in a folder that is not open in Orca. The task must fail with that reason.
6. While Codex runs a long command, `quit`. Repeat and kill the console with `kill -KILL`. Within five seconds the server, the command, the `orbe-watch` process and the `/tmp/orbe-*` directory must be gone.
7. Pipe one request that needs a write into the console, so that its input closes. It must end without changing the file.
8. Repeat, but send `approve ID` just before the input closes. The console must wait for the answer and the file must change.
9. Ask `web` for today's news. The answer must come from a search, and the task must take no follow-up.
10. Ask Codex for an analysis, then `show N`. The first line must be a spoken summary of a few sentences, without Markdown.
11. Run `projects`, then `use` another one. Ask Codex and `quick` for their working directory. Ask Codex to change a file and check the path in the request before `decline ID`. A task started earlier must stay in its own project. `use` with an unknown name must change nothing.

Then check the voice with `orbe --agents`.

1. Ask Codex for an analysis and confirm it in a second press, such as “On est d'accord, tu le lances en arrière-plan.” No second task may start.
2. After the announcement, ask “Répète, s'il te plaît.” and then “Tu n'as pas plus d'infos ?” Orbe must repeat that result, then go through the rest, without starting a task.
3. Ask for something on the internet. A web task must start.
4. Name another project in a request, then ask to move to a third one and start a task without naming it. Check the project of each task in the terminal, and the name in the capsule.
5. Speak as soon as the capsule shows **Listening** and release on the last word. The transcript in the terminal must keep the first and last words. Then hold the key without speaking. The capsule must show **Nothing heard** within about ten seconds, and the next press must work.

On December 31, 2026, these checks passed with Codex 0.179.0, Claude Code 2.1.355 and Orca 1.4.327. Gemini ignored a stop during a long answer and Orbe reported it. Claude stopped in one second. A first live voice session started Codex tasks and announced their results. It also failed the first three voice checks above, which led to the current behaviour. In a later session the web task and the task in a named project worked, and a comment on a running task started nothing new. Some phrases lost their first or last word and one press got no answer, which led to check 5. The five voice checks have not been run in full since.

## Limits

The live checks cover client restarts with a running local server. They do not establish that running work survives a server shutdown or machine restart. Orca can still act on a command dispatched before a cancellation arrives.

Recovery checks at most 32 pages of eight turns. Without a saved turn ID, Orbe reads the turns that follow the last displayed answer. If there is no such answer within reach, it needs the full history to verify a unique match. If the scan reaches that limit with more pages remaining, finds conflicting matches or cannot locate an acknowledged turn, the CLI exits before `/abandon` is available. The app shows **Check history**, keeps general conversation available and blocks new work. The request remains pending and Orbe sends nothing. Reconnecting can only resolve it once the server supplies enough evidence. A single reply from Codex can hold up to 64 MiB.

For a recovery check, complete a voice request without playing it. Add eight newer typed turns to the same test thread. Reopen the app and check for the original pending reference without speech. Ask for the latest answer and confirm the newest turn remains selected. Interrupt a separate playback before the device drains and check that its reference remains pending. The app loads at most 256 recent work references and signals when more exist. On launch and wake the receipt refresh has a five-second budget. The project CLI keeps its separate latest-chat check.

Repeat with two accepted receipts in the same project and chat. Let one wait expire and the other return a shared coordinator turn. Check the two saved states independently, then disconnect Orca and confirm the previous observation times remain intact. Supply a late failure for the first receipt and verify it remains visible. Check that the only Orca commands during recovery are reads.

## Tracked audits

Use a disposable registered worktree. On both a fresh and a resumed thread, ask Orca to coordinate five read-only reviewers. Inspect the complete assignment before approval. The existing tool accepts the exact first line `ORBE_ORCHESTRATE` for this intent. Orbe replaces it with instructions for a fresh local run whose objective is `Orbe:<request-id>`. The identifier correlates evidence and grants no permission. Compare the preview with the single sent message.

1. Check the original receipt and local worktree instance. Verify the approved instruction in `agent read`, exactly one matching non-legacy run in `orchestration run-list`, and the complete `orchestration task-list` for that run. A partial chat or a run inventory beyond 50 pages of 100 cannot establish the link.
2. Return an early shared coordinator reply. Add a fifth task after the first four, then return a blocked task, a failed task and an outage. Confirm that progress updates remain silent, checks back off and the last valid counts survive. Ask a general question and verify that a slow status check cannot delay a Codex approval.
3. Complete every task with a dated result. Require the coordinator’s final line `ORBE_FINAL <request-id> <run-id> <finding>` after the matching user instruction. A later message mentioning a task from the same run supersedes an earlier conclusion. A notification from another run must leave it intact.
4. Repeat with two assignments sharing a chat. Check both states in order and verify each receipt keeps its own run. Replace the chat or the registered instance and check that Orbe withholds new findings. Restore the original evidence, reopen the app and request progress after an unrelated question. Verify that only read commands ran after approval and that no report text appears in SQLite.

## Result playback

1. Complete a tracked audit while dictating another question. Ask for progress after an unrelated public search. Verify that speech reads the actual counts and waits for the active answer to drain before announcing the project and final finding. The finding must stay out of Live, routing, dialogue history and SQLite.
2. Repeat with an approval arriving while speech connects. Expect no first sound until the review ends. Interrupt before and after the first sample. Only the former defers delivery automatically. Disconnect speech during a manual read of a queued result and verify that the automatic copy does not play.
3. Produce two replies with identical text and different turn IDs. Check the pending count and say “Lis le prochain résultat en attente.” Play one and restart during the other. Expect one pending reference and a silent launch. Repeat with an offline audit ahead of a direct answer. The next request must reach the direct answer without marking the audit played.
4. Ask for the audit result by project. Replace the registration or the run evidence, then name a different project with no results. Verify that no other finding is spoken. Restore the original evidence and ask again. Replays must cause no new Codex turns, chat launches, sends or worker runs.
