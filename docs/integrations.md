# Agent Integration

Register `claw-hooks hook` in each agent's hooks file. This page lists, per agent, where the file lives, which events to register, and what the agent can and cannot receive back. How claw-hooks reads each agent's payload and what it answers is in the [CLI reference](cli-reference.md).

Command hooks (`[[command_hooks]]`) need no entry of their own: their checkers run inside the command-blocking entry shown for each agent below. A checker can block a command on every agent, but its context reaches the agent only on Claude Code, Codex CLI, and Grok CLI (`PreToolUse`). See [Command Hook Protocol](cli-reference.md#command-hook-protocol).

## Claude Code

Add to `~/.claude/settings.json` (user) or `.claude/settings.json` (project):

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash|PowerShell",
        "hooks": [{ "type": "command", "command": "claw-hooks hook", "onFailure": "block" }]
      }
    ],
    "PreSkillShellCommand": [
      {
        "matcher": "Bash|PowerShell",
        "hooks": [{ "type": "command", "command": "claw-hooks hook", "onFailure": "block" }]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "Write|Edit|MultiEdit|NotebookEdit",
        "hooks": [{ "type": "command", "command": "claw-hooks hook" }]
      }
    ],
    "Stop": [
      {
        "matcher": "",
        "hooks": [{ "type": "command", "command": "claw-hooks hook" }]
      }
    ]
  }
}
```

`PreSkillShellCommand` checks the shell commands that a skill or slash command injects while it loads (`` !`command` ``). `PreToolUse` does not fire for those commands, so without this entry they run unchecked. It needs Claude Code v2.1.332 or later. Earlier versions ignore the entry and open each interactive session with the warning `Unknown hook event "PreSkillShellCommand" was ignored`, so update first or leave the entry out.

`onFailure: "block"` (v2.1.295 or later) stops the command when claw-hooks itself cannot start, crashes, or times out. Without it, Claude Code lets the command through in those cases. Set it only on the two command-blocking entries: it has no effect on `Stop`, and a formatter failure after an edit has nothing left to block.

Use `PostToolUse` for post-edit formatters. Claude Code also offers the filesystem-watcher event `FileChanged`, which claw-hooks passes through: a formatter rewrite can trigger that event again, and a generic formatter need not be idempotent. Do not register extension hooks under `FileChanged`.

The `Bash|PowerShell` matcher also covers Monitor shell commands on Claude Code v2.1.314+. With a broad matcher such as `.*` or one naming `Monitor`, claw-hooks reads Monitor’s `command` through the same filters; WebSocket-only `ws` watches pass through. See [Monitor matching](https://code.claude.com/docs/en/hooks#match-monitor-commands).

Grok CLI and Devin read these settings files too. If you use either of them, see [Grok CLI](#grok-cli) and [Devin CLI / Devin Local](#devin-cli--devin-local) before you register claw-hooks a second time.

## Cursor

Add to `<project>/.cursor/hooks.json` (project) or `~/.cursor/hooks.json` (user):

```json
{
  "version": 1,
  "hooks": {
    "preToolUse": [
      {
        "command": "claw-hooks hook --format cursor",
        "matcher": "Shell|Bash|Terminal|Exec|Run|Command",
        "failClosed": true
      }
    ],
    "beforeShellExecution": [
      { "command": "claw-hooks hook --format cursor", "failClosed": true }
    ],
    "afterFileEdit": [
      { "command": "claw-hooks hook --format cursor" }
    ],
    "stop": [
      { "command": "claw-hooks hook --format cursor" }
    ]
  }
}
```

> **`failClosed: true` on the command-blocking hooks is recommended.** Cursor is fail-open by default: a clean block (exit `0` plus `{"permission":"deny", …}` on stdout) works without it, but if claw-hooks itself crashes or times out, Cursor lets the command through unless `failClosed: true` is set. Leave it off for `afterFileEdit`/`stop` (a formatter/lint crash should not block the agent).

> **Keep the matcher on `preToolUse`.** That hook fires for *every* tool, so without a matcher a large `Write` also reaches claw-hooks; once the payload exceeds the 4 MiB stdin limit it can no longer be parsed, and `preToolUse` is a pre-execution gate, so the fail-closed path denies a file write that claw-hooks has no opinion about. Cursor matchers are regular expressions, so the pattern above stays deliberately broad — a false positive is harmless (claw-hooks still passes through anything without `tool_input.command`), and a false negative is covered by `beforeShellExecution`, which is shell-specific by event rather than by tool name.

> **Prefer project hooks when you use stop-time lint.** Cursor runs project hooks (`<project>/.cursor/hooks.json`) from the project root, but user hooks (`~/.cursor/hooks.json`) from `~/.cursor/`. claw-hooks resolves `condition = { file_exists = "Cargo.toml" }`, the `.claw-hooks.toml` lookup, and each hook's own working directory from that directory, so a user-level registration makes every project-type condition fail silently — and a hook without a condition (a `git-sc` auto-commit, say) runs in your Cursor config directory instead of the repository.

To format files after Tab completions too, register the same command under `afterTabFileEdit`.

> **Post-edit diagnostics can't be returned to Cursor.** `afterFileEdit` has no documented output schema, so formatters still rewrite files but linter text has nowhere to go. Run project-wide lint as a `stop` hook when you need the diagnostics — those come back through `followup_message`.

Cursor's official hooks page now redirects to [Agents Window hooks](https://docs.grok.com/build/agents-window/hooks) in the Grok Build documentation. The Agents Window reads the same `.cursor/hooks.json` with the same camelCase event names, so use this section for it. For Grok's terminal UI, see [Grok CLI](#grok-cli).

## Windsurf (Cascade)

Add to `~/.codeium/windsurf/hooks.json` (user) or `.windsurf/hooks.json` (project):

```json
{
  "hooks": {
    "pre_run_command": [
      { "command": "claw-hooks hook --format windsurf", "show_output": true }
    ],
    "post_write_code": [
      { "command": "claw-hooks hook --format windsurf", "show_output": true }
    ],
    "post_cascade_response": [
      { "command": "claw-hooks hook --format windsurf", "show_output": true }
    ]
  }
}
```

`post_cascade_response_with_transcript` is also supported as a Stop event. Register the same command under **one** of the two response events to avoid running stop hooks twice. The transcript path is not read; this event does not supply a final response for `CLAW_HOOKS_AGENT_MESSAGE`. Both events are asynchronous, so stop-hook failures cannot block the agent.

## Antigravity CLI

Add to `~/.gemini/config/hooks.json` (user) or `<project>/.agents/hooks.json` (project workspace):

```json
{
  "claw-hooks": {
    "PreToolUse": [
      {
        "matcher": "run_command|manage_task",
        "hooks": [{ "type": "command", "command": "claw-hooks hook --format agy --event PreToolUse" }]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "write_to_file|replace_file_content|multi_replace_file_content",
        "hooks": [{ "type": "command", "command": "claw-hooks hook --format agy --event PostToolUse" }]
      }
    ],
    "Stop": [
      { "type": "command", "command": "claw-hooks hook --format agy --event Stop" }
    ]
  }
}
```

Notes:
- **The matcher covers `manage_task` as well as `run_command`.** With `Action: "send_input"`, `manage_task` writes its `Input` to a running process's stdin. Start a persistent shell with `run_command` + `RunPersistent: true` and every later command arrives through `send_input` without ever passing `CommandLine`, so leaving `manage_task` unmatched lets the rm/kill/dd filters be bypassed entirely. The other actions (`list` / `status` / `kill`) manage the agent's own background tasks — unrelated to the shell `kill` command — and pass through.
- **Pass `--event` for Antigravity.** Antigravity payloads carry no event-name field, and `PreToolUse` and `PostToolUse` are indistinguishable by shape — both send `toolCall` plus `stepIdx`, differing only in an optional `error`. Since `hooks.json` registers each event separately, `--event` tells claw-hooks which one it is. Without it, claw-hooks infers the event and resolves the ambiguous case to `PreToolUse`, which keeps command blocking intact but leaves post-edit hooks inactive. The name can also be written as `preToolUse` or `pre_tool_use`; a name claw-hooks does not know has the same effect as leaving the option out.
- Extension hooks work on Antigravity when `--event PostToolUse` is set: the edited path is read from `toolCall.args.TargetFile`. The official `PostToolUse` output is fixed at `{}`, so formatters and linters **run** but their diagnostics cannot be returned to the agent. To surface diagnostics, run project-wide lint/typecheck as Stop hooks — those failures are injected back via `{"decision":"continue","reason":"..."}`.
- Antigravity has no `stop_hook_active` / `loop_count` equivalent (`executionNum` is just an attempt counter and is `1` on a normal first stop), so claw-hooks cannot break a loop caused by a stop hook that fails forever. Give reported stop hooks a self-limiting exit condition.
- `PreInvocation` / `PostInvocation` are out of claw-hooks' scope and pass through automatically; no hook entry is needed for those events.
- Official Antigravity hooks docs: <https://antigravity.google/docs/customizations/hooks>

## Codex CLI

Register the hooks once in `$CODEX_HOME/hooks.json` (usually `~/.codex/hooks.json`) or in a trusted project's `.codex/hooks.json`. Codex runs matches from both files, so duplicate registration can run a formatter or Stop command twice. Open [`/hooks`](https://learn.chatgpt.com/docs/hooks#review-and-trust-hooks) to review and trust new or changed definitions before using them.

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "claw-hooks hook --format codex"
          }
        ]
      }
    ],
    "PermissionRequest": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "claw-hooks hook --format codex"
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "Bash|apply_patch|Edit|Write",
        "hooks": [
          {
            "type": "command",
            "command": "claw-hooks hook --format codex"
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "claw-hooks hook --format codex"
          }
        ]
      }
    ]
  }
}
```

