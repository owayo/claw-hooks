//! Stop フックの stage の打ち切り（gate）と、再停止での 1 回だけの再試行、Claude Code の
//! チームメイト（split-pane の別プロセス）の Stop の扱いの統合テスト。
//!
//! claw-hooks の実バイナリを起動し、エージェントへ返す JSON と、フックが実際に動いた回数を
//! 確かめる。回数は「検査の実行回数」「後続（副作用）の起動回数」を別々のマーカーファイルの
//! 行数で数え、判定（Block の有無）・ユーザー向け通知（`systemMessage`）の有無とは分けて検証する。
//!
//! チームメイトの判定は祖先プロセスの argv を読むため、通常のテストは子プロセスに
//! `CLAW_HOOKS_TEAMMATE_PROBE=off` を渡し、テストを動かしている環境（チームメイトの中かどうか）に
//! 左右されないようにする。判定そのもののテストだけが、チームメイトの argv を持つ `/bin/sh` を
//! 親にして `auto` で起動する。
//!
//! 再試行の予定はユーザーのキャッシュディレクトリ（`dirs::cache_dir()/claw-hooks`）に置かれる
//! ため、子プロセスの `HOME` / `XDG_CACHE_HOME` を一時ディレクトリへ向けて隔離する。Windows は
//! 環境変数でキャッシュの場所を変えられないので、このファイルのテストは Unix 限定にする。
#![cfg(unix)]

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 再試行を予定できたときに Block の要約の 3 行目に入る文。
const RETRY_SCHEDULED_LINE: &str = "One retry is scheduled: at the next stop, the reported hooks \
     up to stage 1 run again, and the stages that were not run start if they pass.";

/// テスト 1 つ分の作業場所（設定・マーカー・フックのプログラム・状態の置き場所）。
struct Fixture {
    dir: tempfile::TempDir,
    /// 対照のマーカーの通し番号（確認のたびに別のマーカーを使う）。
    control_seq: Cell<usize>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::Builder::new()
                .prefix("claw-hooks-stop-test")
                .tempdir()
                .expect("Failed to create temp dir"),
            control_seq: Cell::new(0),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// `/bin/sh` を `name` の名前で指すシンボリックリンクを作り、そのパスを返す。
    ///
    /// Block の文面のラベルは実行ファイル名なので、検査と副作用を別の名前にして見分ける。
    /// 書いた直後のスクリプトを直接実行すると、並列のテストが fork した子に書き込み中の
    /// ファイルを握られて ETXTBSY で起動に失敗し得るため、既存の `/bin/sh` を別名で指す。
    fn program(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        if std::fs::symlink_metadata(&path).is_err() {
            std::os::unix::fs::symlink("/bin/sh", &path).expect("Failed to link a program");
        }
        path
    }

    /// `program` を名前にした `sh -c '<script>'` のコマンドを TOML の文字列にする。
    fn command(&self, program: &str, script: &str) -> String {
        toml_string(&format!(
            "{} -c '{}'",
            self.program(program).display(),
            script
        ))
    }

