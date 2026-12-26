# 0002. Read Claude Code and Grok CLI events through one table

Accepted on 2026-12-24.

## Context

The event name decides whether claw-hooks checks a command. Two places need that mapping. The parser picks the filters to run, and the fail-closed guard (`blocks_would_loop_or_be_ignored`) decides whether a payload that cannot be read is denied or let through. Each compared the name with its own list of exact spellings.

Grok CLI sends `pre_tool_use` in `hookEventName` and `PreToolUse` in the alias `hook_event_name`. Both lists knew only `PreToolUse` and looked at `hookEventName` first, so the parser passed every command through as an unsupported event and the guard let unreadable payloads through. Grok also runs the hooks in Claude Code's settings files, so the same payload can arrive with `--format claude`.

## Decision

`claude_compatible_event` (`src/service/adapter.rs`) is the only event table for Claude Code and Grok CLI. It compares names without case or separators, so `pre_tool_use` and `PreToolUse` are one event. The parser and the guard both use it, and the guard takes its answer from `HookEvent::gates_command()`, which also selects the events the command filters handle. A payload with `hookEventName` goes to the Grok parser whichever `--format` was given of the two.

A name that is not in the table still passes through. claw-hooks supports only the events it needs, so an unknown name is normally a lifecycle event it never inspects.

## Alternatives and consequences

Adding `pre_tool_use` to both lists would have fixed this spelling and kept two lists that can drift apart again. Reading the `hook_event_name` alias first would have depended on Grok continuing to send it. Denying unknown names would have blocked every event claw-hooks does not support, including those an agent adds later.

Codex and Devin keep their own tables, because `PermissionRequest` is a gate there and passes through for Claude Code and Grok. Cursor, Windsurf, and Antigravity use other names or payload shapes. Their parser and guard must still be changed together. Revisit the loose comparison if an agent introduces two events whose names differ only in case or separators.
