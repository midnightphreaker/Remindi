# Remindi for Codex

An optional Linux adapter for an existing Remindi MCP endpoint. It runs independently of Todoer. It uses remindi_list for delivery and never acknowledges reminders or starts an idle model turn.

## Setup

Build with `cargo build --locked --release` in this directory. Place the remindi-codex executable on PATH. Set REMINDI_URL to the MCP endpoint, REMINDI_PROJECT_ID to the exact project ID and REMINDI_PROJECT_ROOT to the absolute directory. Supply REMINDI_API_TOKEN through the process environment only if required. Use a trusted endpoint without credentials in its URL.

Merge the UserPromptSubmit entry from hooks.json into your Codex hooks configuration. Preserve other hooks and review the resulting hook in Codex. The hook only runs for the configured directory and reads the current session ID. For reminders with no source session, optionally set REMINDI_FALLBACK_SESSION to one explicit session ID.

For idle polling, set REMINDI_SESSION_ID to the thread you intend to resume and run `sh codex-with-remindi`. The launcher supervises a single poller while that Codex process is running. Use one launcher per thread. The launcher assumes the selected thread is active and belongs to this project. It has no independent archive lookup. For a new thread, use the prompt hook alone until you have its ID.

## Delivery

The poller checks immediately, then every ten seconds or at the next deadline, whichever comes first. It emits only a count on stderr. The prompt hook rechecks before passing up to eight new notices to a user-started turn. Condition and lifecycle triggers without timestamps require normal lifecycle checks.

Receipts and the latest due snapshot live in `$XDG_DATA_HOME/remindi-codex/inbox.db` or `~/.local/share/remindi-codex/inbox.db`. The inbox contains reminder text. Display and prompt delivery have separate receipts. A failure after persisting a receipt but before presenting it can lose a notification. Check Remindi directly for outstanding work. Neither a receipt nor an alert proves completion.

The optional Todoer integration uses the schedule subcommand for explicit writes. Set TODOER_REMINDI to the absolute path to this executable in the Codex process environment. Remove that setting to use local scheduling for new tasks. Existing remote reminders still need this adapter for changes.

## Validation

Run `cargo test --locked` and `cargo clippy --all-targets -- -D warnings`. The loopback fixture checks timed polling, MCP call names and prompt deduplication without a model or live Remindi service. The fake clock tests cover deadline, snooze and recurrence behavior.