Codex hooks are enabled by default. If you explicitly configure feature flags, use the current `[features] hooks` key; the older `codex_hooks` alias is deprecated.

## Devin CLI / Devin Local

Use `--format devin`, separate from legacy Windsurf Cascade. Put this object in `.devin/hooks.v1.json`; in `~/.config/devin/config.json` (`%APPDATA%\devin\config.json` on Windows), nest it under `"hooks"`:

```json
{
  "PreToolUse": [{"matcher": "^exec$", "hooks": [{"type": "command", "command": "claw-hooks hook --format devin"}]}],
  "PostToolUse": [{"matcher": "^(write|edit|notebook_edit|apply_patch)$", "hooks": [{"type": "command", "command": "claw-hooks hook --format devin"}]}],
  "Stop": [{"hooks": [{"type": "command", "command": "claw-hooks hook --format devin"}]}]
}
```

`PermissionRequest` can also use the `^exec$` entry. Non-blocking calls return `{}`; rejected calls and failed reported Stop hooks return `decision: "block"` with `reason`. Post-edit output uses `hookSpecificOutput.additionalContext`. Continuing stops (`stop_hook_active: true`) skip hooks, with no automatic retry.

**A Claude Code registration does not protect Devin.** By default Devin also loads the hooks in `.claude/settings.json` and `~/.claude/settings.json`, but it matches them against its own tool names. `Bash|PowerShell` does not match `exec`, so commands stay unchecked, while the `Stop` entry has no tool name to match and does run. Register the hooks above as well. Stop hooks then run twice, once from each file; to prevent that, turn off the import from Claude Code in `~/.config/devin/config.json`. This also stops Devin from reading Claude Code's rules, skills, and MCP servers:

