//! フック入出力用のコアドメイン型。

use serde::{Deserialize, Serialize};

/// フックイベント型。
///
/// エージェント非依存の方法でフックイベントの種類を表現する。
/// 各 AI コーディングエージェントは外部で異なるイベント名を使用するが、
/// 内部的には型安全性のためにこの統一列挙型を使用する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    /// コマンド実行前（rm, kill ブロッキングの対象）。
    ///
    /// 外部イベント名:
    /// - Claude Code: `PreToolUse`
    /// - Cursor: `beforeShellExecution`
    /// - Windsurf: `pre_run_command`
    /// - Codex CLI: `PreToolUse`
    /// - Grok CLI: `PreToolUse`
    BeforeCommand,

    /// スキルやコマンドの読み込み中に走る差し込みコマンド（`` !`<command>` ``）の実行前
    /// （危険コマンドブロッキングの対象）。
    ///
    /// Claude Code は差し込みコマンドに `PreToolUse` を発火しないため、別イベントで受ける。
    /// できるのはブロックだけで、判定なしの補足（`additionalContext`）は届かない。
    ///
    /// 外部イベント名:
    /// - Claude Code: `PreSkillShellCommand`
    BeforeSkillCommand,

    /// Codex CLI の権限承認要求前（危険コマンドブロッキングの対象）。
    ///
    /// 外部イベント名:
    /// - Codex CLI: `PermissionRequest`
    PermissionRequest,

    /// ファイル編集後（拡張フックの対象）。
    ///
    /// 外部イベント名:
    /// - Claude Code: `PostToolUse`（`Write` / `Edit` の保存後）
    /// - Cursor: `afterFileEdit`, `afterTabFileEdit`
    /// - Windsurf: `post_write_code`
    /// - Codex CLI: `PostToolUse`（`Bash` はパススルー、`apply_patch` は変更ファイルを抽出）
    AfterFileEdit,

    /// エージェントループ停止。
    ///
    /// 外部イベント名:
    /// - Claude Code: `Stop`
    /// - Cursor: `stop`
    /// - Windsurf: `post_cascade_response`（非同期の事後フック。実行はベストエフォート）
    /// - Codex CLI: `Stop`
    Stop,

    /// 未対応・スコープ外イベント用の汎用パススルーマーカー。
    ///
    /// 各フォーマットアダプター（Claude Code / Cursor / Windsurf / Antigravity /
    /// Codex）が claw-hooks のスコープ外とみなすイベント
    /// （`SessionStart` / `UserPromptSubmit` / `PreInvocation` / 非シェルの
    /// `preToolUse` など）をこの variant にマップする。常に Allow で素通しする。
    Passthrough,

    /// サブエージェント起動前。
    ///
    /// 外部イベント名:
    /// - Claude Code: `SubagentStart`
    /// - Cursor: `subagentStart`
    SubagentStart,

    /// サブエージェント終了後。
    ///
    /// 外部イベント名:
    /// - Claude Code: `SubagentStop`
    /// - Cursor: `subagentStop`
    SubagentStop,
}

impl HookEvent {
    /// シェルコマンドの実行前ゲート（危険コマンドをブロックできるイベント）か。
    ///
    /// 危険コマンドの検査（組み込みフィルター / カスタムフィルター / command hooks）は、
    /// どれもこの判定で対象のイベントを決める。イベントを足したときに一部のフィルターだけ
    /// 対応が漏れると、そのイベントでは危険コマンドが素通りするため、ここに集約する。
    pub fn gates_command(self) -> bool {
        matches!(
            self,
            HookEvent::BeforeCommand | HookEvent::BeforeSkillCommand | HookEvent::PermissionRequest
        )
    }
}

/// AI エージェントから受信したフック入力。
///
/// 注意: この構造体は JSON から直接デシリアライズできない。
/// エージェント固有の JSON 形式をこの内部表現に変換するには
/// `FormatAdapter::parse_input()` を使用すること。
#[derive(Debug, Clone)]
pub struct HookInput {
    /// イベント型（エージェント非依存）。
    pub event: HookEvent,

    /// ツール名: "Bash", "Write", "Edit", "MultiEdit", "Read" 等。
    pub tool_name: String,

    /// ツール固有の入力
    pub tool_input: ToolInput,

    /// オプションのセッション識別子
    pub session_id: Option<String>,
}

