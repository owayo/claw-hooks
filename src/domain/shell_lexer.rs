//! シェルのコマンド文字列の字句解析。
//!
//! コマンド文字列を 1 回読み、語・区切り・リダイレクト・ヒアドキュメントの本文・置換
//! （`$(…)` / `` `…` `` / `<(…)` / `>(…)`）を切り出す。引用・ヒアドキュメント・コメント・
//! 行継続の規則を知っているのはこのモジュールだけで、[`crate::domain::parser`] は
//! 切り出した結果からプログラム呼び出しを組み立てる。
//!
//! 迷ったときは、実行されるかもしれない文字列を読み飛ばさない側に倒す。閉じない引用や
//! 括弧は、ただの文字として扱って後ろを読み続ける。区切り行の無いヒアドキュメントの本文も、
//! コマンドとして読めるまま残す。

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::domain::invocation::shell_word;

/// 引用・置換・サブシェルの入れ子の深さ上限。
///
/// 入れ子は再帰で読むので、深すぎる入力はスタックを使い切って異常終了し、検査を素通りする。
/// 上限を超えたら読むのをやめ、呼び出し側が安全側（拒否）に倒す。
const MAX_DEPTH: usize = 128;

/// 1 回の解析で調べるバイト数の上限。
///
/// 閉じる相手や区切り行が見つからないと、先頭の 1 文字だけを文字とみなして読み直す。それが
/// 続く入力では長さの二乗の時間が掛かり、フックが時間切れになって検査を素通りする。普通の
/// 入力は 1 バイトにつき 5 回ほどしか調べないので、検査する入力の最大長でも届かない。
const MAX_STEPS: usize = 8_000_000;

/// 予約語と、コマンドの先頭で特別に扱う語。
pub(super) const KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "for", "select", "case",
    "esac", "in", "function", "time", "coproc", "{", "}", "!", "[[",
];

/// リダイレクトの演算子。
const REDIRECT_OPERATORS: &[&str] = &[
    "<", "<<", "<<-", "<<<", "<&", "<>", ">", ">>", ">&", ">|", "&>", "&>>",
];

/// トークンの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// コマンドの語（コマンド名と引数）。
    Word,
    /// コマンド名の前の代入（`NAME=value`）。
    Assignment,
    /// リダイレクト。標準入力を差し替えるなら、流し込むものを持つ。
    Redirect(Option<Input>),
    /// 複合コマンドの始まり（`(` `{` `if` `while` `until` `for` `select` `case`）。
    Open,
    /// 複合コマンドの終わり（`)` `}` `fi` `done` `esac`）。
    Close,
    /// `[[ … ]]` と `(( … ))`。
    Test,
    /// 複合コマンドの途中の予約語（`then` `do` `in` など）。
    Reserved,
    /// 実行されない語（`for` の変数とリスト、`case` の語とパターン、関数名）。
    Inert,
    /// コマンドの前に付くだけで構造を変えない語（`!`、複合コマンドの前の `time` など）。
    Prefix,
    /// 関数定義の `()` と、`case` のパターンの記号。
    Punctuation,
    /// `|` と `|&`。
    Pipe,
    /// コマンドの区切り（`;` `&` `&&` `||` と改行）。
    End,
    /// `case` の節の終わり（`;;` `;&` `;;&`）。
    ClauseEnd,
}

/// 標準入力へ流し込むもの。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Input {
    /// ファイルや別の記述子。
    File,
    /// here-string（`<<< 語`）の語の範囲（開始, 終了）。
    HereString(usize, usize),
    /// ヒアドキュメント（[`Lexed::heredocs`] の添字）。
    Heredoc(usize),
}

/// 入力の中の範囲と、その種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

/// ヒアドキュメント 1 つ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Heredoc {
    /// クォートを外した区切り語。
    delimiter: String,
    /// 区切り語が引用されているか（本文を展開しない）。
    pub quoted: bool,
    /// `<<-` か（各行の先頭のタブを除く）。
    pub strip_tabs: bool,
    /// 本文の範囲。区切り行が無ければ入力の末尾まで。
    pub body: Option<Range<usize>>,
}

/// 置換 1 つ。中のコマンドは実行される。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Substitution {
    /// 中身のコマンド文字列（バッククォートのエスケープは戻してある）。
    pub text: String,
    /// `>(…)` か（外側のコマンドの出力を標準入力から読む）。
    pub reads_output: bool,
}

/// 字句解析の結果。
#[derive(Debug, Default)]
pub(crate) struct Lexed {
    /// 置換の中を除いた、この文字列のトークン。
    pub tokens: Vec<Token>,
    pub heredocs: Vec<Heredoc>,
    /// 最も外側の置換。入れ子の置換は、中身を解析し直したときに見つかる。
    pub substitutions: Vec<Substitution>,
    /// 入れ子が深すぎるか読み直しが多すぎて、途中で読むのをやめたか。
    pub gave_up: bool,
}

/// コマンド文字列を字句解析する。
pub(crate) fn lex(text: &str) -> Lexed {
    let mut lexer = Lexer::new(text);
    lexer.scan_list(0, false, &mut Vec::new());
    // 引用しない区切りのヒアドキュメントでは、本文の置換も実行される。
    for heredoc in &lexer.heredocs {
        if let Some(body) = heredoc.body.clone().filter(|_| !heredoc.quoted) {
            let mut inner = Lexer::new(&text[body]);
            inner.steps = lexer.steps.clone();
            inner.scan_literal();
            lexer.substitutions.append(&mut inner.substitutions);
            lexer.too_deep |= inner.gave_up();
            lexer.steps = inner.steps;
        }
    }
    Lexed {
        gave_up: lexer.gave_up(),
        tokens: lexer.tokens,
        heredocs: lexer.heredocs,
        substitutions: lexer.substitutions,
    }
}

impl Lexed {
    /// 構文木に渡す、構造だけを残した同じ長さの文字列と、その中のコマンド名の位置を返す。
    ///
    /// tree-sitter-bash は、ヒアドキュメントと同じ行に続くコマンド、3 段以上のパイプの次の行、
    /// リダイレクトの後ろに続く引数などで木を崩す。構造を確かめるのに要らない部分は、
    /// 位置を保ったまま取り除いて渡す。
    ///
    /// - 語・`[[ … ]]`・`(( … ))` は、同じ長さの `_` にする
    /// - リダイレクト・ヒアドキュメントの本文・コメント・行継続は、空白にする
    /// - コマンドを終える改行は `;` にする
    #[cfg(any(feature = "ast-parser", test))]
    pub fn outline(&self, text: &str) -> (String, Vec<usize>) {
        let mut outline = vec![b' '; text.len()];
        let mut names = Vec::new();
        // コマンド名の無いリダイレクト（`> file`）は、空のコマンドにならないよう語を 1 つ置く。
        let mut bare_redirect = None;
        let mut at_start = true;
        let mut has_name = false;
        for token in &self.tokens {
            let range = token.start..token.end;
            let raw = joined(&text[range.clone()]);
            let symbol = match token.kind {
                TokenKind::Word if KEYWORDS.contains(&&*raw) => &*raw,
                TokenKind::Word | TokenKind::Inert | TokenKind::Test => {
                    outline[range].fill(b'_');
                    ""
                }
                TokenKind::Assignment => {
                    let equals = raw.find('=').unwrap_or_default();
                    outline[range.clone()].fill(b'_');
                    outline[range.start + equals] = b'=';
                    ""
                }
                TokenKind::Redirect(_) | TokenKind::Prefix => "",
                TokenKind::End if &*raw == "\n" => ";",
                TokenKind::ClauseEnd => ";;",
                _ => &*raw,
            };
            outline[token.start..token.start + symbol.len()].copy_from_slice(symbol.as_bytes());

            match token.kind {
                TokenKind::Redirect(_) if at_start => {
                    bare_redirect.get_or_insert(token.start);
                }
                TokenKind::Redirect(_) => {}
                TokenKind::Word | TokenKind::Assignment | TokenKind::Test => {
                    if token.kind != TokenKind::Assignment && !has_name {
                        names.push(token.start);
                        has_name = true;
                    }
                    bare_redirect = None;
                    at_start = false;
                }
                _ => {
                    if let Some(position) = bare_redirect.take() {
                        outline[position] = b'_';
                        names.push(position);
                    }
                    at_start = token.kind != TokenKind::Close;
                    has_name = false;
                }
            }
        }
        if let Some(position) = bare_redirect {
            outline[position] = b'_';
            names.push(position);
        }
        // 書き込むのは ASCII だけなので、必ず UTF-8 になる。
        (String::from_utf8(outline).unwrap_or_default(), names)
    }
}

