//! Grok CLI のフック入出力。
//!
//! 公式仕様は Grok CLI に同梱されるユーザーガイドの `10-hooks.md`
//! （`~/.grok/docs/user-guide/`）。大半は Claude Code 互換だが、次の点が違う。
//! - イベント名は `hookEventName` に snake_case（`pre_tool_use`）、`hook_event_name` に
//!   PascalCase（`PreToolUse`）で入る
//! - ほかのキーは camelCase（`toolName` / `toolInput` / `stopHookActive`）。主なキーは
//!   Claude Code の snake_case の別名も一緒に届く
//! - ツール名は Grok 自身のもの（`run_terminal_command` / `search_replace` など）
//! - `PreToolUse` の明示的な拒否は exit 2 と deny の JSON。0 と 2 以外の終了コードは素通りする
//!
//! Grok は `~/.claude/settings.json` のフックも既定で読み、そこへも同じ入力を渡す。
//! `--format claude` に届いたその入力も、`parse_claude_input` がこのモジュールへ回す。

use super::{
    FormatAdapter, claude_compatible_event, claude_compatible_event_name, reported_cwd,
    reported_session_id,
};
use crate::domain::{
    BashInput, Decision, FileOperationInput, HookEvent, HookInput, StopInput, StopSessionKind,
    SubagentInput, ToolInput,
};
use crate::service::log_sanitizer::summarize_hook_input;
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use tracing::debug;

/// 編集したファイルのパスが入る引数名（ツールの系統ごとに違う）。
const EDIT_PATH_KEYS: [&str; 5] = [
    // search_replace / hashline_edit / write
    "file_path",
    // OpenCode 互換の edit / write
    "filePath",
    // Cursor 互換の StrReplace / Write
    "path",
    // Cursor 互換の EditNotebook
    "target_notebook",
    // Claude Code の NotebookEdit
    "notebook_path",
];

/// 1 つのファイルを編集するツールか。
///
/// ファイルパスの有無では判定しない。LSP の問い合わせや、Codex 互換・OpenCode 互換の
/// 読み取りツールも `file_path` / `filePath` を送るため、読んだだけのファイルに formatter が
/// 走って内容を書き換えてしまう。
fn edits_single_file(tool_name: &str) -> bool {
    matches!(
        tool_name,
        // Grok の標準のツール（`write` は OpenCode 互換でも同じ名前）
        "search_replace" | "hashline_edit" | "write"
            // OpenCode 互換のツール
            | "edit"
            // Cursor 互換のツール
            | "StrReplace" | "Write" | "EditNotebook"
            // Claude Code のツール名
            | "Edit" | "MultiEdit" | "NotebookEdit"
    )
}

/// 候補のキーを順に見て、最初に見つかった空白でない文字列を返す。
fn text_field<'a>(object: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| object.get(*key)?.as_str())
        .find(|value| !value.trim().is_empty())
}

/// ツールの引数（`toolInput`。別名は `tool_input`）を返す。引数の無いツールでは `Null`。
fn tool_arguments(raw: &Value) -> &Value {
    raw.get("toolInput")
        .or_else(|| raw.get("tool_input"))
        .unwrap_or(&Value::Null)
}

/// claw-hooks が検査しないツール・イベント用の HookInput を組み立てる。
fn passthrough(name: &str, session_id: Option<String>) -> HookInput {
    HookInput {
        event: HookEvent::Passthrough,
        tool_name: name.to_string(),
        tool_input: ToolInput::Other(Value::Null),
        session_id,
    }
}

impl FormatAdapter {
    pub(super) fn parse_grok_input(&self, input: &str) -> Result<HookInput> {
        debug!(input = %summarize_hook_input(input), "{} raw input", self.log_prefix());

        let raw: Value =
            serde_json::from_str(input).map_err(|e| anyhow!("Failed to parse Grok input: {e}"))?;
        self.parse_grok_payload(&raw)
    }

