# エージェント統合

各エージェントのフック設定ファイルに `claw-hooks hook` を登録します。このページでは、エージェントごとに設定ファイルの場所、登録するイベント、エージェントへ返せるものと返せないものを説明します。claw-hooks が各エージェントのペイロードをどう読み、何を返すかは [CLI リファレンス](cli-reference.ja.md) にあります。

コマンドフック（`[[command_hooks]]`）のために別のエントリを登録する必要はありません。判定器を走らせるのは、以下で各エージェントに登録するコマンドブロック用のエントリです。判定器による拒否はどのエージェントでも効きますが、エージェントへの補足が届くのは Claude Code・Codex CLI・Grok CLI（`PreToolUse`）だけです。詳しくは [コマンドフックのプロトコル](cli-reference.ja.md#コマンドフックのプロトコル) を参照してください。

## Claude Code

`~/.claude/settings.json`（ユーザー）または`.claude/settings.json`（プロジェクト）に追加:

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

`PreSkillShellCommand` は、スキルやスラッシュコマンドが読み込み時に埋め込むシェルコマンド（`` !`command` ``）を検査します。これらのコマンドでは `PreToolUse` が発火しないため、このエントリが無いと検査されずに実行されます。Claude Code v2.1.332 以降が必要です。それより前の版はエントリを無視し、対話セッションを開くたびに `Unknown hook event "PreSkillShellCommand" was ignored` と警告します。先に更新するか、エントリを外してください。

`onFailure: "block"`（v2.1.295 以降）は、claw-hooks 自体が起動できない・クラッシュした・タイムアウトした場合に、コマンドを止めます。指定しないと、Claude Code はコマンドを通します。付けるのは、コマンドをブロックする上の 2 つのエントリだけにしてください。`Stop` では効果がなく、編集後のフォーマッターの失敗には止める対象が残っていません。

保存後のフォーマッターは `PostToolUse` に登録します。Claude Code のファイル監視イベント `FileChanged` は claw-hooks ではパススルーします。フォーマッターの書き換えでも再発火し、設定したコマンドが毎回ファイルを書き直す場合はループになるため、拡張子フックの登録先には使いません。

`Bash|PowerShell` は Claude Code v2.1.314 以降の Monitor のシェル実行にも一致します。`.*` や `Monitor` を含む広い matcher で Monitor 自身の入力が届いた場合も、`command` を同じフィルターで検査します。WebSocket 専用の `ws` 監視はパススルーします。[Monitor の matcher 仕様](https://code.claude.com/docs/en/hooks#match-monitor-commands)を参照してください。

Grok CLI と Devin もこの設定ファイルを読み込みます。どちらかを使う場合は、claw-hooks をもう 1 か所に登録する前に [Grok CLI](#grok-cli) と [Devin CLI / Devin Local](#devin-cli--devin-local) を確認してください。

## Cursor

`<project>/.cursor/hooks.json`（プロジェクト）または `~/.cursor/hooks.json`（ユーザー）に追加:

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

> **コマンドブロック用フックには `failClosed: true` を推奨します。** Cursor は既定でフェイルオープンです。正常なブロック（exit `0` + stdout の `{"permission":"deny", …}`）は `failClosed` なしでも機能しますが、claw-hooks 自体がクラッシュ・タイムアウトした場合、`failClosed: true` を設定していないと Cursor はコマンドを通してしまいます。`afterFileEdit`/`stop` では付けません（フォーマッター/lint のクラッシュでエージェントを止めるべきではないため）。

> **`preToolUse` には matcher を付けたままにしてください。** このフックは*すべての*ツールで発火するため、matcher が無いと巨大な `Write` も claw-hooks に届きます。stdin の 4 MiB 上限を超えるとパースできなくなり、`preToolUse` は実行前ゲートなのでフェイルクローズドの deny になって、claw-hooks が何の意見も持たないファイル書き込みを止めてしまいます。Cursor の matcher は正規表現なので、上の例はあえて広めにしてあります。誤って一致しても無害で（`tool_input.command` を持たない入力はパススルーされます）、取りこぼしはツール名ではなくイベント単位でシェルを捉える `beforeShellExecution` が二重に受けます。

> **停止時 lint を使うならプロジェクトフックに置いてください。** Cursor はプロジェクトフック（`<project>/.cursor/hooks.json`）をプロジェクトルートで、ユーザーフック（`~/.cursor/hooks.json`）を `~/.cursor/` で実行します。claw-hooks の `condition = { file_exists = "Cargo.toml" }` による判定、`.claw-hooks.toml` の探索、各フックの作業ディレクトリはいずれもそのディレクトリを基準にするため、ユーザーレベルに登録するとプロジェクト種別の条件が無言で不成立になります。条件なしのフック（`git-sc` の自動コミット等）はリポジトリではなく Cursor の設定ディレクトリで走ります。

Tab 補完で編集したファイルも整形するには、`afterTabFileEdit` にも同じコマンドを登録します。

> **保存後の診断は Cursor へ返せません。** `afterFileEdit` には出力スキーマが定義されていないため、フォーマッターによるファイル書き換えは反映されますが、linter のテキストを渡す先がありません。診断が必要な場合はプロジェクト全体の lint を `stop` フックで回してください（`followup_message` 経由で返ります）。

Cursor のフックの公式ページは、現在 Grok Build のドキュメントの [Agents Window hooks](https://docs.grok.com/build/agents-window/hooks) に転送されます。Agents Window も同じ `.cursor/hooks.json` を読み、イベント名も同じ camelCase なので、この節の設定を使ってください。Grok のターミナル UI については [Grok CLI](#grok-cli) を参照してください。

## Windsurf (Cascade)

`~/.codeium/windsurf/hooks.json`（ユーザー）または`.windsurf/hooks.json`（プロジェクト）に追加:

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

`post_cascade_response_with_transcript` も Stop イベントとして扱います。停止フックの二重実行を避けるため、同じコマンドを登録する応答イベントは **どちらか1つ**にしてください。トランスクリプトのパスは読み込みません。この形式には最終応答がないため、`CLAW_HOOKS_AGENT_MESSAGE` も渡されません。どちらも非同期イベントなので、停止フックの失敗でエージェントをブロックすることはできません。

## Antigravity CLI

`~/.gemini/config/hooks.json`（ユーザー）または `<project>/.agents/hooks.json`（プロジェクトワークスペース）に追加:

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

注意点:
- **Antigravity では `--event` を指定してください。** Antigravity のペイロードにはイベント名フィールドが無く、`PreToolUse` と `PostToolUse` は形状で区別できません（どちらも `toolCall` と `stepIdx` を持ち、差は Optional な `error` のみ）。`hooks.json` はイベントごとに別エントリで登録するため、`--event` でどちらかを伝えます。未指定の場合は形状から推定し、区別できないケースは `PreToolUse` に倒します（コマンドブロックは維持されますが、保存後フックは動作しません）。イベント名は `preToolUse` や `pre_tool_use` と書いても構いません。claw-hooks の知らない名前は、指定しなかった場合と同じ扱いになります。
- `--event PostToolUse` を指定すると Antigravity でも拡張子フックが動作します。編集対象は `toolCall.args.TargetFile` から復元します。ただし公式仕様で `PostToolUse` の出力は `{}` 固定のため、formatter/linter は**実行されますが診断結果をエージェントへ返せません**。診断を伝えたい場合は Stop hooks でプロジェクト全体の lint/typecheck を回し、失敗を `{"decision":"continue","reason":"..."}` で再投入してください。
- **matcher は `run_command` に加えて `manage_task` も対象にします。** `manage_task` は `Action: "send_input"` のとき `Input` を実行中プロセスの標準入力へ書き込みます。`run_command` + `RunPersistent: true` で永続シェルを起動すれば、以降のコマンドは `CommandLine` を一度も通らずに `send_input` から届くため、`manage_task` を matcher から外すと rm/kill/dd フィルターを完全に迂回できてしまいます。それ以外のアクション（`list` / `status` / `kill`）はエージェント自身のバックグラウンドタスク管理（シェルの `kill` コマンドとは別物）なのでパススルーします。
- Antigravity には `stop_hook_active`（Claude/Codex）や `loop_count`（Cursor）に相当する入力がありません（`executionNum` は実行試行の連番で、通常の初回停止でも `1` です）。そのため恒久的に失敗する stop hook によるループを claw-hooks 側では遮断できません。report=true の stop hook には自己完結する終了条件を持たせてください。
- `PreInvocation` / `PostInvocation` は claw-hooks のスコープ外（モデル呼び出し前後のオーケストレーション）なので、自動的にパススルーされます。これらのイベントは hook 登録不要です。
- Antigravity hooks 公式仕様: <https://antigravity.google/docs/customizations/hooks>

## Codex CLI

`$CODEX_HOME/hooks.json`（通常は `~/.codex/hooks.json`）か、信頼済みプロジェクトの `.codex/hooks.json` のどちらかに登録します。両方に同じ設定を書くと、フォーマッターや Stop コマンドが二重に実行されることがあります。追加・変更した定義は [`/hooks`](https://learn.chatgpt.com/docs/hooks#review-and-trust-hooks) で内容を確認し、信頼する設定にしてください。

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

Codex hooks はデフォルトで有効です。明示的に機能フラグを設定する場合は、現行の `[features] hooks` キーを使用してください。旧 `codex_hooks` エイリアスは非推奨です。

## Devin CLI / Devin Local

従来の Windsurf Cascade とは別に `--format devin` を使います。次のオブジェクトを `.devin/hooks.v1.json` に保存します。`~/.config/devin/config.json`（Windows では `%APPDATA%\devin\config.json`）では `"hooks"` の下に入れてください。

```json
{
  "PreToolUse": [{"matcher": "^exec$", "hooks": [{"type": "command", "command": "claw-hooks hook --format devin"}]}],
  "PostToolUse": [{"matcher": "^(write|edit|notebook_edit|apply_patch)$", "hooks": [{"type": "command", "command": "claw-hooks hook --format devin"}]}],
  "Stop": [{"hooks": [{"type": "command", "command": "claw-hooks hook --format devin"}]}]
}
```

`PermissionRequest` にも `^exec$` の設定を使えます。拒否しない場合は `{}`、コマンドの拒否と報告対象の Stop フックの失敗は `decision: "block"` と `reason` を返します。保存後の診断は `hookSpecificOutput.additionalContext` で返します。継続中の停止（`stop_hook_active: true`）ではフックをスキップし、自動再試行は予定しません。

**Claude Code 用の登録だけでは Devin を保護できません。** Devin は既定で `.claude/settings.json` と `~/.claude/settings.json` のフックも読み込みますが、matcher は Devin のツール名と照合します。`Bash|PowerShell` は `exec` に一致しないため、コマンドは検査されません。一方、`Stop` には照合するツール名が無いので、こちらは実行されます。必ず上のフックも登録してください。そのままでは Stop フックが両方のファイルから 1 回ずつ、計 2 回走ります。防ぐには、`~/.config/devin/config.json` で Claude Code からの取り込みを止めます。Claude Code のルール・スキル・MCP サーバーも、Devin に読み込まれなくなります。

```json
{ "read_config_from": { "claude": false } }
```

編集パスは `file_path` / `path` / `notebook_path`、patch 本文は `patch` / `command` を受け付けます。公式資料はツール名を列挙していますが、引数の完全なスキーマは示していません。この形は自動テストで検証しており、CLI / Local の実機接続は未検証です。`write_to_process` の入力転送は検査対象外なので、対話シェル経由を完全に防ぐ境界としては扱わないでください。

出典: [Hooks](https://docs.devin.ai/cli/extensibility/hooks/overview)、[Lifecycle Hooks](https://docs.devin.ai/cli/extensibility/hooks/lifecycle-hooks)、[Configuration Import](https://docs.devin.ai/cli/reference/configuration/read-config-from)。

## Grok CLI

Claude Code に claw-hooks を登録済みなら、Grok もその登録を使います。Grok は既定で `~/.claude/settings.json` と `.claude/settings.json` を読み込み、claw-hooks はそこに届いた Grok のペイロードを見分けます。Grok 用に登録する場合は、`~/.grok/hooks/`（個人）または `<project>/.grok/hooks/`（プロジェクト）に JSON ファイルを追加します。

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

注意点:
- **登録は 1 か所にしてください。** Grok は、`~/.grok/hooks/`、Claude Code の設定、Cursor の `hooks.json` にあるフックをまとめて実行します。同じコマンドは 1 回しか走りませんが、`claw-hooks hook` と `claw-hooks hook --format grok` は別のコマンドなので両方が走り、Stop フックも毎回 2 回ずつ実行されます。上のファイルを使う場合は、`~/.grok/config.toml` でほかの読み込み元を止めてください。それらのファイルにあるほかのフックも、Grok では動かなくなります。

  ```toml
  [compat.claude]
  hooks = false

  [compat.cursor]
  hooks = false
  ```

- **先にフォルダーを信頼してください。** 対話セッションの Grok は、フォルダーが信頼されるまで、個人用のものも含めてフックを 1 つも実行しません。その間はコマンドも検査されません。フォルダーを開くと Grok が確認を求めます。`/hooks-trust` や `--trust` でも信頼できます。`grok -p` では、個人用のフックはこの手順なしで動きますが、プロジェクトのフックは動きません。
- **`PreToolUse` には `failClosed: true` を推奨します。** 指定しないと、claw-hooks が起動できない・クラッシュした・タイムアウトした場合に、Grok はコマンドを通します。Claude Code の設定ファイルでは `onFailure: "block"` が同じ働きをします。
- **`PreToolUse` の `matcher` は省略してください。** シェルコマンドを実行する Grok のツールは `run_terminal_command` だけではありません。`monitor` も実行しますが、公開されている `Bash` の別名には含まれていません。claw-hooks は、入力に `command` を持つツールをすべて検査し、それ以外はパススルーします。`PostToolUse` では、`"matcher": "Edit|Write|NotebookEdit"` を指定すると、ファイルの読み取りや検索のたびに claw-hooks が起動するのを避けられます。これらの名前は、Grok が自身の編集ツールに読み替えます。
- `timeout` の単位は秒です。既定値は `PreToolUse` が `5`、`PostToolUse` と `Stop` が `600` です。コマンドフックの判定器にもっと時間がかかる場合は、`PreToolUse` の値を延ばしてください。
- `PostToolUse` の lint 出力は、`additionalContext` としてエージェントに届きます。報告対象の Stop フックが失敗すると、Claude Code と同じように作業を続けさせます。Grok は、フックが何を返しても、継続が 8 回に達するとターンを終えます。
- Stop フックが走るのは、ターンが完了したとき（`reason: "end_turn"`）だけです。Grok はセッションの終了時にも `Stop` を発火しますが、1.5 秒でフックを打ち切って結果も使いません。このとき claw-hooks は何も実行しません。

ペイロードと応答の形は、Grok CLI に同梱のフックガイド（`~/.grok/docs/user-guide/10-hooks.md`）に合わせ、自動テストで検証しています。実際の Grok セッションでは未検証です。

出典: [Terminal UI hooks](https://docs.grok.com/build/features/hooks)。
