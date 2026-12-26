//! シェルコマンド中のプログラム呼び出しの中間表現（IR）。
//!
//! [`crate::domain::parser::ShellParser::extract_invocations`] がコマンド文字列を解析し、
//! 実行されるプログラム呼び出しを 1 つずつ [`Invocation`] として返す。各語には
//! 「実行時の値が静的に決まるか」と「実行時に何個の引数になるか」を持たせる。
//!
//! 組み込みフィルター・カスタムフィルター・command hooks（外部の判定器にプログラム呼び出しを
//! 渡す機能）は、どれもこの IR から判定する。

use std::borrow::Cow;
use std::iter::Peekable;
use std::rc::Rc;
use std::str::Chars;

use super::parser::{ShellParser, command_key};
use super::shell_lexer::{Input, Lexed, Lexer, TokenKind, brace_groups, lex};

/// 1 つの語が実行時に何個の引数になるか。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cardinality {
    /// ちょうど 1 個の引数になる。
    One,
    /// 0 個以上の引数に展開され得る（非引用の展開・グロブ・ブレース展開、
    /// xargs が実行時に足す引数など）。
    ZeroOrMore,
}

impl Cardinality {
    /// 判定器へ渡す JSON での表記。
    pub fn as_str(self) -> &'static str {
        match self {
            Cardinality::One => "one",
            Cardinality::ZeroOrMore => "zero_or_more",
        }
    }
}

/// 呼び出しの解析の確度。
///
/// 値の大小は確度の低さを表す（`Complete` < `Uncertain` < `Speculative`）。
/// 複数の理由が重なったときは [`Analysis::max`] で低い方の確度に寄せる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Analysis {
    /// 構文として確定した呼び出し。
    Complete,
    /// 実在する呼び出しの候補だが、語の値の判定が不正確かもしれない
    /// （非静的な文字列の再評価から見つけた、構文木で確かめられなかった等）。
    Uncertain,
    /// 実在しない可能性がある過大近似（危険コマンド検出のための再解析が作る候補）。
    /// 組み込みとカスタムのフィルターは調べるが、外部の判定器には渡さない。
    Speculative,
}

impl Analysis {
    /// 判定器へ渡す JSON での表記。`Speculative` は判定器に渡さない前提だが、
    /// 表記が必要になった場合に備えて定義しておく。
    pub fn as_str(self) -> &'static str {
        match self {
            Analysis::Complete => "complete",
            Analysis::Uncertain => "uncertain",
            Analysis::Speculative => "speculative",
        }
    }
}

/// 呼び出しを構成する 1 つの語。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShellWord {
    /// 書かれたままの語（クォートを保持）。実行時に足される引数を表す合成語では空文字列。
    pub raw: String,
    /// クォートを外した語。展開は `$HOME` のように書かれたまま残す。ただし、本文を出力する
    /// だけの `$(cat <<EOF …)` は本文に置き換える。
    pub text: String,
    /// 実行時の値が静的に確定していれば `Some`。
    pub value: Option<String>,
    /// 実行時に何個の引数になるか。
    pub cardinality: Cardinality,
}

impl ShellWord {
    /// 実行時の値が静的に確定しているか。
    pub fn is_static(&self) -> bool {
        self.value.is_some()
    }
}

/// 呼び出しの標準入力。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StdinSource {
    /// リダイレクトもパイプも無い（エージェントのシェルから継承する）。
    Inherited,
    /// ヒアドキュメント / here-string。本文が静的に確定していれば `Some`。
    Literal { value: Option<Rc<str>> },
    /// パイプや `< file` など、中身の分からない入力が流れ込む。
    Other,
}

/// 実行されるプログラム呼び出し 1 つ。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Invocation {
    /// argv。`words[0]` がプログラム名。
    pub words: Vec<ShellWord>,
    /// 標準入力。
    pub stdin: StdinSource,
    /// 解析の確度。
    pub analysis: Analysis,
}

impl Invocation {
    /// プログラム名を判定用のキー（basename・実行拡張子除去・小文字化）に正規化して返す。
    ///
    /// プログラム名が静的に確定しない（`$CMD args` のように展開で決まる）場合は `None`。
    /// その場合どのプログラムが起動するかは実行時まで分からない。
    pub fn command_key(&self) -> Option<String> {
        let name = self.words.first()?.value.as_deref()?;
        let key = command_key(name);
        (!key.is_empty()).then_some(key)
    }
}

/// コマンド文字列 1 つを解析した結果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandLineAnalysis {
    /// 見つかった呼び出し（おおむねコマンド内の出現順）。
    pub invocations: Vec<Invocation>,
    /// 入力が長すぎる・深すぎるため解析を諦めたか。`true` のとき `invocations` は
    /// 不完全で、呼び出しを取りこぼしている可能性がある。
    pub pathological: bool,
}

// === 語の静的解析 ===
//
// 語の境界と、引用・展開がどこで閉じるかは字句解析（`shell_lexer`）が決める。ここでは、
// 書かれたままの語から、実行時の値が静的に決まるかを求める。

/// 書かれたままの語 1 つを [`ShellWord`] にする。
///
/// 値が静的に決まるとみなすのは、クォート除去だけで値が決まる語（単一引用・`$'...'`・展開を
/// 含まない二重引用・エスケープ）と、二重引用の中の「引数なしの `cat` とヒアドキュメント
/// 1 つだけ」のコマンド置換（[`cat_output`]）だけ。変数展開・コマンド置換・算術展開・
/// プロセス置換・非引用のグロブ文字・ブレース展開・語頭のチルダを含む語は非静的にする。値が
/// NUL を含む場合も非静的にする（引数に NUL は渡せないため、実行時の値と一致しない）。
pub(crate) fn shell_word(raw: &str) -> ShellWord {
    let mut scanner = WordScanner {
        raw,
        lexer: Lexer::new(raw),
        pos: 0,
        text: String::with_capacity(raw.len()),
        value: String::with_capacity(raw.len()),
        is_static: true,
        cardinality: Cardinality::One,
        is_windows_path: matches!(raw.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()),
    };
    scanner.scan_unquoted();
    if raw.contains('{') && !brace_groups(raw).is_empty() {
        scanner.dynamic_many();
    }
    ShellWord {
        raw: raw.to_string(),
        value: (scanner.is_static && !scanner.value.contains('\0')).then_some(scanner.value),
        text: scanner.text,
        cardinality: scanner.cardinality,
    }
}

