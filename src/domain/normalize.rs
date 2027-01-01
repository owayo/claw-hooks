//! AI向け出力正規化ユーティリティ。
//!
//! lint/typecheck出力をトークン効率のために最適化し、
//! エラー情報は維持する。

use std::collections::HashSet;

/// デフォルトの出力最大長（文字数）。
pub const DEFAULT_OUTPUT_MAX_LENGTH: usize = 1000;

/// 複数のツールの出力を分け合うとき、1 つの出力に最低限割り当てる文字数。
/// lint の指摘 1 件（見出し・位置・ソースの抜粋）がおおむね読める長さ。
const MIN_SHARED_OUTPUT_LENGTH: usize = 200;

/// テキストを指定された最大長（文字数）に切り詰める。
/// サフィックスが収まる場合のみ省略メッセージ (`\n... (truncated)`) を末尾に付加する。
/// `max_length` が 0 の場合は無制限（切り詰めなし）。
pub fn truncate_output(output: &str, max_length: usize) -> String {
    // バイト長 ≤ max_length なら文字数も必ず ≤ max_length（各文字は1バイト以上）
    if max_length == 0 || output.len() <= max_length {
        return output.to_string();
    }
    // バイト長 > max_length の場合のみ、正確な文字数を算出する
    let char_count = output.chars().count();
    if char_count <= max_length {
        return output.to_string();
    }

    let suffix = "\n... (truncated)";
    let suffix_chars = suffix.chars().count();
    // max_length がサフィックス長以下の場合はサフィックスなしで切り詰める
    if max_length <= suffix_chars {
        let truncated: String = output.chars().take(max_length).collect();
        return truncated;
    }
    let keep = max_length - suffix_chars;
    let truncated: String = output.chars().take(keep).collect();

    format!("{}{}", truncated, suffix)
}

/// 複数のツールの出力を正規化してつなぎ、`budget` 文字に収める（`None` は無制限）。
///
/// つないだ全体を先頭から切り詰めると、先に並んだツールの長い出力（formatter の差分、
/// 解析結果の JSON 等）が上限を使い切り、後ろのツールの指摘が 1 文字も届かない。
/// 収まらないときは出力ごとに切り詰める。短い出力はそのまま残し、残りを長い出力で等分する。
///
/// 出力が多く、等分すると 1 つあたりが短くなりすぎるときは、先頭から読める数だけを残し、
/// 省いた数を末尾に書く。
pub fn join_tool_outputs(outputs: &[String], separator: &str, budget: Option<usize>) -> String {
    // 残りが無ければ、全文を連結・正規化する必要もない。
    if budget == Some(0) {
        return String::new();
    }
    let joined = normalize_lint_output(&outputs.join(separator));
    let Some(budget) = budget else {
        return joined;
    };
    if joined.chars().count() <= budget {
        return joined;
    }

    let mut outputs: Vec<String> = outputs
        .iter()
        .map(|output| normalize_lint_output(output))
        .collect();
    let mut lengths: Vec<usize> = outputs.iter().map(|o| o.chars().count()).collect();
    let separator_length = separator.chars().count();
    let total = outputs.len();
    // 末尾を 1 件外すたびに先頭から合計し直すと、ファイル数の二乗に比例する。
    // 最低限の文字数から外した分だけを引き、省略件数の桁数も実際の表示に合わせる。
    let mut minimum = lengths
        .iter()
        .map(|&n| n.min(MIN_SHARED_OUTPUT_LENGTH))
        .sum::<usize>()
        + separator_length * (total - 1);
    let mut shown = total;
    let mut note = None;
    if minimum > budget {
        loop {
            shown -= 1;
            if shown == 0 {
                // 先頭 1 件と省略表示すら入らなければ、全体の先頭だけを残す。
                return truncate_output(&joined, budget);
            }
            minimum -= lengths[shown].min(MIN_SHARED_OUTPUT_LENGTH) + separator_length;
            if minimum <= budget {
                let text = format!("... (and {} more outputs omitted)", total - shown);
                if minimum + separator_length + text.chars().count() <= budget {
                    note = Some(text);
                    break;
                }
            }
        }
    }
    outputs.truncate(shown);
    lengths.truncate(shown);

    let mut remaining = budget - separator_length * (shown - 1);
    if let Some(text) = &note {
        remaining -= separator_length + text.chars().count();
    }
    // 短い出力から順に割り当て、使い切らなかった分を後の（より長い）出力へ回す。
    let mut order: Vec<usize> = (0..shown).collect();
    order.sort_by_key(|&index| lengths[index]);
    for (position, &index) in order.iter().enumerate() {
        let share = lengths[index].min(remaining / (shown - position));
        remaining -= share;
        if share < lengths[index] {
            outputs[index] = truncate_output(&outputs[index], share);
        }
    }
    if let Some(text) = note {
        outputs.push(text);
    }
    outputs.join(separator)
}

/// テキストからANSIエスケープコード（色、スタイル、カーソル制御、OSCハイパーリンク等）を除去する。
pub fn strip_ansi_codes(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some(']') => {
                    chars.next(); // ']' を消費
                    // OSCシーケンス: ESC ] ... (BEL または ESC \ で終端)
                    // 例: ハイパーリンク \x1b]8;;URL\x1b\\TEXT\x1b]8;;\x1b\\
                    //
                    // 走査は `peek` で行い、終端と判定したものだけを消費する。
                    // `next()` で先に取ってしまうと、ST 以外の ESC（次のシーケンスの開始）
                    // まで消費してしまい、続く `[31m` が CSI として認識されずに
                    // 本文へリテラル混入する。混入した終端バイトは差分行・ソース行・枠線の
                    // 判定を全て外し、その行以降の正規化を無効化する。
                    while let Some(&c) = chars.peek() {
                        if c == '\x07' {
                            chars.next();
                            break;
                        }
                        if c == '\x1b' {
                            // ST (ESC \) のときだけ 2 文字消費して OSC を閉じる。
                            // それ以外の ESC は消費せず外側ループへ返し、新しい
                            // エスケープシーケンスとして解釈させる。
                            let mut lookahead = chars.clone();
                            lookahead.next();
                            if lookahead.peek() == Some(&'\\') {
                                chars.next();
                                chars.next();
                            }
                            break;
                        }
                        // 実端末と同様、BEL 以外の C0 制御文字でも OSC を打ち切る。
                        // 打ち切らないと、終端の無い OSC（途中で切れたハイパーリンク等）が
                        // 残りの出力を丸ごと飲み込み、後続の診断が全てエージェントに
                        // 届かなくなる（lint 通過と誤認される）。
                        if (c as u32) < 0x20 {
                            break;
                        }
                        chars.next();
                    }
                }
                _ => {
                    // CSI は ESC [ に続くパラメーターを先に消費する。途中で切れたときは
                    // 改行・次の ESC・日本語を巻き込まず、外側のループで処理する。
                    let final_start = if chars.next_if_eq(&'[').is_some() {
                        while chars.next_if(|c| ('\x30'..='\x3f').contains(c)).is_some() {}
                        '\x40'
                    } else {
                        '\x30'
                    };
                    // ECMA-48 の中間バイトと終端バイト。CSI 以外の ESC ( B や ESC 7 も扱う。
                    while chars.next_if(|c| ('\x20'..='\x2f').contains(c)).is_some() {}
                    chars.next_if(|c| (final_start..='\x7e').contains(c));
                }
            }
        } else if c == '\x0e' || c == '\x0f' {
            // SO (0x0E) / SI (0x0F) は ESC を伴わない生の C0 制御文字として現れる
            // （TERM によっては terminfo の sgr0 が `\E[m\017` になる）。
            // ANSI エスケープではないため上の分岐に掛からず、そのまま本文に残って
            // 行頭を汚し、ESC ( B と同様に後続の正規化を無効化する。表示上も
            // 意味を持たないため除去する。
        } else {
            result.push(c);
        }
    }
    result
}

/// lint/typecheck出力をAI向けに正規化する。
/// トークン効率を最適化しつつ、エラー情報は維持する:
/// - ANSIエスケープコード（色、スタイル）を除去
/// - キャリッジリターン（`\r`）で同一行を上書きする進捗表示を、端末で実際に
///   見える「最後の状態」だけに圧縮（Godot のヘッドレス import やダウンロード系
///   ツールが進捗バーを `\r` で繰り返し上書きするケースを集約）
/// - 共通の絶対パスプレフィックスを除去（例: `/home/user/GitHub/project/`）
/// - 通常の診断行は先頭・末尾の空白を除去し、連続する空白を1つに圧縮
///   （行番号付きのソース抜粋・差分行のコード本体と、unified diff の全コード行は保持）
/// - biome の重複行番号 `X X │ text` (X 同一) を `X │ text` に圧縮
///   - unchanged context line では old/new が同一整数になるため redundant
///   - old != new のときは情報として保持する
/// - 連続する装飾文字（`.`, `=`, `-`, `─`, `━`, `^`, `·`, `→`）を1文字に圧縮
///   - `^` は ruff / clippy / rust 等の lint 出力で範囲を示すマーカーとして使われる
///   - `·` (U+00B7) は biome 等が空白を視覚化するため diff 行に多用する
///   - `→` (U+2192) は biome 等がタブを視覚化するため diff 行に多用する
/// - 連続する空行を1行に圧縮
/// - 診断ブロックの枠線・キャレットのみの行（`|` / `│` / `^` と空白だけ）を除去
///   - ruff の `|` / `| ^`、biome の `│`、rustc の `   |` 等が該当
///   - 列位置は直前の `file:line:col` ヘッダに残るためエラー情報は失われない
///   - 英数字を含む行（見出し・ソース行・ラベル付きキャレット）は保持する
/// - 進捗系の単語（`Compiling` 等）で始まる行が4行以上連続する場合、4行目以降を集約
///   （診断行 `error:` / `warning:` 等は固有情報があるため対象外）
/// - lint ルールセットの非互換設定警告（ruff の `... are incompatible. Ignoring ...`）を除去
///   - 編集ごとに毎回同じ内容が出るコード非依存のノイズ
///   - コード診断の `warning:`（`warning: unused variable` 等）は保持する
/// - 逐語一致で繰り返される説明行（biome の `i ...`、ruff の `help: ...`、
///   rustc/clippy の `= help:` / `= note:` 等）の2回目以降を除去
///   - 同一ルールの違反が複数あると出現ごとに同じ説明文が繰り返されるため
/// - 同一診断内で逐語一致するソースコンテキスト行（`3 │ code` / `> 3 | code`）の
///   2回目以降を除去
///   - biome は 1 件の診断の中で「`!` メッセージ」「`i` 補足」「`i Safe fix:`」の
///     ブロックごとに同じソース抜粋を丸ごと再掲する
///   - ruff は修正差分ブロックでコンテキスト行を再掲する
///   - `- old` / `+ new` の差分行は修正内容そのものなので対象外
/// - 診断が併記されているときにだけ冗長になる集計行・締めの行を除去
///   （biome の `Checked N file in Xms. No fixes applied.` / `check ━` /
///   `× Some errors were emitted ...`、ruff の `N file would be reformatted`）
///   - 拡張子フックが付ける `[tool] ` ラベルは判定前に剥がす
///   - 書き換えを示す `N file reformatted` / `Fixed N file.` は対象外
///   - 出力がその行だけの場合は「問題なし」の唯一の手掛かりなので残す
pub fn normalize_lint_output(output: &str) -> String {
    let stripped = strip_ansi_codes(output);
    normalize_lines(&strip_common_path_prefix(&stripped))
}

/// ツール名を付ける前に、制御文字や後で消える集計行を取り除く。
/// パスは全ツールに共通する部分だけを短くするため、連結まで元の長さを保つ。
pub(crate) fn normalize_command_body(output: &str) -> String {
    normalize_lines(&strip_ansi_codes(output))
}

fn normalize_lines(stripped: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_blank = false;
    let mut in_unified_diff = false;

    for line in stripped.lines() {
        // キャリッジリターンで上書きされた進捗表示は、端末で最後に見える状態
        // （最後の `\r` 以降の非空セグメント）だけを残す。途中経過と制御文字を捨てる。
        let line = collapse_carriage_return(line);
        // rustfmt は `Diff in ...`、一般的な unified diff は `@@ ...` の後に
        // 先頭 1 文字をマーカーとする文脈行を出す。文脈行の空白もコードそのもの。
        if is_unified_diff_context_line(line, &mut in_unified_diff) {
            // 空行のマーカー（` `）も残す。通常の空行へ変換すると、後段の空行圧縮で
            // 連続する文脈行が消え、複数行文字列の値や差分の行数を書き換えてしまう。
            lines.push(line.to_string());
            prev_blank = false;
            continue;
        }
        let trimmed = line.trim();

        if trimmed.is_empty() {
            if !prev_blank && !lines.is_empty() {
                lines.push(String::new());
            }
            prev_blank = true;
            continue;
        }
        prev_blank = false;
        // 診断のソース抜粋と unified diff では空白もコードの一部。
        // 全体を trim/圧縮するとインデントや文字列リテラルを別のコードに変えてしまう。
        let line = line.trim_start();
        if is_unified_diff_content_line(line) {
            lines.push(line.to_string());
            continue;
        }
        let line = if source_line_body_offset(line).is_some() {
            line
        } else {
            line.trim_end()
        };
        let collapsed = collapse_whitespace_outside_source_body(line);
        let collapsed = collapse_duplicate_diff_context_line_number(&collapsed);
        let collapsed = collapse_repeated_chars_outside_source_body(&collapsed);
        let collapsed = collapse_space_separated_decorative(&collapsed);
        // 診断の枠線・キャレットのみで構成された行（診断テキストを含まない）は
        // トークン節約のため丸ごと除去する。指し示す列位置は直前の
        // `file:line:col` ヘッダに数値で残るため、エラー情報は失われない。
        if is_diagnostic_frame_line(&collapsed) {
            continue;
        }
        // lint ルールセットの非互換設定警告（ruff の `... are incompatible. Ignoring ...`）は
        // 編集ごとに毎回同じ内容が出るコード非依存のノイズなので除去する。
        if is_lint_ruleset_incompatibility_warning(&collapsed) {
            continue;
        }
        lines.push(collapsed);
    }

    // 末尾の空行を除去
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }

    let lines = dedup_repeated_explanation_lines(lines);
    let lines = dedup_repeated_source_context_lines(lines);
    let lines = drop_duplicate_excerpt_blocks_across_diagnostics(lines);
    let lines = drop_redundant_tool_summary_lines(lines);
    let lines = collapse_repeated_prefix_lines(lines);

    lines.join("\n")
}

/// formatter の追加・削除行を判定する。位置マーカー（`-->`）は対象外。
fn is_unified_diff_content_line(line: &str) -> bool {
    let line = strip_tool_label_prefix(line);
    line.starts_with('+')
        || (line.starts_with('-') && !line.trim_start_matches('-').starts_with('>'))
}

/// 差分ヘッダーの後では、空白で始まる文脈行もソースとして扱う。
/// 正規化とパス短縮で同じ判定を使い、片方だけがコードを書き換えるのを防ぐ。
fn is_unified_diff_context_line(line: &str, in_unified_diff: &mut bool) -> bool {
    let without_label = strip_tool_label_prefix(line);
    if without_label.starts_with("Diff in ") || without_label.starts_with("@@ ") {
        *in_unified_diff = true;
        return false;
    }
    *in_unified_diff = *in_unified_diff && line.starts_with([' ', '+', '-']);
    *in_unified_diff
}

/// パスを含んでいても変更してはならないソース抜粋・差分行か。
fn is_source_output_line(line: &str, in_unified_diff: &mut bool) -> bool {
    is_unified_diff_context_line(line, in_unified_diff)
        || is_unified_diff_content_line(line.trim_start())
        || source_line_body_offset(line.trim_start()).is_some()
}

/// 行番号付きのソース抜粋では、区切りより後の空白をそのまま残す。
fn collapse_whitespace_outside_source_body(line: &str) -> String {
    match source_line_body_offset(line) {
        Some(offset) => {
            let (head, body) = line.split_at(offset);
            format!("{}{}", collapse_whitespace(head), body)
        }
        None => collapse_whitespace(line),
    }
}

/// 診断が併記されているときにだけ冗長になるツールの集計行・締めの行を除去する。
///
/// biome は診断を列挙したうえで、次の 2 種類の「情報量ゼロの締め」を必ず付ける:
///
/// 1. `Checked 1 file in 12ms. No fixes applied.`
///    「何件見て何 ms かかったか」「書き換えなかったか」だけの集計行。下に診断が
///    並んでいる時点で「書き換えていない」ことは自明で、経過ミリ秒はエージェントの
///    行動を変えない。
/// 2. `check ━` ヘッダ + `× Some errors were emitted while running checks.`
///    「エラーがあった」ことの再掲。直前に列挙された診断そのものが証拠なので重複。
///
/// `ruff format --check` も同種の締めを出す:
///
/// 3. `1 file would be reformatted`
///    直前に `Would reformat: <path>` が 1 件ずつ列挙されているため、その件数を
///    数え直しただけの再掲になる。`would be ` を持たない `1 file reformatted`
///    （`--check` なしの書き換えモード）は「実際に書き換えた」唯一のシグナルなので
///    絶対に対象にしない。Stop フックの `ruff format .` がこれを出す。
///
/// ただし、これらが出力の全体である場合（診断が 1 件も無い成功時）は削除しない。
/// 「何も問題が無かった」という唯一の手掛かりを消してしまうためである。その場合の
/// 抑制は呼び出し側の成功時 no-op 判定（`is_noop_success_output`）が担当する。
/// この分担により、コマンド失敗時に唯一の出力だった集計行を失う事故を避けられる。
fn drop_redundant_tool_summary_lines(lines: Vec<String>) -> Vec<String> {
    let has_other_content = lines
        .iter()
        .any(|line| !line.is_empty() && !is_redundant_tool_summary_line(line));
    if !has_other_content {
        return lines;
    }

    let mut result: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if is_redundant_tool_summary_line(&line) {
            continue;
        }
        // 集計行の除去で空行が連続し得るため 1 行に圧縮する。
        if line.is_empty() && result.last().is_some_and(|l| l.is_empty()) {
            continue;
        }
        result.push(line);
    }
    while result.last().is_some_and(|l| l.is_empty()) {
        result.pop();
    }
    result
}

/// 診断が併記されているときに冗長になる集計行・締めの行かどうかを判定する。
pub(crate) fn is_redundant_tool_summary_line(line: &str) -> bool {
    // biome の集計行（`Checked N file(s) in <時間>. No fixes applied.`）。
    // `Fixed N file(s).` は「ファイルが書き換えられた」シグナルなので対象外。
    // （`is_noop_success_line` が入口で `[tool] ` ラベルを剥がす）
    if is_noop_success_line(line) {
        return true;
    }
    // 拡張子フックは各コマンドの出力に `[biome] ` のようなラベルを前置してから
    // 正規化へ渡すため、ラベル付きの行でも同じ判定に載るように剥がしてから比較する。
    let line = strip_tool_label_prefix(line);
    // biome の締めブロック。`check ━` は集計ブロックのヘッダで、ファイルパスを持つ
    // 実診断のヘッダ（`src/a.ts:3:1 lint/... ━` / `src/a.ts format ━`）とは異なる。
    // `━` は collapse_repeated_chars で 1 文字に圧縮済み。
    if line == "check ━" || line == "× Some errors were emitted while running checks." {
        return true;
    }
    // 総件数行（biome の `Found N error(s).`）は意図的に残す。出力は既定 1000 文字で
    // 切り詰められるため、列挙された診断が全件とは限らない。件数はそこで失われる
    // 情報を補う唯一の手掛かりになる（`test_biome_checked_summary_dropped_when_diagnostics_follow`）。
    // `ruff format --check` の締め行（`N file(s) would be reformatted`）。
    // 直前の `Would reformat: <path>` の再掲でしかない。
    is_would_be_reformatted_summary(line)
}

/// `ruff format --check` の締め行（`N file(s) would be reformatted`）かどうかを判定する。
///
/// 行全体の完全一致を要求する。ソース抜粋行（`3 │ 1 file would be reformatted`）や
/// 文中に同じ語を含む行を巻き込まないためである。
///
/// `would be ` の有無で書き換えモードと厳密に区別する。`ruff format`（`--check` なし）が
/// 出す `N file(s) reformatted` は「実際にファイルを書き換えた」唯一のシグナルであり、
/// エージェントが編集内容を読み直す必要があることを示すため、絶対に除去してはならない。
fn is_would_be_reformatted_summary(line: &str) -> bool {
    counted_file_message_tail(line).is_some_and(|tail| tail == "would be reformatted")
}

/// 拡張子フックが付ける `[tool] ` 形式のラベル接頭辞を 1 回だけ取り除く。
///
/// `extension_filter` は各コマンドの出力を `format!("[{}] {}", label, output)` で
/// 包んでから正規化へ渡すため、ラベルは出力の 1 行目に貼り付いた状態で
/// `normalize_lint_output` に届く。ラベルを剥がさずに判定すると、
/// `[biome] Checked 1 file in 14ms. No fixes applied.` が
/// `Checked ` 始まりの既存判定にマッチせず、冗長な集計行の除去が
/// 1 行目に限って無効化されていた（実測でコーパスの約 2%）。
///
/// 判定は手書きのパースで行う。ラベルは実行ファイルのベース名なので
/// 「`[` で始まり、空白と `]` を含まない 1 文字以上が続き、`] ` で閉じる」形だけを
/// 受理する。Markdown リンクや `[1, 2] = ...` のようなソース断片は空白や `]` の
/// 位置が条件に合わないため剥がされない。
fn strip_tool_label_prefix(line: &str) -> &str {
    let Some(rest) = line.strip_prefix('[') else {
        return line;
    };
    let Some(close) = rest.find(']') else {
        return line;
    };
    let label = &rest[..close];
    if label.is_empty() || label.chars().any(char::is_whitespace) {
        return line;
    }
    // `] ` の空白まで含めて剥がす。空白が無ければラベルとみなさない。
    rest[close + 1..].strip_prefix(' ').unwrap_or(line)
}

/// 同一診断の中で逐語一致するソースコンテキスト行の2回目以降を除去する。
///
/// biome は 1 件の診断を複数ブロックに分けて出力し、ブロックごとに同じソース抜粋を
/// 丸ごと再掲する（`! <メッセージ>` → 抜粋、`i <補足>` → 同じ抜粋、
/// `i Safe fix: ...` → 同じ抜粋 + 差分）。ruff も修正差分ブロックで
/// コンテキスト行を再掲する。2回目以降の抜粋は情報量ゼロのままトークンを消費する。
///
/// 重複判定は診断単位にスコープする。別の診断で同じソース行が出るのは
/// 「その診断の位置情報」として意味があるため、全体で一意化してはいけない。
/// 診断の切り替わりは以下のヘッダ行で判定する:
/// - biome: 行末が `━`（`collapse_repeated_chars` で 1 文字に圧縮済み）
///   例: `sample.ts:3:1 lint/style/useConst FIXABLE ━` / `sample.ts format ━`
/// - ruff / rustc / clippy: 行頭が `-> `（`-->` を圧縮済み）
///   例: `-> sample.py:5:9`
///
/// 空行はブロックの区切りでしかなく診断の切り替わりではないため、スコープを維持する。
///
/// 対象は「純粋なコンテキスト行」だけに限定する。`- old` / `+ new` の差分行は
/// 適用すべき修正そのものなので、逐語一致しても除去しない。
fn dedup_repeated_source_context_lines(lines: Vec<String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if is_diagnostic_header_line(&line) {
            seen.clear();
        }
        if is_source_context_line(&line) && !seen.insert(line.clone()) {
            continue;
        }
        // 抜粋の除去でブロックが空になると空行が連続し得るため1行に圧縮する。
        if line.is_empty() && result.last().is_some_and(|l| l.is_empty()) {
            continue;
        }
        result.push(line);
    }
    while result.last().is_some_and(|l| l.is_empty()) {
        result.pop();
    }
    result
}