    /// JSON として読めた Grok の入力を、内部の HookInput に変換する。
    pub(super) fn parse_grok_payload(&self, raw: &Value) -> Result<HookInput> {
        let raw_event = claude_compatible_event_name(raw)
            .ok_or_else(|| anyhow!("Missing hookEventName field"))?;
        let session_id =
            reported_session_id(raw.get("sessionId").or_else(|| raw.get("session_id")));

        match claude_compatible_event(raw_event) {
            event if event.gates_command() => self.parse_grok_command(raw, event, session_id),
            HookEvent::AfterFileEdit => Ok(self.parse_grok_edit(raw, session_id)),
            HookEvent::Stop => self.parse_grok_stop(raw, session_id),
            event @ (HookEvent::SubagentStart | HookEvent::SubagentStop) => {
                Ok(Self::parse_grok_subagent(raw, event, session_id))
            }
            _ => {
                debug!(
                    agent = self.format.label(),
                    hook_event_name = raw_event,
                    mapped_event = ?HookEvent::Passthrough,
                    "{} unsupported event, passing through", self.log_prefix()
                );
                Ok(passthrough(raw_event, session_id))
            }
        }
    }

    /// 実行前ゲート（`PreToolUse`）の入力から、検査するコマンドを取り出す。
    ///
    /// シェルを実行するツールは、名前ではなく `toolInput.command` の有無で見分ける。
    /// 名前で絞ると、`monitor` のように別の名前でコマンドを実行するツールが素通りする。
    /// ツール名はログとパススルーの表示に使うだけなので、無くてもエラーにしない。
    fn parse_grok_command(
        &self,
        raw: &Value,
        event: HookEvent,
        session_id: Option<String>,
    ) -> Result<HookInput> {
        let tool_name = text_field(raw, &["toolName", "tool_name"]).unwrap_or("unknown");
        let arguments = tool_arguments(raw);
        let Some(command) = text_field(arguments, &["command"]) else {
            // シェルだと分かっているツールのコマンドが読めないときは、検査できないので拒否する。
            if matches!(tool_name, "run_terminal_command" | "Shell" | "Bash") {
                return Err(anyhow!("Missing toolInput.command field"));
            }
            debug!(
                agent = self.format.label(),
                raw_tool_name = %tool_name,
                mapped_event = ?HookEvent::Passthrough,
                "{} tool out of scope for claw-hooks, passing through", self.log_prefix()
            );
            return Ok(passthrough(tool_name, session_id));
        };
        // セッションの `cwd` を優先し、無ければワークスペースのルートに倒す。
        let cwd = reported_cwd(raw.get("cwd")).or_else(|| reported_cwd(raw.get("workspaceRoot")));

        debug!(
            agent = self.format.label(),
            raw_tool_name = %tool_name,
            mapped_event = ?event,
            mapped_tool = "Bash",
            command_bytes = command.len(),
            has_cwd = cwd.is_some(),
            "{} parsed input", self.log_prefix()
        );
        Ok(HookInput {
            event,
            tool_name: "Bash".to_string(),
            tool_input: ToolInput::Bash(BashInput {
                command: command.to_string(),
                timeout: arguments.get("timeout").and_then(Value::as_u64),
                cwd,
            }),
            session_id,
        })
    }

    /// `PostToolUse` の入力から、保存後フックの対象になる編集済みファイルを取り出す。
    fn parse_grok_edit(&self, raw: &Value, session_id: Option<String>) -> HookInput {
        let tool_name = text_field(raw, &["toolName", "tool_name"]).unwrap_or("unknown");
        let arguments = tool_arguments(raw);
        let edited = if tool_name == "apply_patch" {
            // Codex 互換のツール。1 回で複数のファイルを変更する。
            text_field(arguments, &["patch"]).map(|patch| {
                (
                    "MultiEdit",
                    ToolInput::Files(Self::parse_apply_patch_file_inputs(patch)),
                )
            })
        } else if edits_single_file(tool_name) {
            text_field(arguments, &EDIT_PATH_KEYS).map(|path| {
                (
                    "Write",
                    ToolInput::File(FileOperationInput {
                        file_path: path.to_string(),
                        content: None,
                    }),
                )
            })
        } else {
            None
        };
        let Some((mapped_tool, tool_input)) = edited else {
            debug!(
                agent = self.format.label(),
                raw_tool_name = %tool_name,
                mapped_event = ?HookEvent::Passthrough,
                "{} tool out of scope for claw-hooks, passing through", self.log_prefix()
            );
            return passthrough(tool_name, session_id);
        };

        debug!(
            agent = self.format.label(),
            raw_tool_name = %tool_name,
            mapped_event = ?HookEvent::AfterFileEdit,
            mapped_tool,
            "{} parsed input", self.log_prefix()
        );
        HookInput {
            event: HookEvent::AfterFileEdit,
            tool_name: mapped_tool.to_string(),
            tool_input,
            session_id,
        }
    }