/// 展開されるブレースの組（`{a,b}` / `{1..3}`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BraceGroup {
    /// `{` の位置。
    pub open: usize,
    /// 対応する `}` の位置。
    pub close: usize,
    /// 選択肢を区切るカンマの位置。`{1..3}` では空。
    pub commas: Vec<usize>,
}

/// 語の中で展開されるブレースの組を、`{` の位置の順に返す。引用と展開の中は対象にしない。
pub(crate) fn brace_groups(word: &str) -> Vec<BraceGroup> {
    let mut groups = Vec::new();
    // 開いている `{` の位置・カンマの位置・`..` があるか。
    let mut open: Vec<(usize, Vec<usize>, bool)> = Vec::new();
    let mut lexer = Lexer::new(word);
    let mut pos = 0;
    while let Some(c) = lexer.byte(pos) {
        match c {
            b'{' => open.push((pos, Vec::new(), false)),
            b'}' => {
                if let Some((start, commas, range)) = open.pop()
                    && (range || !commas.is_empty())
                {
                    groups.push(BraceGroup {
                        open: start,
                        close: pos,
                        commas,
                    });
                }
            }
            b',' => {
                if let Some((_, commas, _)) = open.last_mut() {
                    commas.push(pos);
                }
            }
            b'.' if lexer.byte(pos + 1) == Some(b'.') => {
                if let Some((_, _, range)) = open.last_mut() {
                    *range = true;
                }
            }
            _ => {
                if let Some(end) = lexer.scan_piece(pos) {
                    pos = end;
                    continue;
                }
            }
        }
        pos += 1;
    }
    groups.sort_by_key(|group| group.open);
    groups
}

/// 空白だけで語に分ける。区切り（`;` や `|`）とリダイレクトの記号は、語の文字として扱う。
///
/// 閉じない引用は、残りをすべて 1 つの語とみなす。
pub(crate) fn split_words(text: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = None;
    let mut lexer = Lexer::new(text);
    let mut pos = 0;
    while let Some(c) = lexer.byte(pos) {
        if c.is_ascii_whitespace() {
            words.extend(start.take().map(|start| &text[start..pos]));
            pos += 1;
            continue;
        }
        start.get_or_insert(pos);
        pos = match lexer.scan_piece(pos) {
            Some(end) if end == pos + 1 && matches!(c, b'"' | b'\'') => text.len(),
            piece => piece.unwrap_or(pos + 1),
        };
    }
    words.extend(start.map(|start| &text[start..]));
    words
}

/// 行継続（`\` と改行）を取り除く。
fn joined(raw: &str) -> Cow<'_, str> {
    if raw.contains("\\\n") {
        Cow::Owned(raw.replace("\\\n", ""))
    } else {
        Cow::Borrowed(raw)
    }
}

/// 行末のバックスラッシュが、次の行につながるか（`\\` の対は文字としてのバックスラッシュ）。
fn continues(line: &[u8]) -> bool {
    line.iter().rev().take_while(|&&c| c == b'\\').count() % 2 == 1
}

/// コマンドの並びを読んでいる途中の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// コマンドの先頭。予約語・代入・コマンド名のどれかを待つ。
    Command,
    /// コマンドの語を読んでいる。値は読んだ語の数。
    Argument(usize),
    /// 複合コマンドを閉じた後ろ。
    Closed,
    /// `case` の後ろの語。
    CaseWord,
    /// `case 語` の後ろの `in`。
    CaseIn,
    /// `case` のパターン。
    CasePattern,
    /// `for` / `select` の変数名。
    LoopName,
    /// `for 変数` の後ろ（`in` とリスト）。
    LoopList,
    /// `function` の後ろの名前。
    FunctionName,
}

/// 閉じる相手を探す構文。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Span {
    /// `$(…)` / `<(…)` / `>(…)`
    List,
    /// `$((…))` / `((…))`
    Arithmetic,
    /// `$[…]`
    Bracket,
    /// `"…"`
    Double,
    /// `${…}`（二重引用の中か）
    Parameter(bool),
    /// 配列や拡張グロブの `(…)`
    Group,
}

/// 見つけたものの数。途中まで読んだ結果を捨てるときに、ここまで戻す。
struct Mark {
    tokens: usize,
    heredocs: usize,
    substitutions: usize,
}

/// 字句解析器。語の値を求める側（[`crate::domain::invocation`]）も、引用と展開が閉じる位置を
/// これで調べる。
pub(super) struct Lexer<'a> {
    text: &'a str,
    bytes: &'a [u8],
    tokens: Vec<Token>,
    heredocs: Vec<Heredoc>,
    pub(super) substitutions: Vec<Substitution>,
    depth: usize,
    /// 調べたバイト数。
    steps: Cell<usize>,
    too_deep: bool,
    /// 閉じる相手が無いと分かった位置。同じ位置から何度も末尾まで探さないために覚える。
    unclosed: HashSet<(Span, usize)>,
    /// 置換の `(` の位置から、対応する `)` の位置。
    closes: HashMap<usize, usize>,
}

