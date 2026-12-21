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

Once dependencies and advisory data are cached, the tests run without credentials or live services. They use simulated conversations, temporary SQLite databases, scripted Unix sockets and a stand-in Orca executable.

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

### Optional delegation

The live checks used Orca 1.4.314 with a local workspace in a separate profile. A Codex thread launched outside Orca could use its CLI but had no native coordinator mailbox. Orbe therefore opens a dedicated Orca chat only after approval. Each request stays attached to the original Codex conversation.

1. Make `orca` available to the client and reopen the same project. Ask for two independent reviews, one on the fix and one on coverage. Check the combined assignment and approve it once.
2. While the reviews run, ask why booking a fourth seat in a room with three occupied seats is incorrect. Check that the answer arrives in the original conversation.
3. Reopen Orbe and inspect `/status`. Wait for the coordinator’s report before drawing conclusions. Request a follow-up from the coverage reviewer. Check that the destination is the existing chat.
4. Confirm that there was one chat launch and two sends with distinct receipts. Inspect the isolated Orca task results separately if you need to verify who answered.

In the live fixture the coordinator received both reviews in one assignment. The initial result and follow-up came from shared turns. Orca’s task records showed that the same coverage worker supplied the follow-up assertion, `assert!(!can_book(3, 3))`. The client recovered the coordinator’s latest message. The CLI did not expose a verifiable link between the chat and an orchestration run, so Orbe stores no inferred run ID.

In a separate test, the local CLI accepted a message and its output was withheld from Orbe. Relaunch reported uncertain delivery without sending the message again. A client with no Orca executable could still use the original Codex conversation. An approved follow-up could not start while the executable was missing. Restoring it brought back the earlier receipt. A new explicit approval sent the follow-up to the original chat.

## Limits

The live checks cover client restarts with a running local server. They do not establish that running work survives a server shutdown or machine restart. Orca can still act on a command dispatched before a cancellation arrives.

Recovery checks at most 32 pages of eight turns. Without a saved turn ID, Orbe needs the full history to verify a unique match. If the scan reaches that limit with more pages remaining, finds conflicting matches or cannot locate an acknowledged turn, startup exits before `/abandon` is available. The request remains pending and Orbe sends nothing. Reconnecting can only resolve it once the server supplies enough evidence.