/// 実行時に足される引数（xargs が標準入力から読んだ要素など）を表す合成語。
pub(crate) fn runtime_arguments_word() -> ShellWord {
    ShellWord {
        raw: String::new(),
        text: String::new(),
        value: None,
        cardinality: Cardinality::ZeroOrMore,
    }
}

/// 語を先頭から読んで、テキストと値を組み立てる走査器。
struct WordScanner<'a> {
    raw: &'a str,
    /// 引用と展開が閉じる位置を求めるための字句解析器。
    lexer: Lexer<'a>,
    pos: usize,
    /// [`ShellWord::text`]
    text: String,
    /// [`ShellWord::value`]。途中で静的に決まらないと分かったら捨てる。
    value: String,
    is_static: bool,
    cardinality: Cardinality,
    /// `C:\…` で始まるか。バックスラッシュをエスケープと区切りのどちらにも読めるので、
    /// テキストには残す。
    is_windows_path: bool,
}

impl WordScanner<'_> {
    fn peek(&self, offset: usize) -> Option<u8> {
        self.raw.as_bytes().get(self.pos + offset).copied()
    }

    /// 書かれたままの文字列を値に足す。
    fn push(&mut self, literal: &str) {
        self.text.push_str(literal);
        self.value.push_str(literal);
    }

    /// 今の位置の 1 文字を、そのまま値に足す。
    fn push_char(&mut self) {
        let end = self.pos
            + self.raw[self.pos..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        self.push(&self.raw[self.pos..end]);
        self.pos = end;
    }

    /// 実行時に値が決まるが、引数の個数は 1 個のまま（二重引用の中の展開など）。
    fn dynamic_one(&mut self) {
        self.is_static = false;
    }

    /// 実行時に値も個数も決まる（非引用の展開は単語分割とパス名展開を受ける）。
    fn dynamic_many(&mut self) {
        self.is_static = false;
        self.cardinality = Cardinality::ZeroOrMore;
    }

    /// 今の位置から `end` までの展開を、テキストには書かれたまま残して読み飛ばす。
    fn skip_expansion(&mut self, end: usize, splits: bool) {
        self.text.push_str(&self.raw[self.pos..end]);
        self.pos = end;
        if splits {
            self.dynamic_many();
        } else {
            self.dynamic_one();
        }
    }

    /// 閉じない引用符は、記号だけを除いて後ろを読み続ける。値は決まらない。
    fn skip_unclosed_quote(&mut self) {
        self.pos += 1;
        self.dynamic_one();
    }

    /// 引用の外を読む。
    fn scan_unquoted(&mut self) {
        // bash は代入形式の引数でも、最初の `=` と非引用の `:` の直後を展開する。
        let assignment_equals = self
            .raw
            .find('=')
            .filter(|_| ShellParser::is_env_assignment_token(self.raw));
        let mut tilde_prefix = false;
        while let Some(c) = self.peek(0) {
            let start = self.pos;
            match c {
                b'\\' => self.scan_escape(),
                b'\'' => match self.raw[start + 1..].find('\'') {
                    Some(length) => {
                        self.push(&self.raw[start + 1..start + 1 + length]);
                        self.pos = start + length + 2;
                    }
                    None => self.skip_unclosed_quote(),
                },
                b'"' => match self.lexer.scan_double(start) {
                    Some(end) => {
                        self.pos += 1;
                        self.scan_double_quoted(end - 1);
                        self.pos = end;
                    }
                    None => self.skip_unclosed_quote(),
                },
                b'$' => self.scan_dollar(false),
                b'`' => match self.lexer.scan_backtick(start, false) {
                    Some(end) => self.skip_expansion(end, true),
                    None => self.skip_unclosed_quote(),
                },
                // パス名展開: 一致するファイルがあれば複数の引数に置き換わる
                b'*' | b'?' | b'[' => {
                    self.push_char();
                    self.dynamic_many();
                }
                // 語頭、または代入値の有効な区切り直後のチルダを展開として扱う。
                b'~' if start == 0 || assignment_equals.is_some() && tilde_prefix => {
                    self.push_char();
                    self.dynamic_one();
                }
                // プロセス置換 `<(...)` / `>(...)` は /dev/fd/N のようなパスになる
                // （zsh の `=(...)` は一時ファイルのパス）。
                b'<' | b'>' | b'=' if self.peek(1) == Some(b'(') && (c != b'=' || start == 0) => {
                    match self.lexer.scan_substitution(start + 1, c == b'>') {
                        Some(end) => self.skip_expansion(end, false),
                        None => {
                            self.push_char();
                            self.dynamic_one();
                        }
                    }
                }
                // 引用されない空白は、配列の代入（`declare a=(1 2)`）の中にだけ現れる。
                b' ' | b'\t' | b'\n' | b'\r' => {
                    self.push_char();
                    self.dynamic_one();
                }
                _ => self.push_char(),
            }
            // 引用・エスケープで読み取った区切りは、展開の起点にならない。
            tilde_prefix = c == b':' || assignment_equals == Some(start);
        }
    }

    /// 引用の外のバックスラッシュを読む。
    fn scan_escape(&mut self) {
        self.pos += 1;
        match self.peek(0) {
            // 行継続: バックスラッシュと改行は語から消える
            Some(b'\n') => self.pos += 1,
            Some(b'\r') => {
                self.pos += 1;
                self.value.push('\r');
            }
            Some(_) => {
                if self.is_windows_path {
                    self.text.push('\\');
                }
                self.push_char();
            }
            None => self.push("\\"),
        }
    }

    /// 二重引用の中を、閉じる `"` の位置 `end` まで読む。
    fn scan_double_quoted(&mut self, end: usize) {
        while self.pos < end {
            match self.peek(0) {
                Some(b'\\') => {
                    self.pos += 1;
                    match self.peek(0) {
                        Some(b'\n') => {
                            self.pos += 1;
                            continue;
                        }
                        Some(b'$' | b'`' | b'"' | b'\\') => {}
                        _ => self.push("\\"),
                    }
                    self.push_char();
                }
                Some(b'$') => self.scan_dollar(true),
                Some(b'`') => match self.lexer.scan_backtick(self.pos, true) {
                    Some(end) => self.skip_expansion(end, false),
                    None => self.push_char(),
                },
                _ => self.push_char(),
            }
        }
    }

    /// `$` から始まる構文を読む。`quoted` は二重引用の中かどうか。
    fn scan_dollar(&mut self, quoted: bool) {
        let start = self.pos;
        let Some(next) = self.peek(1) else {
            self.push_char();
            return;
        };
        let end = match next {
            // ロケール翻訳文字列 `$"..."`（翻訳が無ければ二重引用と同じ）
            b'"' if !quoted => {
                self.pos += 1;
                return;
            }
            // `$'...'`（二重引用の中では、`$` の後の `'` はただの文字）
            b'\'' if quoted => {
                self.push_char();
                return;
            }
            b'\'' | b'(' | b'{' | b'[' => match self.lexer.scan_dollar(start, quoted) {
                Some(end) => end,
                None => {
                    self.push_char();
                    self.dynamic_one();
                    return;
                }
            },
            b'_' | b'a'..=b'z' | b'A'..=b'Z' => self.raw[start + 1..]
                .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
                .map_or(self.raw.len(), |length| start + 1 + length),
            b'0'..=b'9' | b'@' | b'*' | b'#' | b'?' | b'$' | b'!' | b'-' => start + 2,
            // 展開を始めない `$` はただの文字。行継続が挟まれば、続きしだいで展開になる。
            _ => {
                self.push_char();
                if next == b'\\' {
                    self.dynamic_one();
                }
                return;
            }
        };
        let expansion = &self.raw[start..end];
        match next {
            b'\'' => {
                self.push(&ansi_c_unquoted(&expansion[2..expansion.len() - 1]));
                self.pos = end;
            }
            b'(' => {
                let inner = &expansion[2..expansion.len() - 1];
                let is_command = self
                    .lexer
                    .substitutions
                    .last()
                    .is_some_and(|substitution| substitution.text == inner);
                match cat_output(inner).filter(|_| is_command) {
                    Some((output, is_static)) => {
                        self.push(&output);
                        self.pos = end;
                        // 引用しないコマンド置換は、単語分割とパス名展開を受ける。
                        if !quoted {
                            self.dynamic_many();
                        } else if !is_static {
                            self.dynamic_one();
                        }
                    }
                    // 算術展開 `$((...))` は数値 1 つになる。
                    None => self.skip_expansion(end, is_command && !quoted),
                }
            }
            // bash の旧式の算術展開 `$[...]`
            b'[' => self.skip_expansion(end, false),
            // `"$@"` と `"${array[@]}"` は、二重引用の中でも要素ごとの引数になる。
            _ => {
                let splits = !quoted || next == b'@' || next == b'{' && expansion.contains("[@]");
                self.skip_expansion(end, splits);
            }
        }
    }
}