    /// Stop フックの設定を書く。NanoBuddy はテストでデスクトップ通知を出さないよう切る。
    fn write_config(&self, name: &str, stop_hooks: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, format!("nano_buddy = false\n\n{stop_hooks}"))
            .expect("Failed to write config");
        path
    }

    /// stage 1 の検査（report = true。`ok` が無ければ失敗）と、stage 5 の副作用
    /// （report = false = detached。git の自動コミットに相当）の 2 段構成の設定を書く。
    fn gate_config(&self, check_failure_output: &str) -> PathBuf {
        let check = self.command(
            "gate-check",
            &format!(
                "echo run >> {}; test -f {} || {{ {}; exit 1; }}",
                self.path("checks.log").display(),
                self.path("ok").display(),
                check_failure_output
            ),
        );
        let effect = self.command(
            "side-effect",
            &format!("echo run >> {}", self.path("effects.log").display()),
        );
        self.write_config(
            "config.toml",
            &format!(
                "[[stop_hooks]]\ncommands = [{check}]\nstage = 1\nreport = true\n\n\
                 [[stop_hooks]]\ncommands = [{effect}]\nstage = 5\n"
            ),
        )
    }

    /// メインセッション用（既定の `session_scope = "primary"`）と委譲セッション用
    /// （`"delegated"`）の、どちらも待つ（report = true）フックの設定を書く。
    /// どちらが動いたかは `primary_runs` / `delegated_runs` で数える。
    fn scope_config(&self) -> PathBuf {
        let primary = self.command(
            "primary-hook",
            &format!("echo run >> {}", self.path("primary.log").display()),
        );
        let delegated = self.command(
            "delegated-hook",
            &format!("echo run >> {}", self.path("delegated.log").display()),
        );
        self.write_config(
            "scope.toml",
            &format!(
                "[[stop_hooks]]\ncommands = [{primary}]\nstage = 1\nreport = true\n\n\
                 [[stop_hooks]]\ncommands = [{delegated}]\nstage = 1\nreport = true\n\
                 session_scope = \"delegated\"\n"
            ),
        )
    }

    /// メインセッション用のフックの実行回数。
    fn primary_runs(&self) -> usize {
        count_lines(&self.path("primary.log"))
    }

    /// 委譲セッション用のフックの実行回数。
    fn delegated_runs(&self) -> usize {
        count_lines(&self.path("delegated.log"))
    }

    /// 検査が通るようにする（エージェントが問題を直したことに相当）。
    fn fix(&self) {
        std::fs::write(self.path("ok"), "").expect("Failed to write ok marker");
    }

    /// 検査の実行回数。
    fn checks(&self) -> usize {
        count_lines(&self.path("checks.log"))
    }

    /// 副作用の起動を `expected` 回まで待つ。
    fn wait_for_effects(&self, expected: usize) -> bool {
        wait_for_lines(&self.path("effects.log"), expected)
    }

    /// 副作用（stage 5 の detached のフック）の起動回数が `expected` のまま増えないことを確かめる。
    ///
    /// 起動しなかったことは「待っても現れない」でしか確かめられず、固定の時間だけ待つと遅い
    /// マシンでは確認が空振りする。同じ経路（claw-hooks が detached で起動する stage 5 のフック）
    /// で対照のマーカーを作らせ、対照が現れてからさらに猶予を置いて数える。
    fn assert_effects_settled(&self, expected: usize) {
        let seq = self.control_seq.get();
        self.control_seq.set(seq + 1);
        let control = self.path(&format!("control-{seq}.log"));
        let command = self.command(
            "control-effect",
            &format!("echo run >> {}", control.display()),
        );
        let config = self.write_config(
            &format!("control-{seq}.toml"),
            &format!("[[stop_hooks]]\ncommands = [{command}]\nstage = 5\n"),
        );
        let (stdout, _stderr, code) = self.run(
            "claude",
            &config,
            &claude_stop("control-session", false),
            &[],
        );
        assert_eq!((code, stdout.trim()), (0, "{}"), "対照の停止");
        assert!(
            wait_for_lines(&control, 1),
            "対照の detached フックが起動しなかった"
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            count_lines(&self.path("effects.log")),
            expected,
            "副作用の起動回数"
        );
    }

    /// 再試行の予定の記録が置かれるディレクトリ（macOS は `$HOME/Library/Caches`、
    /// Linux は `$XDG_CACHE_HOME` の下）。
    fn retry_state_dir(&self) -> PathBuf {
        let home = self.path("home");
        if cfg!(target_os = "macos") {
            home.join("Library/Caches/claw-hooks/stop-retry")
        } else {
            home.join("cache/claw-hooks/stop-retry")
        }
    }

    /// 再試行の予定の記録（中身）の一覧。
    fn retry_records(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.retry_state_dir()) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
            .collect()
    }

    /// claw-hooks を実行し、`(stdout, stderr, exit_code)` を返す。
    ///
    /// 状態の置き場所を作業場所の `home` へ向け、同じテストの中の呼び出しで共有する。
    /// cwd も作業場所にし、リポジトリの `.claw-hooks.toml` などを読まないようにする。
    fn run(
        &self,
        format: &str,
        config: &Path,
        input: &str,
        envs: &[(&str, &str)],
    ) -> (String, String, i32) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_claw-hooks"));
        command
            .arg("run")
            .arg("--format")
            .arg(format)
            .arg("--config")
            .arg(config);
        self.execute(command, input, envs)
    }

    /// `/bin/sh` を親にして claw-hooks を実行し、`(stdout, stderr, exit_code)` を返す。
    ///
    /// 親のシェルの argv の末尾に `parent_args` を並べる（チームメイトの claude の argv の
    /// 代わり）。claw-hooks が実際に祖先プロセスの argv を読めることを確かめるためのもので、
    /// シェルが claw-hooks を exec で置き換えて祖先から消えないよう、終了後に終了コードを
    /// 返す文を続ける。
    fn run_under_parent(
        &self,
        format: &str,
        config: &Path,
        input: &str,
        parent_args: &[&str],
        envs: &[(&str, &str)],
    ) -> (String, String, i32) {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(r#""$1" run --format "$2" --config "$3"; status=$?; exit "$status""#)
            .arg("teammate-parent")
            .arg(env!("CARGO_BIN_EXE_claw-hooks"))
            .arg(format)
            .arg(config)
            .args(parent_args);
        self.execute(command, input, envs)
    }

    /// 作業場所に合わせた環境で `command` を実行し、stdin に `input` を渡す。
    fn execute(
        &self,
        mut command: Command,
        input: &str,
        envs: &[(&str, &str)],
    ) -> (String, String, i32) {
        let home = self.path("home");
        command
            .current_dir(self.dir.path())
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join("cache"))
            // テスト自体が claw-hooks の Stop フックの中で走っていても、判定を飛ばさない
            .env_remove("CLAW_HOOKS_STOP_ACTIVE")
            // テストを Claude Code のチームメイトの中で回しても、祖先のチームメイトで
            // Stop が委譲セッション扱いにならないようにする（検出のテストは `envs` で戻す）
            .env("CLAW_HOOKS_TEAMMATE_PROBE", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("Failed to spawn claw-hooks");
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(input.as_bytes())
            .expect("Failed to write stdin");
        let output = child.wait_with_output().expect("Failed to read output");
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.code().unwrap_or(-1),
        )
    }
}