impl HookInput {
    /// Bash コマンド入力からコマンド文字列を取得する。
    pub fn bash_command(&self) -> Option<&str> {
        if let ToolInput::Bash(bash) = &self.tool_input {
            Some(&bash.command)
        } else {
            None
        }
    }

    /// シェルコマンドを実行するツールかどうかを判定する。
    ///
    /// Claude Code は Windows で `PowerShell` ツールを主シェルとして使い、
    /// Git Bash が無い環境では `Bash` ツールを登録すらしない。公式仕様も
    /// 「シェルコマンドを検査するフックは `Bash|PowerShell` にマッチさせること。
    /// `Bash` だけにマッチするフックはそこでは一度も発火しない」と明記している。
    /// そのため `tool_name == "Bash"` だけで判定すると、Windows 環境で
    /// 危険コマンドのブロックが丸ごと無効化される（完全なフェイルオープン）。
    pub fn is_shell_tool(&self) -> bool {
        matches!(self.tool_name.as_str(), "Bash" | "PowerShell")
    }
}

/// ツール固有の入力バリアント。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ToolInput {
    /// Bash コマンド入力
    Bash(BashInput),
    /// ファイル操作入力（Write, Edit, MultiEdit, Read）
    File(FileOperationInput),
    /// 複数ファイル操作入力（Codex apply_patch など）
    Files(Vec<FileOperationInput>),
    /// Stop イベント入力（エージェントループ終了）
    #[allow(dead_code)]
    Stop(StopInput),
    /// サブエージェントイベント入力（SubagentStart/SubagentStop）
    Subagent(SubagentInput),
    /// その他/未知のツール入力
    #[allow(dead_code)]
    Other(serde_json::Value),
}

/// Bash コマンド入力。
#[derive(Debug, Clone, Deserialize)]
pub struct BashInput {
    /// 実行するコマンド
    pub command: String,

    /// オプションの timeout（ミリ秒）
    #[serde(default)]
    #[allow(dead_code)]
    pub timeout: Option<u64>,

    /// コマンドが実行される作業ディレクトリ（エージェントが報告した場合のみ）。
    ///
    /// エージェントごとに入り方が違うため、各アダプターが取り出して設定する
    /// （Claude / Codex / Grok はトップレベルの `cwd`、Cursor の preToolUse は
    /// `tool_input.working_directory`、Antigravity は `toolCall.args.Cwd` 等）。
    /// command hooks の判定器へ渡し、判定器の作業ディレクトリにも使う。
    #[serde(default)]
    pub cwd: Option<String>,
}

/// フィルターが必要とする範囲での、フックの呼び出し元エージェントの性質。
///
/// エージェントの種類はセッション中に変わらないため、`FilterChain` の構築時に
/// アダプターから受け取る（`FormatAdapter::agent_profile`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentProfile {
    /// command hooks の判定器へ渡す機械可読な識別子
    /// （"claude-code" / "codex" / "cursor" / "windsurf" / "antigravity" / "grok"）。
    pub id: &'static str,
    /// BeforeCommand（PreToolUse）の Allow に付けた `additional_context` が
    /// エージェントへ届くか。届かない形式ではアダプターが捨てる。
    pub pre_command_context: bool,
    /// Stop フックの失敗を 1 回だけ再試行できるか。
    ///
    /// Stop の Block をエージェントへ返して作業を続けさせ、その後の停止を「継続中の停止」として
    /// 知らせてくるエージェント（Claude Code / Codex CLI の `stop_hook_active`、Grok CLI の
    /// `stopHookActive`、Cursor の `loop_count`）だけが true。
    /// 継続中の停止を見分けられないエージェントで再試行を予定すると、
    /// 予定を消費する機会が無く、次のターンの停止を誤って再試行として扱ってしまう。
    pub stop_retry: bool,
}

impl Default for AgentProfile {
    fn default() -> Self {
        Self {
            id: "unknown",
            pre_command_context: false,
            stop_retry: false,
        }
    }
}

/// ファイル操作入力。
#[derive(Debug, Clone, Deserialize)]
pub struct FileOperationInput {
    /// ファイルパス
    pub file_path: String,

    /// オプションのコンテンツ（Write/Edit 用）
    #[serde(default)]
    #[allow(dead_code)]
    pub content: Option<String>,
}

/// サブエージェントイベント入力（SubagentStart/SubagentStop）。
#[derive(Debug, Clone, Default, Deserialize)]
#[allow(dead_code)]
pub struct SubagentInput {
    /// サブエージェントの種類（例: "generalPurpose", "explore", "shell"）
    #[serde(default)]
    pub subagent_type: Option<String>,