/// `$'...'` の中身のエスケープを戻す。
fn ansi_c_unquoted(body: &str) -> String {
    let mut result = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        let Some(escaped) = chars.next() else { break };
        result.extend(match escaped {
            'a' => Some('\x07'),
            'b' => Some('\x08'),
            'e' | 'E' => Some('\x1b'),
            'f' => Some('\x0c'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\x0b'),
            '\n' | '\r' => None,
            'x' => char_from_digits(None, &mut chars, 2, 16),
            'u' => char_from_digits(None, &mut chars, 4, 16),
            'U' => char_from_digits(None, &mut chars, 8, 16),
            '0'..='7' => char_from_digits(escaped.to_digit(8), &mut chars, 2, 8),
            _ => Some(escaped),
        });
    }
    result
}

/// 文字コードを表す数字を最大 `limit` 桁読み、その文字を返す。`first` は読み終えた最初の桁。
fn char_from_digits(
    first: Option<u32>,
    chars: &mut Peekable<Chars<'_>>,
    limit: usize,
    radix: u32,
) -> Option<char> {
    let mut code = first;
    for _ in 0..limit {
        let Some(digit) = chars.next_if(|c| c.is_digit(radix)) else {
            break;
        };
        // 8 桁の 16 進数まで読むので、桁あふれは起きない。
        code = Some(code.unwrap_or_default() * radix + digit.to_digit(radix)?);
    }
    code.and_then(char::from_u32)
}

/// コマンド置換の中身が「引数なしの `cat` とヒアドキュメント（または here-string）1 つだけ」
/// なら、その出力と、出力が静的に決まるかを返す。
///
/// `--json "$(cat <<'EOF' ... EOF)"` の形で本文をコマンドの引数へ渡すのはエージェントが
/// よく使う書き方で、本文そのものが検査の対象になる。これ以外の形（パイプ・追加の引数・
/// 別のリダイレクト）は認識しない（呼び出し側は値の決まらない展開として扱う）。
fn cat_output(script: &str) -> Option<(String, bool)> {
    if !script.trim_start().starts_with("cat") || !script.contains("<<") {
        return None;
    }
    let lexed = lex(script);
    let mut input = None;
    let mut words = Vec::new();
    for token in &lexed.tokens {
        match token.kind {
            TokenKind::Word => words.push(&script[token.start..token.end]),
            TokenKind::Redirect(Some(redirected)) if input.is_none() => input = Some(redirected),
            // 区切りの後ろに語が続けば、`words` が一致しなくなる。
            TokenKind::End => {}
            _ => return None,
        }
    }
    if lexed.gave_up || !matches!(words[..], ["cat"] | ["cat", "-"]) {
        return None;
    }
    let (output, is_static) = literal_input(script, &lexed, input?)?;
    // コマンド置換は、出力の末尾の改行をすべて除く。
    Some((output.trim_end_matches('\n').to_string(), is_static))
}