/// Ruff の修正可能な診断から、見出しとファイル名を取り出す。
/// 末尾の行番号・列番号だけを分離し、ドライブ名や空白を含むパスにも対応する。
fn ruff_fix_header<'a>(title: &'a str, location: &'a str) -> Option<(&'a str, &'a str)> {
    let title = title.strip_prefix("[ruff] ").unwrap_or(title);
    let (rule, message) = title.split_once(": [*] ")?;
    if message.is_empty()
        || !rule.contains('-')
        || !rule.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        return None;
    }
    let (path_line, col) = location.strip_prefix("-> ")?.rsplit_once(':')?;
    let (path, line) = path_line.rsplit_once(':')?;
    if path.is_empty() || line.parse::<u32>().ok()? == 0 || col.parse::<u32>().ok()? == 0 {
        return None;
    }
    Some((title, path))
}

/// 空行で区切られた連続する診断だけをまとめる。ツールの切り替わりや他の出力をまたがない。
fn mark_repeated_ruff_titles(lines: &[String], drop_flags: &mut [bool]) {
    let mut previous = None;
    for (index, (heading, location)) in lines.iter().zip(lines.iter().skip(1)).enumerate() {
        if index > 0 && !lines[index - 1].is_empty() {
            continue;
        }
        let Some((title, file)) = ruff_fix_header(heading, location) else {
            previous = None;
            continue;
        };
        // 位置と修正差分はすべて残す。ラベル付きの行は別コマンドの先頭なので省略しない。
        if let Some((last_title, last_file, last_location)) = previous
            && heading == last_title
            && file == last_file
            && location != last_location
        {
            drop_flags[index] = true;
        }
        previous = Some((title, file, location));
    }
}

/// 直前の診断と逐語一致するソース抜粋ブロックと Ruff の重複見出しを除去する。
///
/// ruff / biome は、同じ箇所を指す診断が連続すると診断ごとに同一のソース抜粋を
/// 丸ごと再掲する。例えば 1 つの関数定義に対する `ANN201` / `D103` / `ANN001` や、
/// 1 つの `let` 文に対する `useConst` / `noUnusedVariables` がこれにあたる。
///
/// 抜粋が指す位置は各診断のヘッダ行（`-> file:line:col` /
/// `file:line:col <rule> ━`）に数値で残るため、直前の診断と逐語一致する抜粋は
/// 情報を持たない。[`dedup_repeated_source_context_lines`] は 1 件の診断の内側しか
/// 見ないため、診断をまたいだこの再掲は取り除けない。
///
/// 実測では正規化後の ruff 出力の約 13%、biome 出力の約 7% がこの重複だった。
/// 出力は既定 1000 文字で切り詰められるので、除去した分だけ後続の診断が
/// 切り捨てられずにエージェントへ届くようになる。
///
/// 比較対象は「直前の診断が持っていた抜粋」に限定する（その抜粋を除去したかどうかに
/// 関わらず元の値と比較する）。これにより同一抜粋が3件以上連続する場合も2件目以降を
/// すべて除去でき、かつ離れた診断は自分の抜粋を保持する。
///
/// 除去は抜粋全体の一致に限らず、**先頭から連続して直前の抜粋に含まれる行**まで
/// 広げる。lint は指摘行の前後数行を抜粋するため、同じファイルの近い行に対する
/// 診断が続くと抜粋のウィンドウがずれながら重なる（`6,7,8,9` の次が `7,8,9,10,11`）。
/// 完全一致だけを見ると、この部分的な重なりが丸ごと素通りしていた。
/// 重なった行は直前の診断のブロックに残るため、出力全体としては失われない。
///
/// 対象は純粋なコンテキスト行の並びだけで、`- old` / `+ new` の差分行は
/// [`is_source_context_line`] が除外するため抜粋ブロックに含まれない。
/// 適用すべき修正内容が失われることはない。
fn drop_duplicate_excerpt_blocks_across_diagnostics(lines: Vec<String>) -> Vec<String> {
    let mut drop_flags = vec![false; lines.len()];
    mark_repeated_ruff_titles(&lines, &mut drop_flags);
    // 直前の診断が持っていた抜粋ブロック（除去の有無に関わらず元の値を保持する）。
    let mut previous_excerpt: Option<&[String]> = None;
    let mut index = 0usize;

    while index < lines.len() {
        if !is_diagnostic_header_line(&lines[index]) {
            index += 1;
            continue;
        }

        // ヘッダ以降、次の診断が始まる前に現れる最初のコンテキスト行を探す。
        let mut scan = index + 1;
        let mut block_start = None;
        while scan < lines.len() && !is_diagnostic_header_line(&lines[scan]) {
            if is_source_context_line(&lines[scan]) {
                block_start = Some(scan);
                break;
            }
            scan += 1;
        }

        let Some(block_start) = block_start else {
            // 抜粋を持たない診断。連鎖はここで途切れる。
            previous_excerpt = None;
            index = scan;
            continue;
        };

        // 連続するコンテキスト行の並びを抜粋ブロックとして切り出す。
        let mut block_end = block_start;
        while block_end < lines.len() && is_source_context_line(&lines[block_end]) {
            block_end += 1;
        }

        let block = &lines[block_start..block_end];
        if let Some(previous) = previous_excerpt {
            // 直前の診断が既に見せた行を、抜粋の先頭から連続する範囲に限って落とす。
            // 抜粋が丸ごと一致する場合は全行がこの範囲に入るため、完全一致の除去も
            // ここに含まれる。
            let previous_lines: HashSet<&str> = previous.iter().map(String::as_str).collect();
            let mut drop_end = block_start;
            while drop_end < block_end && previous_lines.contains(lines[drop_end].as_str()) {
                drop_end += 1;
            }
            for flag in &mut drop_flags[block_start..drop_end] {
                *flag = true;
            }
        }
        previous_excerpt = Some(block);
        index = block_end;
    }

    let mut result: Vec<String> = Vec::with_capacity(lines.len());
    for (position, line) in lines.into_iter().enumerate() {
        if drop_flags[position] {
            continue;
        }
        // 抜粋の除去でブロックが空になると空行が連続し得るため1行に圧縮する。
        if line.is_empty() && result.last().is_some_and(|l| l.is_empty()) {
            continue;
        }
        result.push(line);
    }
    while result.last().is_some_and(|l| l.is_empty()) {
        result.pop();
    }
    result
}

/// 診断の開始を示すヘッダ行かどうかを判定する。
///
/// biome は `<file>:<line>:<col> <rule> ━...━` のように行末を罫線で埋めるため、
/// 装飾圧縮後は行末が `━` 1 文字になる。ruff / rustc / clippy は
/// `--> <file>:<line>:<col>` を出力し、圧縮後は `-> ` で始まる。
fn is_diagnostic_header_line(line: &str) -> bool {
    line.ends_with('━') || line.starts_with("-> ")
}

/// 行番号付きのソースコンテキスト行（差分行を除く）かどうかを判定する。
///
/// 受理する形: `3 │ code` / `3 | code` / `> 3 │ code` / `3 │`（空行の抜粋）。
/// `3 │ - let c = 3;` / `3 │ + const c = 3;` のような差分行は修正内容そのものなので
/// 対象から除く。行番号を持たない ruff の差分行（`- import os`）も形が一致しない。
fn is_source_context_line(line: &str) -> bool {
    let rest = line.strip_prefix("> ").unwrap_or(line);
    // 先頭の行番号を読み取る（1桁以上の数字 + 半角スペース）。
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits_end == 0 {
        return false;
    }
    let after_digits = &rest[digits_end..];
    let Some(after_space) = after_digits.strip_prefix(' ') else {
        return false;
    };
    // 区切りは ASCII の `|` か Box Drawing の `│`。
    let Some(body) = after_space
        .strip_prefix('│')
        .or_else(|| after_space.strip_prefix('|'))
    else {
        return false;
    };
    // 区切りのみ（`3 │`）はコンテキスト行として扱う。
    if body.is_empty() {
        return true;
    }
    let Some(code) = body.strip_prefix(' ') else {
        return false;
    };
    // 差分行（`- old` / `+ new`）は修正内容なので除外する。
    !(code.starts_with("- ") || code.starts_with("+ "))
}

/// 逐語一致で繰り返される説明行の2回目以降を除去する。
///
/// 同一ルールの違反が複数あると、biome / ruff / rustc / clippy は違反ごとに
/// まったく同じ説明文を繰り返す（biome の `i any disables many type checking
/// rules. ...`、ruff の `help: Add missing whitespace`、clippy の
/// `= help: for further information visit https://rust-lang.github.io/...` 等）。
/// 説明は1度伝われば十分で、2回目以降は情報量ゼロのままトークンを消費するため
/// 除去する。`file:line:col` ヘッダやソース行は説明行の形式ではないため対象外
/// （位置情報・コード断片は出現ごとに保持される）。
///
/// biome は説明行の前後を空行で挟むため、除去すると空行が連続し得る。
/// 連続空行はここで1行に再圧縮し、末尾に残った空行も落とす。
fn dedup_repeated_explanation_lines(lines: Vec<String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if is_explanation_line(&line) && !seen.insert(line.clone()) {
            continue;
        }
        if line.is_empty() && result.last().is_some_and(|l| l.is_empty()) {
            continue;
        }
        result.push(line);
    }
    while result.last().is_some_and(|l| l.is_empty()) {
        result.pop();
    }
    result
}

/// 診断の補足説明・ヘルプを表す行かどうかを判定する。
///
/// biome は `i <説明>`、ruff は `help: <説明>`、rustc/clippy は
/// `= help: <説明>` / `= note: <説明>` / `note: <説明>` の形式で補足説明を
/// 出力する（`collapse_whitespace` 適用後の行頭を前提とする）。これらは
/// 診断位置に依存しない一般説明のため、逐語一致すれば重複除去して安全。
/// ソース行（`3 │ code` / `3 | code`）や `file:line:col` ヘッダは
/// この形式に一致しないため対象にならない。
fn is_explanation_line(line: &str) -> bool {
    line.starts_with("i ")
        || line.starts_with("help: ")
        || line.starts_with("= help: ")
        || line.starts_with("= note: ")
        || line.starts_with("note: ")
}

/// 進捗系の単語で始まる行が連続する場合、4行目以降を集約する。
/// cargo の `Compiling foo v1.0` のような進捗ログが大量に並ぶケースで
/// AI に返すフィードバックのトークン量を削減する。
///
/// 集約対象は進捗系の行頭語（`leading_progress_prefix` のホワイトリスト）に
/// 限定する。`error:` / `warning:` などの診断行は各行に固有情報があるため、
/// 進捗語以外の行でランが分断され、集約されない（4 行目以降の情報欠落を防ぐ）。
///
/// 進捗語はいずれも診断価値のないノイズなので、`Compiling` と `Checking` が
/// 交互に出力される cargo の並行ビルドのように、異なる進捗語が混在していても
/// 1 つの連続ランとして扱う。同一語に限定すると交互出力ではランが 3 行以下に
/// 分断され、ほとんどの進捗ノイズが集約されずに残ってしまうため。
///
/// ルール:
/// - 各行の行頭語が進捗系ホワイトリストに含まれる連続ランを対象にする
/// - 先頭 3 行を残し、4 行目以降は文字数が減るときだけ要約する。
///   短い進捗行を長い要約に置き換えると、文字数制限で直後の診断が消える。
fn collapse_repeated_prefix_lines(lines: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = Vec::with_capacity(lines.len());
    let mut lines = lines.into_iter();
    while let Some(first) = lines.next() {
        let Some(first_word) = leading_progress_prefix(&first) else {
            result.push(first);
            continue;
        };

        let mut kind = first_word;
        let mut following = 0usize;
        for word in lines
            .as_slice()
            .iter()
            .map_while(|s| leading_progress_prefix(s))
        {
            if word != first_word {
                kind = "progress";
            }
            following += 1;
        }

        // 先頭行と続く最大 2 行を移し、残りだけを要約と比較する。
        let keep = following.min(2);
        let summary = progress_summary(kind, &lines.as_slice()[keep..following]);
        result.push(first);
        if let Some(summary) = summary {
            result.extend(lines.by_ref().take(keep));
            lines.by_ref().take(following - keep).for_each(drop);
            result.push(summary);
        } else {
            result.extend(lines.by_ref().take(following));
        }
    }
    result
}

fn progress_summary(kind: &str, omitted: &[String]) -> Option<String> {
    let count = omitted.len();
    let separators = count.checked_sub(1)?;
    let unit = if count == 1 { "line" } else { "lines" };
    let summary = format!("... (+{count} {kind} {unit})");
    // output_max_length と同じ文字数で比較し、元の行間にある改行も数える。
    let original = omitted.iter().map(|s| s.chars().count()).sum::<usize>() + separators;
    (summary.chars().count() < original).then_some(summary)
}

/// 行頭の集約対象となる「進捗系の単語」を返す。
///
/// 集約してよいのは cargo / npm 等が大量に出力する進捗ログ
/// （`Compiling ...` の連発など）に限る。`error:` / `warning:` / `help:` /
/// `note:` のような診断行は各行に固有の情報を持つため、たとえ同じ単語で
/// 始まっても集約してはならない（4 行目以降のエラー内容が失われる）。
/// そのため、進捗系ホワイトリストに一致する単語だけを集約対象として返す。
///
/// 単語の条件: ASCII 英字始まり、2文字以上、後に空白またはコロンが続き、
/// かつ進捗系ホワイトリストに含まれること。
fn leading_progress_prefix(line: &str) -> Option<&str> {
    /// cargo / npm 等が連続して大量に出力する進捗ログの行頭語。
    /// 診断系（error/warning/help/note など）は意図的に含めない。
    /// `Blocking` は cargo がロック待ち中に繰り返し出力する
    /// `Blocking waiting for file lock on ...` 行（診断価値なし）が対象。
    const PROGRESS_WORDS: &[&str] = &[
        "Blocking",
        "Building",
        "Checking",
        "Compiling",
        "Documenting",
        "Downloaded",
        "Downloading",
        "Finished",
        "Fresh",
        "Installing",
        "Running",
        "Updating",
    ];

    let mut end = 0;
    let bytes = line.as_bytes();
    while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
        end += 1;
    }
    if end < 2 {
        return None;
    }
    // 単語の後に空白かコロンがある場合のみ集約候補とする。
    // （`Compiling foo` ✓、`fnname()` ✗、`error[E0001]` ✗）
    let next = bytes.get(end).copied();
    if !matches!(next, Some(b' ') | Some(b'\t') | Some(b':')) {
        return None;
    }
    let word = &line[..end];
    // 進捗系のみ集約。診断行は固有情報を持つため集約しない。
    if PROGRESS_WORDS.contains(&word) {
        Some(word)
    } else {
        None
    }
}

/// 行番号付きソース抜粋行（`3 │ code` / `182 | code` / `> 3 │ code` /
/// biome の `129 129 │ code`）について、コード本体が始まるバイトオフセットを返す。
/// 行番号と区切りを持たない行では `None`。
///
/// 区切りより前が「数字と半角スペースだけ」で、かつ数字を 1 つ以上含むことを要求する。
/// rustc のマルチライン span 下線（`| |_______^`）は区切りの前が空なので `None` になり、
/// 従来どおり圧縮対象に残る。
///
/// 修正案の差分行は、区切りの代わりに差分記号を行番号の後ろに置く。rustc / clippy の
/// `11 -     for i in …` / `11 +     for x in …` / `4 ~         Some(v) => …` と、ruff の
/// `3  +         x = (` がこれにあたる。エージェントが書き写す修正後のコードなので、
/// 記号の後ろをコード本体として扱う。
fn source_line_body_offset(line: &str) -> Option<usize> {
    // 拡張子フックの先頭行には `[tool] ` が付く。ラベルの分もオフセットに含める。
    let without_label = strip_tool_label_prefix(line);
    let start = line.len() - without_label.len()
        + if without_label.starts_with("> ") {
            2
        } else {
            0
        };
    let head = &line[start..];
    let (sep_at, sep) = head
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit() && *c != ' ')?;
    let number = &head[..sep_at];
    if !number.contains(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let body = &head[sep_at + sep.len_utf8()..];
    let starts_body = match sep {
        '|' | '│' => true,
        // `12-34` や `3 -->` を差分行と取り違えないよう、記号の前後の空白まで確かめる。
        // 空行の差分は記号で行が終わる（パス短縮の判定では改行が残っている）。
        '+' | '-' | '~' => {
            number.ends_with(' ') && body.chars().next().is_none_or(char::is_whitespace)
        }
        _ => false,
    };
    starts_body.then(|| line.len() - body.len())
}

/// 装飾文字の圧縮を、ソース抜粋行の**コード本体には適用せず**行番号側だけに掛ける。
///
/// `collapse_repeated_chars` は行全体に働くため、lint がソース行を再掲する場面で
/// コードそのものを書き換えてしまう。実測で壊れた例:
/// - `3 │ <!-- TODO: fix -->` → `3 │ <!-- TODO: fix ->`（HTML/Vue/Svelte/JSX の
///   コメント終端。`-->` ルールは位置を問わないので必ず当たる）
/// - `4 │ MY____CONST = 1` → `4 │ MY_CONST = 1`（4 連以上の `_` を含む識別子）
/// - `5 │ | --- | ---- |` → `5 │ | --- | - |`（Markdown テーブルの区切り行）
///
/// エージェントはこの断片を読んで修正を書くため、実在しない識別子や構文的に壊れた
/// コードを根拠にしてしまう。行番号・区切りの側には装飾文字が出ないので、
/// 圧縮を本体の手前までに限っても削減効果は落ちない。
fn collapse_repeated_chars_outside_source_body(line: &str) -> String {
    match source_line_body_offset(line) {
        Some(offset) => {
            let (head, body) = line.split_at(offset);
            format!("{}{}", collapse_repeated_chars(head), body)
        }
        None => collapse_repeated_chars(line),
    }
}

/// 同一文字が連続する装飾文字をトークン効率のために圧縮する。
/// 対象: `.`, `=`, `-`, `─`, `━`, `^`, `·`, `→`, `_`
/// ルール:
/// - `=`, `-`, `─`, `━`, `^`, `·`, `→`, `_` は4回以上の連続で1文字に圧縮
/// - `.` は4回以上の連続、または行末の3連続以上で1文字に圧縮
/// - `-` が2回以上連続して直後に `>` が続く場合は1文字に圧縮（`-->` → `->`、rustc の位置マーカー対策）
/// - `_` は rustc/ruff/biome のマルチライン span 下線 `| |_____^` の範囲マーカー対策。
///   snake_case 識別子の区切りは通常 1〜2 連続のため 4 連続以上の閾値では影響しない
///
/// 例: `====` → `=`, `...............` → `.`, `text...` → `text.`, `^^^^^^` → `^`,
///     `············` → `·`, `→→→→` → `→`, `-->` → `->`, `---->` → `->`,
///     `| |_______________^` → `| |_^`
fn collapse_repeated_chars(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    // ここまでに積んだ文字が空白だけか（= この位置が実質的な行頭か）。
    // 行単位で呼ばれるため改行をまたぐ考慮は不要。
    let mut leading_whitespace_only = true;
    while let Some(c) = chars.next() {
        let at_line_start = leading_whitespace_only;
        let prev = result.chars().next_back();
        result.push(c);
        if !c.is_whitespace() {
            leading_whitespace_only = false;
        }
        if is_decorative_char(c) {
            let mut count = 1u32;
            while chars.peek() == Some(&c) {
                chars.next();
                count += 1;
            }
            // 4 連以上の `_` 圧縮は rustc/clippy のマルチライン span 下線
            // （`| |_______^`）が目的。英数字に隣接する `_` 連は `MY____CONST` の
            // ような実在の識別子なので圧縮してはならない。行番号を持たない
            // フォーマッタの diff 行（`-const MY____CONST: u32 = 1;`）は
            // `collapse_repeated_chars_outside_source_body` の保護対象外なので、
            // ここで判定しないとエージェントが存在しない識別子を前提に修正を書く。
            let underscore_in_identifier = c == '_'
                && (prev.is_some_and(char::is_alphanumeric)
                    || chars.peek().is_some_and(|n| n.is_alphanumeric()));
            // Go の「./...」は再帰的なパッケージ指定。「./.」にすると対象が変わる。
            let dots_in_path = c == '.'
                && (matches!(prev, Some('/' | '\\')) || matches!(chars.peek(), Some('/' | '\\')));
            // `-->` → `->` は rustc/clippy の位置マーカー圧縮が目的で、これは
            // 行頭（インデントを除く）にしか現れない。位置を問わずに当てると、
            // diff 行に含まれるソースコードの `<!-- note -->` を `<!-- note ->` に
            // 壊す。4 連以上（`text ---->`）は下の一般ルールが引き続き圧縮する。
            let location_marker =
                c == '-' && count >= 2 && at_line_start && chars.peek() == Some(&'>');
            let should_collapse = !dots_in_path
                && ((count >= 4 && !underscore_in_identifier)
                    || (c == '.' && count >= 3 && chars.peek().is_none())
                    || location_marker);
            if !should_collapse {
                for _ in 1..count {
                    result.push(c);
                }
            }
        }
    }
    result
}

/// Biome の diff 行に現れる重複行番号 `X X │ text` (X が同一の整数) を
/// `X │ text` に圧縮する。
///
/// Biome の diff フォーマット:
/// - `X Y │ text` (X==Y)          = unchanged context line (両側で同じ行)
/// - `X │ - text`                  = 削除行
/// - `Y │ + text`                  = 追加行
///
/// unchanged context line では old/new が必ず同じ整数になるため、片方は
/// 完全に冗長。`-`/`+` プレフィックスの有無で context と diff は判別可能なため、
/// 同一整数のときに限定して圧縮する。
/// old != new (差分前後で context 行番号がズレる稀なケース) では情報として
/// 保持する必要があるため圧縮しない。
fn collapse_duplicate_diff_context_line_number(line: &str) -> String {
    let (line_numbers, text, has_text_separator) =
        if let Some((line_numbers, text)) = line.split_once(" │ ") {
            (line_numbers, text, true)
        } else if let Some(line_numbers) = line.strip_suffix(" │") {
            // normalize_lint_output は行全体を trim するため、Biome の空 context 行
            // `42 42 │ ` はここに来る時点で `42 42 │` になっている。
            (line_numbers, "", false)
        } else {
            return line.to_string();
        };

    let mut parts = line_numbers.split(' ');
    let Some(old_line) = parts.next() else {
        return line.to_string();
    };
    let Some(new_line) = parts.next() else {
        return line.to_string();
    };

    if parts.next().is_none()
        && old_line == new_line
        && !old_line.is_empty()
        && old_line.bytes().all(|b| b.is_ascii_digit())
    {
        return if has_text_separator {
            format!("{old_line} │ {text}")
        } else {
            format!("{old_line} │")
        };
    }

    line.to_string()
}