impl<'a> Lexer<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            tokens: Vec::new(),
            heredocs: Vec::new(),
            substitutions: Vec::new(),
            depth: 0,
            steps: Cell::new(0),
            too_deep: false,
            unclosed: HashSet::new(),
            closes: HashMap::new(),
        }
    }

    /// `pos` のバイトを返す。上限まで調べた後は、入力が終わったものとして読むのをやめさせる。
    fn byte(&self, pos: usize) -> Option<u8> {
        self.spend(1);
        self.bytes
            .get(pos)
            .copied()
            .filter(|_| self.steps.get() <= MAX_STEPS)
    }

    fn spend(&self, steps: usize) {
        self.steps.set(self.steps.get() + steps);
    }

    fn gave_up(&self) -> bool {
        self.too_deep || self.steps.get() > MAX_STEPS
    }

    /// 行継続を読み飛ばした位置を返す。行継続は、演算子や語の途中にあっても消える。
    fn skip_joins(&self, mut pos: usize) -> usize {
        while self.byte(pos) == Some(b'\\') && self.byte(pos + 1) == Some(b'\n') {
            pos += 2;
        }
        pos
    }

    /// 空白と行継続を読み飛ばした位置を返す。CRLF の `\r` も空白として扱う。
    fn skip_blanks(&self, mut pos: usize) -> usize {
        loop {
            match self.byte(pos) {
                Some(b' ' | b'\t' | b'\r') => pos += 1,
                Some(b'\\') if self.byte(pos + 1) == Some(b'\n') => pos += 2,
                _ => return pos,
            }
        }
    }

    /// `pos` を含む行の終わり（改行の位置か、入力の末尾）を返す。
    fn line_end(&self, pos: usize) -> usize {
        self.bytes[pos..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(self.bytes.len(), |offset| pos + offset)
    }

    fn push(&mut self, kind: TokenKind, start: usize, end: usize) {
        self.tokens.push(Token { kind, start, end });
    }

    fn mark(&self) -> Mark {
        Mark {
            tokens: self.tokens.len(),
            heredocs: self.heredocs.len(),
            substitutions: self.substitutions.len(),
        }
    }

    fn reset(&mut self, mark: &Mark) {
        self.tokens.truncate(mark.tokens);
        self.heredocs.truncate(mark.heredocs);
        self.substitutions.truncate(mark.substitutions);
    }

    /// 入れ子を 1 段深くして読む。上限を超えたら読むのをやめる。
    fn nested(&mut self, scan: impl FnOnce(&mut Self) -> Option<usize>) -> Option<usize> {
        self.too_deep |= self.depth >= MAX_DEPTH;
        if self.too_deep {
            return None;
        }
        self.depth += 1;
        let end = scan(self);
        self.depth -= 1;
        end
    }

    /// 閉じる相手を探す。無ければ、途中で見つけたものを捨てて `None` を返す。
    fn enclosed(
        &mut self,
        span: Span,
        open: usize,
        scan: impl FnOnce(&mut Self) -> Option<usize>,
    ) -> Option<usize> {
        if self.unclosed.contains(&(span, open)) {
            return None;
        }
        let mark = self.mark();
        let end = self.nested(scan);
        if end.is_none() {
            self.reset(&mark);
            self.unclosed.insert((span, open));
        }
        end
    }

    // === コマンドの並び ===

    /// コマンドの並びを読む。
    ///
    /// `nested` なら対応する `)` の位置を返し、見つからなければ `None` を返す。そうでなければ
    /// 末尾まで読む。`pending` は本文をまだ読んでいないヒアドキュメントで、次の改行の後ろから
    /// 順に本文が並ぶ。サブシェルの中で始めたヒアドキュメントの本文は、サブシェルを閉じた後ろの
    /// 改行から始まることもあるため、サブシェルとは共有する。
    fn scan_list(&mut self, start: usize, nested: bool, pending: &mut Vec<usize>) -> Option<usize> {
        let mut state = State::Command;
        // 開いている `case` の数。節の終わりの後ろが、パターンかコマンドかを決める。
        let mut cases = 0usize;
        let mut pos = start;
        while !self.too_deep {
            pos = self.skip_blanks(pos);
            let Some(c) = self.byte(pos) else {
                return (!nested).then_some(pos);
            };
            let next = self.skip_joins(pos + 1);
            let following = self.byte(next);
            match c {
                b'#' => pos = self.line_end(pos),
                b'\n' => {
                    if matches!(
                        state,
                        State::Argument(_) | State::Closed | State::LoopName | State::LoopList
                    ) {
                        self.push(TokenKind::End, pos, pos + 1);
                    }
                    if !matches!(state, State::CaseWord | State::CaseIn | State::CasePattern) {
                        state = State::Command;
                    }
                    pos = self.read_heredocs(pos + 1, pending);
                }
                b';' if matches!(following, Some(b';' | b'&' | b'|')) => {
                    let mut end = next + 1;
                    let third = self.skip_joins(end);
                    if following == Some(b';') && self.byte(third) == Some(b'&') {
                        end = third + 1;
                    }
                    self.push(TokenKind::ClauseEnd, pos, end);
                    state = if cases > 0 {
                        State::CasePattern
                    } else {
                        State::Command
                    };
                    pos = end;
                }
                b'&' if following == Some(b'>') => pos = self.scan_redirect(pos, pos, pending),
                b';' | b'&' | b'|' => {
                    let doubled = c != b';' && following == Some(c);
                    let piped = c == b'|' && !doubled;
                    let end = if doubled || piped && following == Some(b'&') {
                        next + 1
                    } else {
                        pos + 1
                    };
                    if piped && state == State::CasePattern {
                        self.push(TokenKind::Punctuation, pos, end);
                    } else {
                        let kind = if piped {
                            TokenKind::Pipe
                        } else {
                            TokenKind::End
                        };
                        self.push(kind, pos, end);
                        state = State::Command;
                    }
                    pos = end;
                }
                b')' if state == State::CasePattern => {
                    self.push(TokenKind::Punctuation, pos, pos + 1);
                    state = State::Command;
                    pos += 1;
                }
                b')' if nested => return Some(pos),
                b')' => {
                    self.push(TokenKind::End, pos, pos + 1);
                    state = State::Command;
                    pos += 1;
                }
                b'(' => match self.scan_paren(state, pos, next, pending) {
                    Some((after, end)) => (state, pos) = (after, end),
                    None => return (!nested).then_some(self.bytes.len()),
                },
                b'<' | b'>' if following != Some(b'(') => {
                    pos = self.scan_redirect(pos, pos, pending);
                }
                b'!' if following == Some(b'(')
                    && matches!(state, State::Command | State::Closed) =>
                {
                    self.push(TokenKind::Prefix, pos, pos + 1);
                    pos += 1;
                }
                _ => {
                    let end = self.scan_word(pos);
                    if matches!(self.byte(end), Some(b'<' | b'>')) && self.is_descriptor(pos, end) {
                        pos = self.scan_redirect(pos, end, pending);
                    } else {
                        (state, pos) = self.place_word(state, pos, end, &mut cases);
                    }
                }
            }
        }
        None
    }

    /// 語の外の `(` を読み、次の状態と位置を返す。閉じないサブシェルなら `None`。
    fn scan_paren(
        &mut self,
        state: State,
        open: usize,
        next: usize,
        pending: &mut Vec<usize>,
    ) -> Option<(State, usize)> {
        if state == State::CasePattern {
            self.push(TokenKind::Punctuation, open, open + 1);
            return Some((state, open + 1));
        }
        let close = self.skip_blanks(open + 1);
        if self.byte(close) == Some(b')') {
            // 関数定義の `名前()`。名前は実行されない。
            if state == State::Argument(1)
                && let Some(name) = self
                    .tokens
                    .iter_mut()
                    .rfind(|token| token.kind == TokenKind::Word)
            {
                name.kind = TokenKind::Inert;
            }
            self.push(TokenKind::Punctuation, open, close + 1);
            return Some((State::Command, close + 1));
        }
        if self.byte(next) == Some(b'(')
            && matches!(state, State::Command | State::Closed | State::LoopName)
            && let Some(end) = self.scan_arithmetic(next + 1)
        {
            self.push(TokenKind::Test, open, end);
            let after = if state == State::LoopName {
                State::LoopList
            } else {
                State::Closed
            };
            return Some((after, end));
        }
        // zsh の `for 変数 (リスト) コマンド`
        if matches!(state, State::LoopName | State::LoopList)
            && let Some(end) = self.scan_group(open)
        {
            self.push(TokenKind::Inert, open, end);
            return Some((State::Command, end));
        }
        // 引数の位置の `(` は、sh では構文エラーになる。fish と PowerShell では中が実行されるので、
        // どの位置にあってもサブシェルとして読む。
        self.push(TokenKind::Open, open, open + 1);
        let close = self.nested(|lexer| lexer.scan_list(open + 1, true, pending))?;
        self.push(TokenKind::Close, close, close + 1);
        Some((State::Closed, close + 1))
    }

    /// 語の種類を状態から決めて記録し、次の状態と位置を返す。
    fn place_word(
        &mut self,
        state: State,
        start: usize,
        end: usize,
        cases: &mut usize,
    ) -> (State, usize) {
        let keyword = self.keyword(start, end);
        let (kind, after) = match (state, keyword) {
            (State::Command | State::Closed, _) => {
                return self.place_command_word(keyword, start, end, cases);
            }
            (State::CaseIn, Some("in")) => {
                *cases += 1;
                (TokenKind::Reserved, State::CasePattern)
            }
            // `in` が続かなければ `case` 文ではない。
            (State::CaseIn, _) => return self.place_command_word(keyword, start, end, cases),
            (State::CaseWord, _) => (TokenKind::Inert, State::CaseIn),
            (State::CasePattern, Some("esac")) => {
                *cases = cases.saturating_sub(1);
                (TokenKind::Close, State::Closed)
            }
            (State::CasePattern, _) => (TokenKind::Inert, state),
            // zsh と PowerShell は、区切りの無い `{` でもブロックを始める
            // （`repeat 3 { … }` / `ForEach-Object { … }`）。
            (_, Some("{")) => (TokenKind::Open, State::Command),
            (State::Argument(words), _) => (TokenKind::Word, State::Argument(words + 1)),
            (State::LoopName, _) => (TokenKind::Inert, State::LoopList),
            (State::LoopList, Some("in")) => (TokenKind::Reserved, state),
            (State::LoopList, Some("do")) => (TokenKind::Reserved, State::Command),
            (State::LoopList | State::FunctionName, _) => (TokenKind::Inert, state),
        };
        self.push(kind, start, end);
        (after, end)
    }

    /// コマンドの先頭にある語を読む。
    fn place_command_word(
        &mut self,
        keyword: Option<&str>,
        start: usize,
        end: usize,
        cases: &mut usize,
    ) -> (State, usize) {
        let (kind, after, end) = match keyword {
            Some("if" | "while" | "until" | "{") => (TokenKind::Open, State::Command, end),
            Some("then" | "elif" | "else" | "do") => (TokenKind::Reserved, State::Command, end),
            Some("fi" | "done" | "}") => (TokenKind::Close, State::Closed, end),
            Some("esac") => {
                *cases = cases.saturating_sub(1);
                (TokenKind::Close, State::Closed, end)
            }
            Some("case") => (TokenKind::Open, State::CaseWord, end),
            Some("for" | "select") => (TokenKind::Open, State::LoopName, end),
            Some("function") => (TokenKind::Reserved, State::FunctionName, end),
            Some("!") => (TokenKind::Prefix, State::Command, end),
            Some("[[") if let Some(close) = self.scan_test(end) => {
                (TokenKind::Test, State::Closed, close)
            }
            Some(prefix @ ("time" | "coproc"))
                if let Some(prefix_end) = self.compound_prefix(prefix, end) =>
            {
                (TokenKind::Prefix, State::Command, prefix_end)
            }
            _ if self.is_assignment(start, end) => (TokenKind::Assignment, State::Command, end),
            _ => (TokenKind::Word, State::Argument(1), end),
        };
        self.push(kind, start, end);
        (after, end)
    }

    /// `time` / `coproc` の後ろに複合コマンドが続くなら、その手前の位置を返す。
    ///
    /// 単純なコマンドが続くときは、`time` をほかのラッパー（`sudo` など）と同じ語として扱う。
    fn compound_prefix(&self, prefix: &str, end: usize) -> Option<usize> {
        let first = self.skip_blanks(end);
        if self.starts_compound(first) {
            return Some(first);
        }
        // `time -p` のオプションと、`coproc NAME` の名前は 1 つだけ付く。
        let first_end = self.simple_word_end(first);
        let second = self.skip_blanks(first_end);
        let skippable = prefix == "coproc" || &self.text[first..first_end] == "-p";
        (skippable && first_end > first && self.starts_compound(second)).then_some(second)
    }

    /// 複合コマンドが `pos` から始まるか。
    fn starts_compound(&self, pos: usize) -> bool {
        self.byte(pos) == Some(b'(')
            || matches!(
                self.keyword(pos, self.simple_word_end(pos)),
                Some("if" | "while" | "until" | "for" | "select" | "case" | "{" | "[[")
            )
    }

    /// 引用や展開を含まない語の終わりを返す。
    fn simple_word_end(&self, start: usize) -> usize {
        self.bytes[start..]
            .iter()
            .position(|&c| !c.is_ascii_alphanumeric() && !b"_-{[".contains(&c))
            .map_or(self.bytes.len(), |offset| start + offset)
    }

    /// 予約語なら、その綴りを返す。引用やエスケープを含む語は予約語にならない。
    fn keyword(&self, start: usize, end: usize) -> Option<&'static str> {
        let word = joined(&self.text[start..end]);
        KEYWORDS.iter().copied().find(|keyword| *keyword == word)
    }

    /// `NAME=` / `NAME+=` / `NAME[…]=` で始まる代入か。
    fn is_assignment(&self, start: usize, end: usize) -> bool {
        let word = joined(&self.text[start..end]);
        let name = word
            .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
            .unwrap_or(word.len());
        if name == 0 || word.starts_with(|c: char| c.is_ascii_digit()) {
            return false;
        }
        let rest = &word[name..];
        let rest = if rest.starts_with('[') {
            // 添字は `]=` か `]+=` までとみなす。
            ["]=", "]+="]
                .iter()
                .filter_map(|close| rest.find(close))
                .min()
                .map_or("", |close| &rest[close + 1..])
        } else {
            rest
        };
        rest.starts_with('=') || rest.starts_with("+=")
    }

    /// リダイレクトの前に付く記述子（`2>` の `2`、`{fd}>` の `{fd}`）か。
    fn is_descriptor(&self, start: usize, end: usize) -> bool {
        let word = &self.bytes[start..end];
        word.iter().all(u8::is_ascii_digit)
            || word.starts_with(b"{")
                && word.ends_with(b"}")
                && word[1..word.len() - 1]
                    .iter()
                    .all(|&c| c == b'_' || c.is_ascii_alphanumeric())
                && word.len() > 2
    }

    // === リダイレクト ===

    /// リダイレクトを読み、その後ろの位置を返す。`start` から `operator` までは記述子。
    fn scan_redirect(&mut self, start: usize, operator: usize, pending: &mut Vec<usize>) -> usize {
        let mut symbol = String::new();
        let mut end = operator;
        loop {
            let at = self.skip_joins(end);
            let Some(c) = self.byte(at) else { break };
            symbol.push(char::from(c));
            // `&` で始まるのは `&>` だけなので、1 文字目は確かめずに読む。
            if end > operator && !REDIRECT_OPERATORS.contains(&symbol.as_str()) {
                symbol.pop();
                break;
            }
            end = at + 1;
        }

        let target = self.skip_blanks(end);
        let has_target = match self.byte(target) {
            None | Some(b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'#') => false,
            Some(b'<' | b'>') => self.byte(self.skip_joins(target + 1)) == Some(b'('),
            _ => true,
        };
        if has_target {
            end = self.scan_word(target);
        }

        let to_stdin = matches!(&self.text[start..operator], "" | "0") && symbol.starts_with('<');
        let input = match symbol.as_str() {
            "<<" | "<<-" if has_target => {
                let raw = joined(&self.text[target..end]);
                let index = self.heredocs.len();
                self.heredocs.push(Heredoc {
                    // 区切り語は展開されない。置換を含むものは書かれたまま比べ、区切り行が
                    // 見つからない側に倒す（語の値を求めると、置換の中をまた字句解析する）。
                    delimiter: if raw.contains("$(") {
                        raw.to_string()
                    } else {
                        shell_word(&raw).text
                    },
                    quoted: raw.contains(['\'', '"', '\\']),
                    strip_tabs: symbol == "<<-",
                    body: None,
                });
                pending.push(index);
                Input::Heredoc(index)
            }
            "<<<" if has_target => Input::HereString(target, end),
            _ => Input::File,
        };
        self.push(TokenKind::Redirect(to_stdin.then_some(input)), start, end);
        end
    }

    /// 改行の後ろに並ぶヒアドキュメントの本文を読み、その後ろの位置を返す。
    fn read_heredocs(&mut self, mut pos: usize, pending: &mut Vec<usize>) -> usize {
        for index in std::mem::take(pending) {
            let Some((body_end, next)) = self.heredoc_end(pos, &self.heredocs[index]) else {
                // 区切り行が無ければ、シェルは残りをすべて本文とみなす。区切り語の読み違いで
                // コマンドを見落とさないよう、残りはコマンドとしても読む。
                self.heredocs[index].body = Some(pos..self.bytes.len());
                break;
            };
            self.heredocs[index].body = Some(pos..body_end);
            pos = next;
        }
        pos
    }

    /// 本文の終わりと、区切り行の次の行の位置を返す。
    fn heredoc_end(&self, start: usize, heredoc: &Heredoc) -> Option<(usize, usize)> {
        let mut line_start = start;
        while line_start < self.bytes.len() {
            let mut end = self.line_end(line_start);
            let mut line = Cow::Borrowed(&self.bytes[line_start..end]);
            // 引用しない区切りでは、行末の `\` で次の行とつながる。
            while !heredoc.quoted && continues(&line) && end < self.bytes.len() {
                let next = end + 1;
                end = self.line_end(next);
                let line = line.to_mut();
                line.pop();
                line.extend_from_slice(&self.bytes[next..end]);
            }
            let mut content = &*line;
            if heredoc.strip_tabs {
                let tabs = content.iter().take_while(|&&c| c == b'\t').count();
                content = &content[tabs..];
            }
            // CRLF の入力でも区切り行を見つける。
            content = content.strip_suffix(b"\r").unwrap_or(content);
            let next = (end + 1).min(self.bytes.len());
            if content == heredoc.delimiter.as_bytes() {
                return Some((line_start, next));
            }
            self.spend(next - line_start);
            line_start = next;
        }
        None
    }

    // === 語と、語の中の構文 ===

    /// 語を読み、その後ろの位置を返す。`start` は語の文字であること。
    fn scan_word(&mut self, start: usize) -> usize {
        let mut pos = start;
        let mut previous = b' ';
        loop {
            let at = self.skip_joins(pos);
            let Some(c) = self.byte(at) else {
                // 上限で読むのをやめたときは、文字の途中で切らないよう残りをすべて含める。
                return if self.gave_up() {
                    self.bytes.len()
                } else {
                    pos
                };
            };
            let next = self.skip_joins(at + 1);
            let end = match c {
                b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b')' => return pos,
                b'<' | b'>' if self.byte(next) != Some(b'(') => return pos,
                // zsh の `=(コマンド)` は、出力を書いた一時ファイルの名前になる。
                b'=' if at == start && self.byte(next) == Some(b'(') => {
                    self.scan_substitution(next, false).unwrap_or(at + 1)
                }
                // 配列の代入と、`?(…)` のような拡張グロブ。
                b'(' => {
                    let grouped = b"?*+@!".contains(&previous)
                        || previous == b'=' && self.is_assignment(start, at);
                    match grouped.then(|| self.scan_group(at)).flatten() {
                        Some(end) => end,
                        None => return pos,
                    }
                }
                _ => self.scan_piece(at).unwrap_or(at + 1),
            };
            previous = c;
            pos = end;
        }
    }

    /// 引用・エスケープ・展開が `at` から始まるなら、その後ろの位置を返す。
    ///
    /// 閉じる相手の無いものは、先頭の 1 文字だけを文字として読む。
    fn scan_piece(&mut self, at: usize) -> Option<usize> {
        let end = match self.byte(at)? {
            b'\\' => Some((at + 2).min(self.bytes.len())),
            b'\'' => self.bytes[at + 1..]
                .iter()
                .position(|&c| c == b'\'')
                .map(|offset| at + offset + 2),
            b'"' => self.scan_double(at),
            b'`' => self.scan_backtick(at, false),
            b'$' => self.scan_dollar(at, false),
            c @ (b'<' | b'>') => {
                let next = self.skip_joins(at + 1);
                if self.byte(next) != Some(b'(') {
                    return None;
                }
                self.scan_substitution(next, c == b'>')
            }
            _ => return None,
        };
        Some(end.unwrap_or(at + 1))
    }

    /// `$` から始まる展開を読む。`quoted` は二重引用の中か。
    pub(super) fn scan_dollar(&mut self, at: usize, quoted: bool) -> Option<usize> {
        let next = self.skip_joins(at + 1);
        match self.byte(next)? {
            b'(' => {
                let second = self.skip_joins(next + 1);
                // `$((` は、`))` で閉じなければサブシェルで始まるコマンド置換になる。
                let arithmetic = (self.byte(second) == Some(b'('))
                    .then(|| self.scan_arithmetic(second + 1))
                    .flatten();
                arithmetic.or_else(|| self.scan_substitution(next, false))
            }
            b'{' => self.scan_parameter(next, quoted),
            b'[' => self.scan_bracket(next),
            b'\'' if !quoted => {
                let mut pos = next + 1;
                loop {
                    match self.byte(pos)? {
                        b'\'' => return Some(pos + 1),
                        b'\\' => pos += 2,
                        _ => pos += 1,
                    }
                }
            }
            b'"' if !quoted => self.scan_double(next),
            _ => None,
        }
    }

    /// `(…)` の中をコマンドとして読み、置換として記録する。
    pub(super) fn scan_substitution(&mut self, open: usize, reads_output: bool) -> Option<usize> {
        let close = match self.closes.get(&open) {
            Some(&close) => close,
            None => {
                let mark = self.mark();
                let close = self.enclosed(Span::List, open, |lexer| {
                    lexer.scan_list(open + 1, true, &mut Vec::new())
                })?;
                // 中で見つけたものは、中身を解析し直すときに数える。
                self.reset(&mark);
                self.closes.insert(open, close);
                close
            }
        };
        self.substitutions.push(Substitution {
            text: self.text[open + 1..close].to_string(),
            reads_output,
        });
        Some(close + 1)
    }

    /// バッククォートの置換を読む。`quoted` は二重引用の中か。
    pub(super) fn scan_backtick(&mut self, open: usize, quoted: bool) -> Option<usize> {
        let mut text = Vec::new();
        let mut pos = open + 1;
        loop {
            match self.byte(pos)? {
                b'`' => break,
                b'\\' => {
                    let escaped = self.byte(pos + 1)?;
                    // `\` が効くのは `$`・`` ` ``・`\` の前だけ。二重引用の中では `"` の前でも効く。
                    if !matches!(escaped, b'$' | b'`' | b'\\') && !(quoted && escaped == b'"') {
                        text.push(b'\\');
                    }
                    text.push(escaped);
                    pos += 2;
                }
                c => {
                    text.push(c);
                    pos += 1;
                }
            }
        }
        self.substitutions.push(Substitution {
            text: String::from_utf8_lossy(&text).into_owned(),
            reads_output: false,
        });
        Some(pos + 1)
    }

    pub(super) fn scan_double(&mut self, open: usize) -> Option<usize> {
        self.enclosed(Span::Double, open, |lexer| {
            let mut pos = open + 1;
            loop {
                pos = match lexer.byte(pos)? {
                    b'"' => return Some(pos + 1),
                    b'\\' => pos + 2,
                    b'$' => lexer.scan_dollar(pos, true).unwrap_or(pos + 1),
                    b'`' => lexer.scan_backtick(pos, true).unwrap_or(pos + 1),
                    _ => pos + 1,
                };
            }
        })
    }

    /// `${…}` を読む。`open` は `{` の位置。
    fn scan_parameter(&mut self, open: usize, quoted: bool) -> Option<usize> {
        let end = self.enclosed(Span::Parameter(quoted), open, |lexer| {
            let mut pos = open + 1;
            loop {
                pos = match lexer.byte(pos)? {
                    b'}' => return Some(pos + 1),
                    // 二重引用の中では、単一引用符もただの文字。
                    b'\'' if quoted => pos + 1,
                    b'$' => lexer.scan_dollar(pos, quoted).unwrap_or(pos + 1),
                    b'`' => lexer.scan_backtick(pos, quoted).unwrap_or(pos + 1),
                    _ => lexer.scan_piece(pos).unwrap_or(pos + 1),
                };
            }
        })?;
        // bash 5.3 以降の `${ コマンド; }` は、中身を実行した出力になる。
        if matches!(self.byte(open + 1), Some(b' ' | b'\t' | b'\n' | b'|')) {
            self.substitutions.push(Substitution {
                text: self.text[open + 2..end - 1].to_string(),
                reads_output: false,
            });
        }
        Some(end)
    }

    /// 算術式を読み、`))` の後ろの位置を返す。`start` は `((` の後ろ。
    fn scan_arithmetic(&mut self, start: usize) -> Option<usize> {
        self.enclosed(Span::Arithmetic, start, |lexer| {
            let mut depth = 0usize;
            let mut pos = start;
            loop {
                pos = match lexer.byte(pos)? {
                    b'(' => {
                        depth += 1;
                        pos + 1
                    }
                    b')' if depth > 0 => {
                        depth -= 1;
                        pos + 1
                    }
                    b')' => {
                        let last = lexer.skip_joins(pos + 1);
                        return (lexer.byte(last) == Some(b')')).then_some(last + 1);
                    }
                    b'<' | b'>' => pos + 1,
                    _ => lexer.scan_piece(pos).unwrap_or(pos + 1),
                };
            }
        })
    }

    /// 旧式の算術展開 `$[…]` を読む。`open` は `[` の位置。
    fn scan_bracket(&mut self, open: usize) -> Option<usize> {
        self.enclosed(Span::Bracket, open, |lexer| {
            let mut depth = 0usize;
            let mut pos = open + 1;
            loop {
                pos = match lexer.byte(pos)? {
                    b'[' => {
                        depth += 1;
                        pos + 1
                    }
                    b']' if depth == 0 => return Some(pos + 1),
                    b']' => {
                        depth -= 1;
                        pos + 1
                    }
                    b'<' | b'>' => pos + 1,
                    _ => lexer.scan_piece(pos).unwrap_or(pos + 1),
                };
            }
        })
    }

    /// 配列や拡張グロブの `(…)` を読む。区切り（`;` と `&`）が現れたら、その構文ではない。
    fn scan_group(&mut self, open: usize) -> Option<usize> {
        self.enclosed(Span::Group, open, |lexer| {
            let mut depth = 0usize;
            let mut pos = open + 1;
            loop {
                pos = match lexer.byte(pos)? {
                    b'(' => {
                        depth += 1;
                        pos + 1
                    }
                    b')' if depth == 0 => return Some(pos + 1),
                    b')' => {
                        depth -= 1;
                        pos + 1
                    }
                    b';' | b'&' => return None,
                    b'#' if lexer.bytes[pos - 1].is_ascii_whitespace() => lexer.line_end(pos),
                    _ => lexer.scan_piece(pos).unwrap_or(pos + 1),
                };
            }
        })
    }

    /// `[[ … ]]` を読み、`]]` の後ろの位置を返す。`start` は `[[` の後ろ。
    fn scan_test(&mut self, start: usize) -> Option<usize> {
        let mark = self.mark();
        let mut pos = start;
        loop {
            pos = self.skip_blanks(pos);
            match self.byte(pos) {
                None | Some(b';') => break,
                Some(b'\n' | b'(' | b')' | b'|' | b'&') => pos += 1,
                Some(b'<' | b'>') if self.byte(self.skip_joins(pos + 1)) != Some(b'(') => pos += 1,
                _ => {
                    let end = self.scan_word(pos);
                    if &self.bytes[pos..end] == b"]]" {
                        return Some(end);
                    }
                    pos = end;
                }
            }
        }
        self.reset(&mark);
        None
    }

    /// 引用符が効かず、展開だけが行われる文字列（ヒアドキュメントの本文）を読む。
    fn scan_literal(&mut self) {
        let mut pos = 0;
        while let Some(c) = self.byte(pos) {
            pos = match c {
                b'\\' => pos + 2,
                b'$' => self.scan_dollar(pos, true).unwrap_or(pos + 1),
                b'`' => self.scan_backtick(pos, false).unwrap_or(pos + 1),
                _ => pos + 1,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 読むのをやめずに、最後まで解析できることを確かめる。
    fn lex_all(text: &str) -> Lexed {
        let lexed = lex(text);
        assert!(!lexed.gave_up, "{text:?}");
        lexed
    }

    /// コマンドごとに、語を空白でつないで返す。
    fn commands(text: &str) -> Vec<String> {
        let mut commands = vec![Vec::new()];
        for token in &lex_all(text).tokens {
            match token.kind {
                TokenKind::Word => {
                    if let Some(words) = commands.last_mut() {
                        words.push(&text[token.start..token.end]);
                    }
                }
                TokenKind::Redirect(_) | TokenKind::Assignment => {}
                _ => commands.push(Vec::new()),
            }
        }
        commands
            .iter()
            .filter(|words| !words.is_empty())
            .map(|words| words.join(" "))
            .collect()
    }

    fn substitutions(text: &str) -> Vec<String> {
        lex_all(text)
            .substitutions
            .into_iter()
            .map(|substitution| substitution.text)
            .collect()
    }

    /// ヒアドキュメントの本文を返す。本文が無いものは `None`。
    fn heredoc_bodies(text: &str) -> Vec<Option<&str>> {
        lex_all(text)
            .heredocs
            .into_iter()
            .map(|heredoc| heredoc.body.map(|body| &text[body]))
            .collect()
    }

    fn assert_commands(cases: &[(&str, &[&str])]) {
        for (text, expected) in cases {
            assert_eq!(commands(text), *expected, "{text:?}");
        }
    }

    #[test]
    fn test_lex_simple_commands() {
        assert_commands(&[
            ("", &[]),
            (" \t\r\n# rm x", &[]),
            (
                "a 1; b 2 && c || d & e | f |& g\nh",
                &["a 1", "b 2", "c", "d", "e", "f", "g", "h"],
            ),
            // 引用・エスケープの中の区切りと空白は、語の一部になる。
            (
                r#"a 'b;c' "d|e" f\ g $'h\'i' j"k l"m"#,
                &[r#"a 'b;c' "d|e" f\ g $'h\'i' j"k l"m"#],
            ),
            // コメントは語の先頭の `#` からで、行末まで続く。
            ("a # b; c\nd e#f", &["a", "d e#f"]),
            ("# don't\na", &["a"]),
            // 行継続は、空白にも語の途中にも現れる。
            ("a \\\n b\nc\\\nd e", &["a b", "c\\\nd e"]),
            ("a |\\\n| b", &["a", "b"]),
            ("a 1\r\nb 2\r\n", &["a 1", "b 2"]),
            // 代入はコマンド名の前だけにある。
            ("A=1 B+=2 C[0]=3 D=$(x) a E=4", &["a E=4"]),
            ("1A=2 b", &["1A=2 b"]),
            // 対応する括弧の無い `)` は、読み飛ばして続きを読む。
            ("a ) b", &["a", "b"]),
        ]);
    }

    #[test]
    fn test_lex_redirects() {
        assert_commands(&[
            ("a>f 1 2>&1 b", &["a 1 b"]),
            ("> f a >>g &>h &>>i >|j <k <>l c", &["a c"]),
            ("a 2> f 3<&- {fd}>g 2x>h", &["a 2x"]),
            ("a > >(b) < <(c) d", &["a d"]),
            // `&` の後ろに空白があれば、コマンドの区切りになる。
            ("a & > f b", &["a", "b"]),
            // 対象の無いリダイレクトは、次の区切りを取り込まない。
            ("a > ; b", &["a", "b"]),
        ]);

        let stdin = |text: &str| -> Vec<Option<Input>> {
            lex_all(text)
                .tokens
                .iter()
                .filter_map(|token| match token.kind {
                    TokenKind::Redirect(input) => Some(input),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(stdin("a < f"), [Some(Input::File)]);
        assert_eq!(stdin("a 0<&3"), [Some(Input::File)]);
        assert_eq!(stdin("a 3< f > g 2>&1"), [None, None, None]);
        assert_eq!(stdin("a <<< 'b c'"), [Some(Input::HereString(6, 11))]);
        assert_eq!(stdin("a <<X"), [Some(Input::Heredoc(0))]);
    }

    #[test]
    fn test_lex_compound_commands() {
        assert_commands(&[
            (
                "if a; then b; elif c; then d; else e; fi",
                &["a", "b", "c", "d", "e"],
            ),
            ("while a; do b; done < f", &["a", "b"]),
            ("until a\ndo\nb\ndone\nc", &["a", "b", "c"]),
            ("for x in 1 2; do a $x; done", &["a $x"]),
            ("for x; do a; done", &["a"]),
            ("select x in 1 2; do a; done", &["a"]),
            ("for ((i = 0; i < 3; i++)); do a; done", &["a"]),
            ("{ a; } > f; ( b ) 2>&1 | c", &["a", "b", "c"]),
            // 予約語は、コマンドの先頭でだけ効く。引用すると効かない。
            ("a if then; \"if\" b", &["a if then", "\"if\" b"]),
            // 関数の名前は実行されない。
            ("f() { a; }", &["a"]),
            ("f () (a)", &["a"]),
            ("function f { a; }", &["a"]),
            ("function f() { a; }; f 1", &["a", "f 1"]),
            // 否定と `time` の後ろにも複合コマンドが付く。
            ("! a; !(b)", &["a", "b"]),
            ("time if a; then b; fi", &["a", "b"]),
            ("time -p { a; }", &["a"]),
            ("coproc N { a; }; coproc { b; }", &["a", "b"]),
            ("time a; coproc b c", &["time a", "coproc b c"]),
        ]);
    }

    #[test]
    fn test_lex_case_patterns_are_not_commands() {
        assert_commands(&[
            (
                "case $c in rm|kill) a;; (dd) b;& e) c;;& *) d; esac; f",
                &["a", "b", "c", "d", "f"],
            ),
            ("case x in esac; a", &["a"]),
            ("case x in\n  1 | 2)\n a\n ;;\n 3) ;;\nesac\nb", &["a", "b"]),
            (
                "case 1 in 2) case 3 in 4) a;; esac;; 5) b;; esac",
                &["a", "b"],
            ),
            (
                "$(case x in y) a;; esac) b",
                &["$(case x in y) a;; esac) b"],
            ),
        ]);
    }

    #[test]
    fn test_lex_tests_and_arithmetic_are_not_commands() {
        assert_commands(&[
            ("[[ $c =~ ^(rm|kill)$ ]] && a", &["a"]),
            ("[[ -n $x && ( $y < z || ! -e w ) ]]; a", &["a"]),
            ("[[ x == y\n&& z ]]\na", &["a"]),
            ("((a < 2)) && b", &["b"]),
            // `))` で閉じなければ、サブシェルの始まり。
            ("((a); b)", &["a", "b"]),
            // `]]` が無ければ、ただの語。
            ("[[ a; b", &["[[ a", "b"]),
        ]);
    }

    #[test]
    fn test_lex_other_shells() {
        assert_commands(&[
            // zsh
            ("for f (1 2) a $f", &["a $f"]),
            ("for f in 1 2; { a $f }", &["a $f }"]),
            ("repeat 3 { a; }", &["repeat 3", "a"]),
            ("{ a } always { b }", &["a } always", "b }"]),
            // fish
            (
                "if a; b; end; echo (c d)",
                &["a", "b", "end", "echo", "c d"],
            ),
            ("switch $x; case 1; a; end", &["switch $x", "a", "end"]),
            // PowerShell
            (
                "foreach ($f in $fs) { a $f }",
                &["foreach", "$f in $fs", "a $f }"],
            ),
            (
                "$x | ForEach-Object { a $_ }",
                &["$x", "ForEach-Object", "a $_ }"],
            ),
        ]);
    }

    #[test]
    fn test_lex_reads_after_unclosed_syntax() {
        assert_commands(&[
            ("a 'b\nc d", &["a 'b", "c d"]),
            ("a \"b\nc d", &["a \"b", "c d"]),
            ("a `b\nc d", &["a `b", "c d"]),
            ("a $(b\nc d", &["a $", "b", "c d"]),
            ("a ${b\nc d", &["a ${b", "c d"]),
            ("(a; b", &["a", "b"]),
            ("x=(a; b)", &["a", "b"]),
        ]);
        // 閉じなかった構文の中で見つけた置換は、読み直したときに 1 回だけ数える。
        assert_eq!(substitutions("a \"$(b) c"), ["b"]);
        assert_eq!(substitutions("a ${x $(b) c"), ["b"]);
    }

    #[test]
    fn test_lex_heredoc_bodies_are_not_commands() {
        // 本文は次の行から始まる。同じ行の続きは実行される。
        assert_commands(&[
            ("a <<X && b\nc\nX\nd", &["a", "b", "d"]),
            ("a <<X \\\n&& b\nc\nX\nd", &["a", "b", "d"]),
            ("(a <<X)\nc\nX\nd", &["a", "d"]),
            ("{ a <<X\nc\nX\n}\nd", &["a", "d"]),
            ("case 1 in 1) a <<X;; esac\nc\nX\nd", &["a", "d"]),
            // コメントと算術式の `<<` は、ヒアドキュメントではない。
            ("a # <<X\nb", &["a", "b"]),
            ("((1<<2))\nb", &["b"]),
            ("a $((1<<2))\nb", &["a $((1<<2))", "b"]),
            // 置換の中で始めた本文は、置換の外の行には続かない。
            ("a $(b <<X)\nc\nX", &["a $(b <<X)", "c", "X"]),
            ("a $(b <<X\nc)\nX\n)\nd", &["a $(b <<X\nc)\nX\n)", "d"]),
        ]);
        for (text, expected) in [
            ("a <<X\nb\nX\n", &[Some("b\n")][..]),
            ("a <<X <<'Y'\nb\nX\nc\nY\nd", &[Some("b\n"), Some("c\n")]),
            ("a <<'X Y'\nb\nX\nX Y\nc", &[Some("b\nX\n")]),
            ("a <<-X\n\tb\n\t\tX\nc", &[Some("\tb\n")]),
            ("a <<X\n\tX\nX\nc", &[Some("\tX\n")]),
            ("a <<X\r\nb\r\nX\r\nc", &[Some("b\r\n")]),
            // 引用しない区切りでは、行継続でつながった行は区切り行にならない。
            ("a <<X\nb \\\nX\nc\nX\nd", &[Some("b \\\nX\nc\n")]),
            ("a <<X\nb \\\\\nX\nd", &[Some("b \\\\\n")]),
            ("a <<X\n\\\nX\nd", &[Some("")]),
            ("a <<'X'\nb \\\nX\nd", &[Some("b \\\n")]),
            // 改行が無ければ、本文も無い。
            ("a <<X", &[None]),
        ] {
            assert_eq!(heredoc_bodies(text), expected, "{text:?}");
        }
    }

    #[test]
    fn test_lex_unterminated_heredoc_is_body_and_commands() {
        let text = "a <<X\nb c\nd";
        assert_eq!(heredoc_bodies(text), [Some("b c\nd")]);
        assert_eq!(commands(text), ["a", "b c", "d"]);
    }

    #[test]
    fn test_lex_substitutions() {
        for (text, expected) in [
            ("a $(b; c) `d` <(e)", &["b; c", "d", "e"][..]),
            // 記録するのは最も外側だけ。中は、呼び出し側が解析し直す。
            ("a $(b $(c) `d`)", &["b $(c) `d`"]),
            (r#"a "$(b "c)")""#, &[r#"b "c)""#]),
            ("a $(b # )\n)", &["b # )\n"]),
            ("a '$(b)' \"\\$(c)\"", &[]),
            // 算術展開と `$(…)` の区別。
            ("a $((1 + $(b)))", &["b"]),
            ("a $((b); c)", &["(b); c"]),
            ("a $[1 + $(b)]", &["b"]),
            ("a ${x:-$(b)} ${x#`c`} ${x:-'$(d)'}", &["b", "c"]),
            // 二重引用の中の `${…}` では、単一引用符は効かない。
            ("a \"${x:-'$(b)'}\"", &["b"]),
            ("a ${ b; }", &["b; "]),
            ("x=(1 $(b)) y=$(c)", &["b", "c"]),
            ("a =(b)", &["b"]),
            // バッククォートの中では、エスケープを 1 段戻す。
            (r"a `b \`c\` \$d \e`", &[r"b `c` $d \e"]),
            (r#"a "`b \"c\"`""#, &[r#"b "c""#]),
            (r#"a `b \"c\"`"#, &[r#"b \"c\""#]),
        ] {
            assert_eq!(substitutions(text), expected, "{text:?}");
        }
        let output = lex_all("a > >(b) <(c)").substitutions;
        assert!(output[0].reads_output && !output[1].reads_output);
    }

    #[test]
    fn test_lex_heredoc_substitutions() {
        // 引用しない区切りの本文では、引用符の中でも置換が実行される。
        assert_eq!(
            substitutions("a <<X\n$(b) '$(c)' \"`d`\" ${x:-$(e)} \\$(f) \\`g\\`\nX"),
            ["b", "c", "d", "e"]
        );
        for text in ["a <<'X'\n$(b)\nX", "a <<\"X\"\n$(b)\nX", "a <<\\X\n$(b)\nX"] {
            assert_eq!(substitutions(text), [""; 0], "{text:?}");
        }
    }

    #[test]
    fn test_lex_gives_up_on_deep_nesting() {
        for open in ["$(", "(", "\"$(", "${x:-", "<(", "$(("] {
            assert!(lex(&open.repeat(MAX_DEPTH + 1)).gave_up, "{open}");
        }
        assert!(!lex(&format!("{}a{}", "(".repeat(64), ")".repeat(64))).gave_up);
    }

    /// 閉じない構文が続いても、長さの二乗や指数の時間を掛けない。
    #[test]
    fn test_lex_time_is_bounded() {
        // 深さが上限より浅ければ、閉じない構文の入れ子も最後まで読む。
        for unit in ["\"$(", "$(\"", "${x:-\"", "$((", "\"${x:-", "((a "] {
            lex_all(&unit.repeat(40));
        }
        // 読み直しが多すぎる入力は、途中でやめる。
        for unit in [
            "[[ a\n",
            "[[ あ\\い\n",
            "a <<X\n",
            "a <<あ\n",
            "((a # (((\n) )\n",
        ] {
            assert!(lex(&unit.repeat(65_536 / unit.len())).gave_up, "{unit:?}");
        }
        // 普通の入力は、検査する最大の長さでも読み終える。
        for unit in [
            "a \"b $(c 'd') ${e:-f}\" 'g' `h` # i\n",
            "cat <<EOF > f\nit's a \"test\nEOF\n",
            "if [[ -n $x ]]; then a; fi\n",
            "a\\\n",
        ] {
            lex_all(&unit.repeat(65_536 / unit.len()));
        }
    }

    #[test]
    fn test_outline_keeps_structure_and_positions() {
        for (text, expected, expected_names) in [
            ("a 'b;c' | d\ne", "_ _____ | _;_", &[0, 10, 12][..]),
            ("A=1 b # c", "_=_ _    ", &[4]),
            ("A=1", "_=_", &[]),
            ("cat <<X | b\nc\nX\nd", "___     | _;    _", &[0, 10, 16]),
            ("a > f b", "_     _", &[0]),
            ("> f a", "    _", &[4]),
            ("> f; a", "_  ; _", &[0, 5]),
            ("a; > f", "_; _  ", &[0, 3]),
            ("{ a; } > f", "{ _; }    ", &[2]),
            ("if [[ x ]]; then b; fi", "if _______; then _; fi", &[3, 17]),
            ("case x in y|z) a;; esac", "case _ in _|_) _;; esac", &[15]),
            (
                "for x in 1 2; do a; done",
                "for _ in _ _; do _; done",
                &[17],
            ),
            ("f() { a; }", "_() { _; }", &[6]),
            ("! a; time { b; }", "  _;      { _; }", &[2, 12]),
        ] {
            let (outline, names) = lex_all(text).outline(text);
            assert_eq!(outline, expected, "{text:?}");
            assert_eq!(names, expected_names, "{text:?}");
            assert_eq!(outline.len(), text.len(), "{text:?}");
        }
    }

    #[test]
    fn test_split_words() {
        for (text, expected) in [
            ("", &[][..]),
            ("  a\tb\n c ", &["a", "b", "c"]),
            ("a 'b c' \"d e\"f\\ g", &["a", "'b c'", "\"d e\"f\\ g"]),
            // コマンドの区切りとリダイレクトは、語の文字のまま残す。
            ("a;b | c >d", &["a;b", "|", "c", ">d"]),
            ("a $(b c) `d e` ${f g}", &["a", "$(b c)", "`d e`", "${f g}"]),
            ("a \\あ い", &["a", "\\あ", "い"]),
            // 閉じない引用は、残りをすべて含む。
            ("a 'b c", &["a", "'b c"]),
            ("a b\"c d", &["a", "b\"c d"]),
            ("a $(b c", &["a", "$(b", "c"]),
            ("a '' b", &["a", "''", "b"]),
        ] {
            assert_eq!(split_words(text), expected, "{text:?}");
        }
    }

    #[test]
    fn test_brace_groups() {
        let groups = |word: &str| -> Vec<(usize, usize, Vec<usize>)> {
            brace_groups(word)
                .into_iter()
                .map(|group| (group.open, group.close, group.commas))
                .collect()
        };
        assert_eq!(groups("{a,b}"), [(0, 4, vec![2])]);
        assert_eq!(groups("x{1..3}y"), [(1, 6, vec![])]);
        assert_eq!(groups("{a,{b,c}}"), [(0, 8, vec![2]), (3, 7, vec![5])]);
        assert_eq!(groups("{a,$(b , c)}"), [(0, 11, vec![2])]);
        assert_eq!(groups("{a,\"b,c\"}"), [(0, 8, vec![2])]);
        // カンマも `..` も無い組、引用した組、`${…}` は展開されない。
        for word in [
            "{}",
            "{a}",
            "'{a,b}'",
            "\"{a,b}\"",
            "\\{a,b}",
            "${a,b}",
            "{a,b",
            "a,b}",
        ] {
            assert_eq!(groups(word), [], "{word}");
        }
    }
}
