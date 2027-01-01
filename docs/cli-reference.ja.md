# CLI リファレンス

claw-hooks は stdin からフックイベントを 1 件読み、呼び出し元のエージェント固有の形式で応答します。このページでは、サブコマンドとオプション、`--format` ごとのペイロードの読み方、イベントごとの出力、終了コード、フェイルクローズドの規則、コマンドフックの判定器とのやり取りを説明します。フックの呼び出しをまたいで残す状態ファイルも扱います。各エージェントへの登録方法は [エージェント統合](integrations.ja.md) にあります。

## コマンド

| コマンド | 説明 |
|---------|------|
| `hook` (別名: `run`) | stdinからフックイベントを処理 |
| `init` | デフォルト設定を生成 |
| `check` | 設定を検証し、設定を不正にはしない問題（`PATH` に無いフックのプログラムなど）を警告する（[設定の検証](configuration.ja.md#設定の検証) を参照） |
| `version` | バージョンを表示 |

## オプション

| オプション | 短縮形 | 説明 |
|-----------|--------|------|
| `--format` | `-f` | 入力形式: `claude` (デフォルト), `cursor`, `windsurf`, `agy` (Antigravity CLI), `codex`, `grok` (Grok CLI), `devin` (Devin CLI / Devin Local) |
| `--event` | `-e` | フックイベント名（例: `PostToolUse`。`postToolUse` や `post_tool_use` でもよい）。ペイロードにイベント名フィールドが無く `PreToolUse` / `PostToolUse` の形状が同一な Antigravity CLI 用。知らない名前は、指定しなかった場合と同じ扱いになる。他エージェントでは不要 |
| `--config` | `-c` | 設定ファイルのパス |
| `--trace` | `-t` | トレースモード: 生の入力・パース結果・出力を stderr に出力（ディスクには保存しない） |
| `--path` | `-p` | `init` 専用: 設定ファイルの作成先（既定は `~/.config/claw-hooks/config.toml`） |
| `--debug` | — | この実行だけデバッグログを有効にする（設定の `debug = true` と同じ） |
| `--quiet` | `-q` | `init` と `check` の状況メッセージを出さない |
| `--help` | `-h` | ヘルプを表示 |
| `--version` | `-V` | バージョンを表示 |

## 例

```bash
# Claude Codeフックを処理（デフォルト）
claw-hooks hook

# Cursorフックを処理
claw-hooks hook --format cursor

# Windsurfフックを処理
claw-hooks hook --format windsurf

# Antigravity CLIフックを処理（ペイロードにイベント名が無いため --event を指定する）
claw-hooks hook --format agy --event PreToolUse
claw-hooks hook --format agy --event PostToolUse

# Codex CLIフックを処理
claw-hooks hook --format codex

# Grok CLIフックを処理
claw-hooks hook --format grok

# カスタム設定を使用
claw-hooks hook --config /path/to/config.toml
```

## フォーマット検出ロジック

各AIエージェントは異なるJSON構造を送信します。claw-hooksは`--format`を使用してパース方法を決定します。

### Claude Code (`--format claude`)

Claude Code公式フック仕様を使用:

```jsonc
// PreToolUse/PostToolUseイベント
{
  "hook_event_name": "PreToolUse",
  "tool_name": "Bash",
  "tool_input": { "command": "..." },
  "session_id": "...",
  "cwd": "/path/to/project"
}

// Stopイベント（tool_name/tool_inputなし）
{
  "hook_event_name": "Stop",
  "stop_hook_active": true,
  "session_id": "..."
}
```

処理対象のフックイベント: `PreToolUse`、`PreSkillShellCommand`、`PostToolUse`、`Stop`、`SubagentStart`、`SubagentStop`。claw-hooks のスコープ外である既知のライフサイクルイベント（`Notification`、`PermissionRequest`、`UserPromptSubmit`、`SessionStart`、`SessionEnd` 等）は判定を返さずパススルーします。

Claude Code の管理設定では、[失敗した呼び出しでも PostToolUse が届く](https://code.claude.com/docs/en/hooks#posttooluse-input)ことがあります。`Write`、`Edit`、`MultiEdit`、`NotebookEdit` の `tool_response` が空でない文字列なら、エラーとして拡張子フックを実行せず `{}` を返します。結果がオブジェクトの場合や省略された場合は通常どおり処理します。

`PreSkillShellCommand` は、スキルやスラッシュコマンドが読み込み時に埋め込むシェルコマンドの実行前に発火します。`tool_name` と `tool_input.command` は `PreToolUse` と同じ形で、同じフィルターとコマンドフックの判定器で検査します。このイベントで Claude Code が受け付けるのは拒否だけなので、判定器の補足は捨てます。

Claude の `Stop` では `stop_hook_active` が必須です。欠落または型不正なら壊れたペイロードとして扱い、stop hook を実行せずセッションの停止を許可します（`{}` + exit `0`）。読み取れないガードを `false` とみなすと stop hook が実行され、報告対象フックの失敗によって `Stop` が無限に再発火し得るためです。

`stop_hook_active: true` は *継続中の停止* を表します。Stop フックに作業を続けさせられた Claude が、もう一度停止したということです。claw-hooks はこの停止では Stop フックを実行しません。例外は、前の停止で予定した 1 回だけの再試行です（[継続中の停止](#継続中の停止) を参照）。

`Stop` はメインセッションか委譲セッションかに分け、それで実行する Stop フック（`session_scope`）が決まります。ペイロードに空白でない `agent_id` と `agent_type` の両方があるときと、claw-hooks の祖先に split-pane モードの teammate（agent team のメンバー）がいるときは委譲セッションです。この teammate の `Stop` には `agent_id` が入りません。そこで claw-hooks は、同じユーザーの祖先プロセスを 32 個まで読み（macOS と Linux）、そのどれかのコマンドラインに `--agent-id`・`--agent-name`・`--team-name` がそろっているかを調べます。`CLAW_HOOKS_TEAMMATE_PROBE=off` でこの祖先の確認を止められます（[条件付きStopフック](configuration.ja.md#条件付きstopフックプロジェクト全体lint) のセッションスコープを参照）。

### Cursor (`--format cursor`)

`hook_event_name` フィールドでイベントを判定します:

| `hook_event_name` | 必須フィールド | 内部マッピング |
|-------------------|----------------|----------------|
| `preToolUse`（全ツール） | `tool_name`（空白以外の `tool_input.command` があればコマンドを検査し、無ければパススルー） | PreToolUse + Bash |
| `beforeShellExecution` | `command` | PreToolUse + Bash |
| `afterFileEdit` / `afterTabFileEdit` | `file_path` / `filePath` | PostToolUse + Write |
| `stop` | なし（`status` と `loop_count` は存在すれば読む） | Stop |

Shell 以外の `preToolUse` を含む未対応の Cursor イベントは、`{"permission":"allow"}` ではなく空オブジェクト（`{}`）として透過されます。claw-hooks はこれらのイベント（`beforeReadFile`、`beforeMCPExecution`、`beforeTabFileRead`、`sessionStart`、`postToolUse` 等）の中身を検査していないため、許可を表明する根拠がありません。`sessionStart` のように `permission` フィールドを持たないイベントもあります。許可したコマンドでも `{}` を返し、実行の可否は Cursor 本来の承認フローと他のフックに委ねます。複数のフックが応答したとき、Cursor は最も厳しい判定を採ります（`deny` は `ask` に、`ask` は `allow` に優先します）。

ブロックは stdout の `{"permission":"deny", …}` + exit code `0` で返します。Cursor は exit `0` のときだけ stdout の JSON を解釈するため、exit `2` で終了すると「safe-rm を使ってください」という代替案を運ぶ `user_message` が破棄されてしまいます。Claude Code は異なり、現行仕様では全終了コードで有効な stdout JSON を読みますが、exit `2` のブロック効果は上書きできません。

`afterFileEdit`・`afterTabFileEdit`・`stop` では、空白でない `conversation_id` をセッション ID として使います。見つからない拡張子フックのプログラムの通知をセッションにつき 1 回にするのと、Stop フックの再試行に使います。ほかのイベントではセッション ID を持たないため、Cursor でコマンドフックの判定器が受け取る `session_id` は `null` のままです。

Cursor が `status: "aborted"` または `status: "error"` を送ったときは、`loop_count` にかかわらず `{}` と終了コード 0 を返します。Stop フックと完了通知をスキップし、同じ `conversation_id` の再試行を取り消します。自動フォローアップは送信しません。`status` を省略するクライアントは従来どおり通常の停止として扱います。

通常の停止では Cursor の `loop_count` フィールド（stop hook が自動フォローアップを発火した回数、0 始まり）が、Claude Code の `stop_hook_active` と同じ役割を担います。`0` なら Stop フックを設定どおりに実行します。`1` なら実行しません。ただし、claw-hooks が前の停止で再試行を予定していた場合（ゲートのフックが失敗し、後続のステージを実行しなかった場合）は、その再試行を 1 回だけ実行します。結果にかかわらず返すのは `{}` で、`followup_message` は返しません。`2` 以上なら Stop フックをすべてスキップします。そのため lint 失敗のフィードバックは、Cursor の `loop_limit` までループせず 1 回だけエージェントに返ります（[継続中の停止](#継続中の停止) を参照）。

不正な `stop` ペイロードは、フェイルクローズドにせず停止を許可します（`{}` + exit `0`）。`followup_message` は次のユーザーメッセージとして自動送信されるため、パースできなかったペイロードに対してこれを返すと同じ失敗が延々と再発火します。詳細は [フェイルクローズド動作](#フェイルクローズド動作) を参照してください。

### Windsurf (`--format windsurf`)

`agent_action_name`フィールドを使用:

| agent_action_name | 内部マッピング |
|-------------------|----------------|
| `pre_run_command` | PreToolUse + Bash |
| `post_write_code` | PostToolUse + Write |
| `post_cascade_response` / `post_cascade_response_with_transcript` | Stop |

未対応の Windsurf アクションは `allow` として透過されます。

`post_write_code` では、空白でない `trajectory_id` をセッション ID として使います。これにより、見つからない拡張子フックのプログラムの通知はセッションにつき 1 回になります。

### Antigravity CLI (`--format agy`)

camelCase スキーマ。代表的な PreToolUse ペイロード:

```jsonc
{
  "toolCall": {
    "name": "run_command",
    "args": { "CommandLine": "rm -rf /tmp/test", "Cwd": "/workspace" }
  },
  "stepIdx": 3,
  "conversationId": "…",
  "workspacePaths": ["/workspace/project"],
  "transcriptPath": "~/.gemini/antigravity-cli/brain/…/transcript.jsonl",
  "artifactDirectoryPath": "~/.gemini/antigravity-cli/brain/…"
}
```

Antigravity の公式ペイロードにはイベント名フィールドが無く、さらに `PreToolUse` と `PostToolUse` は**形状が同一**です（どちらも `toolCall` と `stepIdx` を持ち、差は Optional な `error` のみ）。どちらのイベントかは `--event <name>` で指定してください。`hooks.json` はイベントごとに別エントリで登録するため、呼び出し側は必ず知っています。判別順は `--event` → 空白でない `hook_event_name` / `event`（旧版互換）→ 形状推定（`toolCall` は PreToolUse、Stop 固有フィールドは Stop、invocation 固有フィールドは Pre/PostInvocation）です。推定では PreToolUse / PostToolUse を区別できないため **PreToolUse に倒し**、コマンドブロックを維持します（逆に倒すと未実行のコマンドを素通しします）。`error` は判別条件に使いません — 公式仕様で Optional（「成功時は空」）とされており、これを鍵にすると**成功した**ツール呼び出しを誤判別するためです。

必須フィールドの検証は「claw-hooks が判定に使うもの」に限定します。公式仕様で **Required** マークが付くのは Stop の `fullyIdle`（と出力の `decision`）だけなので、`stepIdx` / `executionNum` / `terminationReason` はいずれも任意扱いです。これらを必須にすると、`run_command` すべてに deny（Antigravity では「即時ハードブロック」）が返り、Stop では**全 stop hook が黙ってスキップ**されます。Stop のパースエラーは `{"decision":"stop"}` + exit 0 に倒し、必須の出力スキーマを満たしながら再投入ループを起こす `continue` を避けます。`toolCall.args` を必須とするのは `run_command` のときだけです（公式仕様は引数を持たないツールを列挙し、`matcher: ""` / `"*"` も認めているため）。必須フィールドの欠落・空白・型不正は、判別したイベント固有の応答でフェイルクローズドになります。

| 判別に使うイベント形状 | toolCall.name | 内部マッピング |
|---|---|---|
| `toolCall` + `stepIdx`（PreToolUse） | `run_command` | BeforeCommand（`toolCall.args.CommandLine` → Bash） |
| `toolCall` + `stepIdx`（PreToolUse） | その他（`write_to_file`、`replace_file_content`、…） | パススルー allow |
| `toolCall` の無い `stepIdx`、または invocation 固有フィールド | n/a | PostToolUse / invocation のパススルー allow（claw-hooks のスコープ外） |
| `executionNum` / `terminationReason` / `fullyIdle` | n/a | Stop |

> **拡張子フック**: Antigravity の `PostToolUse` は `toolCall`（`name` と `args`）を含むため、`write_to_file` / `replace_file_content` / `multi_replace_file_content` の `args.TargetFile` から編集対象を復元できます。hook エントリに `--event PostToolUse` を付けてください（ペイロードは `PreToolUse` と形状が同一のため、未指定だと `PreToolUse` と推定され保存後フックが動きません）。公式仕様の出力は `{}` 固定なので formatter/linter は実行されますが診断は返せません。lint の本文が必要な場合は Stop hooks で回して `"decision":"continue"` で再投入してください。`run_command` の `PostToolUse` はパススルーします（コマンドは実行済みで、事後のブロックは不可能かつ無意味なため）。出力 JSON は [入出力リファレンス](#入出力リファレンス) を参照。明示名を持つ未対応イベントは allow でパススルーし、イベントを判別できない名前なしペイロードは安全な応答形式を選べないためフェイルクローズドになります。 [`error`](https://antigravity.google/docs/hooks#posttooluse) が空でない文字列なら、編集に失敗したため実行を見送ります。空文字列または省略なら通常どおり実行します。

### Codex CLI (`--format codex`)

Codex はパッチ本文を `tool_input.command` に入れます。Codex、Grok、Devin の `apply_patch` は共通の処理で追加・更新されたパスを 1 回ずつ抽出します。`*** Move to:` では移動先に置き換え、`*** Delete File:` では同じパッチ内で先に編集したパスも対象から外します。削除後に再度追加したパスは対象に戻ります。比較時だけ `.` と区切り文字の重複を無視し、フックにはパッチ内の表記で渡します。`..` は解決せず、シンボリックリンクもたどりません。

検証対象は claw-hooks が実際に読むフィールドだけです: イベント名、`tool_name` / `tool_input`（および `Bash` の `tool_input.command`、`apply_patch` の patch 本文）、`Stop` の `stop_hook_active`。公式ドキュメントの `session_id` / `cwd` / `model` / `transcript_path` / `turn_id` / `permission_mode` は「通常使うことになる共通フィールド」の紹介であって厳密なスキーマではなく（公式の `SessionEnd` 実例ペイロードには `model` がありません）、これらを必須にすると 1 フィールドの欠落で全フック呼び出しがフェイルクローズドに倒れてしまいます。スコープ外のパススルーイベントは一切検証しません。

非ファイル系ツール（例: `Bash`）の `PostToolUse` も厳密検証せずパススルーします。Codex の `PostToolUse` では `decision:"block"` が**実際のツール出力をフックのメッセージで置き換える**動作になるため、ここでフェイルクローズドにするとモデルは本来のコマンド出力を一切見られなくなり、しかも保存後フックに必要なのはファイルパスだけなので得るものがありません。claw-hooks が実際に読むフィールドについては、欠落・型不正ならイベント固有の deny/block 応答でフェイルクローズドになります。

`Interrupt` と、`mcp__*` など claw-hooks が検査しない MCP / 関数ツールはスコープ外です。他のフックや Codex 本来の権限判断を上書きしないよう、明示的な allow ではなく中立応答 `{}` でパススルーします。

| hook_event_name | 内部マッピング |
|-----------------|------------------|
| `SessionStart` / `SessionEnd` / `UserPromptSubmit` / `PreCompact` / `PostCompact` / `Interrupt` | パススルー allow |
| `PreToolUse` | BeforeCommand |
| `PermissionRequest` | 承認プロンプト前のコマンドガード（危険な Bash は deny、安全なら `{}`） |
| `PostToolUse` | AfterFileEdit（`Bash` パススルー、`apply_patch` → MultiEdit） |
| `Stop` | Stop |

Codex は許可・ブロック・フェイルクローズドすべてを exit code `0` で返します（非ゼロはフックインフラ失敗扱い）。イベントごとの出力 JSON は [入出力リファレンス](#入出力リファレンス) を参照。

`Stop` の `stop_hook_active: true` は継続中の停止を表し、Claude Code と同じように扱います（[継続中の停止](#継続中の停止) を参照）。

### Grok CLI (`--format grok`)

キーは camelCase で、イベント名は snake_case です。Grok は Claude Code の snake_case のキーも別名として一緒に送ります。そちらのイベント名は PascalCase です。

```jsonc
{
  "hookEventName": "pre_tool_use",
  "hook_event_name": "PreToolUse",
  "sessionId": "…",
  "cwd": "/path/to/project",
  "workspaceRoot": "/path/to/project",
  "toolName": "run_terminal_command",
  "toolInput": { "command": "rm -rf /tmp/test" }
}
```

claw-hooks は、大文字・小文字と区切り文字の違いを無視してイベント名を比べます。`pre_tool_use` と `PreToolUse` は同じイベントとして扱います。

| イベント | ツール | 内部マッピング |
|---|---|---|
| `PreToolUse` | `toolInput` に `command` を持つすべてのツール（`run_terminal_command`、`monitor`、`Shell` など） | BeforeCommand |
| `PreToolUse` | それ以外のツール | パススルー allow |
| `PostToolUse` | 編集ツール: `search_replace`、`hashline_edit`、`write`、`edit`、`StrReplace`、`EditNotebook`、Claude Code の `Write` / `Edit` / `MultiEdit` / `NotebookEdit` | AfterFileEdit（拡張子フック） |
| `PostToolUse` | `apply_patch` | `toolInput.patch` にあるファイルごとに AfterFileEdit |
| `PostToolUse` | それ以外のツール | パススルー allow |
| `reason` が `"end_turn"` の `Stop`、`reason` の無い `Stop` | n/a | Stop |
| それ以外の `reason` の `Stop`（セッションの終了時） | n/a | パススルー allow |
| `SubagentStart` / `SubagentStop`（別名 `SubagentEnd`） | n/a | サブエージェントの通知 |
| 上記以外のイベント | n/a | パススルー allow |

**コマンドは `toolInput.command` で、編集はツール名で見分けます。** シェルを実行するツールの名前を claw-hooks が知らなくても、`command` があれば検査します。シェルだと分かっているツール（`run_terminal_command`、`Shell`、`Bash`）で `command` を読めないときは、フェイルクローズドで拒否します。一方、編集はファイルパスでは見分けられません。読み取りのツールもパスを送るので、エージェントが読んだだけのファイルをフォーマッターが書き換えてしまいます。編集したファイルのパスは、`file_path`、`filePath`、`path`、`target_notebook`、`notebook_path` のいずれかから読みます。引数の無いツールは `toolInput` を送りませんが、エラーにはしません。

**コマンドの拒否では、deny の JSON と exit code `2` の両方を返します。** Grok は exit `2` を明示的な拒否として扱い、それ以外の失敗（タイムアウト・クラッシュ・不正な stdout）ではツール呼び出しを続行します。両方を返せば、Grok がどちらを読んでも拒否が成立します。フェイルクローズドの経路で exit `1` を使わないのも同じ理由です。それ以外の応答は Claude Code と同じ形で、exit `0` で返します。`PostToolUse` の lint 出力は `additionalContext`、報告対象の Stop フックの失敗は `Stop` の `decision: "block"` になります。

**`stopHookActive: true` は継続中の停止を表し**、Claude Code と同じように扱います（[継続中の停止](#継続中の停止) を参照）。値が真偽値でないときは、Stop フックを実行せずに停止を許可します。`subagentType` を持つ `Stop` はサブエージェントのものなので、委譲セッションに分類します（`session_scope`）。Grok はセッションの終了時にも `Stop` をもう一度発火しますが、1.5 秒でフックを打ち切り、出力も使いません。自動コミットなどを走らせても途中で切られるだけなので、claw-hooks はここでは Stop フックを実行しません。

Grok は Claude Code の設定ファイルにあるフックも実行し、同じペイロードを渡します。`--format claude` は `hookEventName` でそれを見分け、上の規則で読み取って Claude Code の形式で応答します。Grok はこの形式も受け付けます。

### Devin (`--format devin`)

`hook_event_name` でイベントを識別します。`PreToolUse` / `PermissionRequest` では `exec` の `tool_input.command` を検査し、`PostToolUse` では編集パスまたは patch 本文を読みます。`Stop` は真偽値の `stop_hook_active` が必須です。管轄外のイベントとツールはパススルーします。実行前ゲートの解析失敗は block JSON + exit 2、Stop と保存後フックの解析失敗は `{}` + exit 0 です。通常の判定は exit 0 で、許可は `{}`、拒否はトップレベルの `decision: "block"` / `reason` を返します。[登録方法と引数の対応範囲](integrations.ja.md#devin-cli--devin-local)も参照してください。

### イベントマッピング

```mermaid
graph LR
    subgraph コマンド実行前
        CC1[Claude: PreToolUse / PreSkillShellCommand + Bash]
        CU1[Cursor: preToolUse Shell / beforeShellExecution]
        WS1[Windsurf: pre_run_command]
        AG1[Antigravity: PreToolUse + run_command]
        CX1[Codex: PreToolUse + Bash]
        GR1[Grok: PreToolUse + command]
        DV1[Devin: PreToolUse + exec]
    end
    CH1[🛡️ 検証・代替ツール提案]
    CC1 --> CH1
    CU1 --> CH1
    WS1 --> CH1
    AG1 --> CH1
    CX1 --> CH1
    GR1 --> CH1
    DV1 --> CH1

    subgraph ファイル保存後
        CC2[Claude: PostToolUse + Write/Edit]
        CU2[Cursor: afterFileEdit]
        WS2[Windsurf: post_write_code]
        AG2[Antigravity: PostToolUse + TargetFile]
        CX2[Codex: PostToolUse + apply_patch]
        GR2[Grok: PostToolUse + 編集ツール / apply_patch]
        DV2[Devin: PostToolUse + edit / write / apply_patch]
    end
    CH2["🔧 拡張子ごとのコマンド実行<br>その後に * のコマンド（全ファイル）"]
    CC2 --> CH2
    CU2 --> CH2
    WS2 --> CH2
    AG2 --> CH2
    CX2 --> CH2
    GR2 --> CH2
    DV2 --> CH2

    subgraph エージェント終了
        CC3[Claude: Stop]
        CU3[Cursor: stop]
        WS3[Windsurf: post_cascade_response]
        AG3[Antigravity: Stop]
        CX3[Codex: Stop]
        GR3[Grok: Stop]
        DV3[Devin: Stop]
    end
    CH3[⏹️ Lint / 通知 / クリーンアップ]
    CC3 --> CH3
    CU3 --> CH3
    WS3 --> CH3
    AG3 --> CH3
    CX3 --> CH3
    GR3 --> CH3
    DV3 --> CH3
```

Codex の `PostToolUse` + `Bash` はコマンド出力フィードバックのため、「ファイル保存後」フローには含めません。ファイル書き込みイベントとして扱うのは `apply_patch` のみです。Antigravity CLI は `--event PostToolUse` を指定した hook エントリでのみ「ファイル保存後」グループに入ります（`toolCall.args.TargetFile` から編集対象を復元）。ただし出力は `{}` 固定で診断を返せないため、lint の本文が必要な場合は Stop hooks でプロジェクト全体の lint/typecheck を回してください。

## 入出力リファレンス

Stdin はエージェント固有のフック JSON（イベント別のペイロードは [フォーマット検出ロジック](#フォーマット検出ロジック) を参照）。Stdout / stderr は `(format, event)` ごとに以下の JSON を返します。

| エージェント | イベント | 許可 | ブロック / フェイルクローズド |
|---|---|---|---|
| Claude Code | PreToolUse | `{}`（判定を返さず、通常の権限フローに委ねる）。コマンドフックが補足を返したときは、判定を付けずに `…additionalContext:"…"` | `…permissionDecision:"deny", permissionDecisionReason:"…"`（exit 0）。パースエラー時は **stderr** にプレーンテキスト、exit 2 |
| Claude Code | PreSkillShellCommand | `{}` | PreToolUse と同じ。`hookEventName` は `"PreSkillShellCommand"` |
| Claude Code | PostToolUse | `{}` または `…additionalContext:"…"`（lint フィードバック） | `{"decision":"block","reason":"…"}` |
| Claude Code | Stop | `{}`。予定した Stop フックの再試行が失敗したときや見送ったときは `{"systemMessage":"…"}`（判定を持たないユーザー向けの警告なので、Claude はそのまま停止する） | `{"decision":"block","reason":"…"}` |
| Cursor | preToolUse / beforeShellExecution | `{}` | `{"permission":"deny","user_message":"…","agent_message":"…"}`（exit 0 — Cursor は exit 0 のときだけ stdout の JSON を読む） |
| Cursor | stop | `{}`（再試行の失敗や見送りはここでは知らせない。`followup_message` に載せるとエージェントが作業を続けてしまう） | `{"followup_message":"…"}` |
| Windsurf | pre_run_command | `{}` | exit code 2 + **stderr** プレーンテキスト（JSON ではない） |
| Windsurf | post_write_code | `{}`（指摘なし） | exit code 2 + **stderr** プレーンテキスト（lint の指摘。事後フックはブロックできないため、編集はそのまま残る） |
| Windsurf | post_cascade_response | `{}` | `{}`（非同期事後フックのためブロック不可） |
| Antigravity | PreToolUse | `{"decision":"allow"}` | `{"decision":"deny","reason":"…"}` |
| Antigravity | PostToolUse / PreInvocation / PostInvocation | `{}` | `{}`（仕様上ブロックパス無し） |
| Antigravity | Stop | `{"decision":"stop"}` | `{"decision":"continue","reason":"…"}`（エージェントループへ再投入、`reason` が system message として注入される） |
| Codex CLI | 任意 | `{}` または `…additionalContext:"…"`。Stop では Claude Code と同じく `{"systemMessage":"…"}` もある | PreToolUse: `…permissionDecision:"deny",…`。PermissionRequest: `…decision:{behavior:"deny",message:"…"}`。PostToolUse / Stop: `{"decision":"block","reason":"…"}` |
| Grok CLI | PreToolUse | `{}`。コマンドフックが補足を返したときは `…additionalContext:"…"` | `{"decision":"deny","reason":"…"}` **と** exit 2 |
| Grok CLI | PostToolUse | `{}` または `…additionalContext:"…"`（lint フィードバック） | `{"decision":"block","reason":"…"}` |
| Grok CLI | Stop | `{}`。Claude Code と同じく `{"systemMessage":"…"}` もある | `{"decision":"block","reason":"…"}` |
| Devin | PreToolUse / PermissionRequest / Stop | `{}` | `{"decision":"block","reason":"…"}` |
| Devin | PostToolUse | `{}` または `…additionalContext:"…"` | `{"decision":"block","reason":"…"}` |

`additionalContext` は、`PostToolUse`（Claude Code・Codex CLI・Grok CLI・Devin）では lint フィードバックを、`PreToolUse`（Claude Code・Codex CLI・Grok CLI）ではコマンドフックの補足を送るチャネルです。Windsurf にはこのフィールドが無いため、`post_write_code` の指摘は exit 2 + stderr で返します。Antigravity にも `additionalContext` チャネルが無いため、Stop の `"decision":"continue"` で lint フィードバックを送ります。

`systemMessage` を返すのは、Claude Code・Codex CLI・Grok CLI の許可した `Stop` だけで、`decision` と一緒に返すことはありません。これはユーザーに見せる警告で、判定ではありません。何も承認せず、エージェントに作業を続けさせることもないため、claw-hooks は予定した Stop フックの再試行が失敗したこと、または見送ったことをユーザーに知らせるのに使います（[継続中の停止](#継続中の停止) を参照）。宛先をユーザーにしているのは、停止しようとしているエージェントにメッセージを送っても、作業の続行を求めることにしかならないためです。

claw-hooks は Claude Code / Cursor / Grok CLI に対して `allow` 判定を返しません。`{}` + exit `0`（Claude Code・Codex CLI・Grok CLI の `Stop` では `{"systemMessage":"…"}` の場合もあります）は「claw-hooks としては異議なし」を意味し、実際の可否はエージェント本来の権限プロンプト・権限ルールが決めます。Antigravity のイベントスキーマは明示的な判定が必須で、安全な `PreToolUse` は `"allow"`、停止を許可する Stop は再投入しない値 `"stop"` を返します。

### 継続中の停止

*継続中の停止* とは、Stop フックのブロックに続く停止のことです。エージェントは作業を続けさせられ、いま再び停止しようとしています。claw-hooks は継続中の停止では Stop フックを実行しないので、失敗し続ける検査があっても、エージェントがいつまでも止まれなくなることはありません。例外は 1 回だけの再試行で、ゲートのフックが失敗して後続のステージを実行しなかったときに、前の停止で予定します。再試行では失敗した検査をもう一度実行し、通れば実行しなかったステージを始めます。ブロックは返しません（[Stopフックの失敗と再試行](configuration.ja.md#stopフックの失敗と再試行) を参照）。

| エージェント | 継続中の停止 | 再試行の予定 | 再試行の失敗・見送りの表示 |
|---|---|---|---|
| Claude Code | `stop_hook_active: true` | する（`session_id` があるとき） | ユーザーに `systemMessage` で表示 |
| Codex CLI | `stop_hook_active: true` | する（`session_id` があるとき） | ユーザーに `systemMessage` で表示 |
| Grok CLI | `stopHookActive: true` | する（`sessionId` があるとき） | ユーザーに `systemMessage` で表示 |
| Cursor | `loop_count` が `1`（`2` 以上は常にスキップ） | する（`conversation_id` があるとき） | デバッグログのみ |
| Windsurf | 知らせてこない | しない | — |
| Antigravity CLI | 知らせてこない | しない | — |
| Devin | `stop_hook_active: true` | しない | — |

再試行を予定するのはメインセッションだけです。また、これらより先に、claw-hooks が自分の Stop フックのプロセスに設定する環境変数 `CLAW_HOOKS_STOP_ACTIVE` を見て、設定されていれば Stop フックをすべてスキップします。エージェントを動かす Stop フックがあっても、再試行かどうかにかかわらず、Stop フックがもう一巡することはありません。

### 終了コード

| エージェント | 許可 | ブロック | フェイルクローズドのパースエラー |
|---|---|---|---|
| Claude Code | `0`（stdout JSON で判定） | `0`（stdout JSON で判定） | `2` + **stderr** プレーンテキスト |
| Cursor | `0` | `0`（stdout の deny JSON。exit `2` だとメッセージが破棄される） | `2` |
| Windsurf | `0` | `2`（BeforeCommand は stderr にプレーンテキストを書き込み、AfterFileEdit も同じ経路で lint 診断をブロックせずに伝え、Stop は `0` のまま） | `2`（`pre_run_command` のみ。事後フックは `{}` + `0`） |
| Antigravity CLI | `0`（stdout JSON で判定） | `0`（stdout JSON で判定） | `0` + イベント固有の deny JSON |
| Codex CLI | `0`（stdout JSON で判定） | `0`（stdout JSON で判定） | `0` + イベント固有の deny/block JSON（非ゼロはフックインフラ失敗扱いで判定が無視される） |
| Grok CLI | `0` | `PreToolUse` は `2` + stdout の deny JSON。他のイベントは `0`（stdout JSON で判定） | `2`（`1` は使わない — Grok は `2` 以外をすべてフェイルオープン扱いにするため） |
| Devin | `0` | `0` (block JSON) | `2` + block JSON |

「フェイルクローズドのパースエラー」列が当てはまるのは実行前ゲートだけです。それ以外のイベント（Stop 系、保存後フック、claw-hooks がパススルーするライフサイクル系）は、上記の拒否ではなく中立の `{}` + exit `0` を返します（次節を参照）。

### フェイルクローズド動作

**実行前ゲートはフェイルクローズドです。** ペイロードをパースできない、stdin が空または上限超過、claw-hooks が実際に読むフィールドが欠けている、といった場合、コマンドブロック系イベント（`PreToolUse`、`PreSkillShellCommand`、`beforeShellExecution`、`pre_run_command`、`PermissionRequest`）はエージェント固有の拒否応答を返します。フックが壊れても、それが黙認（許可）に化けることはありません。

**設定の破損時も、保護を無効化せず拒否します。** TOML 設定の読み込み・検証に失敗した場合も同じ拒否応答を返し、診断は stderr に出して `claw-hooks check` の実行を案内します。exit `1` + stdout 空では終了しません（Codex CLI / Antigravity CLI はこれを「フック失敗＝判定を無視」と解釈するため、そうすると `config.toml` のタイポ 1 つでコマンドブロックが丸ごと無効になります）。ロギングはセキュリティ制御ではなく診断機能なので、ログの初期化に失敗しても警告を出すだけでログ無しのまま処理を続行します。

**Stop 系イベントは逆に許可します。** Stop イベントにおける「ブロック」は拒否ではなく *停止せずに新しいプロンプトを渡す* 指示です（Claude Code / Codex CLI / Grok CLI / Devin は `decision:"block"`、Antigravity CLI は `decision:"continue"`、Cursor の `followup_message` は次のユーザーメッセージとして自動送信される）。壊れたペイロードや設定エラーに対してこれを返すと、失敗 → 継続 → `Stop` 再発火 → 同じ失敗、という自己維持ループになります。ループ防止層（`stop_hook_active` / `stopHookActive` / `loop_count` / `CLAW_HOOKS_STOP_ACTIVE`）はいずれもパース成功後にしか働かないため、この循環を断てません。Stop は危険操作の実行前ゲートではないので、イベント固有の停止許可 + exit `0`（Antigravity は `{"decision":"stop"}`、他エージェントは `{}`）を返します。これは新しい副作用を発生させず、自動継続による追加のツール実行を避けます。

**claw-hooks が中身を見ないイベントも許可します。** 検査していないイベントを拒否しても安全性は上がらず、害だけが残ります。`UserPromptSubmit` の拒否は**ユーザーのプロンプト自体を退け**、Codex の `PostToolUse` の拒否は**実際のツール出力をフックのメッセージで置き換え**ます。Cursor の `beforeReadFile` はファイル全文を入力に含むため、大きなファイルでは容易に stdin の 4 MiB 上限を超え、ファイル読み取りに何の意見も持たない claw-hooks がその読み取りを止めてしまいます。Windsurf の事後フックはそもそもブロック不可なので、拒否は無用なエラーを注入するだけです。これらはすべて `{}` + exit `0` を返します。

**イベントを特定できないペイロードはブロックを維持します。** 上記の判断はイベント名を基準にしています。ペイロードの破損が激しくイベント名すら復元できない場合は拒否応答に倒すため、切り詰められた / 上限を超えた `PreToolUse` はブロックされます。

**コマンドフックの判定器は `on_error` に従います。** 判定器のクラッシュ・時間切れ・起動失敗には上記の規則を当てはめず、そのフックの `on_error` で扱いを決めます。既定ではコマンドを通します。詳しくは [コマンドフックのプロトコル](#コマンドフックのプロトコル) を参照してください。

## コマンドフックのプロトコル

コマンドフック（`[[command_hooks]]`、[設定](configuration.ja.md#コマンドフック) を参照）は、シェルコマンドの中で一致した呼び出し 1 つにつき 1 回、判定器を起動します。この節では claw-hooks と判定器のあいだの取り決めを説明します。

### 判定器が走る場面

判定器が走るのは、シェルツール（`Bash` / `PowerShell`）の呼び出しのうち、[イベントマッピング](#イベントマッピング) の「コマンド実行前」グループのイベントと、`PermissionRequest`（Codex CLI と Devin）だけです。組み込みの `rm` / `kill` / `dd` フィルターとカスタムフィルターの後に走るので、それらが拒否したコマンドは判定器に届きません。

呼び出しはコマンド内の出現順に調べ、同じ呼び出しに複数のフックが一致したときは設定の順に走らせます。同じフックに同じ入力を渡す判定は 1 回しか走らせません。最初に拒否が出た時点で打ち切り、残りの判定器は走らせず、それまでに集めた補足も捨てます。

ラッパー（`sudo`、`env`、`timeout` など）の後ろにある呼び出しは、独立した呼び出しとして扱います。シェルに渡す文字列（`bash -c`、`eval`、`env -S`、`trap`）と、シェルに流し込むヒアドキュメントや here-string は中身を解析し直し、`xargs` / `find -exec` / `-execdir` / `-ok` / `-okdir` が起動する呼び出しも取り出します。たとえば `sudo gws docs …` からは、`sudo` と `gws` の 2 つの呼び出しが得られます。

### 入力

claw-hooks は判定器の stdin に 1 行の JSON を書き込んでから閉じます。

```json
{
  "version": 1,
  "agent": "claude-code",
  "event": "PreToolUse",
  "tool_name": "Bash",
  "session_id": "abc",
  "cwd": "/path/to/project",
  "analysis": "complete",
  "context_delivery": true,
  "argv": [
    {"value": "gws", "static": true, "cardinality": "one"},
    {"value": "docs", "static": true, "cardinality": "one"},
    {"value": null, "static": false, "cardinality": "zero_or_more"}
  ],
  "stdin": null
}
```

| フィールド | 意味 |
|---|---|
| `version` | 常に `1` |
| `agent` | イベントを送ったエージェント。`claude-code`、`codex`、`cursor`、`windsurf`、`antigravity`、`grok`、`devin` のいずれか。`--format` の値で決まるので、Claude Code の設定経由で届いた Grok のイベントは `claude-code` になる |
| `event` | claw-hooks 側でそろえたイベント名。各エージェントのコマンド実行前のイベント（Cursor の `beforeShellExecution`、Windsurf の `pre_run_command`、Claude Code の `PreSkillShellCommand` も含む）は `PreToolUse`、Codex CLI と Devin の `PermissionRequest` は `PermissionRequest` |
| `tool_name` | `Bash` または `PowerShell` |
| `session_id` | エージェントのセッション ID。無ければ `null` |
| `cwd` | エージェントが報告した、コマンドを実行するディレクトリ。報告が無ければ claw-hooks 自身の作業ディレクトリ、それも取得できなければ `null` |
| `analysis` | `complete` または `uncertain`（後述） |
| `context_delivery` | exit `0` の stdout がエージェントへ届くかどうか。Claude Code・Codex CLI・Grok CLI の `PreToolUse` では `true`、それ以外（`PreSkillShellCommand` を含む）では `false`。判定器は、捨てられるだけの補足を作らずに済ませるのに使える |
| `argv` | 呼び出しを構成する語。先頭がプログラム名で、各要素は `value`・`static`・`cardinality` を持つ |
| `stdin` | 呼び出しが標準入力から読むもの（後述） |

コマンド文字列そのものは渡しません。一致した呼び出し以外の部分には、秘密の値や、調べるプログラムと関係の無い文章が含まれ得るからです。判定器に見せるのは一致した呼び出しだけです。

Codex CLI で `PreToolUse` と `PermissionRequest` の両方を登録していると、承認を求めるコマンドは 2 つのイベントのそれぞれで判定器に届きます。どちらのイベントかは `event` で見分けられます。

**`argv` の要素。** `value` は、クォート除去後の実行時の値を claw-hooks が静的に決められればその文字列で、`$VAR` や `$(date)` のように決められなければ `null` です。`static` は `value` が `null` でないときだけ `true` になります。`cardinality` は、実行時にちょうど 1 個の引数になる要素なら `"one"`、0 個を含む任意の個数の引数に展開され得る要素なら `"zero_or_more"` です。クォートしていない展開、グロブ、ブレース展開、`xargs` が付け足す引数が後者に当たります。`zero_or_more` の要素より後ろにある引数は、実行時の位置が定まりません。

判定器を書くときは、次の 2 つを知っておくと役に立ちます。

- ダブルクォートの中の `$(cat <<'EOF' … EOF)`（引数を持たない `cat` がヒアドキュメントを 1 つ読むもの）は静的です。値はヒアドキュメントの本文で、コマンド置換と同じく末尾の改行を取り除きます。`gws … --json "$(cat <<'EOF' … EOF)"` という書き方がこれに当たります。
- `xargs` の内側の呼び出しでは、`xargs` が付け足す引数を末尾の `zero_or_more` の要素 1 つで表します。`-I` を指定したときは何も付け足さず、代わりに置換文字列を含む語が静的でなくなります。`find -exec` / `-execdir` / `-ok` / `-okdir` の `{}` も静的ではありません。

算術展開（`$((…))` と bash の旧式 `$[…]`）、有効な代入形式の引数に含まれる非引用のチルダ（`x=~`、`x=a:~/dir`）は動的で、`cardinality` は `"one"` です。引用・エスケープしたチルダはリテラルのまま扱います。算術展開を含む非引用のヒアドキュメント本文の値は静的に確定しません。

**`analysis`。** `"complete"` は、呼び出しがコマンドの構文から確定していることを表します。`"uncertain"` の呼び出しは候補で、語が実際に実行されるものと完全には一致しないかもしれません。静的でない文字列を解析し直して見つけた場合（`bash -c "gws docs $ARGS"`）、構文エラーを含むコマンドから見つけた場合、`PowerShell` ツールのコマンドをシェルの文法で読んだ場合がこれに当たります。危険コマンドの検出のためだけに作る候補（プログラム名のブレース展開を最初の選択肢に畳んだものなど）は、判定器に渡しません。

**`stdin`。** 入力のリダイレクトが無く、パイプからも受け取らない呼び出しは `null` で、エージェントの標準入力をそのまま引き継ぎます。本文が静的に決まるヒアドキュメントや here-string（`gws … <<'EOF'` など）は `{"value": "…", "static": true}` になります。何かが流れ込むものの中身が分からない場合、つまりパイプ、`< file`、静的でないヒアドキュメントや here-string（`<<< "$TEXT"`）では `{"value": null, "static": false}` になります。

### 出力と終了コード

| 判定器の結果 | claw-hooks の動作 |
|---|---|
| exit `0`、stdout が空か空白のみ | 何もしない |
| exit `0`、stdout に出力あり | 異議なし。`context_delivery` が `true` なら出力を `[<label>] <出力>` の形でエージェントへの補足にし、そうでなければ捨てる |
| exit `2` | `[<label>] <理由>` でコマンドを拒否する。理由は stderr で、stderr が空なら stdout、どちらも空なら `blocked by command hook` |
| それ以外の終了コード、シグナルによる終了、起動失敗、時間切れ、作業ディレクトリとして報告されたパスがディレクトリでない | 判定器の失敗として `on_error` に従う。`allow` ならコマンドを通してデバッグログに警告を残し、`block` なら `[<label>] command hook failed: <原因>` で拒否する。`<原因>` は `timed out after 5s`、`exit code 1`、`terminated by a signal`、`could not be started` など |

`<label>` は `run` のプログラムの basename で、`run = "noslop hook command"` なら `noslop` です。判定器の出力からは ANSI エスケープシーケンスを取り除き、前後の空白を削ります。エージェントへ送る文字列は、ほかのフックの出力と同じく `output_max_length` で切り詰めます。stdout と stderr はそれぞれ 4 MiB までしか保持しません。判定器が stdin を読まずに終了しても、失敗とはみなしません。

### 補足が届くエージェント

| エージェント | exit `0` の補足 |
|---|---|
| Claude Code | `PreToolUse`: `{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"…"}}`。`permissionDecision` を付けないので、通常の権限フローはそのまま働く。`PreSkillShellCommand`: 捨てて `{}` を返す |
| Codex CLI | `PreToolUse`: 同じ形。`PermissionRequest`: 捨てて `{}` を返す |
| Grok CLI | `PreToolUse`: 同じ形 |
| Cursor、Windsurf、Antigravity CLI、Devin | 捨てて、通常の許可応答を返す |

拒否はどのエージェントでも効き、組み込みフィルターと同じ拒否応答を使います（[入出力リファレンス](#入出力リファレンス) を参照）。補足を返すのは、どの判定器もコマンドを拒否しなかったときだけです。

### 上限

- **判定器の実行は 1 回のフックイベントにつき 32 回まで。** 超えた分は走らせず、走らなかったフックそれぞれの `on_error` に従います。`block` のフックは `[<label>] command hook skipped: too many invocations to check` で拒否します。
- **各回の時間はフックの `timeout` だけで決まる。** コマンドフックは、プロジェクト設定から上書きできる `hook_timeout` を使いません（[設定](configuration.ja.md#コマンドフック) を参照）。32 回の上限と合わせ、1 回のフックイベントにかかる時間は最大でも `timeout` の 32 回分（既定なら 160 秒）です。
- **解析しきれないコマンド。** コマンドが長すぎるか入れ子が深すぎてパーサーが解析できないときは、判定器を走らせません。`on_error = "block"` のコマンドフックが 1 つでもあれば `[<label>] command hook could not analyze the command` で拒否し、無ければ通します。

### 作業ディレクトリと環境変数

エージェントが報告したコマンドの作業ディレクトリが実在するディレクトリなら、判定器はそこで走ります。報告されたパスがディレクトリでなければ判定器は起動せず、`on_error` に従います。報告が無ければ、claw-hooks の作業ディレクトリを引き継ぎます。

判定器の環境変数は、claw-hooks の環境変数に `CLAW_HOOKS_COMMAND_HOOK_ACTIVE=1` を加えたものです。この変数が設定された状態で起動した claw-hooks はコマンドフックをまるごと飛ばします。判定器がエージェントを動かし、そのエージェントのフックから claw-hooks が呼ばれても、判定器が再帰的に呼ばれることはありません。そのプロセスでも、ほかのフィルターは通常どおり働きます。

### 調べない呼び出し

フックは呼び出しをプログラム名で照合するため、名前がコマンドにそのまま書かれている必要があります。`$CMD args` や `"$(which gws)" docs …` のように名前が実行時まで決まらない呼び出しでは、どのプログラムが起動するのかを claw-hooks は判断できず、その呼び出しは調べません。そのため、エージェントが意図してプログラム名を隠した場合の防御にはなりません。

### ログ

デバッグログに残すのは、判定器のプログラム名、一致した呼び出しの数、終了コード、バイト数、所要時間、`on_error` の方針だけです。引数、判定器への入力 JSON、判定器の出力はログに書きません。

## 状態ファイル

claw-hooks はフックイベント 1 件につき 1 プロセスで動きます。呼び出しをまたいで残す必要のある 2 種類の情報は、ユーザーのキャッシュディレクトリの小さなファイルに置きます。リポジトリの中には何も書きません。

| プラットフォーム | ディレクトリ |
|---|---|
| macOS | `~/Library/Caches/claw-hooks` |
| Linux | `$XDG_CACHE_HOME/claw-hooks`（既定は `~/.cache/claw-hooks`） |
| Windows | `%LOCALAPPDATA%\claw-hooks` |

| サブディレクトリ | 書き込む場面 | 内容 |
|---|---|---|
| `notices/` | 拡張子フックのプログラムが見つからないことを、セッションで初めて知らせたとき（[詳細](configuration.ja.md#コマンドを起動できないとき)） | 空のファイル |
| `stop-retry/` | ゲートの Stop フックが失敗し、再試行を予定したとき（[詳細](configuration.ja.md#次の停止での-1-回だけの再試行)） | `{"version":1,"failed_stage":<ステージ>,"fingerprint":"<16 桁の 16 進数>"}` |

- ファイル名は、キーを FNV-1a 64 でハッシュした 16 桁の 16 進数です。キーはバージョンの印、エージェント、セッション ID で、通知ではさらにプログラム（相対パスのプログラムなら作業ディレクトリも）を加えます。セッション ID・パス・コマンドをそのまま書き出すことはありません。`fingerprint` は `[[stop_hooks]]` の設定のハッシュで、2 回の停止のあいだに設定が変わったら再試行を見送るのに使います。
- 継続中の停止では、再試行の記録を読み込む前に一時名へ移します。読み取り後はその一時ファイルだけを消すため、同じセッションで新たに書かれた記録は残ります。使わなかった記録は同じセッションの次の初回停止で消します。新しい記録を書いたときに最大 1,000 件を調べ、7 日より古い記録を消します。一時ファイルとして扱うのは、キーの末尾に `.tmp-` と 10 進数のプロセス ID を付けた名前だけです。
- Unix ではディレクトリをモード `0700` で作ります。ディレクトリがシンボリックリンクかディレクトリでない場合と、Unix でほかのユーザーが所有している場合やグループ・ほかのユーザーが書き込める場合は、状態を使いません。そのときは、見つからないプログラムの通知を編集のたびに返し、再試行は予定しません。
- ディレクトリはいつ消しても構いません。影響は、通知がもう一度出ることと、予定した再試行が無くなり、実行しなかったステージが次のターンの停止まで持ち越されることだけです。