/// `→ → → → → → →` や `· · · · · ·` のような「装飾文字＋単一スペース」の
/// 繰り返しパターンを 1 文字に圧縮する。biome 等が diff 行で
/// 連続する空白/タブを 1 文字ごとに視覚化したときに、
/// 同じ文字がスペースを挟んで大量に出現するためトークンが膨らむ。
///
/// 対象は `·` (U+00B7) と `→` (U+2192) のみ。
/// 直前にすでに `collapse_whitespace` が走っている前提で、
/// 区切りは ASCII の単一スペース 1 個に限定する。
///
/// ルール:
/// - パターン `c( c){3,}` (= c が 4 回以上、間に単一スペース 1 個) を `c` に置き換える
/// - 圧縮後に末尾がさらに別の文字に続く場合はスペースを 1 個残す
///   例: `→ → → → → → → Google` → `→ Google`
/// - 行番号付きソース抜粋では、差分マーカー後の可視化されたインデントだけを圧縮し、
///   最初のコード文字以降は文字列リテラルも含めて保持する
fn collapse_space_separated_decorative(input: &str) -> String {
    if let Some(offset) = source_line_body_offset(input) {
        let (head, body) = input.split_at(offset);
        let leading = body.len() - body.trim_start_matches([' ', '\t']).len();
        let after_space = &body[leading..];
        let marker_end = leading
            + if after_space.starts_with("- ") || after_space.starts_with("+ ") {
                2
            } else {
                0
            };
        let (marker, code) = body.split_at(marker_end);
        let prefix_end = code
            .find(|c| !matches!(c, ' ' | '\t' | '→' | '·'))
            .unwrap_or(code.len());
        let (decoration, source) = code.split_at(prefix_end);
        // 再帰対象は空白・矢印・中点のみで、行番号や区切りを含まない。
        return format!(
            "{}{}{}{}",
            head,
            marker,
            collapse_space_separated_decorative(decoration),
            source
        );
    }
    let chars: Vec<char> = input.chars().collect();
    let mut result = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if (c == '→' || c == '·') && i + 2 < chars.len() && chars[i + 1] == ' ' && chars[i + 2] == c
        {
            // パターン `c( c)+` を最大まで走査する。
            // `last_c` は走査中に確認できている最後の `c` の位置を指す。
            let mut count = 1u32;
            let mut last_c = i;
            while last_c + 2 < chars.len() && chars[last_c + 1] == ' ' && chars[last_c + 2] == c {
                count += 1;
                last_c += 2;
            }
            if count >= 4 {
                // 圧縮: 最後の `c` の次の位置へジャンプする。
                // 末尾以外なら直後のスペースはそのまま残るため `→ Google` のような形になる。
                result.push(c);
                i = last_c + 1;
            } else {
                result.push(c);
                i += 1;
            }
        } else {
            result.push(c);
            i += 1;
        }
    }
    result
}

/// 装飾文字かどうかを判定する。
/// `·` (U+00B7) / `→` (U+2192) は biome 等が diff 行で空白・タブを視覚化する際に、
/// `_` (U+005F) は rustc/ruff/biome のマルチライン span 下線
/// (`| |_______________^` のような複数行スパンの範囲マーカー) として大量に出力するため、
/// 4 文字以上連続した場合のみ 1 文字に圧縮してトークン効率を高める。
/// 注: snake_case 識別子の区切りは通常 1〜2 文字連続のため、4 文字以上の閾値により影響しない。
fn is_decorative_char(c: char) -> bool {
    matches!(c, '.' | '=' | '-' | '─' | '━' | '^' | '·' | '→' | '_')
}

/// 行が診断ブロックの枠線・キャレットマーカーのみで構成されているか判定する。
///
/// 対象は ASCII パイプ `|`、キャレット `^`、アンダースコア `_`、Box Drawing 文字
/// (U+2500–U+257F: `│` `─` `╭` `╮` `╰` `╯` `┌` `└` 等の罫線素片全般)、
/// および空白だけからなる行。ruff / biome / rustc が診断ブロックでソース行の
/// 上下に出力する純粋な視覚装飾行（例: ruff の `|` / `| ^`、biome の `│`、
/// rustc の `   |`、rustc/clippy のマルチライン span 下線 `| |_____^` が
/// `collapse_repeated_chars` で `| |_^` に圧縮された後の残骸）、pnpm 等の通知
/// バナー枠（`╭─╮` / `╰─╯`）、biome の `─────` 区切り線が該当する。これらは
/// 診断テキスト（コード・メッセージ・`file:line:col`）を一切含まず、キャレットが
/// 指す列位置は直前の `file:line:col` ヘッダに数値で残るため、除去しても
/// エラー情報は失われない。
///
/// 英数字を含む行（`error:` / `warning:` 見出し、`10 │ let x = ...` のソース行、
/// `| ^ expected u32` のようなラベル付きキャレット行、`│ Update available! │`
/// のようなバナー本文行、`__init__` のような snake_case 識別子を含む行）は対象外。
/// アンダースコアは英数字ではないため許容集合に含めても、英数字を含む行は
/// 引き続き保持される。`| --- |` のような Markdown テーブル区切りも ASCII `-`
/// を含むため保持される。
fn is_diagnostic_frame_line(line: &str) -> bool {
    !line.is_empty()
        && line
            .chars()
            .all(|c| matches!(c, '|' | '^' | '_' | ' ' | '\u{2500}'..='\u{257F}'))
}

/// lint ルールセット同士の非互換を知らせる設定警告かどうかを判定する。
///
/// ruff は互いに衝突するルール（例: D203 と D211、D212 と D213）を同時に有効化すると
/// `warning: `X` (D203) and `Y` (D211) are incompatible. Ignoring `X`.` を **毎回**
/// 出力する。これはルールセット（設定）に関する警告で、編集対象コードの診断ではない。
/// ファイル編集ごとに同じ 2 行が繰り返されるため、AI へのフィードバックでは純粋な
/// ノイズになる。ruff 固有の言い回し（`are incompatible. Ignoring`）で始まる warning 行に
/// 限定して除去し、コード診断（`warning: unused variable` 等）は保持する。
fn is_lint_ruleset_incompatibility_warning(line: &str) -> bool {
    line.starts_with("warning:") && line.contains("are incompatible. Ignoring")
}

/// フォーマッター/リンターが成功時に出す「何もすることがなかった」定型メッセージ
/// だけで構成された出力かどうかを判定する。
///
/// `ruff format --check` の `1 file already formatted`、`ruff format` の
/// `1 file left unchanged`、`ruff check` の `All checks passed!`、biome の
/// `Checked 1 file in 53ms. No fixes applied.` は、編集のたびに毎回出力される
/// コード非依存の完了通知で、エージェントに返しても行動につながらない純粋な
/// ノイズのため、出力ごと破棄する対象とする。
///
/// 「ファイルが書き換えられた」ことを示すメッセージ（`1 file reformatted` /
/// biome の `Fixed 1 file.`）は、エージェントが編集内容を再読すべきシグナル
/// なので対象外。失敗時（exit code 非 0）は診断本文の一部であり得るため、
/// 呼び出し側でコマンド成功時に限って適用すること。
///
/// 拡張子フックが付ける `[ruff] ` のようなラベル接頭辞は判定前に剥がすため、
/// ラベル付き・ラベル無しのどちらの形でも同じ結論になる。
pub fn is_noop_success_output(output: &str) -> bool {
    let mut has_line = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        has_line = true;
        if !is_noop_success_line(trimmed) {
            return false;
        }
    }
    has_line
}

/// 1 行が no-op 完了メッセージかどうかを判定する。
fn is_noop_success_line(line: &str) -> bool {
    // 拡張子フックは出力の 1 行目に `[ruff] ` のようなラベルを前置してから
    // 正規化へ渡すため、ラベルを剥がしてから既存の定型判定に掛ける。
    // 剥がさないと 1 行目だけが定型判定をすり抜けて残っていた。
    let line = strip_tool_label_prefix(line);
    // ruff check: 問題なし
    if line == "All checks passed!" {
        return true;
    }
    // biome check: `Checked N file(s) in <時間>. No fixes applied.`
    // biome format: `Formatted N file(s) in <時間>. No fixes applied.`
    // どちらも「走査したが書き換えは発生しなかった」= no-op を表す同型のメッセージ。
    // 接頭辞と `. No fixes applied.` の両方を要求して限定する。任意の
    // `Checked ... No fixes applied.` を受理すると、利用者向けメッセージまで消えてしまう。
    // 実際に書き換えた場合は末尾が `Fixed N file.` になり一致しないため、
    // 「ファイルが変わった」シグナルを誤って握り潰すことはない。
    let is_biome_noop = line
        .strip_prefix("Checked ")
        .or_else(|| line.strip_prefix("Formatted "))
        .and_then(counted_file_message_tail)
        .and_then(|tail| tail.strip_prefix("in "))
        .and_then(|tail| tail.strip_suffix(". No fixes applied."))
        .is_some_and(|duration| !duration.is_empty());
    if is_biome_noop {
        return true;
    }
    // ruff format / ruff format --check: 整形済み・変更なしを示す定型メッセージ
    counted_file_message_tail(line)
        .is_some_and(|tail| tail == "already formatted" || tail == "left unchanged")
}

/// `<数> file(s) ` で始まる定型メッセージから後続部分を取り出す。
fn counted_file_message_tail(line: &str) -> Option<&str> {
    let (count, rest) = line.split_once(' ')?;
    if count.is_empty() || !count.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.strip_prefix("files ")
        .or_else(|| rest.strip_prefix("file "))
}

/// キャリッジリターン（`\r`）で上書きされた進捗表示を、端末で実際に表示される
/// 「最後の状態」だけに圧縮する。
///
/// Godot のヘッドレス import やダウンロード系ツールなどは、進捗バーを `\r` で
/// 同一行に何度も上書きする。これをパイプで捕捉すると、`str::lines()` は `\n` と
/// `\r\n` でしか行を分割しないため、単独の `\r` で区切られた途中経過がすべて
/// 1 行に残り、制御文字 `\r` ごとトークンを浪費する。
///
/// 端末は `\r` を「カーソルを行頭へ戻す」と解釈し、以降の出力で前の内容を
/// 上書きするため、人間に見えるのは最後のセグメントだけ。そこで `\r` で分割した
/// うち「末尾に最も近い非空セグメント」を採用し、途中経過を捨てる。行末が `\r`
/// （行をクリアした状態）の場合は直前の非空セグメントを残す。
///
/// 注: `\r\n`（Windows 改行）は呼び出し元の `str::lines()` が処理済みのため、
/// ここに渡る `\r` は常に単独の上書き用。lint テキスト本文に `\r` は現れない。
fn collapse_carriage_return(line: &str) -> &str {
    if !line.contains('\r') {
        return line;
    }
    line.rsplit('\r')
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or("")
}

/// 連続する空白（スペースとタブ）を1つのスペースに圧縮する。
fn collapse_whitespace(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut prev_ws = false;
    for c in input.chars() {
        if c == ' ' || c == '\t' {
            if !prev_ws {
                result.push(' ');
            }
            prev_ws = true;
        } else {
            prev_ws = false;
            result.push(c);
        }
    }
    result
}

/// テキスト内の絶対パスから共通ディレクトリプレフィックスを除去する。
/// パスが2つ以上あり、プレフィックスがスラッシュ3つ以上の深さ（例: `/home/user/`）であることが条件。
/// パスコンテキスト（直前がスラッシュ以外またはトークン先頭）でのみ置換し、
/// エラーメッセージ本文中の偶発的な一致を除外する。
fn strip_common_path_prefix(text: &str) -> String {
    let paths = extract_absolute_paths(text);
    if paths.len() < 2 {
        return text.to_string();
    }

    let prefix = common_directory_prefix(&paths);
    // スラッシュ3つ未満だと除去が少なすぎるため、最低3つを要求
    if prefix.is_empty() || prefix.matches('/').count() < 3 {
        return text.to_string();
    }

    // パスコンテキストでのみ置換: プレフィックスの「前後」両方がパス境界条件を
    // 満たす場合にのみ除去する。後方のみを検査すると、非パス文字列に共通プレフィックスが
    // 偶然部分文字列として現れた場合（例: `foo/proj/src/...` のような文中の出現）に
    // 中身を破壊する。`extract_absolute_paths` のパス開始判定と対称な条件を採用する。
    let mut result = String::with_capacity(text.len());
    let mut in_unified_diff = false;
    for line in text.split_inclusive('\n') {
        // コード中の絶対パスは実際の引数・値なので、診断ヘッダーと同じ短縮はできない。
        if is_source_output_line(line, &mut in_unified_diff) {
            result.push_str(line);
            continue;
        }
        let mut remaining = line;
        let mut consumed = 0usize;
        while let Some(pos) = remaining.find(prefix) {
            result.push_str(&remaining[..pos]);
            let abs_pos = consumed + pos;
            let after = &remaining[pos + prefix.len()..];
            // 直前文字: 行頭/空白/`-`/`>`/`=` のいずれかがパス開始位置として有効
            let prev = line[..abs_pos].chars().next_back();
            let is_prev_path_start = match prev {
                None => true,
                Some(c) if c.is_ascii_whitespace() => true,
                Some('-') | Some('>') | Some('=') => true,
                _ => false,
            };
            // 直後文字: ファイル名文字（英数字、_、.、-）が続く場合のみパス継続とみなす
            let is_next_path_char = after
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '-');
            if is_prev_path_start && is_next_path_char {
                // プレフィックスを除去（直後のパス部分はそのまま保持）
                remaining = after;
            } else {
                // パスコンテキストでなければプレフィックスをそのまま保持
                result.push_str(prefix);
                remaining = after;
            }
            consumed = abs_pos + prefix.len();
        }
        result.push_str(remaining);
    }
    result
}

/// lint出力テキストから絶対パスを抽出する。
/// `/path/file.rs:10:5`、`-->/path/file.rs:10:5`、`/path/file.ts(10,5)` 等の形式に対応。
///
/// 行単位で最初の `/` を探し、`:` `(` まで（または改行）をパスとして扱うため、
/// `My Documents` のようにスペースを含むディレクトリパスも正しく抽出できる。
/// 直前文字が空白・行頭・`-` `>` `=` のいずれか（rustc の `--> file:line` 等を許容）の場合のみ
/// パスの開始位置として採用し、`http://` のような URL を誤抽出しないようにする。
fn extract_absolute_paths(text: &str) -> Vec<&str> {
    let mut paths = Vec::new();
    let mut in_unified_diff = false;
    for line in text.lines() {
        // ソース内のパスから共通接頭辞を決めると、無関係な診断まで短縮してしまう。
        if is_source_output_line(line, &mut in_unified_diff) {
            continue;
        }
        let mut search_from = 0;
        while let Some(rel_start) = line[search_from..].find('/') {
            let start = search_from + rel_start;
            let prev = line[..start].chars().next_back();
            let is_path_start = match prev {
                None => true,
                Some(c) if c.is_ascii_whitespace() => true,
                Some('-') | Some('>') | Some('=') => true,
                _ => false,
            };
            if !is_path_start {
                // パス開始位置として採用しない場合でも、続く `/` を探索する
                search_from = start + 1;
                continue;
            }
            let rest = &line[start..];
            let end = rest.find([':', '(']).unwrap_or(rest.len());
            let path = &rest[..end];
            if path.matches('/').count() >= 2 && path.len() > 2 {
                paths.push(path);
            }
            search_from = start + end.max(1);
        }
    }
    paths
}