    /// サブエージェントに与えられたプロンプト（SubagentStart のみ）
    #[serde(default)]
    pub prompt: Option<String>,

    /// サブエージェントのステータス（SubagentStop のみ: "completed", "error"）
    #[serde(default)]
    pub status: Option<String>,

    /// 実行時間（ミリ秒、SubagentStop のみ）
    #[serde(default)]
    pub duration: Option<u64>,
}

/// Stop イベントを発火したセッションの種別。
///
/// Claude Code では、次のどちらかに当たれば委譲セッションとする（判定はアダプター）。
/// - Stop の入力に、空白でない `agent_id` と `agent_type` が両方ある。`--agent` で起動した
///   メインセッションも `agent_type` を持ち得るが、サブエージェント固有の `agent_id` は持たない
/// - フックの祖先プロセスに、split-pane（tmux / iTerm2）のチームメイト（`--agent-id` /
///   `--agent-name` / `--team-name` 付きで起動された別プロセスの claude）がいる。チームメイトは
///   自分のプロセスのメインスレッドとして Stop を出すため、入力に `agent_id` が入らない
///   （`service::teammate_probe` 参照）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StopSessionKind {
    /// ユーザーと対話しているメインセッション。
    #[default]
    Primary,
    /// サブエージェントや、チームメイト（とその配下）の委譲されたエージェントセッション。
    Delegated,
}

/// Stop イベント入力。
#[derive(Debug, Clone, Default, Deserialize)]
#[allow(dead_code)]
pub struct StopInput {
    /// 停止ステータス（Cursor: "completed", "aborted", "error"）
    #[serde(default)]
    pub status: Option<String>,

    /// ループ回数（Cursor: 自動フォローアップの実行回数）
    #[serde(default)]
    pub loop_count: Option<u32>,

    /// レスポンスコンテンツ（Windsurf: 完全なカスケードレスポンス）
    /// `post_cascade_response` は非同期の事後フックのため、失敗してもブロックには使われない。
    #[serde(default)]
    pub response: Option<String>,

    /// エージェントの最後のメッセージ（Claude Code: last_assistant_message, Windsurf: response）
    #[serde(default)]
    pub agent_message: Option<String>,

    /// Stop フックが既にアクティブかどうか（無限ループ防止）
    #[serde(default)]
    pub stop_hook_active: bool,

    /// Stop を発火したセッションの種別（メイン / 委譲エージェント）。
    /// エージェント JSON には直接対応するフィールドが無いためデシリアライズ対象外。
    /// 各アダプターが判別して設定する（判別できないエージェントは Primary のまま）。
    #[serde(skip)]
    pub session_kind: StopSessionKind,
}

/// AI エージェントに返されるフック出力。
///
/// PreToolUse: hookSpecificOutput のみ（トップレベル decision/reason は deprecated）
/// PostToolUse: トップレベル decision/reason を使用
#[derive(Debug, Clone, Serialize)]
pub struct HookOutput {
    /// 判定: "block" のみ使用。Allow 時は省略。
    /// PreToolUse ではこのフィールドは deprecated のため省略する。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,

    /// ブロック理由（PostToolUse Block 時に使用）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Claude Code 用のフック固有出力
    /// PreToolUse の権限判定: permissionDecision / permissionDecisionReason
    /// PostToolUse の追加コンテキスト: additionalContext
    #[serde(rename = "hookSpecificOutput", skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<HookSpecificOutput>,
}

/// Claude Code 用のフック固有出力。
/// PreToolUse の権限判定: permissionDecision / permissionDecisionReason
/// PostToolUse の追加コンテキスト: additionalContext
#[derive(Debug, Clone, Serialize)]
pub struct HookSpecificOutput {
    /// フックイベント名
    #[serde(rename = "hookEventName")]
    pub hook_event_name: String,

    /// エージェントへの追加コンテキスト（例: lint 警告）
    #[serde(rename = "additionalContext", skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,

    /// PreToolUse 用の権限判定: "allow" / "deny"
    #[serde(rename = "permissionDecision", skip_serializing_if = "Option::is_none")]
    pub permission_decision: Option<String>,

    /// PreToolUse 用のブロック理由
    #[serde(
        rename = "permissionDecisionReason",
        skip_serializing_if = "Option::is_none"
    )]
    pub permission_decision_reason: Option<String>,
}