    /// `Stop` の入力を変換する。
    ///
    /// Grok はターンの終わりのほかに、セッションの終了時（`reason` が `channel_closed` /
    /// `shutdown`）にも `Stop` を発火する。こちらは最大 1.5 秒で打ち切られ、判定も捨てられる。
    /// Stop フックを走らせると、自動コミットなどが途中で切られるだけなので素通しする
    /// （公式仕様も `reason == "end_turn"` だけを対象にするよう指示している）。
    fn parse_grok_stop(&self, raw: &Value, session_id: Option<String>) -> Result<HookInput> {
        if let Some(reason) = text_field(raw, &["reason"]).filter(|reason| *reason != "end_turn") {
            debug!(
                agent = self.format.label(),
                reason,
                mapped_event = ?HookEvent::Passthrough,
                "{} stop outside a completed turn, passing through", self.log_prefix()
            );
            return Ok(passthrough("Stop", session_id));
        }

        // 継続中の停止を見落とすと、直らない失敗で作業を続けさせ続ける。値が読めないときは
        // エラーにして停止を許す（`format_error_for_input` が Stop では `{}` を返す）。
        let stop_hook_active = match raw
            .get("stopHookActive")
            .or_else(|| raw.get("stop_hook_active"))
        {
            None | Some(Value::Null) => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| anyhow!("Invalid stopHookActive field"))?,
        };
        // サブエージェントの中で発火したイベントにだけ `subagentType` が入る。
        let session_kind = if text_field(raw, &["subagentType", "agent_type"]).is_some() {
            StopSessionKind::Delegated
        } else {
            StopSessionKind::Primary
        };