/// 文字列を TOML の基本文字列にする（JSON の文字列表記は TOML の基本文字列としても読める）。
fn toml_string(value: &str) -> String {
    serde_json::to_string(value).expect("a string is always serializable")
}

/// マーカーの行数（実行回数）。マーカーが無ければ 0。
fn count_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|contents| contents.lines().count())
        .unwrap_or(0)
}

/// マーカーの行数が `expected` に届くまで待つ（detached のフックの起動待ち）。
fn wait_for_lines(path: &Path, expected: usize) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if count_lines(path) >= expected {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    count_lines(path) >= expected
}

/// Claude Code の Stop 入力。
fn claude_stop(session_id: &str, stop_hook_active: bool) -> String {
    serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": session_id,
        "stop_hook_active": stop_hook_active,
        "last_assistant_message": "Done.",
    })
    .to_string()
}

/// Codex CLI の Stop 入力。
fn codex_stop(session_id: &str, stop_hook_active: bool) -> String {
    serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": session_id,
        "turn_id": "turn-1",
        "transcript_path": null,
        "cwd": "/tmp",
        "model": "gpt-5.4",
        "permission_mode": "default",
        "stop_hook_active": stop_hook_active,
        "last_assistant_message": "Done.",
    })
    .to_string()
}

/// Cursor の stop 入力。
fn cursor_stop(conversation_id: &str, loop_count: u32) -> String {
    serde_json::json!({
        "hook_event_name": "stop",
        "conversation_id": conversation_id,
        "status": "completed",
        "loop_count": loop_count,
    })
    .to_string()
}