/// オプションのブロックメッセージ付き処理判定。
#[derive(Debug, Clone)]
pub enum Decision {
    /// オプションのコンテキスト付きで操作を許可
    Allow {
        /// エージェントに渡す追加コンテキスト（例: lint 警告）
        additional_context: Option<String>,
        /// ユーザーに見せる通知（エージェントには渡さない）。
        ///
        /// 判定とは独立した情報で、許可を表明するフィールドではない。対応するエージェント
        /// （Claude Code / Codex CLI の Stop）ではアダプターが `systemMessage` に載せ、
        /// それ以外の形式では捨てる。`additional_context` と違い会話を継続させないので、
        /// Stop で「停止は許すが、知らせておくこと」に使う。
        user_notice: Option<String>,
    },
    /// メッセージ付きで操作をブロック
    Block { message: String },
}

impl Default for Decision {
    fn default() -> Self {
        Decision::allow()
    }
}

impl Decision {
    /// 追加コンテキストなしの Allow 判定を作成する。
    pub fn allow() -> Self {
        Decision::Allow {
            additional_context: None,
            user_notice: None,
        }
    }

    /// エージェント向けの追加コンテキスト付き Allow 判定を作成する。
    pub fn allow_with_context(context: String) -> Self {
        Decision::Allow {
            additional_context: Some(context),
            user_notice: None,
        }
    }

    /// ユーザー向けの通知付き Allow 判定を作成する。
    pub fn allow_with_notice(notice: String) -> Self {
        Decision::Allow {
            additional_context: None,
            user_notice: Some(notice),
        }
    }

    /// 指定イベントに対して判定を HookOutput に変換する（Claude Code 形式）。
    ///
    /// - BeforeCommand (PreToolUse): hookSpecificOutput のみ（トップレベル decision は deprecated）。
    ///   Allow は判定なし。補足があれば additionalContext だけを返す
    /// - BeforeSkillCommand (PreSkillShellCommand): Block は PreToolUse と同じ形式。
    ///   Allow は判定なしで、補足を渡す経路が無いため捨てる
    /// - PermissionRequest: Codex 専用のため各フォーマットアダプター側で処理する
    /// - AfterFileEdit (PostToolUse): Allow は hookSpecificOutput.additionalContext、Block はトップレベル decision/reason
    /// - Stop: format_claude_output 側で ClaudeStopOutput を使用するため、ここには来ない
    ///
    /// `user_notice` はここでは出力しない。ユーザー向け通知を出すのは Stop だけで、
    /// Stop はこの関数を通らないため（format_claude_output が `systemMessage` に載せる）。
    pub fn into_output(self, event: HookEvent) -> HookOutput {
        match self {
            Decision::Allow {
                additional_context, ..
            } => {
                let hook_specific_output = match event {
                    // PreToolUse: 判定（permissionDecision）は返さず、Claude 本来の
                    // 権限フローに委ねる。公式仕様では permissionDecision "allow" は
                    // 「権限プロンプトをスキップする」であり、exit 0 かつ判定なしが
                    // 「異議なし（通常の権限フローが適用される）」を意味する。
                    // claw-hooks は危険コマンドを拒否するツールであり、
                    // 拒否しなかったコマンドを自動承認する権限は持たない
                    // （matcher "Bash" で導入するだけで Bash の承認プロンプトが
                    // 全て消えてしまうため）。
                    //
                    // 補足（command hooks の判定器の出力など）は additionalContext で返す。
                    // 公式仕様上 additionalContext は permissionDecision とは独立した
                    // フィールドで、判定なしでも「ツール結果の隣」でエージェントに届く。
                    // 補足が無い（空白のみを含む）ときは従来どおり `{}` にする。
                    HookEvent::BeforeCommand => additional_context
                        .filter(|ctx| !ctx.trim().is_empty())
                        .map(|ctx| HookSpecificOutput {
                            hook_event_name: "PreToolUse".to_string(),
                            additional_context: Some(ctx),
                            permission_decision: None,
                            permission_decision_reason: None,
                        }),
                    // PostToolUse では hookSpecificOutput.additionalContext を使用する。
                    HookEvent::AfterFileEdit => additional_context.map(|ctx| HookSpecificOutput {
                        hook_event_name: "PostToolUse".to_string(),
                        additional_context: Some(ctx),
                        permission_decision: None,
                        permission_decision_reason: None,
                    }),
                    _ => None,
                };

                HookOutput {
                    decision: None,
                    reason: None,
                    hook_specific_output,
                }
            }
            Decision::Block { message } => match event {
                // PreToolUse / PreSkillShellCommand: hookSpecificOutput のみ
                // （トップレベル decision/reason は PreToolUse で deprecated）。
                HookEvent::BeforeCommand | HookEvent::BeforeSkillCommand => HookOutput {
                    decision: None,
                    reason: None,
                    hook_specific_output: Some(HookSpecificOutput {
                        hook_event_name: if event == HookEvent::BeforeCommand {
                            "PreToolUse"
                        } else {
                            "PreSkillShellCommand"
                        }
                        .to_string(),
                        additional_context: None,
                        permission_decision: Some("deny".to_string()),
                        permission_decision_reason: Some(message),
                    }),
                },
                // PostToolUse 等: トップレベル decision/reason を使用
                _ => HookOutput {
                    decision: Some("block".to_string()),
                    reason: Some(message),
                    hook_specific_output: None,
                },
            },
        }
    }