        debug!(
            agent = self.format.label(),
            event = ?HookEvent::Stop,
            stop_hook_active,
            session_kind = ?session_kind,
            "{} parsed input", self.log_prefix()
        );
        Ok(HookInput {
            event: HookEvent::Stop,
            tool_name: "Stop".to_string(),
            tool_input: ToolInput::Stop(StopInput {
                status: None,
                loop_count: None,
                response: None,
                agent_message: text_field(raw, &["lastAssistantMessage", "last_assistant_message"])
                    .map(String::from),
                stop_hook_active,
                session_kind,
            }),
            session_id,
        })
    }

    /// `SubagentStart` / `SubagentStop` の入力を変換する（NanoBuddy の通知用）。
    fn parse_grok_subagent(raw: &Value, event: HookEvent, session_id: Option<String>) -> HookInput {
        let tool_name = if event == HookEvent::SubagentStart {
            "SubagentStart"
        } else {
            "SubagentStop"
        };

        HookInput {
            event,
            tool_name: tool_name.to_string(),
            tool_input: ToolInput::Subagent(SubagentInput {
                subagent_type: text_field(
                    raw,
                    &["subagentType", "subagent_type", "agentType", "agent_type"],
                )
                .map(String::from),
                prompt: text_field(raw, &["prompt"]).map(String::from),
                status: text_field(raw, &["status"]).map(String::from),
                duration: raw.get("duration").and_then(Value::as_u64),
            }),
            session_id,
        }
    }

    pub(super) fn format_grok_output(
        &self,
        decision: &Decision,
        event: HookEvent,
    ) -> Result<String> {
        match decision {
            // 実行前の拒否。`exit_code` も 2（明示的な拒否）を返し、JSON と終了コードの
            // どちらを読んでもブロックが成立するようにする。
            Decision::Block { message } if event.gates_command() => Ok(json!({
                "decision": "deny",
                "reason": self.normalize_and_truncate(message)
            })
            .to_string()),
            // それ以外は Claude Code と同じ語彙が届く。PostToolUse と PreToolUse の
            // `additionalContext`、Stop の `decision:"block"` + `reason` と `systemMessage`。
            _ => self.format_claude_output(decision, event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Format;

    fn grok() -> FormatAdapter {
        FormatAdapter::new(Format::Grok, 0)
    }

    /// 公式仕様の形の入力（camelCase のキーと、snake_case の別名の両方を持つ）を作る。
    ///
    /// `hookEventName` は snake_case、`hook_event_name` は PascalCase の値を持つ。
    fn payload(snake_event: &str, pascal_event: &str, extra: Value) -> Value {
        let mut raw = json!({
            "hookEventName": snake_event,
            "hook_event_name": pascal_event,
            "sessionId": "grok-session",
            "session_id": "grok-session",
            "cwd": "/work/project",
            "workspaceRoot": "/work",
            "permissionMode": "default",
            "permission_mode": "default",
            "timestamp": "2026-04-14T12:00:00Z",
        });
        for (key, value) in extra.as_object().unwrap() {
            raw[key] = value.clone();
        }
        raw
    }

    /// ツール系イベントの入力を作る（ツール名と引数は両方の綴りで届く）。
    fn tool_payload(snake_event: &str, pascal_event: &str, tool: &str, input: Value) -> Value {
        payload(
            snake_event,
            pascal_event,
            json!({
                "toolName": tool,
                "tool_name": tool,
                "toolInput": input,
                "tool_input": input,
                "toolUseId": "call-1",
                "tool_use_id": "call-1",
                "toolInputTruncated": false,
            }),
        )
    }

    fn parse(raw: &Value) -> HookInput {
        grok().parse_input(&raw.to_string()).unwrap()
    }

    fn command_of(input: &HookInput) -> &BashInput {
        match &input.tool_input {
            ToolInput::Bash(bash) => bash,
            other => panic!("Bash 入力になるべき: {other:?}"),
        }
    }

    // --- 実行前ゲート ---

    #[test]
    fn documented_shell_call_reaches_the_command_gate() {
        let raw = tool_payload(
            "pre_tool_use",
            "PreToolUse",
            "run_terminal_command",
            json!({"command": "rm -rf /tmp/x", "timeout": 30}),
        );
        let parsed = parse(&raw);
        assert_eq!(parsed.event, HookEvent::BeforeCommand);
        assert!(parsed.is_shell_tool());
        assert_eq!(parsed.session_id.as_deref(), Some("grok-session"));
        let bash = command_of(&parsed);
        assert_eq!(bash.command, "rm -rf /tmp/x");
        assert_eq!(bash.timeout, Some(30));
        assert_eq!(bash.cwd.as_deref(), Some("/work/project"));
    }

    #[test]
    fn every_spelling_of_the_event_name_is_accepted() {
        for name in ["pre_tool_use", "PreToolUse", "preToolUse"] {
            for key in ["hookEventName", "hook_event_name"] {
                let raw = json!({
                    key: name,
                    "toolName": "run_terminal_command",
                    "toolInput": {"command": "rm -rf /"},
                });
                let parsed = parse(&raw);
                assert_eq!(parsed.event, HookEvent::BeforeCommand, "{key}: {name}");
            }
        }
        // 先に見るキーが空でも、もう一方で判別する
        let raw = json!({
            "hookEventName": "",
            "hook_event_name": "PreToolUse",
            "toolInput": {"command": "rm -rf /"},
        });
        assert_eq!(parse(&raw).event, HookEvent::BeforeCommand);
    }

    #[test]
    fn command_is_checked_regardless_of_tool_name() {
        // `monitor` やCursor 互換の `Shell` など、名前の違うツールもコマンドを実行する。
        for tool in [
            "run_terminal_command",
            "Shell",
            "Bash",
            "monitor",
            "future_shell",
        ] {
            let raw = tool_payload(
                "pre_tool_use",
                "PreToolUse",
                tool,
                json!({"command": "rm -rf /"}),
            );
            let parsed = parse(&raw);
            assert_eq!(parsed.event, HookEvent::BeforeCommand, "{tool}");
            assert_eq!(parsed.tool_name, "Bash", "{tool}");
        }
        // ツール名が無くてもコマンドは検査する
        let raw = json!({"hookEventName": "pre_tool_use", "toolInput": {"command": "rm -rf /"}});
        assert_eq!(command_of(&parse(&raw)).command, "rm -rf /");
    }

    #[test]
    fn unreadable_command_of_a_known_shell_tool_is_rejected() {
        for tool in ["run_terminal_command", "Shell", "Bash"] {
            for input in [
                json!({}),
                json!({"command": "  "}),
                json!({"command": ["bash", "-lc", "rm -rf /"]}),
            ] {
                let raw = tool_payload("pre_tool_use", "PreToolUse", tool, input.clone());
                let error = grok().parse_input(&raw.to_string()).unwrap_err();
                assert!(
                    error.to_string().contains("toolInput.command"),
                    "{tool} {input}: {error}"
                );
            }
        }
    }

    #[test]
    fn tools_without_a_command_pass_through() {
        // 引数の無いツールは `toolInput` をキーごと送らないことがある
        let without_input = json!({"hookEventName": "pre_tool_use", "toolName": "todo_read"});
        for raw in [
            without_input,
            tool_payload(
                "pre_tool_use",
                "PreToolUse",
                "read_file",
                json!({"target_file": "/tmp/a"}),
            ),
            // 編集前は対象外（保存後フックは PostToolUse で走る）
            tool_payload(
                "pre_tool_use",
                "PreToolUse",
                "search_replace",
                json!({"file_path": "/tmp/a.py", "old_string": "a", "new_string": "b"}),
            ),
        ] {
            assert_eq!(parse(&raw).event, HookEvent::Passthrough, "{raw}");
        }
    }

    #[test]
    fn missing_event_name_is_an_error() {
        // イベント名は、どのイベントとして扱うかを決めるただ 1 つの項目なので必須。
        for raw in [
            json!({"sessionId": "s"}),
            json!({"hookEventName": "", "hook_event_name": " "}),
            json!({"hookEventName": 1}),
        ] {
            let error = grok().parse_input(&raw.to_string()).unwrap_err();
            assert!(
                error.to_string().contains("hookEventName"),
                "{raw}: {error}"
            );
        }
    }

    // --- 保存後フック ---

    #[test]
    fn edit_tools_report_the_edited_file() {
        for (tool, key) in [
            ("search_replace", "file_path"),
            ("hashline_edit", "file_path"),
            ("write", "file_path"),
            ("write", "filePath"),
            ("edit", "filePath"),
            ("StrReplace", "path"),
            ("Write", "path"),
            ("EditNotebook", "target_notebook"),
            ("Edit", "file_path"),
            ("MultiEdit", "file_path"),
            ("NotebookEdit", "notebook_path"),
        ] {
            let raw = tool_payload(
                "post_tool_use",
                "PostToolUse",
                tool,
                json!({key: "/tmp/a.py"}),
            );
            let parsed = parse(&raw);
            assert_eq!(parsed.event, HookEvent::AfterFileEdit, "{tool} {key}");
            assert_eq!(parsed.tool_name, "Write", "{tool} {key}");
            assert!(
                matches!(&parsed.tool_input, ToolInput::File(file) if file.file_path == "/tmp/a.py"),
                "{tool} {key}: {:?}",
                parsed.tool_input
            );
        }
    }

    #[test]
    fn apply_patch_reports_every_changed_file() {
        let patch = "*** Begin Patch\n*** Update File: old.rs\n*** Move to: new.rs\n\
                     *** Add File: added.rs\n+fn main() {}\n*** Delete File: gone.rs\n*** End Patch";
        let raw = tool_payload(
            "post_tool_use",
            "PostToolUse",
            "apply_patch",
            json!({"patch": patch}),
        );
        let parsed = parse(&raw);
        assert_eq!(parsed.event, HookEvent::AfterFileEdit);
        let ToolInput::Files(files) = parsed.tool_input else {
            panic!("Files 入力になるべき: {:?}", parsed.tool_input);
        };
        let paths: Vec<&str> = files.iter().map(|file| file.file_path.as_str()).collect();
        assert_eq!(paths, ["new.rs", "added.rs"]);
    }

    #[test]
    fn tools_that_do_not_edit_never_run_extension_hooks() {
        for (tool, input) in [
            // 読み取り専用でもファイルパスを送るツールがある
            (
                "lsp",
                json!({"operation": "hover", "file_path": "/tmp/a.py"}),
            ),
            ("read_file", json!({"file_path": "/tmp/a.py"})),
            ("read_file", json!({"target_file": "/tmp/a.py"})),
            ("read", json!({"filePath": "/tmp/a.py"})),
            // 消えたファイルには何も実行できない
            ("Delete", json!({"path": "/tmp/a.py"})),
            // MCP のツールの `path` は手元のファイルとは限らない
            (
                "github__write_file",
                json!({"path": "a.py", "content": "x"}),
            ),
            // コマンドの実行後
            ("run_terminal_command", json!({"command": "ls"})),
            // 編集ツールでも、パスが無ければ対象を決められない
            ("search_replace", json!({"old_string": "a"})),
            ("apply_patch", json!({})),
        ] {
            let raw = tool_payload("post_tool_use", "PostToolUse", tool, input);
            assert_eq!(parse(&raw).event, HookEvent::Passthrough, "{raw}");
        }
    }

    // --- Stop / サブエージェント ---

    fn stop_of(raw: &Value) -> StopInput {
        let parsed = parse(raw);
        assert_eq!(parsed.event, HookEvent::Stop, "{raw}");
        match parsed.tool_input {
            ToolInput::Stop(stop) => stop,
            other => panic!("Stop 入力になるべき: {other:?}"),
        }
    }

    #[test]
    fn stop_reads_the_continuation_flag() {
        for active in [false, true] {
            let raw = payload(
                "stop",
                "Stop",
                json!({
                    "reason": "end_turn",
                    "stopHookActive": active,
                    "stop_hook_active": active,
                    "lastAssistantMessage": "done",
                    "last_assistant_message": "done",
                }),
            );
            let stop = stop_of(&raw);
            assert_eq!(stop.stop_hook_active, active);
            assert_eq!(stop.agent_message.as_deref(), Some("done"));
            assert_eq!(stop.loop_count, None);
            assert_eq!(stop.session_kind, StopSessionKind::Primary);
        }
        // 別名だけの入力も読む。どちらも無ければ最初の停止として扱う。
        assert!(
            stop_of(&json!({"hookEventName": "stop", "stop_hook_active": true})).stop_hook_active
        );
        for raw in [
            json!({"hookEventName": "stop"}),
            json!({"hookEventName": "Stop", "stopHookActive": null}),
        ] {
            assert!(!stop_of(&raw).stop_hook_active, "{raw}");
        }
    }

    #[test]
    fn unreadable_continuation_flag_allows_the_stop() {
        let raw = payload("stop", "Stop", json!({"stopHookActive": "yes"})).to_string();
        let adapter = grok();
        assert!(adapter.parse_input(&raw).is_err());
        assert_eq!(adapter.format_error_for_input("broken", &raw), "{}");
        assert_eq!(adapter.error_exit_code(Some(&raw)), 0);
    }

    #[test]
    fn stop_outside_a_completed_turn_passes_through() {
        for reason in ["channel_closed", "shutdown", "future_reason"] {
            let raw = payload("stop", "Stop", json!({"reason": reason}));
            assert_eq!(parse(&raw).event, HookEvent::Passthrough, "{reason}");
        }
    }

    #[test]
    fn stop_inside_a_subagent_is_delegated() {
        for key in ["subagentType", "agent_type"] {
            let raw = payload(
                "stop",
                "Stop",
                json!({"reason": "end_turn", key: "explore"}),
            );
            assert_eq!(
                stop_of(&raw).session_kind,
                StopSessionKind::Delegated,
                "{key}"
            );
        }
    }

    #[test]
    fn subagent_events_carry_the_type() {
        for (snake, pascal, event, name) in [
            (
                "subagent_start",
                "SubagentStart",
                HookEvent::SubagentStart,
                "SubagentStart",
            ),
            (
                "subagent_stop",
                "SubagentStop",
                HookEvent::SubagentStop,
                "SubagentStop",
            ),
            // `SubagentEnd` は `SubagentStop` の別名
            (
                "subagent_end",
                "SubagentEnd",
                HookEvent::SubagentStop,
                "SubagentStop",
            ),
        ] {
            for key in ["subagentType", "agent_type"] {
                let raw = payload(
                    snake,
                    pascal,
                    json!({key: "explore", "prompt": "look", "status": "completed", "duration": 1200}),
                );
                let parsed = parse(&raw);
                assert_eq!(parsed.event, event, "{snake}");
                assert_eq!(parsed.tool_name, name, "{snake}");
                let ToolInput::Subagent(subagent) = parsed.tool_input else {
                    panic!("Subagent 入力になるべき: {:?}", parsed.tool_input);
                };
                assert_eq!(subagent.subagent_type.as_deref(), Some("explore"), "{key}");
                assert_eq!(subagent.prompt.as_deref(), Some("look"));
                assert_eq!(subagent.status.as_deref(), Some("completed"));
                assert_eq!(subagent.duration, Some(1200));
            }
        }
    }

    #[test]
    fn events_out_of_scope_pass_through() {
        for (snake, pascal) in [
            ("session_start", "SessionStart"),
            ("session_end", "SessionEnd"),
            ("user_prompt_submit", "UserPromptSubmit"),
            ("post_tool_use_failure", "PostToolUseFailure"),
            ("permission_denied", "PermissionDenied"),
            ("stop_failure", "StopFailure"),
            ("stop_cancelled", "StopCancelled"),
            ("notification", "Notification"),
            ("pre_compact", "PreCompact"),
            ("post_compact", "PostCompact"),
            ("future_event", "FutureEvent"),
        ] {
            let parsed = parse(&payload(snake, pascal, json!({})));
            assert_eq!(parsed.event, HookEvent::Passthrough, "{snake}");
            assert_eq!(parsed.tool_name, snake);
        }
    }

    // --- 出力 ---

    fn output(decision: &Decision, event: HookEvent) -> Value {
        serde_json::from_str(&grok().format_output(decision, event).unwrap()).unwrap()
    }

    #[test]
    fn command_block_uses_both_deny_json_and_exit_two() {
        let block = Decision::Block {
            message: "🚫 Use safe-rm instead".to_string(),
        };
        assert_eq!(
            output(&block, HookEvent::BeforeCommand),
            json!({"decision": "deny", "reason": "🚫 Use safe-rm instead"})
        );
        assert_eq!(grok().exit_code(&block, HookEvent::BeforeCommand), 2);
        assert!(!grok().use_stderr(&block, HookEvent::BeforeCommand));
    }

    #[test]
    fn allow_never_approves_but_delivers_context() {
        for event in [
            HookEvent::BeforeCommand,
            HookEvent::AfterFileEdit,
            HookEvent::Stop,
            HookEvent::SubagentStart,
            HookEvent::SubagentStop,
            HookEvent::Passthrough,
        ] {
            assert_eq!(output(&Decision::allow(), event), json!({}), "{event:?}");
            assert_eq!(grok().exit_code(&Decision::allow(), event), 0, "{event:?}");
        }
        let context = Decision::allow_with_context("lint: 1 error".to_string());
        for (event, name) in [
            (HookEvent::BeforeCommand, "PreToolUse"),
            (HookEvent::AfterFileEdit, "PostToolUse"),
        ] {
            assert_eq!(
                output(&context, event),
                json!({"hookSpecificOutput": {
                    "hookEventName": name, "additionalContext": "lint: 1 error"
                }})
            );
            // 0 以外で終わると Grok は additionalContext を捨てる
            assert_eq!(grok().exit_code(&context, event), 0, "{event:?}");
        }
    }

    #[test]
    fn stop_block_keeps_the_agent_working() {
        let block = Decision::Block {
            message: "lint failed".to_string(),
        };
        for event in [HookEvent::Stop, HookEvent::AfterFileEdit] {
            assert_eq!(
                output(&block, event),
                json!({"decision": "block", "reason": "lint failed"}),
                "{event:?}"
            );
            assert_eq!(grok().exit_code(&block, event), 0, "{event:?}");
        }
        let notice = Decision::allow_with_notice("retry scheduled".to_string());
        assert_eq!(
            output(&notice, HookEvent::Stop),
            json!({"systemMessage": "retry scheduled"})
        );
    }

    #[test]
    fn reasons_respect_the_output_limit() {
        let adapter = FormatAdapter::new(Format::Grok, 200);
        let block = Decision::Block {
            message: (0..500).map(|n| format!("error {n}\n")).collect(),
        };
        for event in [HookEvent::BeforeCommand, HookEvent::Stop] {
            let output: Value =
                serde_json::from_str(&adapter.format_output(&block, event).unwrap()).unwrap();
            let reason = output["reason"].as_str().unwrap();
            assert!(reason.len() < 500, "{event:?}: {}", reason.len());
        }
    }

    // --- 壊れた入力 ---

    #[test]
    fn unreadable_input_fails_closed_only_for_the_command_gate() {
        let adapter = grok();
        assert_eq!(adapter.error_exit_code(None), 2);
        assert!(!adapter.format_uses_stderr_for_errors());

        // イベント名が読める・読めないにかかわらず、実行前ゲートは拒否する
        for input in [
            "not json",
            r#"{"hookEventName":"pre_tool_use","toolInput":{"command":"rm"#,
            r#"{"hook_event_name":"PreToolUse","tool_input":{"command":"rm"#,
            r#"{"hookEventName":"pre_tool_use","toolName":"run_terminal_command"}"#,
        ] {
            assert!(adapter.parse_input(input).is_err(), "{input}");
            let error: Value =
                serde_json::from_str(&adapter.format_error_for_input("broken", input)).unwrap();
            assert_eq!(error["decision"], "deny", "{input}");
            assert!(
                error["reason"].as_str().unwrap().contains("fail-closed"),
                "{input}"
            );
            assert_eq!(adapter.error_exit_code(Some(input)), 2, "{input}");
        }

        // ほかのイベントで拒否を返すと、停止を妨げたり無用な失敗を残したりする
        for input in [
            r#"{"hookEventName":"stop","lastAssistantMessage":"cut"#,
            r#"{"hookEventName":"post_tool_use","toolInput":{"file_path":"a"#,
            r#"{"hook_event_name":"SubagentStop","subagentType":"exp"#,
            r#"{"hookEventName":"user_prompt_submit","prompt":"cut"#,
        ] {
            assert_eq!(
                adapter.format_error_for_input("broken", input),
                "{}",
                "{input}"
            );
            assert_eq!(adapter.error_exit_code(Some(input)), 0, "{input}");
        }
    }

    // --- `~/.claude/settings.json` 経由（`--format claude`）---

    #[test]
    fn claude_format_accepts_grok_payloads() {
        let adapter = FormatAdapter::new(Format::Claude, 0);
        let parse = |raw: Value| adapter.parse_input(&raw.to_string()).unwrap();

        let command = parse(tool_payload(
            "pre_tool_use",
            "PreToolUse",
            "run_terminal_command",
            json!({"command": "rm -rf /tmp/x"}),
        ));
        assert_eq!(command.event, HookEvent::BeforeCommand);
        assert_eq!(command_of(&command).command, "rm -rf /tmp/x");

        let edit = parse(tool_payload(
            "post_tool_use",
            "PostToolUse",
            "search_replace",
            json!({"file_path": "/tmp/a.py"}),
        ));
        assert_eq!(edit.event, HookEvent::AfterFileEdit);

        let session_end = parse(payload(
            "stop",
            "Stop",
            json!({"reason": "shutdown", "stopHookActive": false, "stop_hook_active": false}),
        ));
        assert_eq!(session_end.event, HookEvent::Passthrough);

        // 出力は Claude Code の形のまま。Grok は同じ JSON を読む。
        let block = Decision::Block {
            message: "blocked".to_string(),
        };
        let output: Value =
            serde_json::from_str(&adapter.format_output(&block, command.event).unwrap()).unwrap();
        assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(adapter.exit_code(&block, command.event), 0);
    }

    #[test]
    fn claude_format_handles_broken_grok_payloads() {
        let adapter = FormatAdapter::new(Format::Claude, 0);
        for input in [
            r#"{"hookEventName":"pre_tool_use","toolInput":{"command":"rm"#,
            r#"{"hookEventName":"pre_tool_use","toolName":"run_terminal_command"}"#,
        ] {
            assert!(adapter.parse_input(input).is_err(), "{input}");
            assert_eq!(adapter.error_exit_code(Some(input)), 2, "{input}");
        }
        let stop = r#"{"hookEventName":"stop","lastAssistantMessage":"cut"#;
        assert!(adapter.parse_input(stop).is_err());
        assert_eq!(adapter.format_error_for_input("broken", stop), "{}");
        assert_eq!(adapter.error_exit_code(Some(stop)), 0);
    }
}