/// stdout の JSON を読む。
fn parse(stdout: &str) -> serde_json::Value {
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("invalid JSON ({e}): {stdout}"))
}

/// 初回の停止で返る Block の文面の先頭（要約の 3 行と空行、1 件目の失敗の見出し）。
fn expected_block_head() -> String {
    format!(
        "Stop hooks failed: stage 1 [gate-check].\n\
         Not run because a stage 1 hook failed: stage 5 [side-effect].\n\
         {RETRY_SCHEDULED_LINE}\n\
         \n\
         Stop hook failed: gate-check\n"
    )
}

#[test]
fn test_claude_gate_failure_blocks_and_retry_after_fix_starts_skipped_stage() {
    let fx = Fixture::new();
    let config = fx.gate_config("echo gate-check-failed >&2");

    // 初回の停止: 検査が失敗 → Block（先頭に要約）。stage 5 の副作用は起動しない
    let (stdout, _stderr, code) = fx.run("claude", &config, &claude_stop("session-a", false), &[]);
    assert_eq!(code, 0, "{stdout}");
    let output = parse(&stdout);
    assert_eq!(output["decision"], "block", "{stdout}");
    assert_eq!(
        output["reason"].as_str().unwrap(),
        format!("{}gate-check-failed", expected_block_head())
    );
    assert_eq!(fx.checks(), 1);
    fx.assert_effects_settled(0);

    // 予定の記録は隔離した HOME の下に置かれ、セッション ID やコマンドを含まない
    let records = fx.retry_records();
    assert_eq!(records.len(), 1, "再試行の予定が 1 件記録される");
    let record = parse(&records[0]);
    assert_eq!(record["version"], 1);
    assert_eq!(record["failed_stage"], 1);
    assert!(!records[0].contains("session-a"), "{}", records[0]);
    assert!(!records[0].contains("gate-check"), "{}", records[0]);

    // 直した後の継続中の停止: 検査をやり直して通れば副作用を起動し、停止を許す（通知なし）
    fx.fix();
    let (stdout, _stderr, code) = fx.run("claude", &config, &claude_stop("session-a", true), &[]);
    assert_eq!(code, 0);
    assert_eq!(parse(&stdout), serde_json::json!({}), "{stdout}");
    assert_eq!(fx.checks(), 2, "検査をやり直す");
    assert!(fx.wait_for_effects(1), "実行しなかった stage を起動する");
    assert!(fx.retry_records().is_empty(), "予定は消費される");

    // 再試行は 1 回だけ: 次の継続中の停止では何も実行しない
    let (stdout, _stderr, code) = fx.run("claude", &config, &claude_stop("session-a", true), &[]);
    assert_eq!(code, 0);
    assert_eq!(parse(&stdout), serde_json::json!({}), "{stdout}");
    assert_eq!(fx.checks(), 2);
    fx.assert_effects_settled(1);
}

#[test]
fn test_removing_all_stop_hooks_discards_the_pending_retry() {
    for continuing in [true, false] {
        let fx = Fixture::new();
        let config = fx.gate_config("echo failed");
        let empty = fx.write_config("empty.toml", "");
        let stop = |path: &Path, active| {
            let (stdout, stderr, code) =
                fx.run("claude", path, &claude_stop("removed", active), &[]);
            assert_eq!(code, 0, "{stderr}");
            parse(&stdout)
        };
        assert_eq!(stop(&config, false)["decision"], "block");
        assert_eq!(fx.retry_records().len(), 1);

        // 継続中の停止では設定変更を知らせ、別ターンの初回停止では黙って破棄する。
        let answer = stop(&empty, continuing);
        if continuing {
            assert_eq!(
                answer,
                serde_json::json!({
                    "systemMessage": "claw-hooks: the stop hook configuration changed after the failed stop, so the scheduled retry was skipped. Later stages were not run."
                })
            );
        } else {
            assert_eq!(answer, serde_json::json!({}));
        }
        assert!(fx.retry_records().is_empty());
        // 設定を戻しても、前の予定で検査や後続の処理を起動しない。
        fx.fix();
        assert_eq!(stop(&config, true), serde_json::json!({}));
        assert_eq!(fx.checks(), 1);
        fx.assert_effects_settled(0);
    }
}