    /// この判定の終了コードを取得する。
    ///
    /// - 許可: 0
    /// - ブロック: 2
    pub fn exit_code(&self) -> i32 {
        match self {
            Decision::Allow { .. } => 0,
            Decision::Block { .. } => 2,
        }
    }

    /// 別の判定から追加コンテキストをマージする。
    /// 両方にコンテキストがある場合は改行で結合される。
    pub fn merge_context(self, other_context: Option<String>) -> Self {
        match self {
            Decision::Allow {
                additional_context,
                user_notice,
            } => Decision::Allow {
                additional_context: join_lines(additional_context, other_context),
                user_notice,
            },
            Decision::Block { message } => Decision::Block { message },
        }
    }

    /// 別の判定からユーザー向け通知をマージする。
    /// 両方に通知がある場合は改行で結合される。
    pub fn merge_notice(self, other_notice: Option<String>) -> Self {
        match self {
            Decision::Allow {
                additional_context,
                user_notice,
            } => Decision::Allow {
                additional_context,
                user_notice: join_lines(user_notice, other_notice),
            },
            Decision::Block { message } => Decision::Block { message },
        }
    }
}

/// 2 つの任意の文字列を改行で結合する（片方だけならそのまま）。
fn join_lines(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{}\n{}", a, b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hook_event_equality() {
        assert_eq!(HookEvent::BeforeCommand, HookEvent::BeforeCommand);
        assert_eq!(HookEvent::AfterFileEdit, HookEvent::AfterFileEdit);
        assert_eq!(HookEvent::Stop, HookEvent::Stop);
        assert_eq!(HookEvent::Passthrough, HookEvent::Passthrough);
        assert_eq!(HookEvent::SubagentStart, HookEvent::SubagentStart);
        assert_eq!(HookEvent::SubagentStop, HookEvent::SubagentStop);

        assert_ne!(HookEvent::BeforeCommand, HookEvent::AfterFileEdit);
        assert_ne!(HookEvent::BeforeCommand, HookEvent::Stop);
        assert_ne!(HookEvent::BeforeCommand, HookEvent::Passthrough);
        assert_ne!(HookEvent::SubagentStart, HookEvent::SubagentStop);
    }

    #[test]
    fn test_hook_event_copy() {
        let event = HookEvent::BeforeCommand;
        let copied = event; // Copy（ムーブではない）
        assert_eq!(event, copied);
        // コピー後も両方使用可能
        assert_eq!(event, HookEvent::BeforeCommand);
        assert_eq!(copied, HookEvent::BeforeCommand);
    }

    #[test]
    fn test_hook_event_debug() {
        assert_eq!(format!("{:?}", HookEvent::BeforeCommand), "BeforeCommand");
        assert_eq!(format!("{:?}", HookEvent::AfterFileEdit), "AfterFileEdit");
        assert_eq!(format!("{:?}", HookEvent::Stop), "Stop");
        assert_eq!(format!("{:?}", HookEvent::Passthrough), "Passthrough");
        assert_eq!(format!("{:?}", HookEvent::SubagentStart), "SubagentStart");
        assert_eq!(format!("{:?}", HookEvent::SubagentStop), "SubagentStop");
    }

    // Decision::into_output() テスト

    #[test]
    fn test_decision_into_output_allow_before_command() {
        let decision = Decision::allow();
        let output = decision.into_output(HookEvent::BeforeCommand);

        // PreToolUse Allow: 判定を一切返さず空オブジェクト（{}）にする。
        // permissionDecision "allow" は権限プロンプトをスキップしてしまうため、
        // claw-hooks がブロックしないコマンドを自動承認しないよう無出力にする。
        assert!(output.decision.is_none());
        assert!(output.reason.is_none());
        assert!(
            output.hook_specific_output.is_none(),
            "BeforeCommand Allow は hookSpecificOutput を返さない（通常の権限フローに委ねる）"
        );
    }

    #[test]
    fn test_decision_into_output_allow_after_file_edit_no_context() {
        let decision = Decision::allow();
        let output = decision.into_output(HookEvent::AfterFileEdit);

        // PostToolUse Allow: トップレベルに decision/reason を含めない
        assert!(output.decision.is_none());
        assert!(output.reason.is_none());
        // 追加コンテキストがない場合 hookSpecificOutput なし
        assert!(output.hook_specific_output.is_none());
    }

    #[test]
    fn test_decision_into_output_allow_after_file_edit_with_context() {
        let decision = Decision::allow_with_context("Lint warning: unused variable".to_string());
        let output = decision.into_output(HookEvent::AfterFileEdit);

        // PostToolUse Allow: トップレベルに decision/reason を含めない
        assert!(output.decision.is_none());
        assert!(output.reason.is_none());
        // コンテキスト付き AfterFileEdit では hookSpecificOutput が存在するべき
        let hook_output = output
            .hook_specific_output
            .expect("Should have hookSpecificOutput");
        assert_eq!(hook_output.hook_event_name, "PostToolUse");
        assert_eq!(
            hook_output.additional_context,
            Some("Lint warning: unused variable".to_string())
        );
    }

    #[test]
    fn test_decision_into_output_allow_with_context_before_command() {
        // BeforeCommand の Allow に補足があれば additionalContext だけを返す。
        // 公式仕様の additionalContext は permissionDecision と独立したフィールドなので、
        // 判定を付けずに（= 権限プロンプトをスキップさせずに）補足だけを届けられる。
        let decision = Decision::allow_with_context("Some context".to_string());
        let output = decision.into_output(HookEvent::BeforeCommand);

        assert!(output.decision.is_none());
        assert!(output.reason.is_none());
        let hook_output = output
            .hook_specific_output
            .expect("補足付きの BeforeCommand Allow は hookSpecificOutput を持つべき");
        assert_eq!(hook_output.hook_event_name, "PreToolUse");
        assert_eq!(
            hook_output.additional_context,
            Some("Some context".to_string())
        );
        // Deny-Only Policy: 補足を返すときも自動承認の判定は付けない
        assert!(hook_output.permission_decision.is_none());
        assert!(hook_output.permission_decision_reason.is_none());
    }

    #[test]
    fn test_decision_into_output_allow_with_context_before_command_serializes_without_decision() {
        // シリアライズ結果にも permissionDecision が現れないこと（キーの出し忘れ防止）。
        let output = Decision::allow_with_context("Some context".to_string())
            .into_output(HookEvent::BeforeCommand);
        let json = serde_json::to_value(&output).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "additionalContext": "Some context"
                }
            })
        );
    }

    #[test]
    fn test_decision_into_output_allow_with_blank_context_before_command_is_empty() {
        // 空白だけの補足は補足なしと同じ扱い（`{}`）にする。
        for context in ["", "  \n\t"] {
            let output = Decision::allow_with_context(context.to_string())
                .into_output(HookEvent::BeforeCommand);
            assert!(output.decision.is_none());
            assert!(
                output.hook_specific_output.is_none(),
                "{context:?} では hookSpecificOutput を返さない"
            );
        }
    }

    #[test]
    fn test_decision_into_output_block_before_command() {
        let decision = Decision::Block {
            message: "Command blocked for safety".to_string(),
        };
        let output = decision.into_output(HookEvent::BeforeCommand);

        // PreToolUse Block: トップレベルに decision/reason を含めない（deprecated）
        assert!(output.decision.is_none());
        assert!(output.reason.is_none());
        // hookSpecificOutput に permissionDecision = "deny" が含まれる
        let hook_output = output
            .hook_specific_output
            .expect("BeforeCommand Block には hookSpecificOutput が必要");
        assert_eq!(hook_output.hook_event_name, "PreToolUse");
        assert_eq!(hook_output.permission_decision, Some("deny".to_string()));
        assert_eq!(
            hook_output.permission_decision_reason,
            Some("Command blocked for safety".to_string())
        );
    }

    #[test]
    fn test_decision_into_output_before_skill_command() {
        // PreSkillShellCommand のブロックは PreToolUse と同じ形で、イベント名だけが違う
        let block = Decision::Block {
            message: "blocked".to_string(),
        };
        let output = block.into_output(HookEvent::BeforeSkillCommand);
        assert!(output.decision.is_none());
        let hook_output = output.hook_specific_output.unwrap();
        assert_eq!(hook_output.hook_event_name, "PreSkillShellCommand");
        assert_eq!(hook_output.permission_decision, Some("deny".to_string()));
        assert_eq!(
            hook_output.permission_decision_reason,
            Some("blocked".to_string())
        );

        // 補足は届かないので出さない
        let output = Decision::allow_with_context("ctx".to_string())
            .into_output(HookEvent::BeforeSkillCommand);
        assert!(output.decision.is_none());
        assert!(output.hook_specific_output.is_none());
    }

    #[test]
    fn test_gates_command_covers_only_pre_execution_events() {
        for (event, expected) in [
            (HookEvent::BeforeCommand, true),
            (HookEvent::BeforeSkillCommand, true),
            (HookEvent::PermissionRequest, true),
            (HookEvent::AfterFileEdit, false),
            (HookEvent::Stop, false),
            (HookEvent::Passthrough, false),
            (HookEvent::SubagentStart, false),
            (HookEvent::SubagentStop, false),
        ] {
            assert_eq!(event.gates_command(), expected, "{event:?}");
        }
    }

    #[test]
    fn test_decision_into_output_stop_event() {
        let decision = Decision::allow();
        let output = decision.into_output(HookEvent::Stop);

        // Stop Allow: トップレベルに decision を含めない
        assert!(output.decision.is_none());
        // Stop イベントでは hookSpecificOutput なし
        assert!(output.hook_specific_output.is_none());
    }

    #[test]
    fn test_decision_into_output_passthrough_event() {
        let decision = Decision::allow();
        let output = decision.into_output(HookEvent::Passthrough);

        // Passthrough Allow: トップレベルに decision を含めない
        assert!(output.decision.is_none());
        // Passthrough イベントでは hookSpecificOutput なし
        assert!(output.hook_specific_output.is_none());
    }

    #[test]
    fn test_decision_into_output_block_after_file_edit() {
        // AfterFileEdit の Block ではトップレベル decision/reason を使用
        let decision = Decision::Block {
            message: "Error".to_string(),
        };
        let output = decision.into_output(HookEvent::AfterFileEdit);
        assert_eq!(output.decision, Some("block".to_string()));
        assert_eq!(output.reason, Some("Error".to_string()));
        assert!(
            output.hook_specific_output.is_none(),
            "AfterFileEdit Block には hookSpecificOutput を含めない"
        );
    }

    #[test]
    fn test_decision_into_output_allow_with_context_stop_discards() {
        // Stop ではコンテキストを無視し hookSpecificOutput を生成しない
        let decision = Decision::allow_with_context("ctx".to_string());
        let output = decision.into_output(HookEvent::Stop);
        assert!(output.decision.is_none());
        assert!(
            output.hook_specific_output.is_none(),
            "Stop ではコンテキストを無視すべき"
        );
    }

    #[test]
    fn test_decision_exit_code() {
        let allow = Decision::allow();
        assert_eq!(allow.exit_code(), 0);

        let block = Decision::Block {
            message: "blocked".to_string(),
        };
        assert_eq!(block.exit_code(), 2);
    }

    #[test]
    fn test_decision_default_is_allow() {
        let decision: Decision = Decision::default();
        assert!(matches!(
            decision,
            Decision::Allow {
                additional_context: None,
                ..
            }
        ));
    }

    #[test]
    fn test_decision_merge_context_both_some() {
        let decision = Decision::allow_with_context("first".to_string());
        let merged = decision.merge_context(Some("second".to_string()));
        if let Decision::Allow {
            additional_context, ..
        } = merged
        {
            assert_eq!(additional_context, Some("first\nsecond".to_string()));
        } else {
            panic!("Expected Allow");
        }
    }

    #[test]
    fn test_decision_merge_context_first_some() {
        let decision = Decision::allow_with_context("only".to_string());
        let merged = decision.merge_context(None);
        if let Decision::Allow {
            additional_context, ..
        } = merged
        {
            assert_eq!(additional_context, Some("only".to_string()));
        } else {
            panic!("Expected Allow");
        }
    }

    #[test]
    fn test_decision_merge_context_second_some() {
        let decision = Decision::allow();
        let merged = decision.merge_context(Some("new".to_string()));
        if let Decision::Allow {
            additional_context, ..
        } = merged
        {
            assert_eq!(additional_context, Some("new".to_string()));
        } else {
            panic!("Expected Allow");
        }
    }

    #[test]
    fn test_decision_merge_context_both_none() {
        let decision = Decision::allow();
        let merged = decision.merge_context(None);
        if let Decision::Allow {
            additional_context, ..
        } = merged
        {
            assert!(additional_context.is_none());
        } else {
            panic!("Expected Allow");
        }
    }

    #[test]
    fn test_decision_merge_context_block_ignores() {
        let decision = Decision::Block {
            message: "blocked".to_string(),
        };
        let merged = decision.merge_context(Some("context".to_string()));
        if let Decision::Block { message } = merged {
            assert_eq!(message, "blocked");
        } else {
            panic!("Expected Block");
        }
    }

    #[test]
    fn test_decision_merge_notice_keeps_context_and_joins_notices() {
        // 追加コンテキスト（エージェント向け）と通知（ユーザー向け）は別々にマージする
        let decision = Decision::allow_with_context("lint".to_string())
            .merge_notice(Some("first".to_string()))
            .merge_notice(None)
            .merge_notice(Some("second".to_string()));
        match decision {
            Decision::Allow {
                additional_context,
                user_notice,
            } => {
                assert_eq!(additional_context.as_deref(), Some("lint"));
                assert_eq!(user_notice.as_deref(), Some("first\nsecond"));
            }
            other => panic!("Expected Allow: {other:?}"),
        }
    }

    #[test]
    fn test_decision_merge_context_keeps_notice() {
        let decision = Decision::allow_with_notice("notice".to_string())
            .merge_context(Some("context".to_string()));
        match decision {
            Decision::Allow {
                additional_context,
                user_notice,
            } => {
                assert_eq!(additional_context.as_deref(), Some("context"));
                assert_eq!(user_notice.as_deref(), Some("notice"));
            }
            other => panic!("Expected Allow: {other:?}"),
        }
    }

    #[test]
    fn test_decision_merge_notice_block_ignores() {
        let merged = Decision::Block {
            message: "blocked".to_string(),
        }
        .merge_notice(Some("notice".to_string()));
        assert!(matches!(merged, Decision::Block { message } if message == "blocked"));
    }

    #[test]
    fn test_decision_into_output_does_not_emit_user_notice() {
        // ユーザー向け通知は Stop だけが出し、Stop はこの経路を通らない（アダプターが
        // systemMessage に載せる）。PostToolUse 等で判定の出力に混ざらないことを固定する
        let output =
            Decision::allow_with_notice("notice".to_string()).into_output(HookEvent::AfterFileEdit);
        let json = serde_json::to_string(&output).unwrap();
        assert_eq!(json, "{}");
    }

    #[test]
    fn test_decision_into_output_subagent_start() {
        let decision = Decision::allow();
        let output = decision.into_output(HookEvent::SubagentStart);
        assert!(output.decision.is_none());
        assert!(output.hook_specific_output.is_none());
    }

    #[test]
    fn test_decision_into_output_subagent_stop() {
        let decision = Decision::allow();
        let output = decision.into_output(HookEvent::SubagentStop);
        assert!(output.decision.is_none());
        assert!(output.hook_specific_output.is_none());
    }

    #[test]
    fn test_decision_into_output_block_stop_uses_top_level_fields() {
        // Stop Block は hookSpecificOutput を使わず、
        // トップレベルの decision/reason を使用する。
        let decision = Decision::Block {
            message: "lint errors found".to_string(),
        };
        let output = decision.into_output(HookEvent::Stop);
        assert_eq!(output.decision, Some("block".to_string()));
        assert_eq!(output.reason, Some("lint errors found".to_string()));
        assert!(
            output.hook_specific_output.is_none(),
            "Stop Block は hookSpecificOutput を含むべきではない"
        );
    }

    #[test]
    fn test_decision_into_output_block_passthrough() {
        // Passthrough Block もトップレベル decision/reason を使用する。
        let decision = Decision::Block {
            message: "blocked".to_string(),
        };
        let output = decision.into_output(HookEvent::Passthrough);
        assert_eq!(output.decision, Some("block".to_string()));
        assert_eq!(output.reason, Some("blocked".to_string()));
        assert!(output.hook_specific_output.is_none());
    }
}