/// パス群の最長共通ディレクトリプレフィックスを算出する。
fn common_directory_prefix<'a>(paths: &[&'a str]) -> &'a str {
    if paths.is_empty() {
        return "";
    }

    let first = paths[0];
    let mut last_slash = 0;

    for (i, byte) in first.bytes().enumerate() {
        if !paths.iter().all(|p| p.as_bytes().get(i) == Some(&byte)) {
            break;
        }
        if byte == b'/' {
            last_slash = i + 1;
        }
    }

    &first[..last_slash]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_incomplete_escape_preserves_the_next_diagnostic() {
        for escape in ["\x1b", "\x1b[", "\x1b[31", "\x1b[?25"] {
            for tail in ["\nerror: failed", "\r\n日本語の診断", "未完了", "\t次"] {
                assert_eq!(
                    strip_ansi_codes(&format!("head{escape}{tail}")),
                    format!("head{tail}")
                );
            }
            assert_eq!(
                strip_ansi_codes(&format!("{escape}\x1b[31merror\x1b[0m")),
                "error"
            );
        }
        assert_eq!(strip_ansi_codes("\x1b[?25ltext\x1b[0 q"), "text");
    }

    #[test]
    fn test_repeated_ruff_fix_headings_keep_locations_and_edits() {
        let title = "missing-whitespace-around-operator: [*] Missing whitespace around operator";
        let input = format!(
            "[ruff] {title}\n --> example.py:6:6\n  - a=1\n6 + a = 1\n\n\
             {title}\n --> example.py:7:6\n  - b=2\n7 + b = 2\n\n\
             {title}\n --> example.py:8:6\n  - c=3\n8 + c = 3\nFound 3 errors."
        );
        let result = normalize_lint_output(&input);
        assert_eq!(
            result,
            format!(
                "[ruff] {title}\n-> example.py:6:6\n- a=1\n6 + a = 1\n\n\
             -> example.py:7:6\n- b=2\n7 + b = 2\n\n\
             -> example.py:8:6\n- c=3\n8 + c = 3\nFound 3 errors."
            )
        );
        assert_eq!(normalize_lint_output(&result), result);
    }

    #[test]
    fn test_ruff_grouping_stops_at_other_files_rules_and_tool_boundaries() {
        let title = "unused-import: [*] unused import";
        let separated =
            format!("{title}\n-> a.py:1:1\n\n[other] unrelated\n\n{title}\n-> a.py:2:1");
        assert_eq!(normalize_lint_output(&separated), separated);
        for other in [
            "-> b.py:2:1",
            "-> a.py:bad:1",
            "-> a.py:2",
            "-> a.py:1:1",
            "error: other tool\n-> a.py:2:1",
        ] {
            let text = format!("{title}\n-> a.py:1:1\n\n{title}\n{other}");
            assert_eq!(normalize_lint_output(&text), text);
        }
        let text = format!(
            "{title}\n-> a.py:1:1\n\nother-rule: [*] other\n-> a.py:2:1\n\n{title}\n-> a.py:3:1\n\n[ruff] {title}\n-> a.py:4:1"
        );
        assert_eq!(normalize_lint_output(&text), text);
    }

    #[test]
    fn test_normalize_preserves_absolute_paths_in_numbered_source() {
        let input = "error: invalid path\n --> /work/project/main.sh:2:1\n2 | cp /work/project/input /work/project/output\n --> /work/project/other.sh:3:1";
        assert_eq!(
            normalize_lint_output(input),
            "error: invalid path\n-> main.sh:2:1\n2 | cp /work/project/input /work/project/output\n-> other.sh:3:1"
        );
    }

    #[test]
    fn test_normalize_preserves_absolute_paths_in_unified_diff() {
        let input = "Diff in /work/project/main.sh:1:\n cp /work/project/input /work/project/output\n-cp /work/project/old /work/project/output\n+cp /work/project/new /work/project/output\nDiff in /work/project/other.sh:2:";
        assert_eq!(
            normalize_lint_output(input),
            "Diff in main.sh:1:\n cp /work/project/input /work/project/output\n-cp /work/project/old /work/project/output\n+cp /work/project/new /work/project/output\nDiff in other.sh:2:"
        );
    }

    #[test]
    fn test_normalize_preserves_diff_headers_and_resets_after_crlf_blank() {
        // `---` は差分ヘッダーだけでなく、SQL コメントの削除行にも現れる。
        // 同じ形の行はパスを保持し、空行を挟んだ診断情報だけを短縮する。
        let input = "--- /work/project/old.sql\r\n+++ /work/project/new.sql\r\n@@ -1 +1 @@\r\n--- /work/project/old\r\n+-- /work/project/new\r\n\r\n --> /work/project/first.sql:1:1\r\n --> /work/project/second.sql:2:1\r\n";
        assert_eq!(
            normalize_lint_output(input),
            "--- /work/project/old.sql\n+++ /work/project/new.sql\n@@ -1 +1 @@\n--- /work/project/old\n+-- /work/project/new\n\n-> first.sql:1:1\n-> second.sql:2:1"
        );
    }

    #[test]
    fn test_normalize_source_paths_do_not_determine_diagnostic_prefix() {
        for input in [
            "2 | cp /work/project/input /work/project/output\n3 | cat /work/project/input",
            "-cp /work/project/old /work/project/output\n+cp /work/project/new /work/project/output",
            "error: invalid path\n-> /work/project/main.sh:2:1\n2 | cp /work/project/input /work/project/output",
        ] {
            assert_eq!(normalize_lint_output(input), input);
        }
    }

    #[test]
    fn test_normalize_preserves_path_dots_alongside_progress() {
        let input = "Building...\nhint: go test ./...\ncheck .\\...\nfile: src/..../lib.rs";
        let expected = "Building.\nhint: go test ./...\ncheck .\\...\nfile: src/..../lib.rs";
        assert_eq!(normalize_lint_output(input), expected);
        assert_eq!(normalize_lint_output(expected), expected);
    }

    #[test]
    fn test_normalize_migration_progress_decoration() {
        assert_eq!(
            normalize_lint_output(
                "Using attach strategy to execute scripts...\n==== Starting migration for: 3.8.0.rc001 ====\n...............................................................  63 / 212 ( 29%)"
            ),
            "Using attach strategy to execute scripts.\n= Starting migration for: 3.8.0.rc001 =\n. 63 / 212 ( 29%)"
        );
    }

    #[test]
    fn test_strip_ansi_codes_removes_colors() {
        let input = "\x1b[31merror\x1b[0m: something failed";
        assert_eq!(strip_ansi_codes(input), "error: something failed");
    }

    #[test]
    fn test_strip_ansi_codes_no_ansi() {
        let input = "plain text";
        assert_eq!(strip_ansi_codes(input), "plain text");
    }

    #[test]
    fn test_normalize_strips_ansi_and_indentation() {
        let input = "\x1b[31m  error: bad code\x1b[0m\n    at line 10";
        let result = normalize_lint_output(input);
        assert_eq!(result, "error: bad code\nat line 10");
    }

    #[test]
    fn test_normalize_strips_trailing_spaces() {
        let input = "error: bad code   \n  at line 10  ";
        let result = normalize_lint_output(input);
        assert_eq!(result, "error: bad code\nat line 10");
    }

    #[test]
    fn test_normalize_collapses_consecutive_spaces() {
        let input = "error:   type    mismatch\nexpected  `u32`,   got  `String`";
        let result = normalize_lint_output(input);
        assert_eq!(result, "error: type mismatch\nexpected `u32`, got `String`");
    }

    #[test]
    fn test_normalize_collapses_tabs() {
        let input = "error:\t\ttype\tmismatch";
        let result = normalize_lint_output(input);
        assert_eq!(result, "error: type mismatch");
    }

    #[test]
    fn test_normalize_collapses_mixed_whitespace() {
        let input = "error: \t type \t\t mismatch";
        let result = normalize_lint_output(input);
        assert_eq!(result, "error: type mismatch");
    }

    #[test]
    fn test_normalize_collapses_blank_lines() {
        let input = "line1\n\n\n\nline2";
        let result = normalize_lint_output(input);
        assert_eq!(result, "line1\n\nline2");
    }

    #[test]
    fn test_normalize_removes_trailing_blank_lines() {
        let input = "line1\nline2\n\n\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, "line1\nline2");
    }

    #[test]
    fn test_normalize_empty_input() {
        assert_eq!(normalize_lint_output(""), "");
    }

    #[test]
    fn test_is_noop_success_output_recognizes_known_formatter_messages() {
        for output in [
            "All checks passed!",
            "1 file already formatted",
            "2 files already formatted",
            "1 file left unchanged",
            "3 files left unchanged",
            "Checked 1 file in 53ms. No fixes applied.",
            // biome format は `Checked` ではなく `Formatted` で始まる同型の集計行を出す。
            "Formatted 1 file in 15ms. No fixes applied.",
            "Formatted 12 files in 1s. No fixes applied.",
        ] {
            assert!(is_noop_success_output(output), "未認識の出力: {output}");
        }
    }

    #[test]
    fn test_is_noop_success_output_rejects_formatted_with_fixes() {
        // 実際に書き換えた場合は末尾が `Fixed N file.` になる。ファイルが変わった
        // シグナルなので no-op として握り潰してはいけない。
        for output in [
            "Formatted 1 file in 15ms. Fixed 1 file.",
            "Formatted 3 files in 20ms. Fixed 2 files.",
            // 件数のない `Formatted` は定型集計行ではない。
            "Formatted the config in 15ms. No fixes applied.",
        ] {
            assert!(
                !is_noop_success_output(output),
                "書き換え/非定型を no-op と誤判定した: {output}"
            );
        }
    }

    #[test]
    fn test_is_noop_success_output_rejects_empty_output() {
        assert!(!is_noop_success_output(""));
        assert!(!is_noop_success_output("\n  \n"));
    }

    #[test]
    fn test_is_noop_success_output_preserves_actionable_output() {
        for output in [
            "1 file reformatted",
            "Fixed 1 file.",
            "All checks passed!\nwarning: generated file changed",
            "Checked configuration. No fixes applied.",
        ] {
            assert!(
                !is_noop_success_output(output),
                "誤って抑制する出力: {output}"
            );
        }
    }

    #[test]
    fn test_collapse_carriage_return_keeps_last_segment() {
        // 進捗バーが \r で上書きされたケースは最後の状態だけを残す。
        assert_eq!(collapse_carriage_return("1%\r2%\r3%"), "3%");
        // 行末が \r（行クリア）なら直前の非空セグメントを残す。
        assert_eq!(
            collapse_carriage_return("Downloading 100%\r"),
            "Downloading 100%"
        );
        // \r を含まない行はそのまま返す（追加アロケーションなし）。
        assert_eq!(collapse_carriage_return("plain line"), "plain line");
        // \r のみ・空白のみは空文字列に圧縮される。
        assert_eq!(collapse_carriage_return("\r"), "");
        assert_eq!(collapse_carriage_return("done\r   "), "done");
    }

    #[test]
    fn test_normalize_collapses_carriage_return_progress() {
        // \r で同一行を上書きする進捗表示は最後の状態のみ残り、制御文字も消える。
        let input = "Importing: a.png\rImporting: b.png\rImporting: c.png\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, "Importing: c.png");
        assert!(!result.contains('\r'));
    }

    #[test]
    fn test_normalize_carriage_return_then_dot_collapse() {
        // \r 圧縮後に進捗ドットの圧縮も適用される。
        let input = "task\r......................  63 / 212 ( 29%)\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, ". 63 / 212 ( 29%)");
    }

    #[test]
    fn test_normalize_migration_progress_example() {
        // マイグレーション系ツールの装飾枠・末尾ドット・進捗ドットを圧縮する。
        let input = "Using attach strategy to execute scripts...\n\
                     ==== Starting migration for: 3.8.0.rc001 ====\n\
                     ...............................................................  63 / 212 ( 29%)";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "Using attach strategy to execute scripts.\n\
             = Starting migration for: 3.8.0.rc001 =\n\
             . 63 / 212 ( 29%)"
        );
    }

    #[test]
    fn test_normalize_carriage_return_preserves_following_error_line() {
        // \r で進捗を上書きした後、別行に続くエラーは保持されること（情報欠落防止）。
        let input = "Building...\rBuilt\nerror: type mismatch";
        let result = normalize_lint_output(input);
        assert_eq!(result, "Built\nerror: type mismatch");
    }

    #[test]
    fn test_normalize_carriage_return_mixed_with_crlf() {
        // CRLF（Windows 改行）は行として分割され、行内の単独 \r は上書きとして圧縮される。
        let input = "step1\r\n1%\r2%\r100%\r\nstep3";
        let result = normalize_lint_output(input);
        assert_eq!(result, "step1\n100%\nstep3");
    }

    #[test]
    fn test_normalize_carriage_return_without_trailing_newline() {
        // 末尾に改行が無い単独 \r 行でも最後の状態だけ残る。
        let input = "loading 1%\rloading 99%";
        let result = normalize_lint_output(input);
        assert_eq!(result, "loading 99%");
    }

    #[test]
    fn test_collapse_whitespace() {
        assert_eq!(collapse_whitespace("a  b"), "a b");
        assert_eq!(collapse_whitespace("a     b     c"), "a b c");
        assert_eq!(collapse_whitespace("no-extra-spaces"), "no-extra-spaces");
        assert_eq!(collapse_whitespace(""), "");
        assert_eq!(collapse_whitespace(" "), " ");
    }

    #[test]
    fn test_collapse_whitespace_tabs() {
        assert_eq!(collapse_whitespace("a\tb"), "a b");
        assert_eq!(collapse_whitespace("a\t\tb"), "a b");
        assert_eq!(collapse_whitespace("a \t b"), "a b");
        assert_eq!(collapse_whitespace("\t"), " ");
    }

    // === パスプレフィックス除去 ===

    #[test]
    fn test_strip_common_path_prefix_multiple_files() {
        // 同一ディレクトリ → プレフィックスに /src/ を含む
        let input = "/home/user/GitHub/project/src/main.rs:10 error\n/home/user/GitHub/project/src/lib.rs:20 warning";
        let result = strip_common_path_prefix(input);
        assert_eq!(result, "main.rs:10 error\nlib.rs:20 warning");
    }

    #[test]
    fn test_strip_common_path_prefix_different_dirs() {
        let input =
            "/home/user/GitHub/project/src/main.rs:10\n/home/user/GitHub/project/tests/test.rs:20";
        let result = strip_common_path_prefix(input);
        assert_eq!(result, "src/main.rs:10\ntests/test.rs:20");
    }

    #[test]
    fn test_strip_common_path_prefix_single_path_skipped() {
        let input = "/home/user/GitHub/project/src/main.rs:10 error";
        let result = strip_common_path_prefix(input);
        assert_eq!(result, input);
    }

    #[test]
    fn test_strip_common_path_prefix_no_paths() {
        let input = "error: type mismatch";
        let result = strip_common_path_prefix(input);
        assert_eq!(result, input);
    }

    #[test]
    fn test_strip_common_path_prefix_shallow_paths_skipped() {
        // パスごとにスラッシュ2つのみ - プレフィックスが浅すぎて除去不可
        let input = "/usr/file1:10\n/usr/file2:20";
        let result = strip_common_path_prefix(input);
        assert_eq!(result, input);
    }

    #[test]
    fn test_extract_absolute_paths() {
        let text = "error at /home/user/src/main.rs:10:5";
        let paths = extract_absolute_paths(text);
        assert_eq!(paths, vec!["/home/user/src/main.rs"]);
    }

    #[test]
    fn test_extract_absolute_paths_with_arrow() {
        let text = "-->/home/user/src/main.rs:10:5";
        let paths = extract_absolute_paths(text);
        assert_eq!(paths, vec!["/home/user/src/main.rs"]);
    }

    #[test]
    fn test_extract_absolute_paths_with_parens() {
        let text = "/home/user/src/main.ts(10,5): error";
        let paths = extract_absolute_paths(text);
        assert_eq!(paths, vec!["/home/user/src/main.ts"]);
    }

    #[test]
    fn test_common_directory_prefix() {
        let paths = vec!["/a/b/c/file1.rs", "/a/b/d/file2.rs"];
        assert_eq!(common_directory_prefix(&paths), "/a/b/");
    }

    #[test]
    fn test_common_directory_prefix_same_dir() {
        let paths = vec!["/a/b/c/file1.rs", "/a/b/c/file2.rs"];
        assert_eq!(common_directory_prefix(&paths), "/a/b/c/");
    }

    #[test]
    fn test_common_directory_prefix_no_common() {
        let paths = vec!["/a/b/file1.rs", "/c/d/file2.rs"];
        assert_eq!(common_directory_prefix(&paths), "/");
    }

    #[test]
    fn test_normalize_strips_path_prefix() {
        // E2E: 異なるディレクトリ → プレフィックスはプロジェクトルート
        let input = "/home/user/GitHub/project/src/App.tsx:10:5 error\n/home/user/GitHub/project/tests/index.test.tsx:20:3 warning";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "src/App.tsx:10:5 error\ntests/index.test.tsx:20:3 warning"
        );
    }

    // === エッジケースの追加テスト ===

    #[test]
    fn test_common_directory_prefix_empty_input() {
        let paths: Vec<&str> = vec![];
        assert_eq!(common_directory_prefix(&paths), "");
    }

    #[test]
    fn test_common_directory_prefix_single_path() {
        let paths = vec!["/a/b/c/file.rs"];
        // 単一パス: last_slashはイテレーション終了前の最後の '/' まで追跡
        assert_eq!(common_directory_prefix(&paths), "/a/b/c/");
    }

    #[test]
    fn test_common_directory_prefix_identical_paths() {
        let paths = vec!["/a/b/c/file.rs", "/a/b/c/file.rs"];
        assert_eq!(common_directory_prefix(&paths), "/a/b/c/");
    }

    #[test]
    fn test_common_directory_prefix_root_only() {
        let paths = vec!["/foo", "/bar"];
        assert_eq!(common_directory_prefix(&paths), "/");
    }

    #[test]
    fn test_extract_absolute_paths_no_paths() {
        let paths = extract_absolute_paths("no paths here");
        assert!(paths.is_empty());
    }

    #[test]
    fn test_extract_absolute_paths_shallow_path_excluded() {
        // スラッシュ1つのみのパスは除外（2つ以上が必要）
        let paths = extract_absolute_paths("/file:10");
        assert!(paths.is_empty());
    }

    #[test]
    fn test_strip_ansi_codes_multiple_sequences() {
        let input = "\x1b[1m\x1b[31merror\x1b[0m: \x1b[33mwarning\x1b[0m";
        assert_eq!(strip_ansi_codes(input), "error: warning");
    }

    #[test]
    fn test_strip_ansi_codes_incomplete_sequence() {
        // ESCの後に '[' が続かない場合（SS2/SS3等の2文字エスケープシーケンス）
        let input = "text\x1bXmore";
        let result = strip_ansi_codes(input);
        // ESCとそれに続く1文字はエスケープシーケンスとして除去される
        assert_eq!(result, "textmore");
    }

    #[test]
    fn test_strip_ansi_codes_osc_hyperlink() {
        // OSC-8 ハイパーリンク: \x1b]8;;URL\x1b\\TEXT\x1b]8;;\x1b\\
        let input = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "click here");
    }

    #[test]
    fn test_strip_ansi_codes_osc_bel_terminated() {
        // BEL (0x07) で終端する OSC シーケンス
        let input = "before\x1b]0;window title\x07after";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "beforeafter");
    }

    #[test]
    fn test_strip_ansi_codes_mixed_csi_and_osc() {
        // CSI と OSC が混在するケース
        let input = "\x1b[31m\x1b]8;;https://doc.rust-lang.org\x1b\\E0308\x1b]8;;\x1b\\\x1b[0m";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "E0308");
    }

    #[test]
    fn test_strip_ansi_codes_osc_invalid_escape_is_reprocessed_as_escape() {
        // OSC 内で ESC の後に `\` 以外が来た場合、その ESC は消費せず外側のループへ返す。
        // 外側は ESC + 1 文字を通常のエスケープシーケンスとして除去するため、
        // 本文には何も残らない（ESC だけ消えて終端バイトが本文へ漏れる旧挙動は誤り）。
        let input = "before\x1b]0;window title\x1bXafter";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "beforeafter");
    }

    #[test]
    fn test_strip_ansi_codes_osc_unterminated() {
        // BELもSTも無いOSCシーケンスはEOFまで消費される
        let input = "text\x1b]0;unterminated";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "text");
    }

    #[test]
    fn test_strip_ansi_codes_osc_followed_by_csi() {
        // OSC の直後に CSI が続く場合、OSC を閉じたうえで CSI も正しく除去する。
        // OSC 側で ESC を先に消費してしまうと `[0m` が CSI と認識されず本文へ混入し、
        // その行以降の差分行・ソース行・枠線の判定が全て外れる。
        let input = "text\x1b]0;title\x1b[0mmore";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "textmore");
    }

    #[test]
    fn test_strip_ansi_codes_unterminated_osc_does_not_swallow_following_lines() {
        // 終端の無い OSC は BEL / ST 以外の C0 制御文字（ここでは改行）で打ち切る。
        // 打ち切らないと残りの出力を丸ごと飲み込み、後続の診断がエージェントに
        // 一切届かなくなる（lint 通過と誤認される）。
        let input = "\x1b]8;;http://example\nerror: real diagnostic\nmore";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "\nerror: real diagnostic\nmore");
    }

    #[test]
    fn test_collapse_repeated_chars_preserves_source_code_body() {
        // ソース抜粋行のコード本体は装飾圧縮の対象外。
        // HTML コメント終端 `-->` や 4 連以上の `_` を含む識別子が壊れてはいけない。
        assert_eq!(
            collapse_repeated_chars_outside_source_body("3 │ <!-- TODO: fix -->"),
            "3 │ <!-- TODO: fix -->"
        );
        assert_eq!(
            collapse_repeated_chars_outside_source_body("4 │ MY____CONST = 1"),
            "4 │ MY____CONST = 1"
        );
        assert_eq!(
            collapse_repeated_chars_outside_source_body("5 │ | --- | ---- |"),
            "5 │ | --- | ---- |"
        );
        assert_eq!(
            collapse_repeated_chars_outside_source_body("182 | /     loop {"),
            "182 | /     loop {"
        );
        // biome の `旧行 新行 │ text` 形式でも本体を保護する。
        assert_eq!(
            collapse_repeated_chars_outside_source_body("12 13 │ const x = a ---> b;"),
            "12 13 │ const x = a ---> b;"
        );
        // 行番号を持たない行（rustc の位置マーカー・span 下線）は従来どおり圧縮する。
        assert_eq!(
            collapse_repeated_chars_outside_source_body("--> src/main.rs:1:1"),
            "-> src/main.rs:1:1"
        );
        assert_eq!(
            collapse_repeated_chars_outside_source_body("| |_______^"),
            "| |_^"
        );
    }

    #[test]
    fn test_collapse_repeated_chars_preserves_unnumbered_diff_source() {
        // rustfmt --check / ruff format --diff / cargo fmt --check が出す unified diff は
        // 行番号を持たないため `source_line_body_offset` の保護対象外になる。
        // ここでコードを書き換えると、エージェントが存在しない識別子や構文的に
        // 壊れた断片を根拠に修正を書いてしまう。
        assert_eq!(
            collapse_repeated_chars("-const MY____CONST: u32=1;"),
            "-const MY____CONST: u32=1;"
        );
        assert_eq!(
            collapse_repeated_chars("+const MY____CONST: u32 = 1;"),
            "+const MY____CONST: u32 = 1;"
        );
        assert_eq!(
            collapse_repeated_chars(" // tag <!-- note --> end"),
            " // tag <!-- note --> end"
        );
        // 行頭（インデントのみ先行）の位置マーカーは従来どおり圧縮する。
        assert_eq!(
            collapse_repeated_chars("  --> src/main.rs:10:5"),
            "  -> src/main.rs:10:5"
        );
        // 英数字に隣接しない `_` の連続は span 下線なので従来どおり圧縮する。
        assert_eq!(collapse_repeated_chars("| |_______^"), "| |_^");
    }

    #[test]
    fn test_normalize_preserves_formatter_diff_source_code() {
        // E2E: `cargo fmt --check` の diff 出力を通しても識別子・コメントが壊れない。
        let input = "Diff in /tmp/a.rs:1:\n\
                     -const MY____CONST: u32=1;\n\
                     +const MY____CONST: u32 = 1;\n\
                     // tag <!-- note --> end\n";
        let result = normalize_lint_output(input);
        assert!(
            result.contains("MY____CONST"),
            "識別子を書き換えてはいけない: {result}"
        );
        assert!(
            result.contains("<!-- note -->"),
            "コメント終端を壊してはいけない: {result}"
        );
    }

    #[test]
    fn test_normalize_preserves_source_excerpt_whitespace() {
        // インデントと文字列内の空白は診断対象のコードそのものなので維持する。
        let input = "3 │     if enabled:\n4 │         print(\"a  b\")  ";
        assert_eq!(normalize_lint_output(input), input);
    }

    #[test]
    fn test_normalize_preserves_space_separated_symbols_in_source_excerpts() {
        // 矢印や中点が文字列リテラルに含まれる場合は、装飾ではなく実際のコード。
        for prefix in ["3 │", "3 |", "> 3 │", "12 13 │"] {
            for symbols in ["→ → → →", "· · · ·"] {
                let input = format!("{prefix}     let text = \"{symbols}\";  ");
                assert_eq!(normalize_lint_output(&input), input);
            }
        }
    }

    #[test]
    fn test_normalize_preserves_labeled_source_excerpts() {
        // 拡張子フックが先頭行に付けるツール名が、ソース本体の保護を外してはいけない。
        let input = "[formatter] 3 │     let text = \"a  b → → → → · · · ·\";  ";
        assert_eq!(normalize_lint_output(input), input);
    }

    #[test]
    fn test_normalize_preserves_numbered_diff_lines_from_ruff() {
        // ruff の差分は、追加行だけに行番号が付く。削除行・追加行・文脈行のどれも、
        // 字下げと文字列内の空白を含めてコードをそのまま返す。
        let input = "unformatted: File would be reformatted\n  --> demo.py:3:13\n   |\n2  |     try:\n   -         x = \"a    b\" if tag else \"____\"\n3  +         x = (\n4  +             \"a    b\"\n5  +\n6  +             if tag\n17 |     return x\n   |\n";
        assert_eq!(
            normalize_lint_output(input),
            "unformatted: File would be reformatted\n-> demo.py:3:13\n2 |     try:\n-         x = \"a    b\" if tag else \"____\"\n3 +         x = (\n4 +             \"a    b\"\n5 +\n6 +             if tag\n17 |     return x"
        );
    }

    #[test]
    fn test_normalize_preserves_numbered_diff_lines_from_rustc() {
        // rustc / clippy の修正案は、行番号の後ろに `-` / `+` / `~` を置く。
        let input = "help: use the following instead\n   |\n11 -     for i in 0..v.len() { println!(\"{}    ____ {}\", i, v[i]) }\n11 +     for x in &v { println!(\"{}    ____ {}\", 0, x) }\n 4 ~         Some(v) => call(\"<!-- a -->\", \"→ → → →\"),\n   |\n";
        assert_eq!(
            normalize_lint_output(input),
            "help: use the following instead\n11 -     for i in 0..v.len() { println!(\"{}    ____ {}\", i, v[i]) }\n11 +     for x in &v { println!(\"{}    ____ {}\", 0, x) }\n4 ~         Some(v) => call(\"<!-- a -->\", \"→ → → →\"),"
        );
        // 拡張子フックがツール名を付けた後にもう一度正規化しても、同じ結果になる。
        let labeled = "[clippy] 4 ~         Some(v) => call(\"a  b\"),";
        assert_eq!(normalize_lint_output(labeled), labeled);
    }

    #[test]
    fn test_normalize_preserves_absolute_paths_in_numbered_diff() {
        // 修正案のコードに含まれる絶対パスは引数の値なので、診断のパスと一緒に短縮しない。
        let input = "error: invalid path\n --> /work/project/main.rs:2:1\n2 ~ copy(\"/work/project/input\", /work/project/output)\n3 +\n --> /work/project/other.rs:3:1\n";
        assert_eq!(
            normalize_lint_output(input),
            "error: invalid path\n-> main.rs:2:1\n2 ~ copy(\"/work/project/input\", /work/project/output)\n3 +\n-> other.rs:3:1"
        );
    }

    #[test]
    fn test_source_line_body_offset_shapes() {
        // (行, コード本体)。本体が None の行はソース行として扱わない。
        for (line, body) in [
            ("3 │ code", Some(" code")),
            ("129 129 │ code", Some(" code")),
            ("> 3 | a | b", Some(" a | b")),
            ("6 | |     }", Some(" |     }")),
            ("3 |", Some("")),
            ("11 - old", Some(" old")),
            ("3  + new", Some(" new")),
            ("4 ~ new", Some(" new")),
            ("5 +", Some("")),
            ("5 +\r\n", Some("\r\n")),
            ("[ruff] 3 + new", Some(" new")),
            // 行番号が無い、記号の前後に空白が無い、数式・範囲・矢印は差分行ではない。
            ("- old", None),
            ("| |_____^", None),
            ("12-34 lines", None),
            ("3 -->", None),
            ("1 +2", None),
            ("3: 7 error", None),
            ("63 / 212 ( 29%)", None),
            ("", None),
            ("42", None),
        ] {
            assert_eq!(
                source_line_body_offset(line).map(|offset| &line[offset..]),
                body,
                "line: {line:?}"
            );
        }
    }

    #[test]
    fn test_normalize_compresses_indent_and_preserves_source_symbols() {
        // 可視化されたインデントを圧縮しても、後続の文字列リテラルはそのまま残す。
        let input = "[formatter] 3 │ - → → → → let text = \"a  b → → → → · · · ·\";  ";
        let expected = "[formatter] 3 │ - → let text = \"a  b → → → → · · · ·\";  ";
        assert_eq!(normalize_lint_output(input), expected);
    }

    #[test]
    fn test_normalize_preserves_labeled_unified_diff() {
        // ラベル付きの差分ヘッダーでも、続く文脈行・追加行・削除行をコードとして扱う。
        let input = "[formatter] Diff in /tmp/a.rs:1:\n     let text = \"a  b → → → →\";\n-    old();\n+    new();";
        assert_eq!(normalize_lint_output(input), input);
        let input = "[formatter] +    let text = \"a  b → → → →\";  ";
        assert_eq!(normalize_lint_output(input), input);
    }

    #[test]
    fn test_normalize_preserves_unified_diff_whitespace() {
        // formatter の差分行では、空白の違い自体が修正内容になる。
        let input = "Diff in /tmp/a.rs:1:\n-    let text = \"a  b\";\n+    let text = \"a b\";";
        assert_eq!(normalize_lint_output(input), input);
    }

    #[test]
    fn test_normalize_preserves_unified_diff_context_whitespace() {
        // rustfmt の文脈行は先頭 1 文字が差分マーカーで、残りは実際のコード。
        let input = "Diff in /tmp/a.rs:1:\n fn main() {\n     let label = \"a  b\";\n-    println!(\"{}\",label);\n+    println!(\"{}\", label);\n }";
        assert_eq!(normalize_lint_output(input), input);
    }

    #[test]
    fn test_normalize_preserves_blank_diff_context_lines() {
        // 空白だけの文脈行もコード。複数行文字列内では空行数と空白が値を決める。
        for header in ["Diff in sample.rs:1:", "@@ -1,7 +1,7 @@"] {
            for label in ["", "[formatter] "] {
                let input = format!(
                    "{label}{header}\n const TEXT: &str = \"alpha\n \n \n  \t \n omega\";\n-old();\n+new();\n "
                );
                assert_eq!(normalize_lint_output(&input), input);
                // 拡張子フックはツール名を付けた後にもう一度正規化する。
                assert_eq!(normalize_lint_output(&normalize_lint_output(&input)), input);
                assert_eq!(normalize_lint_output(&input.replace('\n', "\r\n")), input);
            }
        }
    }

    #[test]
    fn test_normalize_resumes_prose_compression_after_unified_diff() {
        // hunk 終了後の通常の診断行には、従来の空白圧縮を再適用する。
        let input = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n  let text = \"a  b\";\n-    old();\n+    new();\nwarning:   inspect result";
        let expected = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n  let text = \"a  b\";\n-    old();\n+    new();\nwarning: inspect result";
        assert_eq!(normalize_lint_output(input), expected);
    }

    #[test]
    fn test_strip_ansi_codes_empty_input() {
        assert_eq!(strip_ansi_codes(""), "");
    }

    #[test]
    fn test_strip_ansi_codes_only_escape() {
        // ESCだけの入力
        let result = strip_ansi_codes("\x1b");
        assert_eq!(result, "");
    }

    #[test]
    fn test_normalize_only_blank_lines() {
        let input = "\n\n\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, "");
    }

    #[test]
    fn test_normalize_leading_blank_lines_suppressed() {
        let input = "\n\nerror: foo";
        let result = normalize_lint_output(input);
        assert_eq!(result, "error: foo");
    }

    // === truncate_output テスト ===

    #[test]
    fn test_truncate_output_within_limit() {
        let input = "short text";
        assert_eq!(truncate_output(input, 1000), "short text");
    }

    #[test]
    fn test_truncate_output_exact_limit() {
        let input = "a".repeat(1000);
        assert_eq!(truncate_output(&input, 1000), input);
    }

    #[test]
    fn test_truncate_output_exceeds_limit() {
        let input = "a".repeat(1500);
        let result = truncate_output(&input, 1000);
        assert!(result.chars().count() <= 1000);
        assert!(result.ends_with("... (truncated)"));
    }

    #[test]
    fn test_truncate_output_zero_means_unlimited() {
        let input = "a".repeat(10000);
        assert_eq!(truncate_output(&input, 0), input);
    }

    #[test]
    fn test_truncate_output_utf8_chars() {
        // 日本語文字で文字数ベースの切り詰めを確認
        let input = "あ".repeat(500); // 500文字, 1500バイト
        let result = truncate_output(&input, 100);
        assert!(result.ends_with("... (truncated)"));
        assert!(result.chars().count() <= 100);
    }

    #[test]
    fn test_truncate_output_empty_input() {
        assert_eq!(truncate_output("", 1000), "");
    }

    // === truncate_output 境界ケーステスト ===

    #[test]
    fn test_truncate_output_max_length_equals_suffix_char_count() {
        // サフィックス文字数（16文字）ちょうどの場合はサフィックスなしで切り詰め
        let input = "abcdefghijklmnopqrstuvwxyz";
        let result = truncate_output(input, 16);
        assert_eq!(result, "abcdefghijklmnop");
        assert!(result.chars().count() <= 16);
    }

    #[test]
    fn test_truncate_output_max_length_less_than_suffix() {
        // サフィックス文字数未満の場合もサフィックスなしで切り詰め
        let input = "abcdefghijklmnopqrstuvwxyz";
        let result = truncate_output(input, 5);
        assert_eq!(result, "abcde");
        assert!(result.chars().count() <= 5);
    }

    #[test]
    fn test_truncate_output_max_length_one() {
        let result = truncate_output("hello", 1);
        assert_eq!(result, "h");
    }

    #[test]
    fn test_truncate_output_small_max_length_multibyte() {
        // 文字数ベースの切り詰め: 3文字まで許可 → 3文字残る
        assert_eq!(truncate_output("あいうえお", 3), "あいう");
        // 1文字まで
        assert_eq!(truncate_output("あいうえお", 1), "あ");
        // 4文字まで
        assert_eq!(truncate_output("あいうえお", 4), "あいうえ");
    }

    #[test]
    fn test_truncate_output_emoji_4byte() {
        // 4バイト絵文字でも文字数ベースで正しく切り詰められる
        let input = "🎉🎊🎈🎁🎂🎃🎄🎅🎆🎇🎋🎌🎍🎎🎏🎐🎑🎒🎓🎠";
        let result = truncate_output(input, 5);
        assert_eq!(result.chars().count(), 5);
        assert_eq!(result, "🎉🎊🎈🎁🎂");
    }

    #[test]
    fn test_truncate_output_mixed_ascii_multibyte() {
        // ASCII と日本語の混在
        let input = "error: 型の不一致が発生しました。expected `u32`, got `String`";
        let result = truncate_output(input, 20);
        assert!(result.chars().count() <= 20);
    }

    #[test]
    fn test_truncate_output_fastpath_ascii() {
        // ASCII のみの場合、バイト長チェックで早期リターンする
        let input = "a".repeat(999);
        let result = truncate_output(&input, 1000);
        assert_eq!(result, input);
    }

    // === truncate_output 追加テスト ===

    #[test]
    fn test_truncate_output_ascii_within_limit() {
        // 制限内のテキストはそのまま返される
        let input = "hello world";
        assert_eq!(truncate_output(input, 100), "hello world");
    }

    #[test]
    fn test_truncate_output_ascii_exceeds_limit() {
        // 制限超過時はサフィックス付きで切り詰められる
        let input = "a".repeat(50);
        let result = truncate_output(&input, 30);
        // サフィックス "\n... (truncated)" は16文字 → 30 - 16 = 14文字保持
        let expected = format!("{}\n... (truncated)", "a".repeat(14));
        assert_eq!(result, expected);
        assert_eq!(result.chars().count(), 30);
    }

    #[test]
    fn test_truncate_output_multibyte_chars() {
        // 日本語テキストが文字境界で正しく切り詰められる
        let input = "あいうえお"; // 5文字
        let result = truncate_output(input, 3);
        // max_length(3) <= suffix_chars(16) なのでサフィックスなし
        assert_eq!(result, "あいう");
    }

    #[test]
    fn test_truncate_output_emoji() {
        // 絵文字を含むテキストが文字数ベースで正しく切り詰められる
        let input = "hello 🎉🎊🎈"; // 9文字
        let result = truncate_output(input, 8);
        // max_length(8) <= suffix_chars(16) なのでサフィックスなし
        assert_eq!(result, "hello 🎉🎊");
        assert_eq!(result.chars().count(), 8);
    }

    #[test]
    fn test_truncate_output_zero_limit() {
        // max_length 0 は無制限を意味し、テキストはそのまま返される
        let input = "some text";
        assert_eq!(truncate_output(input, 0), "some text");
    }

    #[test]
    fn test_truncate_output_empty_input_returns_empty() {
        // 空文字列は空文字列を返す
        assert_eq!(truncate_output("", 10), "");
        assert_eq!(truncate_output("", 0), "");
    }

    // === join_tool_outputs テスト ===

    fn outputs(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn test_join_tool_outputs_within_budget_matches_whole_normalization() {
        // 収まるときは、つないだ全体を正規化した結果（ツールをまたぐ重複の除去を含む）を返す。
        let items = outputs(&[
            "[a] x.py:1:1  bad\nhelp: Remove it",
            "[b] y.py:2:1  bad\nhelp: Remove it",
        ]);
        let expected = "[a] x.py:1:1 bad\nhelp: Remove it\n[b] y.py:2:1 bad";
        for budget in [None, Some(1000), Some(expected.chars().count())] {
            assert_eq!(join_tool_outputs(&items, "\n", budget), expected);
        }
        assert_eq!(join_tool_outputs(&[], "\n", Some(10)), "");
    }

    #[test]
    fn test_join_tool_outputs_gives_unused_share_to_long_outputs() {
        // 短い出力は全文を残し、余った分は長い出力で等分する。順番は変えない。
        let long_a = format!("[a] {}", "あ".repeat(2000));
        let long_c = format!("[c] {}", "い".repeat(3000));
        let items = outputs(&[&long_a, "[b] short", &long_c]);
        let result = join_tool_outputs(&items, "\n\n", Some(1000));

        let sections: Vec<&str> = result.split("\n\n").collect();
        assert_eq!(sections.len(), 3);
        assert!(sections[0].starts_with("[a] あ") && sections[0].ends_with("\n... (truncated)"));
        assert_eq!(sections[1], "[b] short");
        assert!(sections[2].starts_with("[c] い") && sections[2].ends_with("\n... (truncated)"));
        let lengths: Vec<usize> = sections.iter().map(|s| s.chars().count()).collect();
        assert_eq!(result.chars().count(), 1000, "上限を使い切る: {lengths:?}");
        assert!(lengths[0].abs_diff(lengths[2]) <= 1, "{lengths:?}");
    }

    #[test]
    fn test_join_tool_outputs_omits_outputs_that_would_be_unreadable() {
        // 10 個を等分すると 1 つ 100 文字に満たない。読める長さで並べ、残りは数だけを書く。
        let items: Vec<String> = (1..=10)
            .map(|i| format!("[tool{i}] {}", "x".repeat(500)))
            .collect();
        let result = join_tool_outputs(&items, "\n", Some(1000));

        assert!(result.chars().count() <= 1000);
        assert_eq!(result.matches("[tool").count(), 4, "{result}");
        assert!(
            result.ends_with("\n... (and 6 more outputs omitted)"),
            "{result}"
        );
        for section in result.split("\n[tool").take(4) {
            assert!(section.chars().count() >= MIN_SHARED_OUTPUT_LENGTH - "\n[tool".len());
        }
    }

    #[test]
    fn test_join_tool_outputs_reserves_only_the_displayed_omission_count() {
        // 全 10 件でも、省略するのは 9 件。ちょうど入る省略表示を桁数の差で落とさない。
        let items = vec!["語".repeat(500); 10];
        let note = "\n... (and 9 more outputs omitted)";
        let limit = MIN_SHARED_OUTPUT_LENGTH + note.chars().count();
        let expected = truncate_output(&items[0], MIN_SHARED_OUTPUT_LENGTH) + note;
        assert_eq!(join_tool_outputs(&items, "\n", Some(limit)), expected);
        assert_eq!(
            join_tool_outputs(&items, "\n", Some(limit - 1)),
            truncate_output(&items[0], limit - 1)
        );
    }

    #[test]
    fn test_join_tool_outputs_with_tiny_budget_keeps_the_beginning() {
        // 分けると何も読めない上限では、従来どおり全体の先頭だけを残す。
        let items = outputs(&[&"a".repeat(300), &"b".repeat(300)]);
        assert_eq!(join_tool_outputs(&items, "\n", Some(0)), "");
        assert_eq!(join_tool_outputs(&items, "\n", Some(5)), "aaaaa");
        assert_eq!(
            join_tool_outputs(&items, "\n", Some(30)),
            format!("{}\n... (truncated)", "a".repeat(14))
        );
    }

    #[test]
    fn test_join_tool_outputs_never_exceeds_budget() {
        // 出力の数・長さ・上限の組み合わせを変えても、上限を超えず、2 回目の正規化でも変わらない。
        for count in 1..=12usize {
            for seed in 0..7usize {
                let items: Vec<String> = (0..count)
                    .map(|i| format!("[t{i}] {}", "語".repeat((i * 97 + seed * 131) % 700)))
                    .collect();
                for budget in [1, 16, 17, 40, 199, 200, 235, 401, 640, 1000, 5000] {
                    let result = join_tool_outputs(&items, "\n", Some(budget));
                    assert!(
                        result.chars().count() <= budget,
                        "count={count} seed={seed} budget={budget}: {}",
                        result.chars().count()
                    );
                    assert_eq!(normalize_lint_output(&result), result);
                }
            }
        }
    }

    // === strip_ansi_codes 追加テスト ===

    #[test]
    fn test_strip_ansi_codes_256_color() {
        // 256色エスケープシーケンスの除去
        let input = "\x1b[38;5;196mred\x1b[0m";
        assert_eq!(strip_ansi_codes(input), "red");
    }

    #[test]
    fn test_strip_ansi_codes_truecolor() {
        // 24ビットTrueColorエスケープシーケンスの除去
        let input = "\x1b[38;2;255;0;0mred\x1b[0m";
        assert_eq!(strip_ansi_codes(input), "red");
    }

    #[test]
    fn test_strip_ansi_codes_multiple_params() {
        // 複数パラメータ（太字+赤+下線）のCSIシーケンス除去
        let input = "\x1b[1;31;4mbold red underline\x1b[0m";
        assert_eq!(strip_ansi_codes(input), "bold red underline");
    }

    #[test]
    fn test_strip_ansi_codes_empty_params() {
        // パラメータなしのCSIシーケンス（ESC [ m）も正しく除去される
        let input = "\x1b[mtext";
        assert_eq!(strip_ansi_codes(input), "text");
    }

    // === normalize_lint_output 追加テスト ===

    #[test]
    fn test_normalize_leading_blank_lines_removed() {
        // 先頭の空行が除去されることを確認
        let input = "\n\n\n  error: something failed\n  at line 42";
        let result = normalize_lint_output(input);
        // 先頭に空行が残らない
        assert!(!result.starts_with('\n'));
        assert_eq!(result, "error: something failed\nat line 42");
    }

    // === common_directory_prefix マルチバイトパステスト ===

    #[test]
    fn test_common_directory_prefix_multibyte_directory() {
        // マルチバイト文字を含むディレクトリパスでも正しく動作する
        let paths = vec![
            "/Users/田中/project/src/main.rs",
            "/Users/田中/project/tests/test.rs",
        ];
        assert_eq!(common_directory_prefix(&paths), "/Users/田中/project/");
    }

    #[test]
    fn test_common_directory_prefix_multibyte_diverge_at_dir() {
        // マルチバイト文字のディレクトリ名が異なる場合
        let paths = vec!["/home/太郎/code/file.rs", "/home/花子/code/file.rs"];
        assert_eq!(common_directory_prefix(&paths), "/home/");
    }

    #[test]
    fn test_common_directory_prefix_emoji_directory() {
        // 絵文字を含むディレクトリ名
        let paths = vec!["/data/🎉project/src/a.rs", "/data/🎉project/src/b.rs"];
        assert_eq!(common_directory_prefix(&paths), "/data/🎉project/src/");
    }

    // === extract_absolute_paths 追加テスト ===

    #[test]
    fn test_extract_absolute_paths_multiple() {
        let text = "/usr/src/main.rs:10 and /usr/src/lib.rs:20";
        let paths = extract_absolute_paths(text);
        assert_eq!(paths, vec!["/usr/src/main.rs", "/usr/src/lib.rs"]);
    }

    #[test]
    fn test_extract_absolute_paths_no_deep_path() {
        // スラッシュ1つだけのパスは除外
        let text = "/tmp:10";
        let paths = extract_absolute_paths(text);
        assert!(paths.is_empty());
    }

    // === strip_ansi_codes CSI境界テスト ===

    #[test]
    fn test_strip_ansi_codes_csi_unterminated() {
        // CSIシーケンスが終端なしで入力が終わる場合
        let input = "text\x1b[31";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "text");
    }

    #[test]
    fn test_strip_ansi_codes_csi_empty_sequence() {
        // CSI直後に終端文字が来る場合（ESC [ @）
        let input = "text\x1b[@more";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "textmore");
    }

    // === normalize_lint_output E2E テスト ===

    #[test]
    fn test_normalize_complex_rust_output() {
        // Rust コンパイラ出力に似た複雑な入力
        let input = "\x1b[1;31merror[E0308]\x1b[0m: mismatched types\n  \x1b[1;34m-->\x1b[0m /Users/dev/project/src/main.rs:10:5\n   |\n10 |     let x: u32 = \"hello\";\n   |                  ^^^^^^^ expected `u32`, found `&str`";
        let result = normalize_lint_output(input);
        // ANSI除去されること
        assert!(!result.contains("\x1b["));
        // エラー情報が保持されること
        assert!(result.contains("error[E0308]"));
        assert!(result.contains("mismatched types"));
    }

    #[test]
    fn test_normalize_whitespace_only_lines() {
        // スペースのみの行は空行として扱われる
        let input = "line1\n   \n   \nline2";
        let result = normalize_lint_output(input);
        assert_eq!(result, "line1\n\nline2");
    }

    // === truncate_output サフィックス境界テスト ===

    #[test]
    fn test_truncate_output_suffix_exactly_fits() {
        // max_length がサフィックス文字数+1のとき、1文字+サフィックスで出力される
        let suffix = "\n... (truncated)"; // 16文字
        let input = "abcdefghijklmnopqrstuvwxyz"; // 26文字
        let result = truncate_output(input, 17);
        assert_eq!(result, format!("a{}", suffix));
        assert_eq!(result.chars().count(), 17);
    }

    // === truncate_output マルチバイト文字テスト ===

    #[test]
    fn test_truncate_output_multibyte_within_limit() {
        // マルチバイト文字（3バイト/文字）で文字数がmax_length以下なら切り詰めない
        let input = "あいうえお"; // 5文字, 15バイト
        let result = truncate_output(input, 10);
        assert_eq!(result, "あいうえお");
    }

    #[test]
    fn test_truncate_output_emoji_within_limit() {
        // エモジ（4バイト/文字）で文字数がmax_length以下なら切り詰めない
        let input = "😀😀😀"; // 3文字, 12バイト
        let result = truncate_output(input, 5);
        assert_eq!(result, "😀😀😀");
    }

    #[test]
    fn test_truncate_output_multibyte_exceeds_limit() {
        // マルチバイト文字で文字数がmax_lengthを超える場合は切り詰める
        // サフィックス "\n... (truncated)" は16文字なので、max_length=20 で確認
        let input = "あいうえおかきくけこさしすせそたちつてと"; // 20文字
        let result = truncate_output(input, 10);
        // max_length=10 < サフィックス長16 のため、サフィックスなしで10文字に切り詰め
        assert_eq!(result.chars().count(), 10);
        assert_eq!(result, "あいうえおかきくけこ");
    }

    #[test]
    fn test_truncate_output_max_length_equals_suffix_length() {
        // max_length がサフィックス長と同じ場合、サフィックスなしで切り詰め
        let input = "abcdefghijklmnopqrstuvwxyz"; // 26文字
        let suffix_len = "\n... (truncated)".chars().count(); // 16
        let result = truncate_output(input, suffix_len);
        assert_eq!(result.chars().count(), suffix_len);
        assert!(!result.contains("truncated"));
    }

    #[test]
    fn test_truncate_output_max_length_one_no_suffix() {
        // max_length = 1 の場合、サフィックスが収まらないので文字だけ切り詰め
        let input = "abcdef";
        let result = truncate_output(input, 1);
        assert_eq!(result, "a");
    }

    // === strip_ansi_codes 不正シーケンステスト ===

    #[test]
    fn test_strip_ansi_codes_unterminated_csi() {
        // 終端文字なしの CSI シーケンス（入力が途中で終了）
        let input = "text\x1b[31";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "text");
    }

    #[test]
    fn test_strip_ansi_codes_unterminated_osc() {
        // BEL も ST もなしの OSC シーケンス（入力が途中で終了）
        let input = "text\x1b]8;;url";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "text");
    }

    #[test]
    fn test_strip_ansi_codes_bare_escape_at_end() {
        // 文字列末尾の孤立 ESC
        let input = "text\x1b";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "text");
    }

    #[test]
    fn test_strip_ansi_codes_consecutive_escape_sequences() {
        // 連続する複数の ANSI シーケンス
        let input = "\x1b[1m\x1b[31m\x1b[4mhello\x1b[0m";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "hello");
    }

    // === normalize_lint_output エッジケース ===

    #[test]
    fn test_normalize_lint_output_empty_input() {
        assert_eq!(normalize_lint_output(""), "");
    }

    #[test]
    fn test_normalize_lint_output_only_whitespace() {
        assert_eq!(normalize_lint_output("   \n  \t  \n  "), "");
    }

    #[test]
    fn test_normalize_lint_output_single_path_no_stripping() {
        // 絶対パスが1つだけの場合はプレフィックス除去しない
        let input = "error: /Users/dev/project/src/main.rs:10: type error";
        let result = normalize_lint_output(input);
        assert!(result.contains("/Users/dev/project/src/main.rs"));
    }

    // === strip_ansi_codes の追加エッジケーステスト ===

    #[test]
    fn test_strip_ansi_codes_csi_only_bracket() {
        // ESC [ だけで入力が終了する場合
        let input = "before\x1b[";
        let result = strip_ansi_codes(input);
        assert_eq!(result, "before", "ESC [ のみでもパニックしないこと");
    }

    #[test]
    fn test_strip_ansi_codes_256color_sequence() {
        // 256色のCSIシーケンス（中間バイトが多い）
        let input = "\x1b[38;5;196mred text\x1b[0m";
        let result = strip_ansi_codes(input);
        assert_eq!(
            result, "red text",
            "256色CSIシーケンスが正しく除去されること"
        );
    }

    // === 繰り返し装飾文字の圧縮テスト ===

    #[test]
    fn test_collapse_repeated_chars_4_or_more() {
        assert_eq!(collapse_repeated_chars("===="), "=");
        assert_eq!(collapse_repeated_chars("...................."), ".");
        assert_eq!(collapse_repeated_chars("─────"), "─");
        assert_eq!(collapse_repeated_chars("━━━━━"), "━");
        assert_eq!(collapse_repeated_chars("------"), "-");
        assert_eq!(collapse_repeated_chars("······"), "·");
        assert_eq!(collapse_repeated_chars("→→→→→→"), "→");
        // ruff / clippy / rust の lint 出力で使われる範囲マーカー
        assert_eq!(collapse_repeated_chars("^^^^"), "^");
        assert_eq!(collapse_repeated_chars("^^^^^^^^^^^^"), "^");
    }

    #[test]
    fn test_collapse_repeated_chars_preserves_3_or_less() {
        // 行末以外の短い繰り返しは維持する
        assert_eq!(collapse_repeated_chars("Wait... what?"), "Wait... what?");
        assert_eq!(collapse_repeated_chars("---"), "---");
        assert_eq!(collapse_repeated_chars("=="), "==");
        assert_eq!(collapse_repeated_chars("text == value"), "text == value");
    }

    #[test]
    fn test_collapse_repeated_chars_compresses_trailing_ellipsis() {
        assert_eq!(
            collapse_repeated_chars("Using attach strategy..."),
            "Using attach strategy."
        );
        assert_eq!(collapse_repeated_chars("..."), ".");
    }

    #[test]
    fn test_collapse_repeated_chars_mixed_text() {
        assert_eq!(
            collapse_repeated_chars("= Starting migration ="),
            "= Starting migration ="
        );
        assert_eq!(
            collapse_repeated_chars("==== Starting migration ===="),
            "= Starting migration ="
        );
        assert_eq!(
            collapse_repeated_chars(".  63 / 212 ( 29%)"),
            ".  63 / 212 ( 29%)"
        );
    }

    #[test]
    fn test_collapse_repeated_chars_ignores_non_decorative() {
        // 装飾文字以外は対象外
        assert_eq!(collapse_repeated_chars("aaaaa"), "aaaaa");
        // `#` は markdown 見出し、`*` は markdown 強調と用法が重なるため装飾扱いしない
        assert_eq!(collapse_repeated_chars("#####"), "#####");
        assert_eq!(collapse_repeated_chars("*****"), "*****");
    }

    #[test]
    fn test_collapse_repeated_chars_arrow_marker() {
        // rustc の位置マーカー `-->` を `->` に圧縮
        assert_eq!(collapse_repeated_chars("-->"), "->");
        assert_eq!(collapse_repeated_chars("--->"), "->");
        assert_eq!(collapse_repeated_chars("---->"), "->");
        // 周囲に文字があっても矢印部分のみ圧縮
        assert_eq!(
            collapse_repeated_chars("  --> src/main.rs:10:5"),
            "  -> src/main.rs:10:5"
        );
    }

    #[test]
    fn test_collapse_repeated_chars_arrow_preserves_single_hyphen_arrow() {
        // 単一ハイフンの `->`（Rust の関数戻り型等）は圧縮対象外で保持
        assert_eq!(
            collapse_repeated_chars("fn foo() -> u32"),
            "fn foo() -> u32"
        );
        assert_eq!(collapse_repeated_chars("->"), "->");
    }

    #[test]
    fn test_collapse_repeated_chars_double_hyphen_not_followed_by_gt() {
        // `--` の直後が `>` でなければ通常ルール（4回以上で圧縮）が適用される
        assert_eq!(collapse_repeated_chars("--feature"), "--feature");
        assert_eq!(collapse_repeated_chars("a -- b"), "a -- b");
    }

    #[test]
    fn test_normalize_collapses_rustc_location_marker() {
        // E2E: rustc 出力に頻出する `--> path:line:col` が `-> path:line:col` になる
        let input = "error[E0308]: mismatched types\n  --> src/main.rs:10:5";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "error[E0308]: mismatched types\n-> src/main.rs:10:5"
        );
    }

    #[test]
    fn test_collapse_repeated_chars_caret_marker() {
        // 単体の caret や2-3個の連続は維持（XOR 演算子等の用法を破壊しない）
        assert_eq!(collapse_repeated_chars("a ^ b"), "a ^ b");
        assert_eq!(collapse_repeated_chars("^^^"), "^^^");
        // 行内の長い caret マーカーも圧縮対象
        assert_eq!(collapse_repeated_chars("| ^^^^^^"), "| ^");
    }

    #[test]
    fn test_collapse_repeated_chars_underscore_span_marker() {
        // rustc/ruff/biome のマルチライン span 下線 `| |_____^` を圧縮（範囲マーカー対策）
        assert_eq!(collapse_repeated_chars("| |_______^"), "| |_^");
        assert_eq!(
            collapse_repeated_chars("| |_______________________________^"),
            "| |_^"
        );
        // snake_case 識別子の区切り（1〜2 連続）は保持する
        assert_eq!(collapse_repeated_chars("MID_MONTH_DAY"), "MID_MONTH_DAY");
        assert_eq!(collapse_repeated_chars("__init__"), "__init__");
        // 3 連続以下は保持、4 連続以上で圧縮
        assert_eq!(collapse_repeated_chars("a___b"), "a___b");
        assert_eq!(collapse_repeated_chars("____"), "_");
    }

    #[test]
    fn test_collapse_repeated_chars_empty() {
        assert_eq!(collapse_repeated_chars(""), "");
    }

    #[test]
    fn test_normalize_collapses_long_decorative_chars() {
        // E2E: normalize_lint_output で装飾文字が圧縮される
        let input = "error\n============================\ntype mismatch\n....................";
        let result = normalize_lint_output(input);
        assert_eq!(result, "error\n=\ntype mismatch\n.");
    }

    #[test]
    fn test_normalize_progress_bar_compression() {
        let input = "Using attach strategy to execute scripts...\n==== Starting migration for: 3.8.0.rc001 ====\n...............................................................  63 / 212 ( 29%)";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "Using attach strategy to execute scripts.\n= Starting migration for: 3.8.0.rc001 =\n. 63 / 212 ( 29%)"
        );
    }

    #[test]
    fn test_normalize_biome_box_drawing_separator() {
        let input = "biome.jsonc:2:13 deserialize ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n\n  i The configuration schema version does not match the CLI version 2.4.13";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "biome.jsonc:2:13 deserialize ━\n\ni The configuration schema version does not match the CLI version 2.4.13"
        );
    }

    // === 診断枠線（frame line）除去テスト ===

    #[test]
    fn test_is_diagnostic_frame_line_basic() {
        // 枠線・キャレットのみの行は frame line
        assert!(is_diagnostic_frame_line("|"));
        assert!(is_diagnostic_frame_line("│"));
        assert!(is_diagnostic_frame_line("| ^"));
        assert!(is_diagnostic_frame_line("│ ^"));
        assert!(is_diagnostic_frame_line("^"));
        assert!(is_diagnostic_frame_line("| | ^"));
        // Box Drawing 文字のみのバナー枠・区切り線も frame line
        assert!(is_diagnostic_frame_line("╭─╮"));
        assert!(is_diagnostic_frame_line("╰─╯"));
        assert!(is_diagnostic_frame_line("│ │"));
        assert!(is_diagnostic_frame_line("┌──┐"));
        assert!(is_diagnostic_frame_line("└──┘"));
        assert!(is_diagnostic_frame_line("─"));
        assert!(is_diagnostic_frame_line("━"));
        // rustc/clippy のマルチライン span 下線 `| |_____^` が圧縮された後の
        // `| |_^` のようなアンダースコア装飾行も frame line
        assert!(is_diagnostic_frame_line("| |_^"));
        assert!(is_diagnostic_frame_line("_"));
        // 英数字を含む行は frame line ではない
        assert!(!is_diagnostic_frame_line("| ^ expected u32"));
        assert!(!is_diagnostic_frame_line("10 | let x = 1;"));
        assert!(!is_diagnostic_frame_line("error: foo"));
        assert!(!is_diagnostic_frame_line("│ Update available! │"));
        // アンダースコアを含んでも英数字があれば frame line ではない（snake_case 等）
        assert!(!is_diagnostic_frame_line("__init__"));
        assert!(!is_diagnostic_frame_line("10 | foo_bar();"));
        // `-` を含む Markdown テーブル区切りは保持対象
        assert!(!is_diagnostic_frame_line("| --- |"));
        // 空文字列は対象外
        assert!(!is_diagnostic_frame_line(""));
    }

    #[test]
    fn test_normalize_removes_pnpm_update_banner_frame() {
        // pnpm の更新通知バナー。枠線行（╭─╮ / │ │ / ╰─╯）は除去され、
        // 本文行（│ Update available! ... │）は保持される。
        let input = "Stop hook failed: pnpm exec tsc --noEmit\n╭─────────────────────────────╮\n│                             │\n│ Update available! 11.5.2 → 11.5.3. │\n│ To update, run: corepack use pnpm@11.5.3 │\n│                             │\n╰─────────────────────────────╯\nsrc/app.ts(1,1): error TS2304";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains('╭'),
            "top frame should be removed: {result}"
        );
        assert!(
            !result.contains('╰'),
            "bottom frame should be removed: {result}"
        );
        assert!(
            result.contains("Update available!"),
            "banner body should be kept: {result}"
        );
        assert!(
            result.contains("error TS2304"),
            "diagnostics should be kept: {result}"
        );
    }

    #[test]
    fn test_normalize_collapses_cargo_blocking_lines() {
        // cargo がロック待ち中に繰り返す Blocking 行は4行目以降が集約される
        let input = "Blocking waiting for file lock on package cache\nBlocking waiting for file lock on package cache\nBlocking waiting for file lock on package cache\nBlocking waiting for file lock on package cache\nBlocking waiting for file lock on build directory\nerror: build failed";
        let result = normalize_lint_output(input);
        let blocking_count = result.matches("Blocking waiting").count();
        assert_eq!(
            blocking_count, 3,
            "only first 3 Blocking lines kept: {result}"
        );
        assert!(result.contains("+2 Blocking lines"), "{result}");
        assert!(result.contains("error: build failed"), "{result}");
    }

    #[test]
    fn test_normalize_removes_ruff_caret_frame_lines() {
        // ruff スタイルの診断ブロック。`|` 区切り行と `| ^` キャレット行は除去され、
        // 見出し・位置ヘッダ・コード行は保持される。
        let input = "F401 unused import\n--> src/foo.py:1:8\n|\n1 | import os\n| ^^^^^^^^^\n|";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "F401 unused import\n-> src/foo.py:1:8\n1 | import os"
        );
    }

    #[test]
    fn test_normalize_removes_biome_pipe_frame_lines() {
        // biome の `│` 単独行・キャレット行を除去する。
        let input = "src/main.ts:1:7 lint/correctness/noUnusedVariables\n│\n1 │ const x = 1;\n│ ^";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "src/main.ts:1:7 lint/correctness/noUnusedVariables\n1 │ const x = 1;"
        );
    }

    #[test]
    fn test_normalize_removes_ruff_ruleset_incompatibility_warning() {
        // ruff が毎回出力する「ルール同士が非互換」設定警告は除去し、
        // 実際のコード診断は保持する。
        let input = "warning: `incorrect-blank-line-before-class` (D203) and `no-blank-line-before-class` (D211) are incompatible. Ignoring `incorrect-blank-line-before-class`.\n\
warning: `multi-line-summary-first-line` (D212) and `multi-line-summary-second-line` (D213) are incompatible. Ignoring `multi-line-summary-second-line`.\n\
undocumented-public-module: Missing docstring in public module\n\
--> probe.py:1:1";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("are incompatible"),
            "ruleset incompatibility warnings should be removed: {result:?}"
        );
        assert!(
            result.contains("undocumented-public-module: Missing docstring in public module"),
            "code diagnostics must be preserved: {result:?}"
        );
    }

    #[test]
    fn test_normalize_preserves_real_code_warning() {
        // 「warning:」で始まっても、コード自体の診断（非互換設定警告ではない）は保持する。
        let input = "warning: unused variable: `x`\n--> src/main.rs:2:9";
        let result = normalize_lint_output(input);
        assert!(
            result.contains("warning: unused variable: `x`"),
            "real code warnings must be preserved: {result:?}"
        );
    }

    #[test]
    fn test_normalize_preserves_caret_line_with_label() {
        // ラベル付きキャレット行（rustc）はテキストを含むため保持する。
        let input = "error[E0308]: mismatched types\n--> src/main.rs:10:18\n|\n10 | let x: u32 = \"hi\";\n| ^^^^ expected u32, found &str";
        let result = normalize_lint_output(input);
        // `|` 単独行は除去、ラベル付きキャレット行は保持
        assert!(!result.contains("\n|\n"));
        assert!(result.contains("expected u32, found &str"));
        assert!(result.contains("10 | let x: u32 = \"hi\";"));
    }

    #[test]
    fn test_normalize_preserves_pipe_in_content_lines() {
        // パイプを含むが英数字もある行（テーブル・コード）は保持する。
        let input = "| Col A | Col B |\n| --- | --- |\nlet r = a | b;";
        let result = normalize_lint_output(input);
        assert!(result.contains("| Col A | Col B |"));
        assert!(result.contains("| --- | --- |"));
        assert!(result.contains("let r = a | b;"));
    }

    // === パスコンテキスト置換テスト ===

    #[test]
    fn test_strip_common_path_prefix_context_only() {
        // プレフィックス直後にパス文字が続く場合のみ除去
        let input =
            "/home/user/GitHub/project/src/main.rs:10\n/home/user/GitHub/project/src/lib.rs:20";
        let result = strip_common_path_prefix(input);
        assert_eq!(result, "main.rs:10\nlib.rs:20");
    }

    #[test]
    fn test_strip_common_path_prefix_non_path_context_preserved() {
        // プレフィックスの直後がスペースや改行等の場合は除去しない
        // このケースでは2パス抽出 → 共通プレフィックスは /home/user/GitHub/project/
        // 「see /home/user/GitHub/project/ 」の直後がスペースなので除去しない
        let input = "/home/user/GitHub/project/src/main.rs:10\n/home/user/GitHub/project/tests/test.rs:20\nsee /home/user/GitHub/project/ for details";
        let result = strip_common_path_prefix(input);
        assert!(result.contains("see /home/user/GitHub/project/ for details"));
        assert!(result.contains("src/main.rs:10"));
    }

    #[test]
    fn test_strip_common_path_prefix_embedded_substring_preserved() {
        // 共通プレフィックスが非パス文字列中の偶発的な部分文字列として現れた場合、
        // 中身を破壊してはいけない（直前が英数字なのでパス境界ではない）。
        // 回帰テスト: かつては直前文字を検査せず除去し、「foo/foo/bar/extra」が
        // 「fooextra」に破壊された。
        let input = "/foo/bar/main.rs:10\n/foo/bar/lib.rs:20\nfoo/foo/bar/extra";
        let result = strip_common_path_prefix(input);
        assert!(
            result.contains("foo/foo/bar/extra"),
            "非パス文脈の部分文字列が破壊された: {}",
            result
        );
        assert!(result.contains("main.rs:10"));
        assert!(result.contains("lib.rs:20"));
    }

    // === collapse_repeated_chars 追加の境界条件 ===

    #[test]
    fn test_collapse_repeated_chars_trailing_ellipsis_with_following_text_after_newline() {
        // 「行末」判定はあくまで chars.peek() == None なので、行が連続しても分割は呼び出し側で行う前提
        // collapse_repeated_chars 単体では \n を含む単一文字列を扱うことは想定しないが、防御的に確認
        let input = "first... second";
        // chars.peek() は次に space があるため、3点リーダは行末と判定されない
        assert_eq!(collapse_repeated_chars(input), "first... second");
    }

    #[test]
    fn test_collapse_repeated_chars_dots_at_start() {
        // 行頭の3点リーダは行末ではないので維持される
        assert_eq!(collapse_repeated_chars("...text"), "...text");
    }

    #[test]
    fn test_collapse_repeated_chars_only_dots_3() {
        // 単独で3点 → chars.peek() == None なので行末扱い
        assert_eq!(collapse_repeated_chars("..."), ".");
    }

    #[test]
    fn test_collapse_repeated_chars_two_dots_preserved() {
        // 2点は装飾文字判定の閾値（4以上 or 行末3以上）に達しないため維持
        assert_eq!(collapse_repeated_chars(".."), "..");
    }

    #[test]
    fn test_collapse_repeated_chars_horizontal_box_drawing() {
        // 罫線文字 ─ ━ の長い連続が圧縮される
        assert_eq!(collapse_repeated_chars("title\n─────"), "title\n─");
        assert_eq!(collapse_repeated_chars("━━━━━━━━━━ end"), "━ end");
    }

    // === normalize_lint_output: ANSI + パス + 装飾の複合 ===

    #[test]
    fn test_normalize_combines_ansi_path_and_decoration_compression() {
        // 実際の lint 出力に近い複合ケース
        let input = "\x1b[31m/home/user/GitHub/project/src/main.rs:10:5 error\x1b[0m\n\
            ===== summary =====\n\
            /home/user/GitHub/project/src/lib.rs:20 warning";
        let result = normalize_lint_output(input);
        // ANSI 除去
        assert!(!result.contains('\x1b'));
        // パスプレフィックス除去（共通部分は /home/user/GitHub/project/src/ なのでファイル名のみ残る）
        assert!(result.contains("main.rs:10:5"));
        assert!(result.contains("lib.rs:20"));
        assert!(!result.contains("/home/user/GitHub/"));
        // 装飾文字圧縮
        assert!(result.contains("= summary ="));
        assert!(!result.contains("====="));
    }

    // === truncate_output 追加: 既存のサフィックスを含む入力 ===

    #[test]
    fn test_truncate_output_input_already_contains_truncated_suffix() {
        // 既に切り詰めサフィックスを含む入力でも、長さ制限さえ守れば正しく動く
        let input = format!("{}\n... (truncated)", "a".repeat(2000));
        let result = truncate_output(&input, 100);
        assert!(result.chars().count() <= 100);
        assert!(result.ends_with("... (truncated)"));
    }

    // === strip_common_path_prefix 追加: マルチバイトパスでも文字境界を維持 ===

    #[test]
    fn test_strip_common_path_prefix_multibyte_path_preserves_char_boundary() {
        // マルチバイトのディレクトリ名を含む共通プレフィックスでも UTF-8 境界を壊さない
        let input = "/Users/田中/proj/src/main.rs:10 error\n/Users/田中/proj/src/lib.rs:20 warning";
        let result = strip_common_path_prefix(input);
        // 元の入力は有効な UTF-8 で、結果も有効な UTF-8 のまま
        assert!(result.is_ascii() || result.chars().count() > 0);
        assert!(result.contains("main.rs:10"));
        assert!(result.contains("lib.rs:20"));
    }

    #[test]
    fn test_strip_common_path_prefix_paths_with_spaces() {
        // スペースを含むディレクトリ名でもファイル単位の共通プレフィックスを除去する
        let input = "/Users/dev/My Project/src/main.rs:10 error\n/Users/dev/My Project/src/lib.rs:20 warning";
        let result = strip_common_path_prefix(input);
        assert_eq!(result, "main.rs:10 error\nlib.rs:20 warning");
    }

    #[test]
    fn test_extract_absolute_paths_ignores_urls() {
        // URL のスラッシュは絶対パスとして扱わない
        let input = "see https://example.com/a/b and /Users/dev/project/src/main.rs:10";
        let paths = extract_absolute_paths(input);
        assert_eq!(paths, vec!["/Users/dev/project/src/main.rs"]);
    }

    // === collapse_repeated_prefix_lines: 同じ単語で始まる行の集約 ===

    #[test]
    fn test_collapse_repeated_prefix_lines_compiling() {
        // cargo の Compiling 連発を 4 行目以降で集約する
        let lines = vec![
            "Compiling foo v1.0.0".to_string(),
            "Compiling bar v2.0.0".to_string(),
            "Compiling baz v3.0.0".to_string(),
            "Compiling qux v4.0.0".to_string(),
            "Compiling fred v5.0.0".to_string(),
            "error: failed".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines);
        assert_eq!(result.len(), 5);
        assert_eq!(result[0], "Compiling foo v1.0.0");
        assert_eq!(result[1], "Compiling bar v2.0.0");
        assert_eq!(result[2], "Compiling baz v3.0.0");
        assert_eq!(result[3], "... (+2 Compiling lines)");
        assert_eq!(result[4], "error: failed");
    }

    #[test]
    fn test_progress_summary_must_save_characters_including_newlines() {
        let summary = "... (+1 Building line)";
        let prefix = "Building ";
        let n = summary.len() - prefix.len();
        // UTF-8 のバイト数だけ長くても、同じ文字数なら具体的な進捗を残す。
        for size in [n - 1, n, n + 1] {
            let line = format!("{prefix}{}", "語".repeat(size));
            let input = format!("Building a\nBuilding b\nBuilding c\n{line}\nerror: failed");
            let expected = if size > n {
                input.replace(&line, summary)
            } else {
                input.clone()
            };
            assert_eq!(normalize_lint_output(&input), expected);
        }
        // 省く 2 行の本文だけなら同じ長さで、改行の分だけ短くなる。
        let lines = ["Building aa".to_owned(), "Building bbb".to_owned()];
        assert_eq!(
            progress_summary("Building", &lines).as_deref(),
            Some("... (+2 Building lines)")
        );
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_three_or_fewer_preserved() {
        // 3行以下は集約せずそのまま保持する
        let lines = vec![
            "Compiling foo v1.0.0".to_string(),
            "Compiling bar v2.0.0".to_string(),
            "Compiling baz v3.0.0".to_string(),
            "error: failed".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_mixed_progress_words_collapsed() {
        // 異なる進捗語（Compiling/Downloading/Checking 等）が混在しても、
        // 進捗語の連続ランとして 1 つにまとめて集約する。
        // cargo の並行ビルドは Compiling と Checking を交互に出力するため、
        // 同一語に限定すると交互出力がほとんど集約されずに残ってしまう。
        let lines = vec![
            "Compiling foo".to_string(),
            "Downloading bar".to_string(),
            "Checking baz".to_string(),
            "Compiling qux".to_string(),
            "Checking quux".to_string(),
            "error: failed".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines);
        assert_eq!(result.len(), 5);
        assert_eq!(result[0], "Compiling foo");
        assert_eq!(result[1], "Downloading bar");
        assert_eq!(result[2], "Checking baz");
        // 混在ランは汎用メッセージで要約する
        assert_eq!(result[3], "... (+2 progress lines)");
        assert_eq!(result[4], "error: failed");
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_mixed_three_or_fewer_preserved() {
        // 混在ランでも 3 行以下なら集約せず保持する
        let lines = vec![
            "Compiling foo".to_string(),
            "Downloading bar".to_string(),
            "Checking baz".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_no_word_prefix_skipped() {
        // 行頭が記号や数字の場合は集約しない（誤検知防止）
        let lines = vec![
            "1. step one".to_string(),
            "2. step two".to_string(),
            "3. step three".to_string(),
            "4. step four".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn test_normalize_collapses_cargo_compiling_lines() {
        // 実際の cargo 出力に近い複合ケース
        let input = "Compiling tauri v2.10.3\n\
                     Compiling clang-sys v1.8.1\n\
                     Compiling prettyplease v0.2.37\n\
                     Compiling minimal-lexical v0.2.1\n\
                     Compiling libloading v0.8.9\n\
                     error: failed to run custom build command";
        let result = normalize_lint_output(input);
        // 最初の3行は維持
        assert!(result.contains("Compiling tauri"));
        assert!(result.contains("Compiling clang-sys"));
        assert!(result.contains("Compiling prettyplease"));
        // 4行目以降は集約
        assert!(result.contains("... (+2 Compiling lines)"));
        // エラー行は維持
        assert!(result.contains("error: failed to run custom build command"));
    }

    #[test]
    fn test_leading_progress_prefix_diagnostics_not_matched() {
        // 診断行（error:/warning:）は進捗系ではないため集約対象にしない（情報欠落防止）。
        assert_eq!(leading_progress_prefix("error: something"), None);
        assert_eq!(leading_progress_prefix("warning: bar"), None);
        // コロン区切りでも進捗系の単語なら認識する
        assert_eq!(leading_progress_prefix("Compiling foo"), Some("Compiling"));
    }

    #[test]
    fn test_leading_progress_prefix_single_char_skipped() {
        // 1文字の単語は集約しない
        assert_eq!(leading_progress_prefix("a foo"), None);
    }

    #[test]
    fn test_leading_progress_prefix_no_word() {
        // 行頭が英字でない場合は None
        assert_eq!(leading_progress_prefix("123 foo"), None);
        assert_eq!(leading_progress_prefix("--> file.rs"), None);
        assert_eq!(leading_progress_prefix(""), None);
    }

    // === collapse_space_separated_decorative テスト ===

    #[test]
    fn test_collapse_space_separated_arrow_compresses_long_run() {
        // 4回以上のスペース区切り `→` パターンが圧縮される
        assert_eq!(
            collapse_space_separated_decorative("→ → → → Google"),
            "→ Google"
        );
        assert_eq!(
            collapse_space_separated_decorative("→ → → → → → → Google"),
            "→ Google"
        );
    }

    #[test]
    fn test_collapse_space_separated_middot_compresses_long_run() {
        // `·` も同じく 4 回以上の連続で圧縮
        assert_eq!(
            collapse_space_separated_decorative("text · · · · · end"),
            "text · end"
        );
    }

    #[test]
    fn test_collapse_space_separated_preserves_short_runs() {
        // 3 個以下はそのまま残る
        assert_eq!(
            collapse_space_separated_decorative("→ → → end"),
            "→ → → end"
        );
        assert_eq!(collapse_space_separated_decorative("→ end"), "→ end");
        assert_eq!(collapse_space_separated_decorative("· · ·"), "· · ·");
    }

    #[test]
    fn test_collapse_space_separated_at_end_of_line() {
        // 圧縮対象が行末で終わる場合
        assert_eq!(collapse_space_separated_decorative("→ → → → →"), "→");
        assert_eq!(collapse_space_separated_decorative("a → → → →"), "a →");
    }

    #[test]
    fn test_collapse_space_separated_not_decorative_char_unchanged() {
        // 対象外の文字 (例: `-`) はこの関数では圧縮しない
        assert_eq!(
            collapse_space_separated_decorative("- - - - end"),
            "- - - - end"
        );
    }

    #[test]
    fn test_collapse_space_separated_multiple_spaces_not_collapsed() {
        // スペースが 2 個以上ある場合は別の関数の責任 (collapse_whitespace 後を想定)
        // この関数では単一スペースのパターンのみを対象とする
        let input = "→  →  →  →"; // 2スペース区切り
        // パターンが一致しないのでそのまま返る
        assert_eq!(collapse_space_separated_decorative(input), input);
    }

    #[test]
    fn test_normalize_collapses_biome_arrow_diff() {
        // biome の diff 行で `→ → → → → → →` のような可視化が圧縮される
        let input = "293 │ - → → → → → → → Google";
        let result = normalize_lint_output(input);
        assert_eq!(result, "293 │ - → Google");
    }

    #[test]
    fn test_normalize_collapses_biome_middot_diff() {
        // biome の diff 行で `·` の可視化が圧縮される
        let input = "5 │ - → → → → :·\"text-gray-400·dark:text-gray-500\"";
        let result = normalize_lint_output(input);
        // → の連続が圧縮される。·は単独・連続2つなので維持。
        assert!(result.contains("→ :·"));
        assert!(!result.contains("→ → → → :"));
    }

    #[test]
    fn test_collapse_space_separated_handles_empty_input() {
        assert_eq!(collapse_space_separated_decorative(""), "");
    }

    #[test]
    fn test_collapse_space_separated_exactly_four() {
        // ちょうど 4 個でも圧縮対象 (4 回以上)
        assert_eq!(collapse_space_separated_decorative("→ → → →"), "→");
        assert_eq!(collapse_space_separated_decorative("· · · ·"), "·");
    }

    #[test]
    fn test_collapse_space_separated_three_preserved() {
        // 3 個は閾値未満で維持
        assert_eq!(collapse_space_separated_decorative("→ → →"), "→ → →");
    }

    #[test]
    fn test_collapse_space_separated_pattern_inside_text() {
        // 前後にテキストがあっても圧縮対象の文字パターンが認識される
        assert_eq!(
            collapse_space_separated_decorative("text → → → → → more"),
            "text → more"
        );
    }

    #[test]
    fn test_collapse_space_separated_mixed_decorative() {
        // 異なる装飾文字が交互に並ぶ場合はそれぞれ独立して扱う
        let input = "→ → → → · · · · end";
        let result = collapse_space_separated_decorative(input);
        assert_eq!(result, "→ · end");
    }

    #[test]
    fn test_collapse_space_separated_pattern_followed_by_decorative() {
        // 圧縮後に直接同じ装飾文字が続かないケース
        let input = "→ → → → a";
        assert_eq!(collapse_space_separated_decorative(input), "→ a");
    }

    #[test]
    fn test_collapse_space_separated_unicode_safe() {
        // マルチバイト文字を含む文字列でも UTF-8 境界を壊さない
        let input = "あ → → → → い";
        let result = collapse_space_separated_decorative(input);
        // 「あ → い」の形になり、result も有効な UTF-8
        assert_eq!(result, "あ → い");
        assert!(result.is_char_boundary(0));
        assert!(result.is_char_boundary(result.len()));
    }

    #[test]
    fn test_collapse_space_separated_no_pattern_passthrough() {
        // パターンに一致しないテキストはそのまま
        assert_eq!(
            collapse_space_separated_decorative("hello world"),
            "hello world"
        );
        // 単一の装飾文字
        assert_eq!(collapse_space_separated_decorative("→"), "→");
        assert_eq!(collapse_space_separated_decorative("·"), "·");
    }

    // === 既存ロジックのエッジケース補強 ===

    #[test]
    fn test_collapse_repeated_chars_arrow_chain_long_prefix() {
        // `----->` のようなさらに長いプレフィックスも `->` に圧縮される
        assert_eq!(collapse_repeated_chars("------>"), "->");
        assert_eq!(collapse_repeated_chars("text ----> end"), "text -> end");
    }

    #[test]
    fn test_collapse_repeated_chars_only_dot_run_at_end() {
        // 行末 3 連続 `.` の圧縮 (`text...` → `text.`)
        assert_eq!(collapse_repeated_chars("text..."), "text.");
        // 4 連続 `.` も圧縮
        assert_eq!(collapse_repeated_chars("....more"), ".more");
    }

    #[test]
    fn test_normalize_keeps_short_decorative_lines() {
        // 装飾文字数が閾値未満の行はそのまま出力される
        let input = "title\n---\n=== sub ===\ntext";
        let result = normalize_lint_output(input);
        assert_eq!(result, "title\n---\n=== sub ===\ntext");
    }

    #[test]
    fn test_normalize_handles_carriage_return_lines() {
        // CR を含む行も `\n` ベースで処理される (split による分割)
        let input = "line1\r\nline2\r\nline3";
        let result = normalize_lint_output(input);
        // CR は通常文字として残るが、トリミングで除去される (\r は trim 対象)
        assert!(result.contains("line1"));
        assert!(result.contains("line2"));
        assert!(result.contains("line3"));
    }

    #[test]
    fn test_truncate_output_does_not_split_multibyte() {
        // マルチバイト文字境界で切り詰めても UTF-8 境界を壊さない
        let input = "あいうえおかきくけこ"; // 10文字
        let result = truncate_output(input, 5);
        // 5 文字以下に切り詰められ、UTF-8 として有効
        assert!(result.chars().count() <= 5);
        assert!(result.is_char_boundary(0));
        assert!(result.is_char_boundary(result.len()));
    }

    #[test]
    fn test_strip_common_path_prefix_paths_in_quotes() {
        // 引用符で囲まれた絶対パスでも、前置文字 (`"`、`'`) は path 開始位置として
        // 認識されないので元の入力どおりに維持される
        let input = "see \"/home/user/proj/main.rs\" and \"/home/user/proj/lib.rs\"";
        let result = strip_common_path_prefix(input);
        // パスは絶対パスとして抽出されないため、共通プレフィックスも除去されない
        assert_eq!(result, input);
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_empty_input() {
        // 空入力でもパニックしない
        let lines: Vec<String> = vec![];
        let result = collapse_repeated_prefix_lines(lines);
        assert!(result.is_empty());
    }

    // === collapse_duplicate_diff_context_line_number: biome の重複行番号圧縮 ===

    #[test]
    fn test_collapse_duplicate_diff_context_line_number_same_numbers() {
        // X == Y のとき X に圧縮される
        assert_eq!(
            collapse_duplicate_diff_context_line_number("129 129 │ data"),
            "129 │ data"
        );
        assert_eq!(
            collapse_duplicate_diff_context_line_number("1 1 │ {"),
            "1 │ {"
        );
    }

    #[test]
    fn test_collapse_duplicate_diff_context_line_number_different_numbers_preserved() {
        // X != Y のときは情報として保持し圧縮しない
        assert_eq!(
            collapse_duplicate_diff_context_line_number("10 9 │ data"),
            "10 9 │ data"
        );
        assert_eq!(
            collapse_duplicate_diff_context_line_number("100 200 │ context"),
            "100 200 │ context"
        );
    }

    #[test]
    fn test_collapse_duplicate_diff_context_line_number_single_number_preserved() {
        // 行番号が片方のみ (削除/追加行) はそのまま保持
        assert_eq!(
            collapse_duplicate_diff_context_line_number("131 │ - text"),
            "131 │ - text"
        );
        assert_eq!(
            collapse_duplicate_diff_context_line_number("132 │ + text"),
            "132 │ + text"
        );
    }

    #[test]
    fn test_collapse_duplicate_diff_context_line_number_no_pipe_separator() {
        // `│` がない行はそのまま保持
        assert_eq!(
            collapse_duplicate_diff_context_line_number("129 129 data"),
            "129 129 data"
        );
        assert_eq!(
            collapse_duplicate_diff_context_line_number("plain text"),
            "plain text"
        );
    }

    #[test]
    fn test_collapse_duplicate_diff_context_line_number_non_digit_preserved() {
        // 数値以外のトークン (例: `a a │`) は誤検知防止のため圧縮しない
        assert_eq!(
            collapse_duplicate_diff_context_line_number("a a │ text"),
            "a a │ text"
        );
        assert_eq!(
            collapse_duplicate_diff_context_line_number("- - │ text"),
            "- - │ text"
        );
    }

    #[test]
    fn test_collapse_duplicate_diff_context_line_number_three_tokens_preserved() {
        // 数値が3つ以上ある場合 (想定外フォーマット) は圧縮しない
        assert_eq!(
            collapse_duplicate_diff_context_line_number("1 1 1 │ text"),
            "1 1 1 │ text"
        );
    }

    #[test]
    fn test_collapse_duplicate_diff_context_line_number_empty_text_preserved() {
        // 行末が `│ ` で終わるケース (text が空) も圧縮対象
        assert_eq!(
            collapse_duplicate_diff_context_line_number("42 42 │ "),
            "42 │ "
        );
        assert_eq!(
            collapse_duplicate_diff_context_line_number("42 42 │"),
            "42 │"
        );
    }

    #[test]
    fn test_normalize_collapses_biome_diff_context_lines_e2e() {
        // E2E: biome 形式の diff で context line のみ重複行番号が圧縮される
        let input = "131 │ - → log(\n132 │ + → log(\n129 129 │ data\n130 130 │ });\n131 131 │";
        let result = normalize_lint_output(input);
        assert_eq!(
            result,
            "131 │ - → log(\n132 │ + → log(\n129 │ data\n130 │ });\n131 │"
        );
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_single_long_run() {
        // 同じ単語の長い連続のみ
        let lines = vec![
            "Building foo".to_string(),
            "Building bar".to_string(),
            "Building baz".to_string(),
            "Building qux".to_string(),
            "Building fred".to_string(),
            "Building waldo".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines);
        assert_eq!(result.len(), 4);
        assert_eq!(result[3], "... (+3 Building lines)");
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_does_not_collapse_warnings() {
        // 診断行（warning:）は固有情報を持つため、同じ単語で始まり 4 行以上
        // 連続しても集約してはならない（4 行目以降のエラー内容の欠落を防ぐ）。
        let lines = vec![
            "warning: unused import foo".to_string(),
            "warning: unused import bar".to_string(),
            "warning: unused import baz".to_string(),
            "warning: unused import qux".to_string(),
            "warning: unused import quux".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines.clone());
        // 全行が保持され、集約行は挿入されない
        assert_eq!(result, lines);
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_does_not_collapse_errors() {
        // error: で始まる異なるエラーが連続しても集約しない（情報欠落防止）
        let lines = vec![
            "error: mismatched types".to_string(),
            "error: cannot find value x".to_string(),
            "error: borrow of moved value".to_string(),
            "error: unused variable y".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn test_collapse_repeated_prefix_lines_ignores_non_progress_words() {
        // 進捗系ホワイトリスト外の単語は集約対象にしない
        let lines = vec![
            "Deleting alpha".to_string(),
            "Deleting beta".to_string(),
            "Deleting gamma".to_string(),
            "Deleting delta".to_string(),
        ];
        let result = collapse_repeated_prefix_lines(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn test_normalize_collapses_progress_lines_e2e() {
        // E2E: 進捗系（Compiling）が 4 行以上連続したら 4 行目以降を集約する
        let input = "Compiling a v1.0\nCompiling b v1.0\nCompiling c v1.0\nCompiling d v1.0\nCompiling e v1.0";
        let result = normalize_lint_output(input);
        assert!(result.contains("Compiling a v1.0"));
        assert!(result.contains("Compiling c v1.0"));
        assert!(result.contains("+2 Compiling lines"));
        // 4・5 行目の生テキストは集約される
        assert!(!result.contains("Compiling d v1.0"));
        assert!(!result.contains("Compiling e v1.0"));
    }

    #[test]
    fn test_normalize_collapses_interleaved_cargo_progress_e2e() {
        // E2E: cargo の並行ビルドは Compiling と Checking を交互に出力する。
        // 異なる進捗語が混在していても 1 つのランとして 4 行目以降を集約する。
        let input = "Compiling libc v0.2\nChecking cfg-if v1.0\nCompiling quote v1.0\nChecking bytes v1.0\nCompiling serde v1.0\nerror: build failed";
        let result = normalize_lint_output(input);
        // 最初の3行は維持
        assert!(result.contains("Compiling libc v0.2"));
        assert!(result.contains("Checking cfg-if v1.0"));
        assert!(result.contains("Compiling quote v1.0"));
        // 混在ランは汎用メッセージで要約
        assert!(result.contains("+2 progress lines"));
        // 4・5 行目の生テキストは集約される
        assert!(!result.contains("Checking bytes v1.0"));
        assert!(!result.contains("Compiling serde v1.0"));
        // 診断行は保持される
        assert!(result.contains("error: build failed"));
    }

    #[test]
    fn test_normalize_removes_compressed_multiline_span_underline() {
        // E2E: rustc/clippy のマルチライン span 下線 `| |_______^` は
        // `| |_^` に圧縮された後、枠線行として除去される。
        // 見出し・位置ヘッダ・ソース行・ラベル付き行は保持される。
        let input = "error[E0308]: mismatched types\n--> src/main.rs:10:18\n|\n10 | let x = foo(\n| |_______^\n| | expected u32";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("| |_^"),
            "span underline should be removed: {result}"
        );
        assert!(result.contains("error[E0308]: mismatched types"));
        assert!(result.contains("-> src/main.rs:10:18"));
        assert!(result.contains("10 | let x = foo("));
        // ラベル付きキャレット行（英数字を含む）は保持
        assert!(result.contains("expected u32"));
    }

    #[test]
    fn test_dedup_explanation_lines_biome_info() {
        // biome は同一ルールの違反ごとに同じ `i` 説明文を繰り返す。
        // 2回目以降は除去され、除去で生じた連続空行は1行に再圧縮される。
        let lines: Vec<String> = [
            "src/a.ts:1:18 lint/suspicious/noExplicitAny",
            "! Unexpected any. Specify a different type.",
            "",
            "i any disables many type checking rules. Its use should be avoided.",
            "",
            "src/a.ts:3:32 lint/suspicious/noExplicitAny",
            "! Unexpected any. Specify a different type.",
            "",
            "i any disables many type checking rules. Its use should be avoided.",
            "",
            "Found 2 warnings.",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let result = dedup_repeated_explanation_lines(lines);
        let joined = result.join("\n");
        assert_eq!(
            joined.matches("i any disables").count(),
            1,
            "duplicate biome info line should be removed: {joined}"
        );
        assert!(!joined.contains("\n\n\n"), "no double blank: {joined}");
        // 診断ヘッダと本文行は出現ごとに保持される
        assert_eq!(joined.matches("lint/suspicious/noExplicitAny").count(), 2);
        assert_eq!(joined.matches("! Unexpected any").count(), 2);
    }

    #[test]
    fn test_dedup_explanation_lines_ruff_help() {
        // ruff は同種違反ごとに同じ `help:` 行を繰り返す。逐語一致のみ除去し、
        // 内容が異なる help 行は保持する。
        let lines: Vec<String> = [
            "missing-whitespace-around-operator: [*] Missing whitespace around operator",
            "-> src/a.py:7:10",
            "help: Add missing whitespace",
            "missing-whitespace-around-operator: [*] Missing whitespace around operator",
            "-> src/a.py:9:10",
            "help: Add missing whitespace",
            "docstring-missing-returns: `return` is not documented in docstring",
            "-> src/a.py:2:5",
            "help: Add a \"Returns\" section to the docstring",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let result = dedup_repeated_explanation_lines(lines);
        let joined = result.join("\n");
        assert_eq!(joined.matches("help: Add missing whitespace").count(), 1);
        assert_eq!(joined.matches("help: Add a \"Returns\"").count(), 1);
        // 位置ヘッダは出現ごとに保持される
        assert!(joined.contains("-> src/a.py:7:10"));
        assert!(joined.contains("-> src/a.py:9:10"));
    }

    #[test]
    fn test_dedup_explanation_lines_clippy_help_url() {
        // clippy は lint 出現ごとに同じ `= help: for further information...` を繰り返す
        let lines: Vec<String> = [
            "warning: this expression creates a reference which is immediately dereferenced",
            "= help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#needless_borrow",
            "warning: this expression creates a reference which is immediately dereferenced",
            "= help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#needless_borrow",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let result = dedup_repeated_explanation_lines(lines);
        let joined = result.join("\n");
        assert_eq!(joined.matches("= help: for further information").count(), 1);
        // 診断見出し行は説明行ではないため重複していても保持される
        assert_eq!(joined.matches("warning: this expression").count(), 2);
    }

    #[test]
    fn test_dedup_explanation_lines_preserves_identical_source_lines() {
        // ソース行や位置ヘッダは説明行の形式ではないため、同一でも除去しない
        let lines: Vec<String> = [
            "> 1 │ var legacyValue: any = 42;",
            "3 │ export function compute(input: any): number {",
            "> 1 │ var legacyValue: any = 42;",
            "3 │ export function compute(input: any): number {",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let result = dedup_repeated_explanation_lines(lines);
        assert_eq!(result.len(), 4, "source lines must not be deduped");
    }

    #[test]
    fn test_dedup_explanation_lines_trailing_blank_removed() {
        // 末尾の説明行を除去した結果、末尾に空行が残る場合は落とす
        let lines: Vec<String> = [
            "i See MDN web docs for more details.",
            "body",
            "",
            "i See MDN web docs for more details.",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let result = dedup_repeated_explanation_lines(lines);
        assert_eq!(
            result,
            vec!["i See MDN web docs for more details.", "body"],
            "trailing blank after dedup should be removed"
        );
    }

    #[test]
    fn test_normalize_dedups_biome_repeated_info_e2e() {
        // E2E: biome check の実出力形状で、同じルールの `i` 説明が1回に集約される
        let input = "src/sample.ts:1:1 lint/suspicious/noVar  FIXABLE  ━━━━━━━━\n\n  ! Use let or const instead of var.\n\n  i A variable declared with var is accessible in the whole module.\n\n  i See MDN web docs for more details.\n\nsrc/sample.ts:4:3 lint/suspicious/noVar  FIXABLE  ━━━━━━━━\n\n  ! Use let or const instead of var.\n\n  i A variable declared with var is accessible in the whole module.\n\n  i See MDN web docs for more details.\n\nFound 2 warnings.";
        let result = normalize_lint_output(input);
        assert_eq!(
            result.matches("i A variable declared with var").count(),
            1,
            "repeated biome info should be deduped: {result}"
        );
        assert_eq!(result.matches("i See MDN web docs").count(), 1);
        // 診断ヘッダは位置情報を持つため出現ごとに保持される
        assert_eq!(result.matches("lint/suspicious/noVar").count(), 2);
        assert!(result.contains("Found 2 warnings."));
        assert!(!result.contains("\n\n\n"), "no double blanks: {result}");
    }

    // === 同一診断内のソースコンテキスト再掲の除去 ===

    #[test]
    fn test_dedup_biome_repeated_source_context_within_diagnostic() {
        // biome は 1 件の診断を複数ブロックに分け、ブロックごとに同じソース抜粋を
        // 丸ごと再掲する（`!` メッセージ → 抜粋、`i` 補足 → 同じ抜粋、
        // `i Safe fix:` → 同じ抜粋 + 差分）。2 回目以降は情報量ゼロ。
        let input = "sample.ts:3:1 lint/style/useConst FIXABLE \u{2501}\u{2501}\u{2501}\u{2501}\n\
             \n\
             \u{0021} This let declares a variable that is only assigned once.\n\
             \n\
             1 \u{2502} const a = 1;\n\
             > 3 \u{2502} let c = 3;\n\
             4 \u{2502} const d = 4;\n\
             \n\
             i 'c' is never reassigned.\n\
             \n\
             1 \u{2502} const a = 1;\n\
             > 3 \u{2502} let c = 3;\n\
             4 \u{2502} const d = 4;\n\
             \n\
             i Safe fix: Use const instead.\n\
             \n\
             1 \u{2502} const a = 1;\n\
             3 \u{2502} - let c = 3;\n\
             3 \u{2502} + const c = 3;\n\
             4 \u{2502} const d = 4;\n";

        let result = normalize_lint_output(input);

        // 抜粋は 1 回だけ残る
        assert_eq!(
            result.matches("> 3 \u{2502} let c = 3;").count(),
            1,
            "context line should appear once: {result}"
        );
        assert_eq!(
            result.matches("1 \u{2502} const a = 1;").count(),
            1,
            "context line should appear once: {result}"
        );
        // 説明文と差分行は保持する
        assert!(result.contains("i 'c' is never reassigned."), "{result}");
        assert!(
            result.contains("i Safe fix: Use const instead."),
            "{result}"
        );
        assert!(result.contains("3 \u{2502} - let c = 3;"), "{result}");
        assert!(result.contains("3 \u{2502} + const c = 3;"), "{result}");
    }

    #[test]
    fn test_dedup_ruff_repeated_context_in_fix_diff() {
        // ruff は修正差分ブロックでコンテキスト行を再掲する
        let input = "missing-whitespace-around-operator: [*] Missing whitespace around operator\n\
             --> sample.py:6:6\n\
             5 | def foo(a, b):\n\
             6 |     x=1\n\
             7 |     y = 2\n\
             help: Add missing whitespace\n\
             5 | def foo(a, b):\n\
             - x=1\n\
             6 + x = 1\n\
             7 |     y = 2\n";

        let result = normalize_lint_output(input);

        assert_eq!(
            result.matches("5 | def foo(a, b):").count(),
            1,
            "context line should appear once: {result}"
        );
        assert_eq!(
            result.matches("7 |     y = 2").count(),
            1,
            "context line should appear once: {result}"
        );
        // 差分行は修正内容なので保持する
        assert!(result.contains("- x=1"), "{result}");
        assert!(result.contains("6 + x = 1"), "{result}");
    }

    #[test]
    fn test_consecutive_diagnostics_drop_duplicate_excerpt_block() {
        // 連続する診断が逐語一致する抜粋を再掲する場合、2件目以降は情報を持たない。
        // 位置は各診断のヘッダ (`-> sample.py:2:1`) に数値で残る。
        let input = "rule-a: first problem\n\
             --> sample.py:1:1\n\
             1 | import os\n\
             2 | import sys\n\
             \n\
             rule-b: second problem\n\
             --> sample.py:2:1\n\
             1 | import os\n\
             2 | import sys\n";

        let result = normalize_lint_output(input);

        assert_eq!(
            result.matches("1 | import os").count(),
            1,
            "consecutive duplicate excerpt should be dropped: {result}"
        );
        // 各診断のメッセージと位置情報は必ず残す。
        assert!(result.contains("rule-a: first problem"), "{result}");
        assert!(result.contains("rule-b: second problem"), "{result}");
        assert!(result.contains("-> sample.py:1:1"), "{result}");
        assert!(result.contains("-> sample.py:2:1"), "{result}");
    }

    #[test]
    fn test_non_adjacent_diagnostics_keep_their_own_excerpt() {
        // 間に別の抜粋を持つ診断が挟まると連鎖が切れる。離れた診断は
        // 「その診断の位置情報」として自分の抜粋を保持する。
        let input = "rule-a: first problem\n\
             --> sample.py:1:1\n\
             1 | import os\n\
             \n\
             rule-b: other place\n\
             --> sample.py:9:1\n\
             9 | print(1)\n\
             \n\
             rule-c: back to the top\n\
             --> sample.py:1:5\n\
             1 | import os\n";

        let result = normalize_lint_output(input);

        assert_eq!(
            result.matches("1 | import os").count(),
            2,
            "non-adjacent diagnostics keep their own context: {result}"
        );
    }

    #[test]
    fn test_duplicate_excerpt_drop_preserves_diff_lines() {
        // 差分行は「適用すべき修正」そのものなので、抜粋を落としても必ず残す。
        let input = "rule-a: first problem\n\
             --> sample.py:1:1\n\
             1 | import os\n\
             2 | import sys\n\
             help: remove it\n\
             - import os\n\
             \n\
             rule-b: second problem\n\
             --> sample.py:2:1\n\
             1 | import os\n\
             2 | import sys\n\
             help: remove it too\n\
             - import sys\n";

        let result = normalize_lint_output(input);

        assert_eq!(
            result.matches("1 | import os").count(),
            1,
            "duplicate excerpt dropped: {result}"
        );
        assert!(result.contains("- import os"), "fix kept: {result}");
        assert!(result.contains("- import sys"), "fix kept: {result}");
    }

    #[test]
    fn test_overlapping_excerpt_windows_drop_only_repeated_lines() {
        // lint は指摘行の前後を抜粋するため、同じファイルの近い行を指す診断が
        // 続くと抜粋のウィンドウがずれながら重なる。重なった先頭部分だけを落とし、
        // 新しく現れた行は残す。
        let input = "rule-a: long line\n\
             --> sample.py:7:64\n\
             6 | first\n\
             7 | second\n\
             8 | third\n\
             \n\
             rule-b: long line\n\
             --> sample.py:9:58\n\
             7 | second\n\
             8 | third\n\
             9 | fourth\n\
             10 | fifth\n";

        let result = normalize_lint_output(input);

        assert_eq!(
            result.matches("7 | second").count(),
            1,
            "重なった行は1回だけ残す: {result}"
        );
        assert_eq!(
            result.matches("8 | third").count(),
            1,
            "重なった行は1回だけ残す: {result}"
        );
        assert!(result.contains("9 | fourth"), "新しい行は残す: {result}");
        assert!(result.contains("10 | fifth"), "新しい行は残す: {result}");
        assert!(
            result.contains("-> sample.py:9:58"),
            "位置情報は残す: {result}"
        );
    }

    #[test]
    fn test_excerpt_overlap_stops_at_first_non_repeated_line() {
        // 除去は先頭から連続する範囲に限る。先頭が新しい行なら、後方に重複が
        // あっても落とさない（飛び飛びに抜くと抜粋の並びが読めなくなるため）。
        let input = "rule-a: first problem\n\
             --> sample.py:1:1\n\
             1 | alpha\n\
             2 | bravo\n\
             \n\
             rule-b: second problem\n\
             --> sample.py:5:1\n\
             5 | echo\n\
             1 | alpha\n";

        let result = normalize_lint_output(input);

        assert_eq!(
            result.matches("1 | alpha").count(),
            2,
            "先頭が非重複なら以降は落とさない: {result}"
        );
        assert!(result.contains("5 | echo"), "{result}");
    }

    #[test]
    fn test_dedup_does_not_touch_lines_without_line_numbers() {
        // 行番号のない繰り返し（ソース行に見えないもの）は対象外
        let input = "Found 2 errors.\n\
             Found 2 errors.\n";

        let result = normalize_lint_output(input);
        assert_eq!(result.matches("Found 2 errors.").count(), 2, "{result}");
    }

    #[test]
    fn test_is_source_context_line_classification() {
        // コンテキスト行として扱うもの
        assert!(is_source_context_line("3 \u{2502} let c = 3;"));
        assert!(is_source_context_line("> 3 \u{2502} let c = 3;"));
        assert!(is_source_context_line("12 | x = 1"));
        assert!(is_source_context_line("3 \u{2502}"), "empty excerpt line");

        // 差分行は修正内容なので対象外
        assert!(!is_source_context_line("3 \u{2502} - let c = 3;"));
        assert!(!is_source_context_line("3 \u{2502} + const c = 3;"));
        assert!(!is_source_context_line("- import os"));
        assert!(!is_source_context_line("5 + def foo():"));

        // 行番号や区切りが無いものは対象外
        assert!(!is_source_context_line("help: Add missing whitespace"));
        assert!(!is_source_context_line("-> sample.py:1:1"));
        assert!(!is_source_context_line("Found 2 errors."));
        assert!(!is_source_context_line(""));
    }

    #[test]
    fn test_source_context_line_handles_multibyte_without_panic() {
        // 行番号の直後をバイト添字でスライスするため、マルチバイト文字を含む
        // ソース行でパニックしないことを保証する。
        let cases = [
            "3 \u{2502} let msg = \"日本語コメント\";",
            "> 12 \u{2502} 絵文字🐱を含む行",
            "1 | \u{00e9}\u{00e8}\u{00ea}",
            "日本語だけの行",
            "3\u{2502}区切り前に空白なし",
            "\u{2502} 行番号なし",
        ];
        for line in cases {
            // パニックしないことが検証対象（真偽値そのものは問わない）
            let _ = is_source_context_line(line);
            let _ = is_diagnostic_header_line(line);
        }

        // マルチバイトを含む抜粋も重複除去の対象になる
        let input = "-> a.py:1:1\n\
             3 \u{2502} let msg = \"日本語\";\n\
             help: fix it\n\
             3 \u{2502} let msg = \"日本語\";\n";
        let result = normalize_lint_output(input);
        assert_eq!(
            result.matches("let msg = \"日本語\";").count(),
            1,
            "multibyte context line should dedup: {result}"
        );
    }

    #[test]
    fn test_is_diagnostic_header_line_classification() {
        assert!(is_diagnostic_header_line(
            "sample.ts:3:1 lint/style/useConst FIXABLE \u{2501}"
        ));
        assert!(is_diagnostic_header_line("sample.ts format \u{2501}"));
        assert!(is_diagnostic_header_line("-> sample.py:5:9"));
        assert!(!is_diagnostic_header_line("3 \u{2502} let c = 3;"));
        assert!(!is_diagnostic_header_line(""));
    }

    // === ESC + 中間バイトのエスケープシーケンス（terminfo sgr0）===

    #[test]
    fn test_strip_ansi_removes_g0_charset_escape() {
        // terminfo の sgr0 は `\E(B\E[m`。`ESC ( B` の中間バイト `(` を読み飛ばさないと
        // 終端バイト `B` が本文に残り、行頭が `B+` になる（rustfmt の色付き差分で発生）。
        let input = "\x1b(B\x1b[m\x1b[32m+ assert!(\x1b(B\x1b[m";
        assert_eq!(strip_ansi_codes(input), "+ assert!(");
    }

    #[test]
    fn test_strip_ansi_removes_bare_shift_in_out() {
        // TERM によっては sgr0 が `\E[m\017`（生の SI）になる。ESC を伴わないため
        // エスケープ解析に掛からず、そのまま本文へ残る。
        let input = "\x1b[m\x0f+ second_line\x0e";
        assert_eq!(strip_ansi_codes(input), "+ second_line");
    }

    #[test]
    fn test_strip_ansi_preserves_two_byte_escapes() {
        // ESC 7 / ESC 8（カーソル保存・復元）のような 2 バイト形式は従来どおり除去する。
        assert_eq!(strip_ansi_codes("a\x1b7b\x1b8c"), "abc");
        // SS2 / SS3 も同様。
        assert_eq!(strip_ansi_codes("a\x1bNb"), "ab");
    }

    #[test]
    fn test_normalize_rustfmt_colored_diff_has_no_residue() {
        // 実際の `cargo fmt --check` 出力（色付き）を通しで正規化する。
        let input = "Diff in js_ts.rs:735:\n\
                     \x1b(B\x1b[m\x1b[32m+ assert!(\x1b(B\x1b[m\n\
                     \x1b(B\x1b[m\x1b[32m+ a.has_unresolved_access,\x1b(B\x1b[m\n";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("B+"),
            "sgr0 の終端バイトが残ってはいけない: {result}"
        );
        assert!(result.contains("+ assert!("), "差分行は保持する: {result}");
    }

    // === biome の冗長な集計行・締めの行 ===

    #[test]
    fn test_biome_checked_summary_dropped_when_diagnostics_follow() {
        let input = "Checked 1 file in 12ms. No fixes applied.\n\
                     Found 1 error.\n\
                     web/a.ts:25:2 lint/correctness/noUnusedImports FIXABLE \u{2501}\u{2501}\u{2501}\n";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("No fixes applied"),
            "診断があるとき集計行は冗長: {result}"
        );
        assert!(
            result.contains("Found 1 error."),
            "件数は保持する: {result}"
        );
        assert!(
            result.contains("noUnusedImports"),
            "診断は保持する: {result}"
        );
    }

    #[test]
    fn test_biome_formatted_summary_dropped_when_diagnostics_follow() {
        // biome format は `Formatted N file in Xms. No fixes applied.` を出す。
        // `Checked` 版と同型の集計行なので、診断が併記されていれば冗長。
        let input = "Formatted 1 file in 15ms. No fixes applied.\n\
                     web/a.ts:25:2 lint/correctness/noUnusedImports FIXABLE \u{2501}\u{2501}\u{2501}\n";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("No fixes applied"),
            "診断があるとき集計行は冗長: {result}"
        );
        assert!(
            result.contains("noUnusedImports"),
            "診断は保持する: {result}"
        );
    }

    #[test]
    fn test_biome_formatted_summary_kept_when_only_content() {
        // 集計行しか無い場合は消さない（成功時の抑制は呼び出し側の no-op 判定が担当）。
        let input = "Formatted 1 file in 15ms. No fixes applied.\n";
        let result = normalize_lint_output(input);
        assert!(
            result.contains("No fixes applied"),
            "唯一の出力なら残す: {result}"
        );
    }

    #[test]
    fn test_biome_checked_summary_kept_when_only_content() {
        // 集計行しか無い場合は消さない（成功時の抑制は呼び出し側の no-op 判定が担当）。
        let input = "Checked 1 file in 12ms. No fixes applied.\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, "Checked 1 file in 12ms. No fixes applied.");
    }

    #[test]
    fn test_biome_trailing_check_block_dropped() {
        let input = "web/a.ts:25:2 lint/correctness/noUnusedImports FIXABLE \u{2501}\u{2501}\u{2501}\n\
                     \n\
                     check \u{2501}\u{2501}\u{2501}\u{2501}\n\
                     \n\
                     \u{d7} Some errors were emitted while running checks.\n";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("Some errors were emitted"),
            "締めの再掲は冗長: {result}"
        );
        assert!(
            !result.contains("check \u{2501}"),
            "集計ブロックのヘッダも不要: {result}"
        );
        assert!(
            result.contains("noUnusedImports"),
            "実診断は保持する: {result}"
        );
    }

    #[test]
    fn test_biome_file_header_with_box_char_is_preserved() {
        // ファイルパスを持つ実診断のヘッダは `check ━` と違い残す。
        let input = "web/a.ts format \u{2501}\u{2501}\u{2501}\n\
                     \u{d7} Formatter would have printed the following content:\n\
                     3 \u{2502} + const a = 1;\n";
        let result = normalize_lint_output(input);
        assert!(
            result.contains("web/a.ts format"),
            "実ヘッダは保持: {result}"
        );
        assert!(
            result.contains("Formatter would have printed"),
            "整形差分の見出しは保持: {result}"
        );
    }

    #[test]
    fn test_all_checks_passed_alone_is_preserved_by_normalize() {
        // normalize 自体は `All checks passed!` を消さない（成功時のみ抑制するのは
        // 呼び出し側の責務。失敗時に唯一の出力を失わないための分担）。
        let result = normalize_lint_output("All checks passed!");
        assert_eq!(result, "All checks passed!");
    }

    #[test]
    fn test_ruff_incompatibility_warnings_with_all_checks_passed_becomes_noop() {
        // ruff の `check --select D...` は毎回 stderr にルールセット非互換警告を出す。
        // 正規化後は `All checks passed!` だけが残り、no-op 判定が成立する必要がある
        // （これが成立しないと編集のたびに `[ruff] All checks passed!` が返る）。
        let input = "All checks passed!\n\
                     warning: `one-blank-line-before-class` (D203) and `no-blank-line-before-class` (D211) are incompatible. Ignoring `one-blank-line-before-class`.\n\
                     warning: `multi-line-summary-first-line` (D212) and `multi-line-summary-second-line` (D213) are incompatible. Ignoring `multi-line-summary-second-line`.\n";
        let normalized = normalize_lint_output(input);
        assert_eq!(normalized, "All checks passed!");
        assert!(
            is_noop_success_output(&normalized),
            "正規化後は no-op と判定されるべき: {normalized}"
        );
    }

    // === `[tool] ` ラベル接頭辞付きの集計行 ===

    #[test]
    fn test_strip_tool_label_prefix_accepts_only_label_shape() {
        // 実行ファイルのベース名を想定した形だけ剥がす。
        assert_eq!(strip_tool_label_prefix("[biome] Checked"), "Checked");
        assert_eq!(strip_tool_label_prefix("[ruff] x"), "x");
        assert_eq!(strip_tool_label_prefix("[ERROR] boom"), "boom");
        // ラベル内に空白があるものは対象外（ソース断片・本文の誤検出を避ける）。
        assert_eq!(strip_tool_label_prefix("[a b] x"), "[a b] x");
        // 閉じ括弧の直後に空白が無いものも対象外。
        assert_eq!(strip_tool_label_prefix("[ruff]x"), "[ruff]x");
        // 空ラベル・閉じ括弧なし・そもそも `[` で始まらない行は素通し。
        assert_eq!(strip_tool_label_prefix("[] x"), "[] x");
        assert_eq!(strip_tool_label_prefix("[ruff x"), "[ruff x");
        assert_eq!(strip_tool_label_prefix("plain line"), "plain line");
        // 剥がすのは 1 回だけ（多重ラベルを再帰的に剥がさない）。
        assert_eq!(strip_tool_label_prefix("[a] [b] x"), "[b] x");
    }

    #[test]
    fn test_labeled_biome_checked_summary_dropped_when_diagnostics_follow() {
        // 拡張子フックは 1 行目にラベルを前置するため、ラベル付きでも冗長判定に載ること。
        let input = "[biome] Checked 1 file in 14ms. No fixes applied.\n\
                     web/a.ts:25:2 lint/correctness/noUnusedImports FIXABLE \u{2501}\u{2501}\u{2501}\n";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("No fixes applied"),
            "ラベル付きでも集計行は冗長: {result}"
        );
        assert!(
            result.contains("noUnusedImports"),
            "診断は保持する: {result}"
        );
    }

    #[test]
    fn test_labeled_biome_checked_summary_kept_when_only_content() {
        // 唯一の出力なら「問題なし」の手掛かりなので残す（ラベル付きでも同じ）。
        let input = "[biome] Checked 1 file in 14ms. No fixes applied.\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, "[biome] Checked 1 file in 14ms. No fixes applied.");
    }

    #[test]
    fn test_labeled_reformatted_signal_is_preserved() {
        // `would be` の無い `N file reformatted` は「書き換えた」唯一のシグナル。
        // 他に内容があっても消してはいけない。
        let input = "[ruff] 1 file reformatted\n\
                     web/a.ts:25:2 lint/correctness/noUnusedImports FIXABLE \u{2501}\u{2501}\u{2501}\n";
        let result = normalize_lint_output(input);
        assert!(
            result.contains("[ruff] 1 file reformatted"),
            "書き換えシグナルは保持する: {result}"
        );
    }

    #[test]
    fn test_labeled_ruff_all_checks_passed_dropped_when_diagnostics_follow() {
        // ラベル付きの `All checks passed!` も既存の no-op 判定に載る。
        let input = "[ruff] All checks passed!\n\
                     [biome] web/a.ts:25:2 lint/correctness/noUnusedImports FIXABLE \u{2501}\u{2501}\u{2501}\n";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("All checks passed!"),
            "他に診断があるなら定型行は冗長: {result}"
        );
        assert!(
            result.contains("noUnusedImports"),
            "診断は保持する: {result}"
        );
    }

    #[test]
    fn test_labeled_biome_trailing_check_block_dropped() {
        // `check ━` / `× Some errors ...` もラベル付きで来ることがある。
        let input = "web/a.ts:25:2 lint/correctness/noUnusedImports FIXABLE \u{2501}\u{2501}\u{2501}\n\
                     [biome] check \u{2501}\u{2501}\u{2501}\u{2501}\n\
                     [biome] \u{d7} Some errors were emitted while running checks.\n";
        let result = normalize_lint_output(input);
        assert!(
            !result.contains("Some errors were emitted"),
            "締めの再掲は冗長: {result}"
        );
        assert!(
            !result.contains("check \u{2501}"),
            "締めヘッダも不要: {result}"
        );
        assert!(
            result.contains("noUnusedImports"),
            "実診断は保持する: {result}"
        );
    }

    #[test]
    fn test_is_noop_success_output_accepts_labeled_lines() {
        for output in [
            "[ruff] All checks passed!",
            "[ruff] 1 file already formatted",
            "[biome] Checked 1 file in 53ms. No fixes applied.",
        ] {
            assert!(is_noop_success_output(output), "未認識の出力: {output}");
        }
        // 書き換えシグナルはラベル付きでも no-op ではない。
        for output in ["[ruff] 1 file reformatted", "[biome] Fixed 1 file."] {
            assert!(
                !is_noop_success_output(output),
                "誤って抑制する出力: {output}"
            );
        }
    }

    // === `ruff format --check` の締め行 ===

    #[test]
    fn test_ruff_would_be_reformatted_summary_dropped_when_diagnostics_follow() {
        let input = "Would reformat: web/a.py\n1 file would be reformatted\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, "Would reformat: web/a.py");
    }

    #[test]
    fn test_ruff_would_be_reformatted_summary_dropped_with_label() {
        // 拡張子フック経由ではラベルが 1 行目に付くため、締め行は 2 行目に来る。
        let input = "[ruff] Would reformat: web/a.py\n2 files would be reformatted\n";
        let result = normalize_lint_output(input);
        assert_eq!(result, "[ruff] Would reformat: web/a.py");
    }

    #[test]
    fn test_ruff_would_be_reformatted_summary_kept_when_only_content() {
        // 唯一の出力なら「整形が必要」という情報を失うので残す。
        assert_eq!(
            normalize_lint_output("1 file would be reformatted\n"),
            "1 file would be reformatted"
        );
        assert_eq!(
            normalize_lint_output("[ruff] 1 file would be reformatted\n"),
            "[ruff] 1 file would be reformatted"
        );
    }

    #[test]
    fn test_ruff_reformatted_signal_is_never_dropped() {
        // `--check` なしの書き換えモードが出す `N file(s) reformatted` は
        // 「実際に書き換えた」唯一のシグナルなので、他に内容があっても保持する。
        for summary in ["1 file reformatted", "3 files reformatted"] {
            let input = format!("Would reformat: web/a.py\n{summary}\n");
            let result = normalize_lint_output(&input);
            assert!(
                result.contains(summary),
                "書き換えシグナルを消してはいけない: {result}"
            );
        }
        // no-op 判定にも載らないこと（成功時に出力ごと破棄されない）。
        assert!(!is_noop_success_output("1 file reformatted"));
    }

    #[test]
    fn test_would_be_reformatted_requires_full_line_match() {
        // ソースコードや文中に同じ語が現れるだけの行は消さない（行全体一致が条件）。
        let input = "web/a.py:1:1 E501 line too long \u{2501}\u{2501}\u{2501}\n\
                     3 | print(\"1 file would be reformatted\")\n\
                     note: 1 file would be reformatted when --fix is passed\n\
                     10 files would be reformatted eventually\n";
        let result = normalize_lint_output(input);
        assert!(
            result.contains("print(\"1 file would be reformatted\")"),
            "ソース行は保持する: {result}"
        );
        assert!(
            result.contains("note: 1 file would be reformatted when --fix is passed"),
            "文中一致は保持する: {result}"
        );
        assert!(
            result.contains("10 files would be reformatted eventually"),
            "後続語がある行は保持する: {result}"
        );
    }

    #[test]
    fn test_is_would_be_reformatted_summary_boundaries() {
        assert!(is_would_be_reformatted_summary(
            "1 file would be reformatted"
        ));
        assert!(is_would_be_reformatted_summary(
            "12 files would be reformatted"
        ));
        // `would be` 無し = 書き換えた。対象外。
        assert!(!is_would_be_reformatted_summary("1 file reformatted"));
        assert!(!is_would_be_reformatted_summary("3 files reformatted"));
        // 件数が無い / 数字でない / 余分な語がある形も対象外。
        assert!(!is_would_be_reformatted_summary(
            "file would be reformatted"
        ));
        assert!(!is_would_be_reformatted_summary(
            "a file would be reformatted"
        ));
        assert!(!is_would_be_reformatted_summary(
            "1 file would be reformatted, 2 files already formatted"
        ));
    }
}