#[test]
fn test_stop_active_env_only_checks_presence() {
    let fx = Fixture::new();
    let config = fx.gate_config("echo failed");
    // Unix の環境変数は UTF-8 とは限らない。親プロセスの環境は書き換えない。
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(r#"export CLAW_HOOKS_STOP_ACTIVE="$(printf '\377')"; exec "$1" hook --config "$2""#)
        .arg("parent")
        .arg(env!("CARGO_BIN_EXE_claw-hooks"))
        .arg(config);
    let (stdout, stderr, code) = fx.execute(command, &claude_stop("active", false), &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(parse(&stdout), serde_json::json!({}));
    assert_eq!(fx.checks(), 0);
}

#[test]
fn test_claude_retry_failure_returns_system_message_without_block() {
    let fx = Fixture::new();
    let config = fx.gate_config("echo gate-check-failed >&2");

    let (stdout, _stderr, _code) = fx.run("claude", &config, &claude_stop("session-b", false), &[]);
    assert_eq!(parse(&stdout)["decision"], "block", "{stdout}");

    // 直さないまま継続中の停止: 検査が再び失敗 → 副作用は起動せず、Block もせず、
    // ユーザー向けの systemMessage で知らせる（作業を続けさせるフィールドは付けない）
    let (stdout, _stderr, code) = fx.run("claude", &config, &claude_stop("session-b", true), &[]);
    assert_eq!(code, 0);
    assert_eq!(
        parse(&stdout),
        serde_json::json!({
            "systemMessage": "claw-hooks: stop hook retry failed at stage 1 [gate-check]. \
                              Not run: stage 5 [side-effect]. No further retry is scheduled."
        }),
        "{stdout}"
    );
    assert_eq!(fx.checks(), 2, "検査をやり直す");
    fx.assert_effects_settled(0);

    // 再試行は 1 回だけ: 次の継続中の停止では何も実行せず、通知もしない
    let (stdout, _stderr, _code) = fx.run("claude", &config, &claude_stop("session-b", true), &[]);
    assert_eq!(parse(&stdout), serde_json::json!({}), "{stdout}");
    assert_eq!(fx.checks(), 2);
}

#[test]
fn test_claude_long_failure_output_keeps_summary_after_truncation() {
    // 長い失敗出力でも、adapter で既定の 1000 文字に切り詰めた後に先頭の要約が残る
    let fx = Fixture::new();
    let config = fx.gate_config("yes x | head -n 2500 >&2");

    let (stdout, _stderr, code) = fx.run("claude", &config, &claude_stop("session-c", false), &[]);
    assert_eq!(code, 0);
    let output = parse(&stdout);
    assert_eq!(output["decision"], "block", "{stdout}");
    let reason = output["reason"].as_str().unwrap();
    assert!(
        reason.chars().count() <= 1000,
        "既定の上限で切り詰められる: {} chars",
        reason.chars().count()
    );
    assert!(reason.ends_with("... (truncated)"), "{reason}");
    assert!(reason.starts_with(&expected_block_head()), "{reason}");
    fx.assert_effects_settled(0);
}

#[test]
fn test_stop_active_env_skips_all_stop_hooks() {
    // claw-hooks の Stop フックが起動したプロセスの中の停止（CLAW_HOOKS_STOP_ACTIVE=1）は、
    // 失敗する検査があっても何も実行しない（クロスプロセスのループ防止。再試行より優先）
    let fx = Fixture::new();
    let config = fx.gate_config("echo gate-check-failed >&2");

    let (stdout, _stderr, code) = fx.run(
        "claude",
        &config,
        &claude_stop("session-d", false),
        &[("CLAW_HOOKS_STOP_ACTIVE", "1")],
    );
    assert_eq!(code, 0);
    assert_eq!(parse(&stdout), serde_json::json!({}), "{stdout}");
    assert_eq!(fx.checks(), 0);
    fx.assert_effects_settled(0);
}

#[test]
fn test_codex_retry_failure_returns_system_message_without_block() {
    let fx = Fixture::new();
    let config = fx.gate_config("echo gate-check-failed >&2");

    let (stdout, _stderr, code) = fx.run("codex", &config, &codex_stop("codex-1", false), &[]);
    assert_eq!(code, 0);
    let output = parse(&stdout);
    assert_eq!(output["decision"], "block", "{stdout}");
    assert!(
        output["reason"]
            .as_str()
            .unwrap()
            .starts_with(&expected_block_head()),
        "{stdout}"
    );

    let (stdout, _stderr, code) = fx.run("codex", &config, &codex_stop("codex-1", true), &[]);
    assert_eq!(code, 0);
    assert_eq!(
        parse(&stdout),
        serde_json::json!({
            "systemMessage": "claw-hooks: stop hook retry failed at stage 1 [gate-check]. \
                              Not run: stage 5 [side-effect]. No further retry is scheduled."
        }),
        "{stdout}"
    );
    assert_eq!(fx.checks(), 2);
    fx.assert_effects_settled(0);
}

#[test]
fn test_cursor_interrupted_stop_does_not_request_a_followup() {
    let fx = Fixture::new();
    let config = fx.gate_config("echo failed");
    for status in ["aborted", "error"] {
        let input = serde_json::json!({
            "hook_event_name": "stop",
            "conversation_id": "interrupted",
            "status": status,
            "loop_count": 0,
        });
        let (stdout, stderr, code) = fx.run("cursor", &config, &input.to_string(), &[]);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(parse(&stdout), serde_json::json!({}), "{status}");
        assert_eq!(fx.checks(), 0);
        assert!(fx.retry_records().is_empty());
    }

    // status を送らない版でも、通常の停止では検査を続ける。
    let (stdout, _, _) = fx.run("cursor", &config, r#"{"hook_event_name":"stop"}"#, &[]);
    assert!(parse(&stdout)["followup_message"].is_string());
    assert_eq!(fx.checks(), 1);
}

#[test]
fn test_cursor_interruption_discards_only_its_own_pending_retry() {
    for status in ["aborted", "error"] {
        let fx = Fixture::new();
        let config = fx.gate_config("echo failed");
        let stop = |input: &str| {
            let (stdout, stderr, code) = fx.run("cursor", &config, input, &[]);
            assert_eq!(code, 0, "{stderr}");
            parse(&stdout)
        };
        for id in ["interrupted", "other"] {
            assert!(stop(&cursor_stop(id, 0))["followup_message"].is_string());
        }
        assert_eq!(fx.retry_records().len(), 2);
        fx.fix();

        // 検査が通るようになっても、中断した会話の後続ステージを開始しない。
        let mut input = parse(&cursor_stop("interrupted", 1));
        input["status"] = status.into();
        assert_eq!(stop(&input.to_string()), serde_json::json!({}));
        assert_eq!(fx.checks(), 2, "{status}");
        assert_eq!(fx.retry_records().len(), 1);
        assert_eq!(stop(&cursor_stop("interrupted", 1)), serde_json::json!({}));
        assert_eq!(fx.checks(), 2);
        assert_eq!(stop(&cursor_stop("other", 1)), serde_json::json!({}));
        assert_eq!(fx.checks(), 3);
        assert!(fx.wait_for_effects(1));
        fx.assert_effects_settled(1);
    }
}

#[test]
fn test_cursor_retries_once_at_loop_count_one() {
    // Cursor: loop_count = 1 + 予定あり → 再試行、loop_count = 2 → 何も実行しない
    let fx = Fixture::new();
    let config = fx.gate_config("echo gate-check-failed >&2");

    let (stdout, _stderr, code) = fx.run("cursor", &config, &cursor_stop("conv-1", 0), &[]);
    assert_eq!(code, 0);
    let output = parse(&stdout);
    assert!(
        output["followup_message"]
            .as_str()
            .unwrap()
            .starts_with(&expected_block_head()),
        "{stdout}"
    );
    fx.assert_effects_settled(0);

    fx.fix();
    let (stdout, _stderr, code) = fx.run("cursor", &config, &cursor_stop("conv-1", 1), &[]);
    assert_eq!(code, 0);
    assert_eq!(parse(&stdout), serde_json::json!({}), "{stdout}");
    assert_eq!(fx.checks(), 2, "検査をやり直す");
    assert!(fx.wait_for_effects(1), "実行しなかった stage を起動する");

    let (stdout, _stderr, code) = fx.run("cursor", &config, &cursor_stop("conv-1", 2), &[]);
    assert_eq!(code, 0);
    assert_eq!(parse(&stdout), serde_json::json!({}), "{stdout}");
    assert_eq!(fx.checks(), 2);
    fx.assert_effects_settled(1);
}

#[test]
fn test_windsurf_gate_failure_does_not_start_later_stage() {
    // Windsurf は Stop の Block がエージェントへ届かない（事後フック）ので再試行を予定しないが、
    // 後続の stage を止める動作は同じく効く
    let fx = Fixture::new();
    let config = fx.gate_config("echo gate-check-failed >&2");

    let input = r#"{"agent_action_name":"post_cascade_response","tool_info":{"response":"Done."}}"#;
    let (stdout, _stderr, code) = fx.run("windsurf", &config, input, &[]);
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), "{}", "Windsurf の Stop はベストエフォート");
    assert_eq!(fx.checks(), 1);
    fx.assert_effects_settled(0);
    assert!(fx.retry_records().is_empty(), "再試行を予定しない");
}

#[test]
fn test_condition_on_marker_under_worktree_git_file_holds_as_absent() {
    // git worktree の中では `.git` が `gitdir: …` の 1 行のファイルになる。`.git/` の下の印を
    // 条件に書いたゲートのフックが、条件を評価できないとして失敗せず、印が無いものとして動く
    let fx = Fixture::new();
    std::fs::write(fx.path(".git"), "gitdir: /repo/.git/worktrees/wt\n").unwrap();
    let unless_marked = fx.command(
        "unless-marked",
        &format!("echo run >> {}", fx.path("unless-marked.log").display()),
    );
    let when_marked = fx.command(
        "when-marked",
        &format!("echo run >> {}", fx.path("when-marked.log").display()),
    );
    let later = fx.command(
        "later-stage",
        &format!("echo run >> {}", fx.path("later-stage.log").display()),
    );
    // condition を付けたフックは既定で report = true（ゲートのフック）になる。stage 1 が
    // 失敗すれば、stage 5 の待つフックは動かない
    let config = fx.write_config(
        "worktree.toml",
        &format!(
            "[[stop_hooks]]\ncommands = [{unless_marked}]\nstage = 1\n\
             condition = {{ file_not_exists = \".git/skip-format\" }}\n\n\
             [[stop_hooks]]\ncommands = [{when_marked}]\nstage = 1\n\
             condition = {{ file_exists = \".git/skip-format\" }}\n\n\
             [[stop_hooks]]\ncommands = [{later}]\nstage = 5\nreport = true\n"
        ),
    );

    let (stdout, stderr, code) = fx.run("claude", &config, &claude_stop("session-wt", false), &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(parse(&stdout), serde_json::json!({}), "{stdout}");
    assert_eq!(
        count_lines(&fx.path("unless-marked.log")),
        1,
        "印が無いので動く"
    );
    assert_eq!(
        count_lines(&fx.path("when-marked.log")),
        0,
        "印が無いので動かない"
    );
    assert_eq!(
        count_lines(&fx.path("later-stage.log")),
        1,
        "stage 1 を失敗にしないので、後続の stage も動く"
    );
}

// === Claude Code のチームメイト（split-pane の別プロセス）の Stop ===

/// Claude Code が split-pane のチームメイトを起動するときの argv（値を別の引数で渡す形）。
#[cfg(any(target_os = "macos", target_os = "linux"))]
const TEAMMATE_ARGS: &[&str] = &[
    "--agent-id",
    "docs@session-test",
    "--agent-name",
    "docs",
    "--team-name",
    "session-test",
    "--agent-color",
    "blue",
];

/// 値を `=` でつなぐ形と、別の引数で渡す形が混ざった argv。
#[cfg(any(target_os = "macos", target_os = "linux"))]
const TEAMMATE_ARGS_INLINE: &[&str] = &[
    "--agent-id=docs@session-test",
    "--agent-name",
    "docs",
    "--team-name=session-test",
];

/// チームメイトの Stop の入力。`--agent-type` 付きで起動したチームメイトは `agent_type` だけを
/// 持ち、`agent_id` は持たない（`--agent` で起動したメインセッションと同じ形）。
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn claude_teammate_stop() -> String {
    serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": "teammate-session",
        "stop_hook_active": false,
        "agent_type": "general-purpose",
        "last_assistant_message": "Done.",
    })
    .to_string()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn test_claude_stop_under_teammate_process_runs_only_delegated_hooks() {
    // 祖先のプロセスの argv にチームメイトの識別子がそろっていれば、入力に agent_id が
    // 無くても委譲セッションとして扱い、既定（primary）のフックを動かさない
    let fx = Fixture::new();
    let config = fx.scope_config();
    for parent_args in [TEAMMATE_ARGS, TEAMMATE_ARGS_INLINE] {
        let (stdout, stderr, code) = fx.run_under_parent(
            "claude",
            &config,
            &claude_teammate_stop(),
            parent_args,
            &[("CLAW_HOOKS_TEAMMATE_PROBE", "auto")],
        );
        assert_eq!(
            (code, stdout.trim()),
            (0, "{}"),
            "{parent_args:?}: {stderr}"
        );
    }
    assert_eq!(fx.primary_runs(), 0, "primary のフックは動かない");
    assert_eq!(fx.delegated_runs(), 2, "delegated のフックは毎回動く");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn test_teammate_probe_off_keeps_input_based_session_kind() {
    // `CLAW_HOOKS_TEAMMATE_PROBE=off` は祖先の走査だけを止める。同じ親の下でも入力だけで
    // 判定し、入力に agent_id と agent_type がそろえば従来どおり委譲セッションになる
    let fx = Fixture::new();
    let config = fx.scope_config();
    let off = [("CLAW_HOOKS_TEAMMATE_PROBE", "off")];

    let (stdout, stderr, code) = fx.run_under_parent(
        "claude",
        &config,
        &claude_teammate_stop(),
        TEAMMATE_ARGS,
        &off,
    );
    assert_eq!((code, stdout.trim()), (0, "{}"), "{stderr}");
    assert_eq!((fx.primary_runs(), fx.delegated_runs()), (1, 0));

    let subagent_stop = serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": "subagent-session",
        "stop_hook_active": false,
        "agent_id": "agent-1",
        "agent_type": "Explore",
    })
    .to_string();
    let (stdout, stderr, code) =
        fx.run_under_parent("claude", &config, &subagent_stop, TEAMMATE_ARGS, &off);
    assert_eq!((code, stdout.trim()), (0, "{}"), "{stderr}");
    assert_eq!((fx.primary_runs(), fx.delegated_runs()), (1, 1));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn test_teammate_probe_does_not_change_other_agents() {
    // 祖先の走査は Claude Code の Stop だけに使う。Codex CLI の Stop は同じ親の下でも
    // メインセッションとして扱う
    let fx = Fixture::new();
    let config = fx.scope_config();
    let (stdout, stderr, code) = fx.run_under_parent(
        "codex",
        &config,
        &codex_stop("codex-session", false),
        TEAMMATE_ARGS,
        &[("CLAW_HOOKS_TEAMMATE_PROBE", "auto")],
    );
    assert_eq!((code, stdout.trim()), (0, "{}"), "{stderr}");
    assert_eq!((fx.primary_runs(), fx.delegated_runs()), (1, 0));
}