/// ヒアドキュメントか here-string が標準入力へ流し込む文字列と、それが静的に決まるかを返す。
///
/// `source` は `lexed` の元の文字列。ファイルのリダイレクトと、本文の無いヒアドキュメントなら
/// `None` を返す。
pub(crate) fn literal_input(source: &str, lexed: &Lexed, input: Input) -> Option<(String, bool)> {
    match input {
        Input::File => None,
        Input::HereString(start, end) => {
            let word = shell_word(&source[start..end]);
            let is_static = word.is_static();
            // here-string は、語の末尾に改行を 1 つ足して渡す。
            Some((word.value.unwrap_or(word.text) + "\n", is_static))
        }
        Input::Heredoc(index) => {
            let heredoc = &lexed.heredocs[index];
            let mut body = Cow::Borrowed(&source[heredoc.body.clone()?]);
            if heredoc.strip_tabs {
                let lines: Vec<&str> = body
                    .split_inclusive('\n')
                    .map(|line| line.trim_start_matches('\t'))
                    .collect();
                body = Cow::Owned(lines.concat());
            }
            Some(if heredoc.quoted {
                (body.into_owned(), true)
            } else {
                unquoted_heredoc_text(&body)
            })
        }
    }
}

/// クォートしない区切りのヒアドキュメント本文のエスケープを戻し、静的に決まるかも返す。
///
/// 本文ではバックスラッシュが `\`・`$`・`` ` `` と改行だけを引用する（`\"` は
/// そのまま残る）。引用されていない `$`（展開の開始）や `` ` `` があれば、
/// 値は実行時まで決まらない。展開は書かれたまま残す。
fn unquoted_heredoc_text(body: &str) -> (String, bool) {
    let mut text = String::with_capacity(body.len());
    let mut is_static = true;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next_if(|next| matches!(next, '\n' | '$' | '`' | '\\')) {
                Some('\n') => {}
                Some(escaped) => text.push(escaped),
                None => text.push('\\'),
            },
            '$' => {
                is_static &= !chars.peek().is_some_and(|next| {
                    next.is_ascii_alphanumeric() || "_{([@*#?$!-".contains(*next)
                });
                text.push('$');
            }
            '`' => {
                is_static = false;
                text.push('`');
            }
            _ => text.push(c),
        }
    }
    (text, is_static)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "ast-parser")]
    use crate::domain::shell_lexer::KEYWORDS;

    /// 語 1 つの、静的に決まる値と、実行時の引数の個数。
    fn analyze_word(raw: &str) -> (Option<String>, Cardinality) {
        let word = shell_word(raw);
        (word.value, word.cardinality)
    }

    #[test]
    fn test_maintenance_legacy_arithmetic_and_assignment_tilde() {
        for raw in ["\"$[1+2]\"", "$[1+2]", "x=~", "a=b:~/x"] {
            assert_eq!(analyze_word(raw), (None, Cardinality::One), "{raw}");
        }
        for raw in [
            "--flag=~",
            "'x=~'",
            "x='~'",
            "x=\\~",
            "x=a\\:~",
            "x=a=~",
            "x=\"a:\"~",
        ] {
            assert!(analyze_word(raw).0.is_some(), "{raw}");
        }
        assert!(!unquoted_heredoc_text("v=$[2*3]").1);
        assert_eq!(
            unquoted_heredoc_text("v=\\$[2*3]"),
            ("v=$[2*3]".to_string(), true)
        );
        assert_eq!(analyze_word("\"$(cat <<EOF\nv=$[2*3]\nEOF\n)\"").0, None);
    }

    #[test]
    fn test_maintenance_invocation_execution_delegation() {
        for input in [
            "g\\\nws x",
            "builtin command gws x",
            "find . -ok gws x \\;",
            "find . -okdir gws x \\;",
        ] {
            let invocation = only_invocation(input, "gws");
            assert_eq!(invocation.words[0].value.as_deref(), Some("gws"));
        }
    }

    #[test]
    fn test_line_continuation_keeps_heredoc_stdin_and_raw_words() {
        for input in [
            "gws docs x \\\n --title t <<'EOF'\nbody\nEOF",
            "g\\\nws docs x <<'EOF'\nbody\nEOF",
        ] {
            let invocation = only_invocation(input, "gws");
            assert_eq!(
                invocation.stdin,
                StdinSource::Literal {
                    value: Some("body\n".into())
                }
            );
            assert_eq!(invocation.analysis, parsed_analysis());
            assert_eq!(
                invocation.words[0].raw,
                input.split(" docs").next().unwrap()
            );
        }
        assert!(invocations_of("cat <<'EOF'\na \\\nb\ngws docs x\nEOF", "gws").is_empty());
        let invocation = only_invocation("gws do\\\ncs x", "gws");
        assert_eq!(invocation.words[1].raw, "do\\\ncs");
        assert_eq!(invocation.words[1].value.as_deref(), Some("docs"));
        assert_eq!(
            only_invocation("echo \"$(g\\\nws docs x)\"", "gws").words[0].raw,
            "g\\\nws"
        );
    }

    /// 構文木で確かめられる呼び出しの確度。構文木が無いビルドでは候補にとどまる。
    fn parsed_analysis() -> Analysis {
        if cfg!(feature = "ast-parser") {
            Analysis::Complete
        } else {
            Analysis::Uncertain
        }
    }

    fn analyze(command: &str) -> CommandLineAnalysis {
        ShellParser::new().extract_invocations(command)
    }

    /// 指定したプログラム名の呼び出しを、判定器に渡すもの（Speculative 以外）だけ返す。
    fn invocations_of(command: &str, name: &str) -> Vec<Invocation> {
        analyze(command)
            .invocations
            .into_iter()
            .filter(|invocation| invocation.analysis != Analysis::Speculative)
            .filter(|invocation| invocation.command_key().as_deref() == Some(name))
            .collect()
    }

    /// 指定したプログラム名の呼び出しが 1 つだけあることを確かめて返す。
    fn only_invocation(command: &str, name: &str) -> Invocation {
        let found = invocations_of(command, name);
        assert_eq!(
            found.len(),
            1,
            "{command:?}: expected exactly one `{name}` invocation, got {found:#?}"
        );
        found.into_iter().next().unwrap()
    }

    fn values(invocation: &Invocation) -> Vec<Option<&str>> {
        invocation
            .words
            .iter()
            .map(|word| word.value.as_deref())
            .collect()
    }

    fn cardinalities(invocation: &Invocation) -> Vec<Cardinality> {
        invocation
            .words
            .iter()
            .map(|word| word.cardinality)
            .collect()
    }

    // --- 語の静的解析 ---

    #[test]
    fn test_analyze_word_static_forms() {
        let cases = [
            ("docs", "docs"),
            ("'a b'", "a b"),
            ("\"a b\"", "a b"),
            ("a\\ b", "a b"),
            ("$'a\\tb'", "a\tb"),
            ("'{\"title\":\"x\"}'", "{\"title\":\"x\"}"),
            ("--json='{}'", "--json={}"),
            ("\"q*\"", "q*"),
            ("{}", "{}"),
            ("a$", "a$"),
            ("\"\\$HOME\"", "$HOME"),
            ("\"a\\nb\"", "a\\nb"),
            ("$\"hello\"", "hello"),
            ("''", ""),
            ("x~y", "x~y"),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                analyze_word(raw),
                (Some(expected.to_string()), Cardinality::One),
                "raw word {raw:?}"
            );
        }
    }

    #[test]
    fn test_analyze_word_dynamic_forms() {
        // (語, 実行時の引数の個数)
        let cases = [
            ("$X", Cardinality::ZeroOrMore),
            ("\"$X\"", Cardinality::One),
            ("${X}", Cardinality::ZeroOrMore),
            ("\"${X:-a}\"", Cardinality::One),
            ("\"${arr[@]}\"", Cardinality::ZeroOrMore),
            ("\"$@\"", Cardinality::ZeroOrMore),
            ("$(date)", Cardinality::ZeroOrMore),
            ("\"$(date)\"", Cardinality::One),
            ("`date`", Cardinality::ZeroOrMore),
            ("\"`date`\"", Cardinality::One),
            ("$((1 + 2))", Cardinality::One),
            ("*.txt", Cardinality::ZeroOrMore),
            ("file?", Cardinality::ZeroOrMore),
            ("[ab]", Cardinality::ZeroOrMore),
            ("a{b,c}d", Cardinality::ZeroOrMore),
            ("{1..3}", Cardinality::ZeroOrMore),
            ("~/x", Cardinality::One),
            ("<(ls)", Cardinality::One),
            ("--json=$X", Cardinality::ZeroOrMore),
            ("'unterminated", Cardinality::One),
            ("\"unterminated", Cardinality::One),
            ("\"nul\\\\\u{0}\"", Cardinality::One),
        ];
        for (raw, cardinality) in cases {
            assert_eq!(analyze_word(raw), (None, cardinality), "raw word {raw:?}");
        }
    }

    #[test]
    fn test_analyze_word_heredoc_in_double_quoted_substitution() {
        let raw = "\"$(cat <<'EOF'\n{\"title\": \"テスト\", \"body\": \"$HOME は展開されない\"}\nEOF\n)\"";
        assert_eq!(
            analyze_word(raw).0.as_deref(),
            Some("{\"title\": \"テスト\", \"body\": \"$HOME は展開されない\"}")
        );

        // 区切りの引用の書き方はどれでもよい
        for delimiter in ["\"EOF\"", "\\EOF", "E'O'F"] {
            let raw = format!("\"$(cat <<{delimiter}\nbody $X\nEOF\n)\"");
            assert_eq!(analyze_word(&raw).0.as_deref(), Some("body $X"), "{raw:?}");
        }

        // 連結: `--json="$(cat <<'EOF' ... EOF)"`
        let raw = "--json=\"$(cat <<'EOF'\n[1, 2]\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("--json=[1, 2]"));

        // 本文の括弧や引用の対応が崩れていても本文として扱う
        let raw = "\"$(cat <<'EOF'\nit's (unbalanced \"\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("it's (unbalanced \""));

        // 末尾の改行はすべて除かれ、途中の空行は残る
        let raw = "\"$(cat <<'EOF'\na\n\nb\n\n\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("a\n\nb"));

        // 空の本文
        let raw = "\"$(cat <<'EOF'\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some(""));

        // `cat -` も同じ
        let raw = "\"$(cat - <<'EOF'\nx\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("x"));
    }

    #[test]
    fn test_analyze_word_unquoted_heredoc_delimiter() {
        // 展開の無い本文は確定する
        let raw = "\"$(cat <<EOF\nplain text\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("plain text"));
        // 引用された `$` / `` ` `` / `\` は文字になり、それ以外のバックスラッシュは残る
        let raw = "\"$(cat <<EOF\ncost \\$5 \\`x\\` a\\\\b \\\"q\\\"\nEOF\n)\"";
        assert_eq!(
            analyze_word(raw).0.as_deref(),
            Some("cost $5 `x` a\\b \\\"q\\\"")
        );
        // 行継続は消える
        let raw = "\"$(cat <<EOF\none \\\ntwo\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("one two"));
        // 展開のある本文は確定しない
        for body in ["$HOME", "${X}", "$(date)", "`date`", "$1"] {
            let raw = format!("\"$(cat <<EOF\nvalue {body}\nEOF\n)\"");
            assert_eq!(analyze_word(&raw), (None, Cardinality::One), "{raw:?}");
        }
        // 展開を始めない `$` はただの文字
        let raw = "\"$(cat <<EOF\nprice: 5$ / $ alone\nEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("price: 5$ / $ alone"));
    }

    #[test]
    fn test_analyze_word_dash_heredoc_strips_tabs() {
        let raw = "\"$(cat <<-'EOF'\n\t{\n\t\t\"a\": 1\n\t}\n\tEOF\n)\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("{\n\"a\": 1\n}"));
    }

    #[test]
    fn test_analyze_word_herestring_in_substitution() {
        let raw = "\"$(cat <<< '{\"a\": 1}')\"";
        assert_eq!(analyze_word(raw).0.as_deref(), Some("{\"a\": 1}"));
        let raw = "\"$(cat <<< \"$X\")\"";
        assert_eq!(analyze_word(raw), (None, Cardinality::One));
    }

    #[test]
    fn test_analyze_word_unrecognized_substitutions_stay_dynamic() {
        for raw in [
            // 非引用のコマンド置換は単語分割とパス名展開を受ける
            "$(cat <<'EOF'\nx\nEOF\n)",
            // パイプ・追加の引数・別のコマンド
            "\"$(cat <<'EOF' | tr a b\nx\nEOF\n)\"",
            "\"$(cat file <<'EOF'\nx\nEOF\n)\"",
            "\"$(printf '%s' <<'EOF'\nx\nEOF\n)\"",
            "\"$(tac <<'EOF'\nx\nEOF\n)\"",
            // 区切り行が無い
            "\"$(cat <<'EOF'\nx\n)\"",
            // 区切り行の後ろに別のコマンドがある
            "\"$(cat <<'EOF'\nx\nEOF\necho y)\"",
            // 区切り行に空白が付く（bash は区切りとみなさない）
            "\"$(cat <<'EOF'\nx\nEOF \n)\"",
        ] {
            assert_eq!(analyze_word(raw).0, None, "{raw:?}");
        }
    }

    // --- 呼び出しの抽出 ---

    #[test]
    fn test_extract_simple_invocation() {
        let invocation = only_invocation(
            "gws docs documents get --params '{\"documentId\": \"abc\"}'",
            "gws",
        );
        assert_eq!(
            values(&invocation),
            [
                Some("gws"),
                Some("docs"),
                Some("documents"),
                Some("get"),
                Some("--params"),
                Some("{\"documentId\": \"abc\"}"),
            ]
        );
        assert_eq!(invocation.stdin, StdinSource::Inherited);
        assert_eq!(invocation.analysis, parsed_analysis());
    }

    #[test]
    fn test_extract_issue_example_heredoc_json() {
        let command = "gws docs documents create --json \"$(cat <<'EOF'\n{\"title\": \"週報\", \"body\": \"本文 $HOME\"}\nEOF\n)\"";
        let invocation = only_invocation(command, "gws");
        assert_eq!(
            values(&invocation).last().copied().flatten(),
            Some("{\"title\": \"週報\", \"body\": \"本文 $HOME\"}")
        );
        assert!(invocation.words.iter().all(ShellWord::is_static));
        // コマンド置換の中の cat も呼び出しとして見つかる
        assert_eq!(invocations_of(command, "cat").len(), 1);
    }

    #[test]
    fn test_extract_dynamic_arguments() {
        let invocation = only_invocation("gws docs \"$TITLE\" $BODY *.md", "gws");
        assert_eq!(
            values(&invocation),
            [Some("gws"), Some("docs"), None, None, None]
        );
        assert_eq!(
            cardinalities(&invocation),
            [
                Cardinality::One,
                Cardinality::One,
                Cardinality::One,
                Cardinality::ZeroOrMore,
                Cardinality::ZeroOrMore,
            ]
        );
        assert_eq!(invocation.words[2].text, "$TITLE");
    }

    #[test]
    fn test_extract_normalizes_program_name() {
        for command in [
            "/opt/homebrew/bin/gws docs x",
            "g\\ws docs x",
            "'gws' docs x",
            "$'g\\x77s' docs x",
            "GWS docs x",
        ] {
            let invocation = only_invocation(command, "gws");
            assert_eq!(
                values(&invocation)[1..],
                [Some("docs"), Some("x")],
                "{command:?}"
            );
        }
    }

    #[test]
    fn test_extract_dynamic_program_name_has_no_key() {
        let analysis = analyze("$CMD docs x");
        assert!(!analysis.invocations.is_empty());
        assert!(
            analysis
                .invocations
                .iter()
                .all(|invocation| invocation.command_key().is_none())
        );
    }

    #[test]
    fn test_extract_through_wrappers() {
        for command in [
            "sudo -u me gws docs x",
            "timeout 5 gws docs x",
            "env A=1 B=2 gws docs x",
            "nohup nice -n 10 gws docs x",
            "command gws docs x",
            "sudo env A=1 timeout -s TERM 5 gws docs x",
            "A=1 gws docs x",
        ] {
            let invocation = only_invocation(command, "gws");
            assert_eq!(
                values(&invocation),
                [Some("gws"), Some("docs"), Some("x")],
                "{command:?}"
            );
        }
    }

    #[test]
    fn test_extract_sequences_pipelines_and_substitutions() {
        let command = "gws a && gws b | jq . ; echo \"$(gws c)\" || (gws d)";
        let names: Vec<Vec<Option<String>>> = invocations_of(command, "gws")
            .iter()
            .map(|invocation| {
                invocation
                    .words
                    .iter()
                    .map(|word| word.value.clone())
                    .collect()
            })
            .collect();
        for expected in ["a", "b", "c", "d"] {
            assert!(
                names.contains(&vec![Some("gws".to_string()), Some(expected.to_string())]),
                "{command:?}: missing gws {expected} in {names:?}"
            );
        }
    }

    #[test]
    fn test_extract_control_structures() {
        for command in [
            "if true; then gws docs x; fi",
            "for i in 1 2; do gws docs x; done",
            "while false; do gws docs x; done",
            "{ gws docs x; }",
            "time gws docs x",
        ] {
            let invocation = only_invocation(command, "gws");
            assert_eq!(
                values(&invocation),
                [Some("gws"), Some("docs"), Some("x")],
                "{command:?}"
            );
        }
    }

    #[test]
    fn test_extract_reevaluated_shell_strings() {
        // 静的な文字列の再評価は確定
        let invocation = only_invocation("bash -c 'gws docs \"a b\"'", "gws");
        assert_eq!(
            values(&invocation),
            [Some("gws"), Some("docs"), Some("a b")]
        );
        assert_eq!(invocation.analysis, parsed_analysis());

        for command in ["sh -c 'gws docs x'", "eval gws docs x", "eval 'gws docs x'"] {
            let invocation = only_invocation(command, "gws");
            assert_eq!(
                values(&invocation),
                [Some("gws"), Some("docs"), Some("x")],
                "{command:?}"
            );
        }

        // 非静的な文字列の再評価は候補。展開を含む語は値を確定させない
        let invocation = only_invocation("bash -c \"gws docs '$TITLE' plain\"", "gws");
        assert_eq!(invocation.analysis, Analysis::Uncertain);
        assert_eq!(
            values(&invocation),
            [Some("gws"), Some("docs"), None, Some("plain")]
        );
    }

    #[test]
    fn test_extract_xargs_and_find_exec() {
        let invocation = only_invocation("ls | xargs gws docs \"a b\"", "gws");
        assert_eq!(
            values(&invocation),
            [Some("gws"), Some("docs"), Some("a b"), None]
        );
        assert_eq!(
            invocation.words.last().map(|word| word.cardinality),
            Some(Cardinality::ZeroOrMore)
        );

        let invocation = only_invocation("ls | xargs -I{} gws docs --id {} --x", "gws");
        assert_eq!(
            values(&invocation),
            [Some("gws"), Some("docs"), Some("--id"), None, Some("--x")]
        );

        let invocation = only_invocation("find . -name '*.md' -exec gws docs {} \\;", "gws");
        assert_eq!(values(&invocation), [Some("gws"), Some("docs"), None]);
        assert_eq!(invocation.words[2].cardinality, Cardinality::One);

        let invocation = only_invocation("find . -exec gws docs {} +", "gws");
        assert_eq!(invocation.words[2].cardinality, Cardinality::ZeroOrMore);
    }

    #[test]
    fn test_extract_script_fed_to_shell() {
        let invocation = only_invocation("bash <<< 'gws docs x'", "gws");
        assert_eq!(values(&invocation), [Some("gws"), Some("docs"), Some("x")]);
        assert!(!invocations_of("bash <<'EOF'\ngws docs x\nEOF", "gws").is_empty());
        // シェル以外へ流し込んだ本文はコマンドではない
        assert!(invocations_of("cat <<'EOF'\ngws docs x\nEOF", "gws").is_empty());
    }

    #[test]
    fn test_extract_stdin_sources() {
        assert_eq!(
            only_invocation("echo a | gws docs", "gws").stdin,
            StdinSource::Other
        );
        assert_eq!(
            only_invocation("gws docs < body.json", "gws").stdin,
            StdinSource::Other
        );
        assert_eq!(
            only_invocation("gws docs <<< \"hi\"", "gws").stdin,
            StdinSource::Literal {
                value: Some("hi\n".into())
            }
        );
        assert_eq!(
            only_invocation("gws docs <<< \"$X\"", "gws").stdin,
            StdinSource::Literal { value: None }
        );
        assert_eq!(
            only_invocation("gws docs <<'EOF'\nline 1\nline 2\nEOF", "gws").stdin,
            StdinSource::Literal {
                value: Some("line 1\nline 2\n".into())
            }
        );
        assert_eq!(
            only_invocation("gws docs 2>/dev/null", "gws").stdin,
            StdinSource::Inherited
        );
    }

    #[test]
    fn test_extract_words_around_redirects() {
        let invocation = only_invocation("gws docs - <<'EOF'\nbody\nEOF", "gws");
        assert_eq!(values(&invocation), [Some("gws"), Some("docs"), Some("-")]);
        let invocation = only_invocation("gws docs - 2>/dev/null <<-EOF\n\tbody\n\tEOF", "gws");
        assert_eq!(values(&invocation), [Some("gws"), Some("docs"), Some("-")]);
        assert_eq!(
            invocation.stdin,
            StdinSource::Literal {
                value: Some("body\n".into())
            }
        );

        // リダイレクトの後ろにも引数が続く
        let invocation = only_invocation("gws 2>/dev/null docs create > out.json --x", "gws");
        assert_eq!(
            values(&invocation),
            [Some("gws"), Some("docs"), Some("create"), Some("--x")]
        );

        // `0<` の `0` は引数ではなく fd
        let invocation = only_invocation("gws docs 0< in.json", "gws");
        assert_eq!(values(&invocation), [Some("gws"), Some("docs")]);
        assert_eq!(invocation.stdin, StdinSource::Other);
    }

    #[test]
    fn test_extract_pipe_after_heredoc_line() {
        let invocation = only_invocation("cat <<'EOF' | gws docs x\nbody\nEOF", "gws");
        assert_eq!(values(&invocation), [Some("gws"), Some("docs"), Some("x")]);
        assert_eq!(invocation.stdin, StdinSource::Other);
        let cat = only_invocation("cat <<'EOF' | gws docs x\nbody\nEOF", "cat");
        assert_eq!(
            cat.stdin,
            StdinSource::Literal {
                value: Some("body\n".into())
            }
        );
    }

    #[test]
    fn test_extract_process_substitution_stdin() {
        let analysis = analyze("diff <(gws a) >(gws b)");
        let stdin_of = |argument: &str| {
            analysis
                .invocations
                .iter()
                .find(|invocation| {
                    invocation.command_key().as_deref() == Some("gws")
                        && invocation
                            .words
                            .get(1)
                            .and_then(|word| word.value.as_deref())
                            == Some(argument)
                })
                .map(|invocation| invocation.stdin.clone())
        };
        assert_eq!(stdin_of("a"), Some(StdinSource::Inherited));
        assert_eq!(stdin_of("b"), Some(StdinSource::Other));
    }

    #[test]
    fn test_extract_brace_expansion_is_speculative() {
        let analysis = analyze("{gws,x} docs");
        let speculative: Vec<&Invocation> = analysis
            .invocations
            .iter()
            .filter(|invocation| invocation.command_key().as_deref() == Some("gws"))
            .collect();
        assert!(!speculative.is_empty());
        assert!(
            speculative
                .iter()
                .all(|invocation| invocation.analysis == Analysis::Speculative)
        );
        // 引用した JSON はブレース展開されないので、呼び出しも増えない
        let command = "gws docs --json '{\"a\":1,\"b\":2}'";
        assert_eq!(analyze(command).invocations.len(), 1);
        let invocation = only_invocation(command, "gws");
        assert_eq!(
            values(&invocation).last().copied().flatten(),
            Some("{\"a\":1,\"b\":2}")
        );
    }

    #[test]
    fn test_extract_words_after_compound_redirect_are_speculative() {
        // 複合文の後ろに続く語は bash では構文エラーだが、危険コマンドの検出用に候補として残す
        let analysis = analyze("(cd x) > out rm -rf /");
        let rm = analysis
            .invocations
            .iter()
            .find(|invocation| invocation.command_key().as_deref() == Some("rm"))
            .expect("rm should be found");
        assert_eq!(rm.analysis, Analysis::Speculative);
    }

    #[test]
    fn test_extract_syntax_error_marks_uncertain() {
        let analysis = analyze("gws docs x )(");
        let found: Vec<&Invocation> = analysis
            .invocations
            .iter()
            .filter(|invocation| invocation.command_key().as_deref() == Some("gws"))
            .collect();
        assert!(!found.is_empty());
        assert!(
            found
                .iter()
                .all(|invocation| invocation.analysis >= Analysis::Uncertain)
        );
    }

    #[test]
    fn test_extract_pathological_input() {
        let long = format!("gws {}", "a ".repeat(40_000));
        assert!(analyze(&long).pathological);
        let deep = format!("{}gws x{}", "$(".repeat(200), ")".repeat(200));
        assert!(analyze(&deep).pathological);
    }

    #[test]
    fn test_extract_deep_wrapper_chain_is_pathological() {
        let command = format!("{}gws x", "sudo ".repeat(200));
        assert!(analyze(&command).pathological);
    }

    /// エージェントが実際に書く形のコマンド。
    #[test]
    fn test_extract_realistic_agent_commands() {
        let invocation = only_invocation(
            "cd /tmp && gws sheets values update --params '{\"range\":\"A1\"}' --json \"$(cat <<'EOF'\n{\"values\": [[\"テスト\"]]}\nEOF\n)\" | jq .",
            "gws",
        );
        assert_eq!(
            values(&invocation),
            [
                Some("gws"),
                Some("sheets"),
                Some("values"),
                Some("update"),
                Some("--params"),
                Some("{\"range\":\"A1\"}"),
                Some("--json"),
                Some("{\"values\": [[\"テスト\"]]}"),
            ]
        );
        assert_eq!(
            only_invocation("gws docs x | jq .", "jq").stdin,
            StdinSource::Other
        );

        let invocation = only_invocation(
            "sudo -u me bash -c 'gws docs x --json \"$(cat <<EOF\nhello\nEOF\n)\"'",
            "gws",
        );
        assert_eq!(
            values(&invocation),
            [
                Some("gws"),
                Some("docs"),
                Some("x"),
                Some("--json"),
                Some("hello")
            ]
        );

        let invocation = only_invocation("gws x \"a\"'b'$'c' > out 2>&1 &", "gws");
        assert_eq!(values(&invocation), [Some("gws"), Some("x"), Some("abc")]);
    }

    /// 本文の `'` や `(` はシェルの構文として数えない（ヒアドキュメントの本文は文字どおり）。
    #[test]
    fn test_extract_heredoc_body_with_unbalanced_syntax() {
        let invocation = only_invocation(
            "gws docs --json \"$(cat <<'EOF'\nit's (fine)\nEOF\n)\" --params '{}' && echo done",
            "gws",
        );
        assert_eq!(
            values(&invocation),
            [
                Some("gws"),
                Some("docs"),
                Some("--json"),
                Some("it's (fine)"),
                Some("--params"),
                Some("{}"),
            ]
        );
        let invocation = only_invocation("gws docs x <<'EOF' > out.json\nbody\nEOF", "gws");
        assert_eq!(
            invocation.stdin,
            StdinSource::Literal {
                value: Some("body\n".into())
            }
        );
    }

    // --- 構文木との照合 ---

    /// tree-sitter-bash がコマンド名とみなした語の、クォートを外した形。構文エラーがあれば `None`。
    #[cfg(feature = "ast-parser")]
    fn syntax_tree_names(source: &str) -> Option<Vec<String>> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_bash::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None)?;
        let mut names = Vec::new();
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.is_error() || node.is_missing() {
                return None;
            }
            // 予約語だけの文字列（`then` / `}`）や、複合コマンドの前の `time` も、
            // 構文木ではコマンド名になる。
            let name = &source[node.byte_range()];
            if node.kind() == "command_name" && !KEYWORDS.contains(&name) {
                names.push(shell_word(name).text);
            }
            pending.extend(node.children(&mut node.walk()));
        }
        Some(names)
    }

    /// 構文エラーの無い入力なら、構文木に現れるコマンドを 1 つも取りこぼさない。
    ///
    /// コーパスは、テストに現れる文字列（コマンド・期待値・メッセージ）を区別せず集めたもの。
    #[cfg(feature = "ast-parser")]
    #[test]
    fn test_invocations_cover_syntax_tree() {
        let corpus: Vec<String> =
            serde_json::from_str(include_str!("testdata/shell_corpus.json")).unwrap();
        let mut failures = Vec::new();
        for command in &corpus {
            let analysis = analyze(command);
            let found: Vec<&str> = analysis
                .invocations
                .iter()
                .map(|invocation| invocation.words[0].text.as_str())
                .collect();
            let missing: Vec<String> = syntax_tree_names(command)
                .unwrap_or_default()
                .into_iter()
                .filter(|name| !name.is_empty() && !found.contains(&name.as_str()))
                .collect();
            if !missing.is_empty() && !analysis.pathological {
                failures.push(format!("{command:?}: {missing:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