```json
{ "read_config_from": { "claude": false } }
```

File edits accept `file_path`, `path`, or `notebook_path`; patches accept `patch` or `command`. The official reference names the tools without a complete argument schema: these shapes have automated coverage, but live CLI/Local integration is unverified. `write_to_process` input forwarding is outside this adapter's coverage; interactive shell sessions are not a complete enforcement boundary.

Sources: [Hooks](https://docs.devin.ai/cli/extensibility/hooks/overview), [Lifecycle Hooks](https://docs.devin.ai/cli/extensibility/hooks/lifecycle-hooks), [Configuration Import](https://docs.devin.ai/cli/reference/configuration/read-config-from).

## Grok CLI

If claw-hooks is already registered for Claude Code, Grok uses that registration as well: it reads `~/.claude/settings.json` and `.claude/settings.json` by default, and claw-hooks recognizes Grok's payload there. To register claw-hooks for Grok itself, add a JSON file under `~/.grok/hooks/` (personal) or `<project>/.grok/hooks/` (project):

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "hooks": [{ "type": "command", "command": "claw-hooks hook --format grok", "failClosed": true }]
      }
    ],
    "PostToolUse": [
      {
        "hooks": [{ "type": "command", "command": "claw-hooks hook --format grok" }]
      }
    ],
    "Stop": [
      {
        "hooks": [{ "type": "command", "command": "claw-hooks hook --format grok" }]
      }
    ]
  }
}
```

Notes:
- **Register claw-hooks in one place.** Grok merges the hooks from `~/.grok/hooks/`, Claude Code's settings, and Cursor's `hooks.json`. It runs the same command only once, but `claw-hooks hook` and `claw-hooks hook --format grok` are different commands, so both run and every stop hook runs twice. If you use the file above, turn off the other sources in `~/.grok/config.toml`. Any other hooks in those files then stop running in Grok too:

  ```toml
  [compat.claude]
  hooks = false

  [compat.cursor]
  hooks = false
  ```

- **Trust the folder first.** In an interactive session Grok runs no hooks, not even your personal ones, until the folder is trusted, so commands are not checked either. Grok asks when you open the folder; `/hooks-trust` and `--trust` do the same. `grok -p` runs your personal hooks without that step, but not the project's.
- **`failClosed: true` on `PreToolUse` is recommended.** Without it, Grok lets the command through when claw-hooks cannot start, crashes, or times out. In Claude Code's settings file, `onFailure: "block"` does the same.
- **Leave `matcher` out on `PreToolUse`.** `run_terminal_command` is not the only Grok tool that runs shell commands: `monitor` does too, and the documented aliases of `Bash` do not include it. claw-hooks checks every tool whose input has a `command` and passes the rest through. On `PostToolUse`, you can set `"matcher": "Edit|Write|NotebookEdit"` to avoid starting claw-hooks after every read or search; Grok maps those names onto its own editing tools.
- `timeout` is in seconds. It defaults to `5` on `PreToolUse` and `600` on `PostToolUse` and `Stop`. Raise the `PreToolUse` value if a command hook's checker needs longer.
- Lint output from `PostToolUse` reaches the agent as `additionalContext`, and a failed reported stop hook keeps the agent working, as on Claude Code. Grok ends the turn after 8 continuations, whatever the hooks return.
- Stop hooks run only when a turn completes (`reason: "end_turn"`). Grok also fires `Stop` when the session ends, but cancels those hooks after 1.5 seconds and ignores the result, so claw-hooks runs nothing there.

The payloads and responses follow the hook guide that ships with Grok CLI (`~/.grok/docs/user-guide/10-hooks.md`) and have automated coverage. They have not been tried against a live Grok session.

Source: [Terminal UI hooks](https://docs.grok.com/build/features/hooks).
