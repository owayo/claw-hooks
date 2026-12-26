//! シェルコマンドパーサー。
//!
//! コマンド文字列から、実行されるプログラム呼び出し（[`Invocation`]）を集める。
//!
//! 1. 字句解析（[`crate::domain::shell_lexer`]）で、語・区切り・リダイレクト・置換に分ける
//! 2. 区切りまでの語を 1 つの呼び出しとし、標準入力へ何が流れ込むかを求める
//! 3. ラッパー（`sudo` など）の内側と、文字列をコマンドとして実行する形（`sh -c` / `eval` /
//!    シェルへのヒアドキュメントなど）の中身を、同じ手順で読む
//!
//! 組み込みフィルター・カスタムフィルター・command hooks は、すべてこの結果から判定する。
//! 判定ごとに別の解析を持つと、片方だけが知っている形が検出漏れ（フェイルオープン）になる。
//!
//! `ast-parser` フィーチャーが有効なら、切り出した構造を tree-sitter-bash の構文木と比べ、
//! 一致した呼び出しを確定（[`Analysis::Complete`]）とする。フィーチャーの有無で変わるのは
//! この確度だけで、見つける呼び出しは変わらない。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::LazyLock;

use base64::Engine;
use regex::{Captures, Regex};

use crate::domain::command_options::{OptionName, OptionReader, join_words, takes_next_value};
use crate::domain::invocation::{
    Analysis, Cardinality, CommandLineAnalysis, Invocation, ShellWord, StdinSource, literal_input,
    runtime_arguments_word, shell_word,
};
use crate::domain::shell_lexer::{Input, Lexed, Token, TokenKind, brace_groups, lex, split_words};

/// 読み直しの入れ子（`eval` / `sh -c` / コマンド置換など）と、ラッパーの連鎖の上限。
///
/// 読み直しは再帰なので、深すぎる入力はスタックを溢れさせて異常終了し、検査を素通りする。
/// 上限を超えたら解析を諦め、使う側が安全側（拒否）に倒す。
const MAX_RECURSION_DEPTH: usize = 64;

/// 1 つのコマンド文字列の長さの上限（バイト）。
const MAX_COMMAND_LEN: usize = 65_536;

/// 1 回の解析で読む文字列と、記録する語の合計の上限（バイト）。
///
/// `eval` や `sh -c` の中身は読み直すので、入力が短くても読む量が増え続ける形がある。
const MAX_ANALYZED_BYTES: usize = 16 * MAX_COMMAND_LEN;

/// 実コマンドを実行するラッパーコマンド。
///
/// `pkexec`（Polkit）と `gosu`（コンテナ向けの軽量 setuid 代替）は `sudo` / `doas` と同様に
/// 後続の引数を昇格権限で実行するため、ここで認識しないと `pkexec rm -rf /` や
/// `gosu root rm -rf /` のように危険コマンド検出を root 権限ごとバイパスされる。
///
/// `arch` は macOS 標準の `/usr/bin/arch` で、`arch -arm64 rm -rf /` のように
/// アーキテクチャを指定して後続コマンドを実行する（`env` / `nice` と同じ実行委譲）。
/// Linux の coreutils `arch` は引数を無視して機種名を表示するだけなので、そこでは
/// 過剰ブロックになり得るが、フェイルクローズ方針に従い検出漏れより過剰ブロックを選ぶ。
///
/// `systemd-run` は一時ユニットとしてコマンドを実行し、`--uid` / `--machine` 等で
/// 特権委譲も伴うため、`pkexec` / `gosu` と同じ理由で認識する必要がある。
///
/// `script` は擬似端末を割り当てて後続コマンドを実行する（BSD/macOS の
/// `script -q /dev/null rm -rf /` 形式）。Linux 版は `-c` でコマンド文字列を取るため
/// `SHELL_COMMANDS` にも登録して両形式を捕捉する。
const COMMAND_WRAPPERS: &[&str] = &[
    "sudo",
    "env",
    "nohup",
    "nice",
    "ionice",
    "time",
    "timeout",
    "strace",
    "ltrace",
    "doas",
    "command",
    "exec",
    "builtin",
    "setsid",
    "stdbuf",
    "unshare",
    "nsenter",
    "setpriv",
    "chroot",
    "flock",
    "taskset",
    "watch",
    "busybox",
    "toybox",
    "runuser",
    "pkexec",
    "gosu",
    "su",
    "arch",
    "systemd-run",
    "script",
    // bash >= 4 / zsh の予約語。後続をコマンドとして非同期実行する（`time` と同種の
    // 実行委譲キーワード）。登録しないと `coproc rm -rf /` が両経路とも素通しする。
    "coproc",
];

/// -c フラグでコマンド文字列を実行できるシェル / シェル相当（`su -c` 等）。
/// `su` / `runuser` は `-c "cmd"` を sh 経由で実行し、`flock` は `<file> -c cmd` 形式を
/// 取るため、いずれも shell -c と同様に内側コマンド文字列を再評価する必要がある。
/// util-linux の `script -c "cmd"` も同様にコマンド文字列をシェル経由で実行する。
const SHELL_COMMANDS: &[&str] = &[
    "bash", "sh", "zsh", "ksh", "csh", "tcsh", "fish", "dash", "cmd", "su", "runuser", "flock",
    "script",
];

/// find で後続引数をコマンドとして実行する述語
const FIND_EXEC_PREDICATES: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];

/// xargs が標準入力の要素を差し込む語。
#[derive(Debug, PartialEq, Eq)]
enum XargsPlaceholder {
    /// `-I R`: 語に含まれる R を、要素 1 つで置き換える。
    Replace(String),
    /// `-J R`（macOS / FreeBSD）: R だけの語 1 つを、要素の並びで置き換える。
    Splice(String),
}

/// コマンド名を判定用のキーに正規化する。
///
/// 以下を行う:
/// - basename 抽出（`/bin/rm`、`./rm`、`C:\Windows\rm.exe` → `rm`）
/// - 実行可能ファイル拡張子の除去（`.exe`、`.cmd`、`.bat`、`.com`、大文字小文字を問わない）
/// - 小文字化（`DEL`、`Rm` → `del`、`rm`）
///
/// これにより `/bin/rm`・`cmd.exe`・`DEL` などのパス・拡張子・大文字経由のバイパスを防ぐ。
pub(crate) fn command_key(command: &str) -> String {
    command_basename(command).to_ascii_lowercase()
}

/// パスと実行可能ファイル拡張子を除いたコマンド名を返す。大文字小文字は元のまま残す。
pub(crate) fn command_basename(command: &str) -> &str {
    // zsh の `=rm` は、PATH から見つけた `rm` のパスになる。
    let command = command
        .strip_prefix('=')
        .filter(|name| !name.is_empty())
        .unwrap_or(command);
    let leaf = command
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(command);
    // ASCII の小文字化はバイト位置を変えないので、そのまま元の文字列を切れる。
    let lower = leaf.to_ascii_lowercase();
    [".exe", ".cmd", ".bat", ".com"]
        .iter()
        .find_map(|suffix| lower.strip_suffix(suffix))
        .map_or(leaf, |stem| &leaf[..stem.len()])
}

/// コマンド文字列を解析する。
///
/// 同じイベントのフィルターが同じ文字列を順に調べるので、直前の結果を覚えておいて共有する。
pub(crate) fn analyze_command(command: &str) -> Rc<CommandLineAnalysis> {
    type Analyzed = (String, Rc<CommandLineAnalysis>);
    thread_local! {
        static LAST: RefCell<Option<Analyzed>> = const { RefCell::new(None) };
    }
    LAST.with_borrow_mut(|last| {
        if let Some((analyzed, analysis)) = last
            && analyzed == command
        {
            return Rc::clone(analysis);
        }
        let analysis = Rc::new(ShellParser::new().extract_invocations(command));
        *last = Some((command.to_string(), Rc::clone(&analysis)));
        analysis
    })
}

/// 標準入力をシェルが読んだときに、スクリプトとして実行される文字列。
#[derive(Debug, PartialEq, Eq, Hash)]
struct Script {
    text: String,
    /// 実行時の値と違うかもしれないか。
    tainted: bool,
}

/// 標準入力へ流れ込むもの。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Stdin {
    source: StdinSource,
    script: Option<Rc<Script>>,
}

impl Stdin {
    const INHERITED: Self = Self {
        source: StdinSource::Inherited,
        script: None,
    };

    /// パイプやファイル。前のコマンドの出力が分かれば `script` に渡す。
    fn other(script: Option<Rc<Script>>) -> Self {
        Self {
            source: StdinSource::Other,
            script,
        }
    }

    /// リダイレクトが流し込むもの。`text` は `lexed` の元の文字列。
    fn redirected(input: Input, text: &str, lexed: &Lexed, tainted: bool) -> Self {
        let Some((literal, is_static)) = literal_input(text, lexed, input) else {
            return if input == Input::File {
                Self::other(None)
            } else {
                Self {
                    source: StdinSource::Literal { value: None },
                    script: None,
                }
            };
        };
        let is_static = is_static && !(tainted && literal.contains(['$', '`']));
        Self {
            source: StdinSource::Literal {
                value: is_static.then(|| literal.as_str().into()),
            },
            script: Some(Rc::new(Script {
                text: literal,
                tainted: !is_static,
            })),
        }
    }
}

/// 呼び出しを集めるときの文脈。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Context {
    /// 元の語が非静的だった文字列を再評価している内側か（汚染伝播）。
    tainted: bool,
    /// この文脈で見つけた呼び出しに付ける確度の下限。
    analysis: Analysis,
    /// この文脈の既定の標準入力。
    stdin: Stdin,
}

impl Context {
    const TOP: Self = Self {
        tainted: false,
        analysis: Analysis::Complete,
        stdin: Stdin::INHERITED,
    };

    fn with_stdin(&self, stdin: Stdin) -> Self {
        Self {
            stdin,
            ..self.clone()
        }
    }

    fn at_least(&self, analysis: Analysis) -> Self {
        Self {
            analysis: self.analysis.max(analysis),
            ..self.clone()
        }
    }

    fn tainted_if(&self, tainted: bool) -> Self {
        Self {
            tainted: self.tainted || tainted,
            ..self.clone()
        }
    }

    fn invocation_analysis(&self) -> Analysis {
        if self.tainted {
            self.analysis.max(Analysis::Uncertain)
        } else {
            self.analysis
        }
    }
}

/// 集めた呼び出しと、集めるために読んだ量。
#[derive(Default)]
struct Collector {
    invocations: Vec<Invocation>,
    /// 記録した呼び出し。完全に同じ呼び出しは 1 つにする。
    recorded: HashSet<Invocation>,
    /// 読んだ文字列と文脈。同じ組からは同じ呼び出ししか見つからないので、2 度は読まない。
    analyzed: HashSet<(String, Context)>,
    bytes: usize,
    depth: usize,
    /// 上限を超えて、途中で諦めたか。
    pathological: bool,
}

impl Collector {
    /// `bytes` を読んだことを記録し、続けて読んでよいかを返す。
    fn spend(&mut self, bytes: usize) -> bool {
        self.bytes += bytes;
        self.pathological |= self.bytes > MAX_ANALYZED_BYTES;
        !self.pathological
    }

    fn record(&mut self, words: &[ShellWord], ctx: &Context) {
        if !self.spend(words.iter().map(|word| word.raw.len() + 1).sum()) {
            return;
        }
        let invocation = Invocation {
            words: words.to_vec(),
            stdin: ctx.stdin.source.clone(),
            analysis: ctx.invocation_analysis(),
        };
        if self.recorded.insert(invocation.clone()) {
            self.invocations.push(invocation);
        }
    }
}

/// 複合コマンドの後ろのリダイレクト（`{ …; } < file`）が差し替える標準入力を、
/// 複合コマンドの始まりのトークンの添字ごとに返す。
fn compound_inputs(tokens: &[Token]) -> HashMap<usize, Input> {
    let mut inputs = HashMap::new();
    let mut open = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Open => open.push(index),
            TokenKind::Close => {
                let redirects = tokens[index + 1..]
                    .iter()
                    .map_while(|token| match token.kind {
                        TokenKind::Redirect(input) => Some(input),
                        _ => None,
                    });
                if let (Some(start), Some(input)) = (open.pop(), redirects.flatten().last()) {
                    inputs.insert(start, input);
                }
            }
            _ => {}
        }
    }
    inputs
}

/// コマンドが標準出力へ書く文字列を返す。
///
/// `echo 'rm …' | sh` や `cat <<EOF | bash` で、シェルが読むスクリプトを求めるために使う。
/// 分かるのは、文字列を書き出すときによく使うコマンドだけ。
fn written_output(words: &[ShellWord], stdin: &Stdin) -> Option<Rc<Script>> {
    let (name, args) = words.split_first()?;
    let texts = || args.iter().map(|word| word.text.as_str());
    let text = match command_key(&name.text).as_str() {
        "tee" => return stdin.script.clone(),
        "cat" if texts().all(|text| text == "-") => return stdin.script.clone(),
        "echo" => {
            let is_option = |text: &&str| {
                text.len() > 1
                    && text.starts_with('-')
                    && text[1..].chars().all(|c| "neE".contains(c))
            };
            texts().skip_while(is_option).collect::<Vec<_>>().join(" ")
        }
        "printf" => {
            let mut texts = texts().skip_while(|text| *text == "--");
            formatted_output(texts.next()?, &texts.collect::<Vec<_>>())
        }
        _ => return None,
    };
    Some(Rc::new(Script {
        tainted: text.contains(['\\', '%']) || args.iter().any(|word| !word.is_static()),
        // エスケープを戻すかはシェルとオプションで変わる。戻さない場合も、改行の前後は
        // 同じ行のままなので見つかるコマンドは変わらない。
        text: text.replace("\\n", "\n") + "\n",
    }))
}

/// `printf` の書式へ引数を差し込む。数値の整形などは区別せず、引数をそのまま入れる。
fn formatted_output(format: &str, args: &[&str]) -> String {
    let mut output = String::new();
    let mut args = args.iter();
    loop {
        let remaining = args.len();
        let mut chars = format.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                output.push(c);
                continue;
            }
            // 幅や精度（`%-10s`）は読み飛ばす。
            match chars.find(|c| c.is_ascii_alphabetic() || *c == '%') {
                Some('%') => output.push('%'),
                _ => output.push_str(args.next().copied().unwrap_or_default()),
            }
        }
        // 引数が余れば、書式を繰り返す。
        if args.len() == 0 || args.len() == remaining || output.len() > MAX_COMMAND_LEN {
            return output;
        }
    }
}

/// `sh -c 台本 名前 引数…` の台本の位置パラメーター（`"$@"` / `$1` など）を、渡した語で置き換える。
///
/// 置き換えるものが無ければ `None`。`positionals` の先頭は `$0`。
fn with_positionals(script: &str, positionals: &[String]) -> Option<String> {
    static POSITIONAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"("?)\$(?:([0-9@*])|\{([0-9@*])\})("?)"#).expect("valid regex")
    });
    if positionals.is_empty() || !POSITIONAL.is_match(script) {
        return None;
    }
    let replaced = POSITIONAL.replace_all(script, |captures: &Captures<'_>| {
        let name = captures
            .get(2)
            .or(captures.get(3))
            .map_or("", |name| name.as_str());
        let words = match name.parse::<usize>() {
            Ok(index) => positionals.get(index..=index),
            Err(_) => positionals.get(1..),
        };
        let words = join_words(words.unwrap_or_default());
        match (&captures[1], &captures[4]) {
            ("\"", "\"") => words,
            (open, close) => format!("{open}{words}{close}"),
        }
    });
    Some(replaced.into_owned())
}

/// tree-sitter-bash を使用した AST ベースのシェルコマンドパーサー。
pub struct ShellParser {
    #[cfg(feature = "ast-parser")]
    parser: tree_sitter::Parser,
}

impl ShellParser {
    /// 新しい ShellParser を作成する。
    pub fn new() -> Self {
        #[cfg(feature = "ast-parser")]
        {
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_bash::LANGUAGE.into())
                .expect("Failed to load tree-sitter-bash grammar");
            Self { parser }
        }
        #[cfg(not(feature = "ast-parser"))]
        Self {}
    }

    /// シェルコマンド文字列から、実行されるプログラム呼び出しを抽出する。
    ///
    /// ラッパー（sudo / env / timeout ...）の内側、shell -c / eval / env -S / trap /
    /// シェルへ流し込んだスクリプトの再評価、xargs / find -exec、コマンド置換・
    /// プロセス置換、制御構文の中も調べる。各呼び出しの語には、実行時の値が静的に決まるかと、
    /// 実行時に何個の引数になるかを持たせる（[`shell_word`]）。
    pub fn extract_invocations(&mut self, command: &str) -> CommandLineAnalysis {
        let mut out = Collector::default();
        self.collect(command, &Context::TOP, &mut out);
        CommandLineAnalysis {
            invocations: out.invocations,
            pathological: out.pathological,
        }
    }

    // === 呼び出しの切り出し ===

    /// 入れ子を 1 段深くして読む。上限を超えたら解析を諦める。
    fn nested(&mut self, out: &mut Collector, read: impl FnOnce(&mut Self, &mut Collector)) {
        out.pathological |= out.depth >= MAX_RECURSION_DEPTH;
        if !out.pathological {
            out.depth += 1;
            read(self, out);
            out.depth -= 1;
        }
    }

    /// 文字列 1 つを解析して呼び出しを集める。再評価した内側の文字列にも使う。
    fn collect(&mut self, text: &str, ctx: &Context, out: &mut Collector) {
        out.pathological |= text.len() > MAX_COMMAND_LEN;
        if !out.spend(text.len()) || !out.analyzed.insert((text.to_string(), ctx.clone())) {
            return;
        }
        let lexed = lex(text);
        out.pathological |= lexed.gave_up;
        self.nested(out, |parser, out| {
            let confirmed = ctx.invocation_analysis() > Analysis::Complete
                || parser.matches_syntax_tree(text, &lexed);
            let ctx = if confirmed {
                ctx.clone()
            } else {
                ctx.at_least(Analysis::Uncertain)
            };
            parser.collect_commands(text, &lexed, &ctx, out);
            for substitution in &lexed.substitutions {
                // 置換の中のコマンドは、外側のコマンドではなくシェルの標準入力を読む。
                // `>(cmd)` の cmd だけは、外側のコマンドが書いた出力を読む。
                let stdin = if substitution.reads_output {
                    Stdin::other(None)
                } else {
                    Stdin::INHERITED
                };
                parser.collect(&substitution.text, &ctx.with_stdin(stdin), out);
            }
        });
    }

    /// 字句解析で切り出した構造が、tree-sitter-bash の構文木と一致するか。
    #[cfg(feature = "ast-parser")]
    fn matches_syntax_tree(&mut self, text: &str, lexed: &Lexed) -> bool {
        let (outline, commands) = lexed.outline(text);
        let Some(tree) = self.parser.parse(&outline, None) else {
            return false;
        };
        if tree.root_node().has_error() {
            return false;
        }
        // 深い木でもスタックを使わないよう、再帰せずに巡回する。
        let mut names = Vec::new();
        let mut cursor = tree.walk();
        'tree: loop {
            if cursor.node().kind() == "command_name" {
                names.push(cursor.node().start_byte());
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'tree;
                }
            }
        }
        names == commands
    }

    /// 構文木が無いので、切り出した構造は確かめられない。
    #[cfg(not(feature = "ast-parser"))]
    fn matches_syntax_tree(&mut self, _text: &str, _lexed: &Lexed) -> bool {
        false
    }

    /// トークンの並びをコマンドに分けて、呼び出しを集める。
    fn collect_commands(&mut self, text: &str, lexed: &Lexed, ctx: &Context, out: &mut Collector) {
        let inputs = compound_inputs(&lexed.tokens);
        // 今いる複合コマンドごとの、中のコマンドの既定の標準入力。
        let mut scopes = vec![ctx.stdin.clone()];
        // 次のコマンドの標準入力。パイプの後ろでは、前のコマンドの出力になる。
        let mut stdin = ctx.stdin.clone();
        let mut output = None;
        let mut after_compound = false;
        let mut index = 0;
        while let Some(token) = lexed.tokens.get(index) {
            let start = index;
            index += 1;
            match token.kind {
                TokenKind::Word | TokenKind::Assignment | TokenKind::Redirect(_) => {
                    let is_part = |token: &&Token| {
                        matches!(
                            token.kind,
                            TokenKind::Word | TokenKind::Assignment | TokenKind::Redirect(_)
                        )
                    };
                    index += lexed.tokens[index..].iter().take_while(is_part).count();
                    // 複合コマンドの後ろに続く語は構文エラーになるが、検査の候補としては残す。
                    let analysis = if after_compound {
                        Analysis::Speculative
                    } else {
                        Analysis::Complete
                    };
                    let ctx = ctx.at_least(analysis).with_stdin(stdin.clone());
                    output =
                        self.simple_command(text, lexed, &lexed.tokens[start..index], ctx, out);
                }
                TokenKind::Open => {
                    if let Some(&input) = inputs.get(&start) {
                        stdin = Stdin::redirected(input, text, lexed, ctx.tainted);
                    }
                    scopes.push(stdin.clone());
                }
                TokenKind::Close => {
                    if scopes.len() > 1 {
                        scopes.pop();
                    }
                    output = None;
                }
                TokenKind::Pipe => stdin = Stdin::other(output.take()),
                TokenKind::End | TokenKind::ClauseEnd => {
                    stdin = scopes.last().unwrap_or(&ctx.stdin).clone();
                    output = None;
                }
                TokenKind::Test
                | TokenKind::Reserved
                | TokenKind::Inert
                | TokenKind::Prefix
                | TokenKind::Punctuation => {}
            }
            after_compound = matches!(token.kind, TokenKind::Close | TokenKind::Test);
        }
    }

    /// 1 つのコマンドのトークンから呼び出しを作り、標準出力へ書く文字列が分かれば返す。
    fn simple_command(
        &mut self,
        text: &str,
        lexed: &Lexed,
        tokens: &[Token],
        mut ctx: Context,
        out: &mut Collector,
    ) -> Option<Rc<Script>> {
        let mut words = Vec::new();
        for token in tokens {
            match token.kind {
                TokenKind::Word => words.push(Self::word(&text[token.start..token.end], &ctx)),
                TokenKind::Redirect(Some(input)) => {
                    ctx.stdin = Stdin::redirected(input, text, lexed, ctx.tainted);
                }
                _ => {}
            }
        }
        let output = written_output(&words, &ctx.stdin);
        let expanded = Self::brace_expanded_words(&words, &ctx, out);
        self.emit(words, &ctx, out);
        if let Some(expanded) = expanded {
            // 展開した並びは、引用やほかの展開との組み合わせで実際と違うことがある。
            self.emit(expanded, &ctx.at_least(Analysis::Speculative), out);
        }
        output
    }

    /// 書かれたままの語を IR の語にする。
    fn word(raw: &str, ctx: &Context) -> ShellWord {
        let mut word = shell_word(raw);
        // 非静的な文字列を再評価している内側では、展開やグロブを含む語の値は外側の
        // 展開結果で変わり得る（`bash -c "gws '$X'"` の `'$X'` は実行時には X の値になる）。
        if ctx.tainted && raw.contains(['$', '`', '*', '?', '[', '{', '~']) {
            word.value = None;
        }
        word
    }

    /// ブレース展開（`{rm,-rf,x}`）を済ませた語の並びを返す。展開するものが無ければ `None`。
    fn brace_expanded_words(
        words: &[ShellWord],
        ctx: &Context,
        out: &mut Collector,
    ) -> Option<Vec<ShellWord>> {
        let expands = |word: &str| {
            word.contains('{')
                .then(|| brace_groups(word))?
                .into_iter()
                .find(|group| !group.commas.is_empty())
        };
        words.iter().find(|word| expands(&word.raw).is_some())?;
        let mut expanded = Vec::new();
        for word in words {
            // 先頭の選択肢から順に取り出す。
            let mut pending = vec![word.raw.clone()];
            while let Some(raw) = pending.pop() {
                if !out.spend(raw.len()) {
                    return None;
                }
                let Some(group) = expands(&raw) else {
                    // 引用しない空の語は、展開の後で消える（`{,rm}` は `rm` を起動する）。
                    if !raw.is_empty() || word.raw.is_empty() {
                        expanded.push(Self::word(&raw, ctx));
                    }
                    continue;
                };
                let mut ends = group.commas;
                ends.push(group.close);
                for (index, end) in ends.iter().enumerate().rev() {
                    let start = index.checked_sub(1).map_or(group.open, |index| ends[index]) + 1;
                    pending.push(
                        [
                            &raw[..group.open],
                            &raw[start..*end],
                            &raw[group.close + 1..],
                        ]
                        .concat(),
                    );
                }
            }
        }
        Some(expanded)
    }

    /// 呼び出しを記録し、その呼び出しが実行する内側の呼び出し（ラッパーの配下・再評価）も辿る。
    ///
    /// ラッパーの連鎖（`sudo sudo … rm`）は反復で辿る。再帰にすると、連鎖の長さに比例して
    /// スタックを使う。
    fn emit(&mut self, mut words: Vec<ShellWord>, ctx: &Context, out: &mut Collector) {
        for _ in 0..MAX_RECURSION_DEPTH {
            let Some((name, args)) = words.split_first() else {
                return;
            };
            out.record(&words, ctx);
            if out.pathological {
                return;
            }
            let texts: Vec<String> = args.iter().map(|word| word.text.clone()).collect();
            self.reevaluate(&command_key(&name.text), args, &texts, ctx, out);
            let Some(index) = Self::find_wrapped_command_index(&name.text, &texts) else {
                return;
            };
            words.drain(..=index);
        }
        out.pathological = true;
    }

    // === 再評価 ===

    /// 呼び出しが後続の語や標準入力をコマンドとして実行する形なら、その内側の呼び出しを集める。
    ///
    /// `texts` は `args` のクォートを外した形。
    fn reevaluate(
        &mut self,
        key: &str,
        args: &[ShellWord],
        texts: &[String],
        ctx: &Context,
        out: &mut Collector,
    ) {
        match key {
            // xargs と find -exec は、後続の語をシェルを介さず argv として実行する。文字列へ
            // 戻して読み直すと語の境界が崩れる（`xargs gws "a b"` が 4 語に割れる）ため、
            // 語の列をそのまま切り出す。
            "xargs" => {
                if let Some(index) = Self::find_xargs_command_index(texts) {
                    let inner = Self::xargs_command(&args[index..], &texts[..index]);
                    // xargs は実行するコマンドの標準入力を /dev/null にする。
                    let ctx = ctx.with_stdin(Stdin::INHERITED);
                    self.nested(out, |parser, out| parser.emit(inner, &ctx, out));
                }
            }
            "find" => {
                for (start, end, batched) in Self::find_exec_ranges(texts) {
                    let mut inner = args[start..end].to_vec();
                    // `{}` は見つかったパスに置き換わる。`+` 終端なら複数のパスになる。
                    for word in inner.iter_mut().filter(|word| word.text.contains("{}")) {
                        word.value = None;
                        if batched {
                            word.cardinality = Cardinality::ZeroOrMore;
                        }
                    }
                    let ctx = ctx.with_stdin(Stdin::INHERITED);
                    self.nested(out, |parser, out| parser.emit(inner, &ctx, out));
                }
            }
            _ => {
                // 引数で渡したスクリプトは、呼び出しと同じ標準入力を読む。
                let inner = ctx.tainted_if(args.iter().any(|word| !word.is_static()));
                for script in Self::reevaluated_scripts(key, texts) {
                    self.collect(&script, &inner, out);
                }
                if let Some(script) = Self::script_with_positionals(key, texts) {
                    self.collect(&script, &inner.at_least(Analysis::Speculative), out);
                }
                if let Some(script) = &ctx.stdin.script
                    && Self::reads_script_from_stdin(key, texts)
                {
                    let ctx = ctx.tainted_if(script.tainted).with_stdin(Stdin::INHERITED);
                    self.collect(&script.text, &ctx, out);
                }
            }
        }
    }

    /// 引数の文字列をコマンドとして実行するプログラムなら、その文字列を列挙する。
    ///
    /// 新しい再評価の形への対応は、ここと [`Self::reads_script_from_stdin`] に足す。
    fn reevaluated_scripts(key: &str, args: &[String]) -> Vec<String> {
        let script = match key {
            // PowerShell の -Command は残りの引数をコードとして実行する。
            // Bash の -c クラスタ判定では -ConfigurationName 等まで誤認するため分ける。
            "powershell" | "pwsh" => {
                Self::extract_powershell_command_from_args(args, key == "powershell")
            }
            // env -S / --split-string（分割した文字列をコマンドとして実行する）
            "env" => Self::expand_env_split_string(args),
            "eval" => Self::join_eval_args(args),
            // trap（登録した文字列をシグナル受信時にシェルが実行する）
            "trap" => Self::extract_trap_command_string_from_args(args),
            // `-x` の無い watch は、引数を空白でつないだ文字列をシェルへ渡す。
            "watch" if !Self::runs_operands("watch", args) => {
                let mut options = OptionReader::new(key, args);
                options.by_ref().for_each(drop);
                args.get(options.index()..).map(|words| words.join(" "))
            }
            // shell -c "command"（su -c / runuser -c / flock -c なども含む）
            _ if SHELL_COMMANDS.contains(&key) => return Self::shell_scripts_from_args(key, args),
            _ => None,
        };
        script.into_iter().collect()
    }

    /// `sh -c 台本 名前 引数…` の台本に、渡した引数を差し込んだものを返す。
    ///
    /// `sh -c '"$@"' _ rm x` のように、実行するコマンドを引数の側に書く形を見つけるために使う。
    fn script_with_positionals(key: &str, args: &[String]) -> Option<String> {
        if !Self::is_posix_shell(key) {
            return None;
        }
        let index = Self::posix_shell_script_index(args)?;
        with_positionals(args.get(index)?, &args[index + 1..])
    }

    /// 標準入力をスクリプトとして実行する使い方か（`bash <<EOF` / `… | sudo sh` / `sudo -s`）。
    fn reads_script_from_stdin(key: &str, args: &[String]) -> bool {
        let is_stdin = |path: &String| {
            matches!(
                path.as_str(),
                "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0"
            )
        };
        let runs_command = || Self::find_wrapped_command_index(key, args).is_some();
        match key {
            "." | "source" => args.first().is_some_and(is_stdin),
            // コマンドを省くと、利用者のシェルを起動する。
            "su" | "runuser" | "script" => {
                !runs_command() && Self::shell_scripts_from_args(key, args).is_empty()
            }
            "chroot" | "nsenter" | "unshare" | "pkexec" | "run0" => !runs_command(),
            // `-s` と `-i` だけが、コマンドを省いてもシェルを起動する。
            "sudo" | "doas" => {
                !runs_command()
                    && OptionReader::new(key, args).any(|(name, _)| {
                        matches!(name, OptionName::Short('s' | 'i'))
                            || name.is_long("shell")
                            || name.is_long("login")
                    })
            }
            "cmd" => Self::cmd_script(args).is_none(),
            "fish" => {
                let mut options = OptionReader::new(key, args);
                let runs_script = options
                    .by_ref()
                    .any(|(name, _)| name == OptionName::Short('c') || name.is_long("command"));
                !runs_script && args.get(options.index()).is_none_or(is_stdin)
            }
            _ if Self::is_posix_shell(key) => {
                Self::posix_shell_script_index(args).is_none()
                    && (args.iter().any(|word| Self::has_shell_flag(word, 's'))
                        || args
                            .get(Self::shell_operand_index(args, 0))
                            .is_none_or(is_stdin))
            }
            _ => false,
        }
    }

    /// `sh -c` と同じ規則で引数を読むシェルか。
    fn is_posix_shell(key: &str) -> bool {
        SHELL_COMMANDS.contains(&key)
            && !matches!(key, "su" | "runuser" | "flock" | "script" | "fish" | "cmd")
    }

    /// `-c` などで渡されたシェルの実行文字列を列挙する。`key` は [`SHELL_COMMANDS`] のいずれか。
    fn shell_scripts_from_args(key: &str, args: &[String]) -> Vec<String> {
        let posix_script =
            || Self::posix_shell_script_index(args).and_then(|index| args.get(index).cloned());
        match key {
            // `-c` が値を取るオプションになっているプログラム。
            "su" | "runuser" | "flock" | "script" | "fish" => {
                Self::scripts_from_option_values(key, args)
            }
            "cmd" => Self::cmd_script(args)
                .or_else(posix_script)
                .into_iter()
                .collect(),
            _ => posix_script().into_iter().collect(),
        }
    }

    /// `sh -c` の実行文字列の位置を返す。
    ///
    /// シェルの `-c` は値を取らないフラグで、残りのオプションを読み終えた後の最初の語が
    /// 実行文字列になる（`sh -c -x 'rm …'` / `bash -ceuo pipefail 'rm …'` / `bash -c -- 'rm …'`）。
    /// `-c` の直後を実行文字列とみなすと、`-x` や `pipefail` を調べて終わってしまう。
    fn posix_shell_script_index(args: &[String]) -> Option<usize> {
        let flag = args
            .iter()
            .position(|word| Self::has_shell_flag(word, 'c'))?;
        Some(Self::shell_operand_index(args, flag))
    }

    /// シェルの短縮フラグの束（`-euc` など）が、`flag` を含むか。
    fn has_shell_flag(word: &str, flag: char) -> bool {
        word.starts_with('-') && !word.starts_with("--") && word.contains(flag)
    }

    /// `start` からシェルのオプションを読み飛ばし、最初の非オプション語の位置を返す。
    fn shell_operand_index(args: &[String], start: usize) -> usize {
        let mut index = start;
        while let Some(word) = args.get(index) {
            // シェルでは、単独の `-` も `--` と同じくオプションの終わりを表す。
            if matches!(word.as_str(), "--" | "-") {
                return index + 1;
            }
            if !word.starts_with(['-', '+']) {
                return index;
            }
            index += 1;
            index += if word.starts_with("--") {
                usize::from(matches!(
                    word.as_str(),
                    "--rcfile" | "--init-file" | "--emulate"
                ))
            } else {
                // `-o` / `-O` は束のどこに書いても、オプション名を後ろの語から取る。
                word.matches(['o', 'O']).count()
            };
        }
        index
    }

    /// `cmd /c` の実行文字列を返す。`/c` より後ろは、すべて 1 つのコマンドラインになる。
    ///
    /// `/cdel` のように付けて書く形と、Git Bash がパスへ書き換えないように重ねて書く `//c` も受ける。
    fn cmd_script(args: &[String]) -> Option<String> {
        args.iter().enumerate().find_map(|(index, word)| {
            let switch = word.strip_prefix("//").or_else(|| word.strip_prefix('/'))?;
            let attached = switch.strip_prefix(['c', 'C', 'k', 'K'])?;
            let mut script = attached.to_string();
            for word in &args[index + 1..] {
                if !script.is_empty() {
                    script.push(' ');
                }
                script.push_str(word);
            }
            (!script.is_empty()).then_some(script)
        })
    }

    /// `su -c 'rm …' root` のように、オプションの値で渡される実行文字列を列挙する。
    ///
    /// オプションはユーザー名やロックファイルの後ろにも書けるので、非オプション語をまたいで読む。
    fn scripts_from_option_values(key: &str, args: &[String]) -> Vec<String> {
        let mut scripts = Vec::new();
        let mut options = OptionReader::new(key, args);
        while options.index() < args.len() {
            for (name, value) in options.by_ref() {
                let is_script = name == OptionName::Short('c')
                    || name.is_long("command")
                    || name.is_long("session-command")
                    // fish は起動時に実行する文字列も受け取る。
                    || key == "fish"
                        && (name == OptionName::Short('C') || name.is_long("init-command"));
                if is_script {
                    scripts.extend(value.map(str::to_string));
                }
            }
            // `--` で止まったときは、後ろの `-c` も読む（`su user -- -c 'rm …'`）。
            if args
                .get(options.index())
                .is_some_and(|word| !word.starts_with('-'))
            {
                options.skip_words(1);
            }
        }
        scripts
    }

    /// env の `-S` / `--split-string` を展開した後のコマンド文字列を返す。
    ///
    /// env は `-S` の文字列を語に分けて自分の引数列へ差し込み、そのまま読み続ける。
    /// 文字列の後ろの引数は、分けた語の続きになる（`env -S 'bash -c' 'rm …'`）。
    /// 注意: env 固有の処理なので、他コマンドの -S（例: sort -S=メモリ指定）と混同しないよう、
    /// 呼び出し側で env のときのみ使用すること。
    fn expand_env_split_string(args: &[String]) -> Option<String> {
        let mut options = OptionReader::new("env", args);
        loop {
            while let Some((name, value)) = options.next() {
                if name != OptionName::Short('S') && !name.is_long("split-string") {
                    continue;
                }
                let rest = join_words(args.get(options.index()..).unwrap_or_default());
                let expanded = format!("{} {rest}", value?);
                // 文字列が env のオプションから始まるなら（`-S '-i rm …'`）、env としてもう一度読ませる。
                return Some(if expanded.trim_start().starts_with('-') {
                    format!("env {expanded}")
                } else {
                    expanded
                });
            }
            Self::skip_expansion(&mut options, args)?;
        }
    }

    /// xargs のオプションを読み飛ばし、実行対象コマンドの位置を返す。
    fn find_xargs_command_index(args: &[String]) -> Option<usize> {
        let mut options = OptionReader::new("xargs", args);
        loop {
            options.by_ref().for_each(drop);
            if Self::skip_expansion(&mut options, args).is_none() {
                return Some(options.index()).filter(|&position| position < args.len());
            }
        }
    }

    /// 次の語が展開なら読み飛ばす。それ以外（語が無いときも）は `None` を返す。
    ///
    /// `xargs $OPTS rm` で展開をコマンドとみなして止まると、後ろにある実コマンドを取りこぼす。
    fn skip_expansion(options: &mut OptionReader<'_>, args: &[String]) -> Option<()> {
        let word = args.get(options.index())?;
        Self::is_expansion_token(word).then(|| options.skip_words(1))
    }

    /// xargs が実行する呼び出しを返す。`command` はコマンドの語、`options` は xargs のオプション。
    fn xargs_command(command: &[ShellWord], options: &[String]) -> Vec<ShellWord> {
        let mut words = command.to_vec();
        match Self::xargs_placeholder(options) {
            // `-I R`: 置換文字列を含む語は実行時に標準入力の要素で置き換わる。
            Some(XargsPlaceholder::Replace(replace)) => {
                for word in words.iter_mut().filter(|word| word.text.contains(&replace)) {
                    word.value = None;
                }
            }
            // `-J R`: 置換文字列だけの語が、標準入力の要素の並びに置き換わる。
            Some(XargsPlaceholder::Splice(replace))
                if words.iter().any(|word| word.text == replace) =>
            {
                for word in words.iter_mut().filter(|word| word.text == replace).take(1) {
                    *word = runtime_arguments_word();
                }
            }
            // 既定では標準入力の要素が末尾に足される。
            _ => words.push(runtime_arguments_word()),
        }
        words
    }

    /// xargs が標準入力の要素を差し込む語（`-I R` / `-i[R]` / `--replace[=R]` / `-J R`）を返す。
    fn xargs_placeholder(options: &[String]) -> Option<XargsPlaceholder> {
        OptionReader::new("xargs", options).find_map(|(name, value)| {
            let is_optional = name == OptionName::Short('i') || name.is_long("replace");
            let text = match value.filter(|value| !value.is_empty()) {
                Some(value) => value,
                None if is_optional => "{}",
                None => return None,
            };
            match name {
                OptionName::Short('J') => Some(XargsPlaceholder::Splice(text.to_string())),
                _ if is_optional || name == OptionName::Short('I') => {
                    Some(XargsPlaceholder::Replace(text.to_string()))
                }
                _ => None,
            }
        })
    }

    /// eval の引数を再解析用のコマンド文字列へ戻す。
    ///
    /// eval は引数を空白で連結してから解釈するので、語の引用は復元しない。
    fn join_eval_args(args: &[String]) -> Option<String> {
        let args = match args {
            [first, rest @ ..] if first == "--" => rest,
            _ => args,
        };
        (!args.is_empty()).then(|| args.join(" "))
    }

    /// find の -exec/-execdir 述語が実行するコマンドの範囲 `(開始, 終端の位置, + 終端か)` を返す。
    fn find_exec_ranges(args: &[String]) -> Vec<(usize, usize, bool)> {
        let mut ranges = Vec::new();
        let mut i = 0;

        while i < args.len() {
            if FIND_EXEC_PREDICATES.contains(&args[i].as_str()) {
                let start = i + 1;
                let mut end = start;
                while end < args.len() && !matches!(args[end].as_str(), ";" | "+") {
                    end += 1;
                }
                if start < end {
                    ranges.push((start, end, args.get(end).is_some_and(|t| t == "+")));
                }
                i = end;
            }
            i += 1;
        }

        ranges
    }

    /// `trap "cmd" SIGNAL` の第 1 位置引数（シェルが後で再評価するコマンド文字列）を返す。
    ///
    /// `trap - EXIT`（ハンドラ解除）と `trap '' EXIT`（無視）はコマンドを実行しないので
    /// 対象外。`-p` / `-l` は登録済みハンドラの一覧表示でコマンドを取らない。
    fn extract_trap_command_string_from_args(args: &[String]) -> Option<String> {
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            // 明示的なオプション終端。次のトークンが無条件でコマンド文字列になる。
            if arg == "--" {
                return iter
                    .next()
                    .filter(|s| !s.trim().is_empty() && s.as_str() != "-")
                    .cloned();
            }
            // 単独の `-` はハンドラ解除で、オプションではない。
            if arg.len() > 1 && arg.starts_with('-') {
                continue;
            }
            if arg.trim().is_empty() || arg.as_str() == "-" {
                return None;
            }
            return Some(arg.clone());
        }
        None
    }

    // === ラッパー ===

    /// ラッパー引数列から実際に実行されるコマンド位置を返す。
    ///
    /// 展開（`$(...)` / `$VAR`）はコマンド名に確定できない。空になることも、オプションや
    /// 数値になることもあるので、読み飛ばして後ろにある実コマンドを探す
    /// （`sudo $SUDO_OPTS rm …`）。
    fn find_wrapped_command_index(wrapper: &str, args: &[String]) -> Option<usize> {
        let key = command_key(wrapper);
        if !COMMAND_WRAPPERS.contains(&key.as_str()) || !Self::runs_operands(&key, args) {
            return None;
        }
        let mut positionals = Self::wrapper_leading_positionals(&key);
        let mut taskset_mask_consumed = false;
        // `--` が打ち切るのはオプションの解釈だけで、ラッパーが取る位置引数や代入は
        // `--` の後ろにも残る（`env -- FOO=1 rm …` / `gosu -- root rm …`）。
        let mut options_ended = false;
        let mut i = 0usize;

        while let Some(arg) = args.get(i) {
            i += 1;
            if !options_ended && arg.starts_with('-') {
                options_ended = arg == "--";
                // `flock --fd 9 cmd` は、ロックファイルの代わりにファイル記述子を取る。
                if key == "flock" && arg.starts_with("--fd") {
                    positionals = 0;
                }
                i += usize::from(takes_next_value(&key, arg));
                continue;
            }
            if Self::is_wrapper_assignment(&key, arg) {
                continue;
            }
            if positionals > 0 {
                positionals -= 1;
                continue;
            }
            let is_operand = match key.as_str() {
                "timeout" => Self::is_timeout_duration_token(arg),
                // taskset <mask> cmd: -c 不使用時は先頭に CPU マスクを取る。
                "taskset" if !taskset_mask_consumed => {
                    taskset_mask_consumed = Self::is_taskset_mask_token(arg);
                    taskset_mask_consumed
                }
                // `time ! cmd` と、zsh の `repeat 3 do cmd; done`
                _ => matches!(arg.as_str(), "!" | "do"),
            };
            if !is_operand && !Self::is_expansion_token(arg) {
                return Some(i - 1);
            }
        }

        None
    }

    /// ラッパーが、後ろの語をコマンドとして直接実行する使い方か。
    fn runs_operands(key: &str, args: &[String]) -> bool {
        let mut options = OptionReader::new(key, args);
        match key {
            // `command -v rm` は、名前を調べるだけ。
            "command" => !options.any(|(name, _)| matches!(name, OptionName::Short('v' | 'V'))),
            // `sudo -l rm` は権限を調べるだけで、`sudo -e file` はファイルを編集する。
            "sudo" => !options.any(|(name, _)| {
                matches!(name, OptionName::Short('l' | 'e'))
                    || name.is_long("list")
                    || name.is_long("edit")
            }),
            // `-x` が無ければ、引数をつないだ文字列をシェルへ渡す。
            "watch" => {
                options.any(|(name, _)| name == OptionName::Short('x') || name.is_long("exec"))
            }
            _ => true,
        }
    }

    /// ラッパーが、コマンドの前の `NAME=value` を環境変数の代入として読むか。
    fn is_wrapper_assignment(key: &str, arg: &str) -> bool {
        match key {
            // env と sudo は、シェルの変数名に使えない名前（`FOO-BAR=1`）も受け付ける。
            "env" => arg.contains('='),
            "sudo" => arg.contains('=') && !arg.starts_with(['/', '=']),
            _ => Self::is_env_assignment_token(arg),
        }
    }

    /// GNU timeout の制限時間トークンかを判定する（例: 10, 0.5, 30s, 5m, infinity）。
    fn is_timeout_duration_token(token: &str) -> bool {
        let value = token.trim();
        let value = value.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(value);
        value.parse::<f64>().is_ok_and(|seconds| seconds >= 0.0)
    }

    /// トークンがシェル展開（コマンド置換・算術展開・変数展開）かどうかを判定する。
    fn is_expansion_token(token: &str) -> bool {
        token.trim_start().starts_with(['$', '`'])
    }

    /// ラッパーがコマンド名の前に取る位置引数の数（オプションを除く）を返す。
    ///
    /// - `chroot <dir> cmd` / `flock <file> cmd` / `timeout <時間> cmd`
    /// - `gosu <user[:group]> cmd` / `su <user> cmd`（Busybox/Alpine で広く使われる）
    /// - `script <file> cmd`（BSD/macOS）
    /// - zsh の `repeat <回数> cmd`
    ///
    /// `runuser` は `-u USER` フラグでユーザを指定する形式が GNU 標準なので含めない（含めると
    /// `runuser -u user cmd` の `cmd` を消費してしまう）。
    fn wrapper_leading_positionals(wrapper_key: &str) -> usize {
        match wrapper_key {
            "chroot" | "flock" | "timeout" | "gosu" | "su" | "script" | "repeat" => 1,
            _ => 0,
        }
    }

    /// taskset の CPU マスクトークンらしさを判定する（16進 `0x1`・10進 `1`・カンマ列 `0,2`・
    /// 範囲 `0-3`）。コマンド名が数字始まりになることはまず無いため、先頭の1トークンのみ
    /// マスクとして読み飛ばす。判定を誤っても危険コマンドの検出漏れになるだけで過剰
    /// ブロックは生じない。
    fn is_taskset_mask_token(token: &str) -> bool {
        let body = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"));
        match body {
            Some(hex) => !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            None => {
                !token.is_empty()
                    && token.bytes().next().is_some_and(|b| b.is_ascii_digit())
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b == b',' || b == b'-')
            }
        }
    }

    /// シェル形式の環境変数代入（例: KEY=value）かを判定する。
    /// クォート除去前の語なら、引用・エスケープされた名前や `=` を代入と誤認しない。
    pub(crate) fn is_env_assignment_token(token: &str) -> bool {
        token.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        })
    }

    // === PowerShell ===

    /// PowerShell のオプション名を、上流と同じ区切り・大文字小文字の規則で読む。
    fn powershell_option(arg: &str) -> Option<String> {
        let arg = arg.trim();
        let first = arg.chars().next()?;
        if !matches!(first, '-' | '/' | '\u{2013}' | '\u{2014}' | '\u{2015}') {
            return None;
        }
        let rest = &arg[first.len_utf8()..];
        let rest = if first == '/' {
            rest
        } else {
            rest.strip_prefix(first).unwrap_or(rest)
        };
        Some(rest.to_ascii_lowercase())
    }

    /// 上流の最短の非曖昧名以上の接頭辞か。短縮形でも次の値を正しく消費する。
    fn powershell_switch_matches(option: &str, name: &str, minimum: &str) -> bool {
        option.len() >= minimum.len() && name.starts_with(option)
    }

    /// `-EncodedCommand` の Base64 / UTF-16LE を、PowerShell と同じ置換文字の規則で戻す。
    fn decode_powershell_command(encoded: &str) -> Option<String> {
        let encoded: String = encoded
            .chars()
            .filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n'))
            .collect();
        let engine = base64::engine::general_purpose::GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            base64::engine::general_purpose::GeneralPurposeConfig::new()
                .with_decode_allow_trailing_bits(true),
        );
        let bytes = engine.decode(encoded).ok()?;
        let (pairs, remainder) = bytes.as_chunks::<2>();
        let words: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        let mut text = String::from_utf16_lossy(&words);
        // .NET の Unicode decoder は、奇数バイトや不正サロゲートを U+FFFD へ置換する。
        if !remainder.is_empty() {
            text.push('\u{fffd}');
        }
        Some(text)
    }

    /// 実行される文字列を取り出す。Windows PowerShell の既定は Command、pwsh は File。
    /// 明示的な `-File` 以降と `-cwa` の追加引数は、コードとして再評価しない。
    fn extract_powershell_command_from_args(args: &[String], legacy: bool) -> Option<String> {
        const VALUE_FLAGS: &[(&str, &str)] = &[
            ("configurationname", "config"),
            ("configurationfile", "configurationfile"),
            ("custompipename", "cus"),
            ("encodedarguments", "encodeda"),
            ("ea", "ea"),
            ("executionpolicy", "ex"),
            ("ep", "ep"),
            ("inputformat", "inp"),
            ("if", "if"),
            ("outputformat", "o"),
            ("of", "of"),
            ("psconsolefile", "psconsolefile"),
            ("settingsfile", "settings"),
            ("windowstyle", "w"),
            ("workingdirectory", "wo"),
            ("wd", "wd"),
        ];
        const SWITCH_FLAGS: &[(&str, &str)] = &[
            ("noprofile", "nop"),
            ("noprofileloadtime", "noprofileloadtime"),
            ("nologo", "nol"),
            ("noexit", "noe"),
            ("noninteractive", "noni"),
            ("interactive", "i"),
            ("login", "l"),
            ("mta", "mta"),
            ("sta", "sta"),
            ("sshservermode", "sshs"),
        ];
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            // Windows PowerShell は空引数を読み飛ばす。pwsh は File のエラーになるため区別する。
            if legacy && arg.trim().is_empty() {
                index += 1;
                continue;
            }
            let Some(option) = Self::powershell_option(arg) else {
                return legacy.then(|| args[index..].join(" "));
            };
            let matches = |name, minimum| Self::powershell_switch_matches(&option, name, minimum);
            if matches("command", "c") {
                let script = args.get(index + 1)?;
                return (script != "-").then(|| args[index + 1..].join(" "));
            }
            if matches("commandwithargs", "commandwithargs") || matches("cwa", "cwa") {
                return args.get(index + 1).cloned();
            }
            if matches("encodedcommand", "e") || matches("ec", "e") {
                return Self::decode_powershell_command(args.get(index + 1)?);
            }
            if matches("file", "f") || matches("help", "h") || option == "?" {
                return None;
            }
            if matches("version", "v") {
                if !legacy {
                    return None;
                }
                index += 2;
            } else if VALUE_FLAGS
                .iter()
                .any(|(name, minimum)| matches(name, minimum))
            {
                index += 2;
            } else if SWITCH_FLAGS
                .iter()
                .any(|(name, minimum)| matches(name, minimum))
            {
                index += 1;
            } else {
                return legacy.then(|| args[index..].join(" "));
            }
        }
        None
    }
}

impl Default for ShellParser {
    fn default() -> Self {
        Self::new()
    }
}

/// シェルのクォート規則を考慮してコマンド文字列をトークン化する。
/// `ShellParser` を生成せずに使える独立関数。
///
/// # 使用例
/// ```
/// let tokens = parse_shell_tokens("echo 'hello world'");
/// assert_eq!(tokens, vec!["echo", "hello world"]);
/// ```
pub fn parse_shell_tokens(command: &str) -> Vec<String> {
    split_words(command)
        .into_iter()
        .map(|word| shell_word(word).text)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ShellParser {
        /// 見つけた呼び出しのコマンド名（クォートを外したもの）を、重複を除いて返す。
        fn extract_commands(&mut self, command: &str) -> Vec<String> {
            let mut names: Vec<String> = Vec::new();
            for invocation in self.extract_invocations(command).invocations {
                let name = &invocation.words[0].text;
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            names
        }

        /// 見つけた呼び出しを、書かれたままの語を空白でつないで返す。
        fn extract_command_strings(&mut self, command: &str) -> Vec<String> {
            self.extract_invocations(command)
                .invocations
                .iter()
                .map(|invocation| {
                    let words: Vec<&str> = invocation
                        .words
                        .iter()
                        .map(|word| word.raw.as_str())
                        .collect();
                    words.join(" ").trim_end().to_string()
                })
                .collect()
        }
    }

    /// 見つけた呼び出しの、判定用に正規化したコマンド名を返す。
    fn names(command: &str) -> Vec<String> {
        ShellParser::new()
            .extract_commands(command)
            .iter()
            .map(|name| command_key(name))
            .collect()
    }

    #[test]
    fn test_maintenance_execution_delegation_and_line_continuation() {
        let mut parser = ShellParser::new();
        for input in [
            "r\\\nm -f /tmp/sample",
            "sudo r\\\nm /tmp/sample",
            "\"r\\\nm\" /tmp/sample",
            "echo \"$(r\\\nm /tmp/sample)\"",
            "bash -c 'r\\\nm /tmp/sample'",
            "builtin command rm /tmp/sample",
            "builtin exec rm /tmp/sample",
            "builtin eval 'rm /tmp/sample'",
            "builtin trap 'rm /tmp/sample' EXIT",
            "find . -ok rm {} \\;",
            "find . -okdir rm {} \\;",
        ] {
            assert!(
                parser
                    .extract_commands(input)
                    .iter()
                    .any(|name| name == "rm"),
                "{input:?}"
            );
        }
        for input in [
            "echo 'r\\\nm /tmp/sample'",
            "r\\\n m /tmp/sample",
            "r\\\\\nm /tmp/sample",
            "builtin printf '%s' 'rm /tmp/sample'",
            "find . -name rm",
        ] {
            assert!(
                !parser
                    .extract_commands(input)
                    .iter()
                    .any(|name| name == "rm"),
                "{input:?}"
            );
        }
    }

    #[cfg(feature = "ast-parser")]
    #[test]
    fn test_line_continuations_in_heredoc_text_are_not_commands() {
        let input = "cat > Dockerfile <<'EOF'\nRUN apt-get update \\\n && apt-get install -y curl \\\n && rm -rf /var/lib/apt/lists/*\nEOF";
        let mut parser = ShellParser::new();
        assert!(
            !parser
                .extract_commands(input)
                .iter()
                .any(|name| name == "rm")
        );
        assert!(
            !parser
                .extract_command_strings(input)
                .iter()
                .any(|command| command.starts_with("rm "))
        );
        // シェルへ渡す本文は、文字列として再解析されるため検出対象になる。
        assert!(
            parser
                .extract_commands("bash <<'EOF'\nr\\\nm /tmp/sample\nEOF")
                .iter()
                .any(|name| name == "rm")
        );
    }

    #[cfg(feature = "ast-parser")]
    #[test]
    fn test_line_continuation_repair_does_not_quote_shell_syntax() {
        let mut parser = ShellParser::new();
        for input in [
            "cat <<EO\\\nF\n$(rm /tmp/sample)\nEOF",
            "echo $\\\n(rm /tmp/sample)",
            "cat <\\\n(rm /tmp/sample)",
            "true &\\\n& rm /tmp/sample",
            "r\\\n\\\nm /tmp/sample",
        ] {
            assert!(
                parser
                    .extract_commands(input)
                    .iter()
                    .any(|name| name == "rm"),
                "{input:?}"
            );
        }
        let invocation = parser
            .extract_invocations("echo a\\\n#b\\\nc")
            .invocations
            .remove(0);
        assert_eq!(invocation.words[1].value.as_deref(), Some("a#bc"));
        let input = format!("r{}m /tmp/sample", "\\\n".repeat(256));
        assert!(
            parser
                .extract_commands(&input)
                .iter()
                .any(|name| name == "rm")
        );
    }

    #[test]
    fn test_extract_simple_command() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("ls -la");
        assert!(commands.contains(&"ls".to_string()));
    }

    #[test]
    fn test_extract_piped_commands() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("cat file.txt | grep error | wc -l");
        assert!(commands.contains(&"cat".to_string()));
        assert!(commands.contains(&"grep".to_string()));
        assert!(commands.contains(&"wc".to_string()));
    }

    #[test]
    fn test_extract_logical_ops() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("mkdir -p dir && cd dir && ls");
        assert!(commands.contains(&"mkdir".to_string()));
        assert!(commands.contains(&"cd".to_string()));
        assert!(commands.contains(&"ls".to_string()));
    }

    #[test]
    fn test_extract_semicolon() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_command_strings("echo hello; echo world");
        assert_eq!(commands, ["echo hello", "echo world"]);
    }

    #[test]
    fn test_extract_background_amp_separator() {
        // 単独の `&` (バックグラウンド実行) でもコマンドが分割されること。
        // 後続コマンドが見落とされると危険コマンドブロックが回避される。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo ok & rm -rf /tmp/dummy");
        assert!(commands.contains(&"echo".to_string()));
        assert!(
            commands.contains(&"rm".to_string()),
            "single `&` should split commands; got {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_newline_separator() {
        // 改行で区切られた複数コマンドも個別に抽出できること。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo ok\nrm -rf /tmp/dummy");
        assert!(commands.contains(&"echo".to_string()));
        assert!(
            commands.contains(&"rm".to_string()),
            "newline should split commands; got {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_amp_inside_quotes_not_split() {
        // 引用符内の `&` はコマンド分離子として扱わない。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo 'a & b' && ls");
        assert!(commands.contains(&"echo".to_string()));
        assert!(commands.contains(&"ls".to_string()));
        assert!(!commands.contains(&"b".to_string()));
    }

    #[test]
    fn test_extract_backslash_escaped_command_name() {
        // シェルは `r\m` を quote removal 後に `rm` として実行する。
        // raw 表記のままだと危険コマンドブロックを回避できてしまう。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands(r"r\m -rf /tmp/dummy");
        assert!(
            commands.contains(&"rm".to_string()),
            "escaped command name should normalize to rm; got {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_quoted_concatenated_command_name() {
        // シェルでは `r''m` も quote removal 後に `rm` として実行される。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("r''m -rf /tmp/dummy");
        assert!(
            commands.contains(&"rm".to_string()),
            "quoted command name should normalize to rm; got {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_ansi_c_quoted_command_name() {
        // Bash の $'...' 形式も quote removal 後のコマンド名で判定する。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands(r"$'r\x6d' -rf /tmp/dummy");
        assert!(
            commands.contains(&"rm".to_string()),
            "ANSI-C quoted command name should normalize to rm; got {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_locale_quoted_command_name() {
        // Bash の $"..." は未翻訳なら通常の二重引用と同じコマンド名になる。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands(r#"$"rm" -rf /tmp/dummy"#);
        assert!(
            commands.contains(&"rm".to_string()),
            "locale quoted command name should normalize to rm; got {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_with_env_assignment_prefix() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("NODE_ENV=prod npm install");
        assert!(commands.contains(&"npm".to_string()));
    }

    #[test]
    fn test_command_key_basename() {
        // basename 抽出: /bin/rm → rm
        assert_eq!(command_key("/bin/rm"), "rm");
        assert_eq!(command_key("/usr/bin/rm"), "rm");
        assert_eq!(command_key("./rm"), "rm");
    }

    #[test]
    fn test_command_key_windows_path() {
        // Windows パス区切り `\` も basename として扱う
        assert_eq!(command_key("C:\\Windows\\rm.exe"), "rm");
    }

    #[test]
    fn test_command_key_extension_strip() {
        // 実行ファイル拡張子の除去
        assert_eq!(command_key("rm.exe"), "rm");
        assert_eq!(command_key("rm.CMD"), "rm");
        assert_eq!(command_key("rm.Bat"), "rm");
        assert_eq!(command_key("rm.com"), "rm");
    }

    #[test]
    fn test_command_key_lowercase() {
        // 大文字小文字を正規化
        assert_eq!(command_key("DEL"), "del");
        assert_eq!(command_key("Rm"), "rm");
        assert_eq!(command_key("TASKKILL.EXE"), "taskkill");
    }

    #[test]
    fn test_command_key_already_normalized() {
        // 既に正規化されている文字列はそのまま
        assert_eq!(command_key("rm"), "rm");
        assert_eq!(command_key("bash"), "bash");
    }

    #[test]
    fn test_command_name_brace_expansion() {
        // コマンド名の位置のブレースは、展開した最初の語が起動するプログラムになる。
        for (input, expected) in [
            ("{rm,-rf,/tmp/foo}", "rm"),
            ("{kill,-9,1}", "kill"),
            ("/bin/{rm,ls}", "rm"),
            ("{r,}m", "rm"),
            ("{r{m,d},ls}", "rm"),
            // 空の選択肢は、展開した後で消える。
            ("{,rm} x", "rm"),
            // 引数や、ラッパーが起動する語でも展開される。
            ("{sudo,rm} x", "rm"),
            ("sudo {rm,-rf,x}", "rm"),
            // 引用や置換を含む組も展開される。
            ("{rm,\"-r f\",$(ls)}", "rm"),
        ] {
            assert!(
                names(input).contains(&expected.to_string()),
                "{input}: {:?}",
                names(input)
            );
        }
        // 起動するのは最初の語だけ。
        assert!(!names("{ls,rm} x").contains(&"rm".to_string()));
        // 展開されないもの。
        for input in ["'{rm,-rf}' x", "\\{rm,-rf} x", "{rm} x", "${rm,-rf} x"] {
            assert!(
                !names(input).contains(&"rm".to_string()),
                "{input}: {:?}",
                names(input)
            );
        }
    }

    #[test]
    fn test_extract_commands_absolute_path_rm() {
        // /bin/rm の絶対パス指定でもコマンドが抽出される
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("/bin/rm -rf /tmp/test");
        assert!(commands.iter().any(|c| command_key(c) == "rm"));
    }

    #[test]
    fn test_extract_commands_cmd_exe_del() {
        // cmd.exe /c del を経由しても del が抽出される
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("cmd.exe /c del C:\\tmp\\file.txt");
        assert!(commands.iter().any(|c| command_key(c) == "del"));
    }

    #[test]
    fn test_extract_commands_brace_expansion_bypass() {
        // ブレース展開 `{rm,...}` 経由でも rm が抽出される（#1 バイパス対策）。
        let mut parser = ShellParser::new();
        for input in [
            "{rm,-rf,/tmp/x}",
            "/bin/{rm,ls} -rf /tmp/x",
            "{r,}m -rf /tmp/x",
            "{r{m,d},ls} -rf /tmp/x",
            "echo hi; {rm,-rf,/tmp/x}",
            "{,rm} -rf /tmp/x",
            "{,}rm -rf /tmp/x",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                commands.iter().any(|c| command_key(c) == "rm"),
                "rm should be detected in: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_brace_first_choice_not_overblocked() {
        // `{ls,rm}` は bash で先頭 `ls` が起動コマンドになり rm は引数。過剰ブロックしない。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("{ls,rm} -rf /tmp/x");
        assert!(!commands.iter().any(|c| command_key(c) == "rm"));
    }

    #[test]
    fn test_pathological_deep_brace_nesting_fails_closed() {
        // 深いブレースグループのネストは病的入力として安全側（rm/kill/dd 候補）に倒す（#2）。
        // 括弧を使わないため、`{`/`}` を計数しない実装ではスタックオーバーフロー→fail-open
        // し得たケース。
        let payload = format!("{}rm -rf /{}", "{ ".repeat(2000), " ;}".repeat(2000));
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands(&payload);
        assert!(
            commands
                .iter()
                .any(|c| matches!(command_key(c).as_str(), "rm" | "kill" | "dd")),
            "deep nesting must fail closed"
        );
    }

    #[test]
    fn test_extract_commands_execution_wrapper_bypasses() {
        // 実行委譲ラッパー / シェル委譲経由でも内側の rm が抽出される（#3 バイパス対策）。
        let mut parser = ShellParser::new();
        for input in [
            "setsid rm -rf /tmp/x",
            "flock /tmp/lock rm -rf /tmp/x",
            "flock -e /tmp/lock rm -rf /tmp/x",
            "flock /tmp/lock -c \"rm -rf /tmp/x\"",
            "stdbuf -oL rm -rf /tmp/x",
            "taskset 1 rm -rf /tmp/x",
            "taskset 0x3 rm -rf /tmp/x",
            "taskset -c 0 rm -rf /tmp/x",
            "su -c \"rm -rf /tmp/x\"",
            "su root -c \"rm -rf /tmp/x\"",
            // Busybox/Alpine 形式の `su <user> cmd` でも内側の rm を検出する
            // （leading positional 1 でユーザを skip して cmd を抽出）。
            "su root rm -rf /tmp/x",
            "su -l root rm -rf /tmp/x",
            "su -s /bin/sh root rm -rf /tmp/x",
            "runuser -u user rm -rf /tmp/x",
            "runuser -c \"rm -rf /tmp/x\"",
            "watch -n 1 rm -rf /tmp/x",
            "busybox rm -rf /tmp/x",
            "chroot /jail rm -rf /tmp/x",
            "nsenter -t 123 -m rm -rf /tmp/x",
            "unshare rm -rf /tmp/x",
            // 値取得フラグ（long/short）の後ろに実コマンドが続くケース（codex 指摘の
            // フェイルオープン回帰対策）。フラグ値を実コマンドと誤認しないこと。
            "watch -d rm -rf /tmp/x",
            "stdbuf --output L rm -rf /tmp/x",
            "unshare -R /jail rm -rf /tmp/x",
            "unshare --root /jail rm -rf /tmp/x",
            // 値の省略が可能なオプションは、付けて書いた値だけを取る。次の語はコマンド。
            "nsenter --wd=/tmp rm -rf /tmp/x",
            "nsenter -t 1 --wd rm -rf /tmp/x",
            "nsenter -t 1 --root rm -rf /tmp/x",
            "env --ignore-signal rm -rf /tmp/x",
            "env --default-signal rm -rf /tmp/x",
            "env --block-signal rm -rf /tmp/x",
            // 表から漏れていた、値を取るフラグ。
            "nsenter -N 3 -t 1 rm -rf /tmp/x",
            "env -a name rm -rf /tmp/x",
            "env -P /bin rm -rf /tmp/x",
            "sudo --chroot /jail rm -rf /tmp/x",
            "sudo --command-timeout 5 rm -rf /tmp/x",
            "sudo --role r --type t rm -rf /tmp/x",
            "sudo --login rm -rf /tmp/x",
            "pkexec --user root rm -rf /tmp/x",
            "doas -C /etc/doas.conf rm -rf /tmp/x",
            "chroot -u user -g group /jail rm -rf /tmp/x",
            "unshare -w /tmp rm -rf /tmp/x",
            "unshare --propagation private rm -rf /tmp/x",
            "setpriv --ruid 0 --rgid 0 rm -rf /tmp/x",
            "flock --wait 3 /tmp/lock rm -rf /tmp/x",
            "flock --fd 9 rm -rf /tmp/x",
            "flock --fd=9 rm -rf /tmp/x",
            "su -w LANG root rm -rf /tmp/x",
            "watch --equexit 3 rm -rf /tmp/x",
            "strace -I 1 rm -rf /tmp/x",
            "strace --trace open rm -rf /tmp/x",
            "strace --summary rm -rf /tmp/x",
            "ltrace -n 2 rm -rf /tmp/x",
            "time --output-file /tmp/t rm -rf /tmp/x",
            "systemd-run --job-mode replace rm -rf /tmp/x",
            // ltrace の `-S` / `-b` は、strace と違って値を取らない。
            "ltrace -S rm -rf /tmp/x",
            "ltrace -b rm -rf /tmp/x",
            // 長いオプションの省略形と、`=` で始まる値。
            "timeout --kill 5 10 rm -rf /tmp/x",
            "stdbuf --out L rm -rf /tmp/x",
            "time -o=file rm -rf /tmp/x",
            "flock -w 1 /tmp/lock rm -rf /tmp/x",
            "time -o /tmp/t rm -rf /tmp/x",
            "strace -o /tmp/trace rm -rf /tmp/x",
            // su / runuser / flock の long-form コマンド指定。
            "su --command \"rm -rf /tmp/x\" root",
            "su --command=\"rm -rf /tmp/x\" root",
            "runuser --session-command \"rm -rf /tmp/x\" user",
            "flock --command \"rm -rf /tmp/x\" /tmp/lock",
            // macOS の arch(1): アーキテクチャ指定フラグを読み飛ばして実コマンドへ到達する。
            // `-arch <name>` はダッシュ1つの複数文字フラグなので cluster 解釈では扱えない。
            "arch rm -rf /tmp/x",
            "arch -arm64 rm -rf /tmp/x",
            "arch -x86_64 rm -rf /tmp/x",
            "arch -32 rm -rf /tmp/x",
            "arch -arch arm64 rm -rf /tmp/x",
            "arch -arm64e rm -rf /tmp/x",
            "arch -arch x86_64 -e FOO=1 rm -rf /tmp/x",
            "arch -d PATH rm -rf /tmp/x",
            "/usr/bin/arch -arm64 rm -rf /tmp/x",
            // systemd-run: 一時ユニットとしてコマンドを実行する（--uid 等で特権委譲も伴う）。
            "systemd-run rm -rf /tmp/x",
            "systemd-run --uid 0 rm -rf /tmp/x",
            "systemd-run -u myunit rm -rf /tmp/x",
            "systemd-run --unit=foo --scope rm -rf /tmp/x",
            "systemd-run -p MemoryMax=1G rm -rf /tmp/x",
            // script: 擬似端末を割り当てて後続コマンドを実行する。
            // BSD/macOS は `<file> cmd` 形式、util-linux は `-c "cmd"` 形式。
            "script -q /dev/null rm -rf /tmp/x",
            "script /tmp/log.txt rm -rf /tmp/x",
            "script -a -q /dev/null rm -rf /tmp/x",
            "script -c \"rm -rf /tmp/x\" /tmp/log.txt",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                commands.iter().any(|c| command_key(c) == "rm"),
                "rm should be detected in: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_wrapper_reevaluation_bypasses() {
        // ラッパー（sudo/timeout/doas 等）配下に再評価系コマンド（eval/xargs/
        // find -exec/env -S）が来ても内側の危険コマンドを検出する。
        // これらは以前、ラッパー展開が shell -c しか再評価しなかったため
        // 素通り（fail-open）していた（#wrapper-reeval 対策）。
        let mut parser = ShellParser::new();
        for input in [
            "sudo eval 'rm -rf /tmp/x'",
            "sudo xargs rm",
            r"sudo find . -exec rm {} \;",
            "sudo env -S 'rm -rf /tmp/x'",
            "timeout 10 eval 'rm -rf /tmp/x'",
            "timeout 10 xargs rm",
            "nice -n 10 find . -exec rm {} +",
            "command eval 'rm -rf /tmp/x'",
            // 値取得フラグを挟んでも wrap されたコマンドを正しく特定して再評価する。
            "sudo -u root eval 'rm -rf /tmp/x'",
            // xargs の -I（置換）や find の -execdir など別の述語形式でも検出する。
            "sudo xargs -I {} rm {}",
            r"sudo find . -execdir rm {} \;",
            // env -S の中身がさらに eval 等でも再帰的に解析する。
            "env -S 'eval rm -rf /tmp/x'",
            // 連鎖ラッパーの終端が再評価系でも取りこぼさない。
            "sudo sudo eval 'rm -rf /tmp/x'",
            "busybox xargs rm",
            "doas find . -exec kill -9 {} +",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                commands
                    .iter()
                    .any(|c| matches!(command_key(c).as_str(), "rm" | "kill" | "dd")),
                "dangerous command should be detected in: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_xargs_option_forms() {
        // 束ね書き・値の省略・省略形・macOS だけのフラグ。どれも手前の語を読み違えると、
        // `rm` を値とみなすか、値をコマンドとみなして取りこぼす。
        let mut parser = ShellParser::new();
        for input in [
            "xargs -0n 1 rm",
            "xargs -rn 1 rm",
            "xargs -0P 4 rm -rf",
            "xargs -0I {} rm {}",
            "xargs --replace rm {}",
            "xargs --eof rm",
            "xargs --max-lines rm",
            "xargs --max-args 1 rm",
            "xargs --max-arg 1 rm",
            "xargs --arg-file list --delimiter , rm",
            "xargs -d= rm",
            "xargs -J % rm %",
            "xargs -R 5 -S 1024 -I {} rm {}",
            "xargs $OPTS rm -rf",
            "xargs -- rm -rf",
            "find . -print0 | xargs -0 --replace rm {}",
            "sudo xargs -0n 1 rm",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                commands.iter().any(|c| command_key(c) == "rm"),
                "rm should be detected in: {input} -> {commands:?}"
            );
        }
        // オプションの値は、コマンドとみなさない。
        for input in ["xargs -I rm echo rm", "xargs -d rm echo", "xargs -0n"] {
            let commands = parser.extract_commands(input);
            assert!(
                !commands.iter().any(|c| command_key(c) == "rm"),
                "rm must NOT be detected in: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_shell_script_option_forms() {
        // シェルの `-c` は値を取らず、残りのオプションの後ろにある最初の語を実行する。
        // su などの `-c` は値を取るので、付けて書ける。
        let mut parser = ShellParser::new();
        for input in [
            "sh -c -x 'rm -rf /tmp/x'",
            "sh -c +x 'rm -rf /tmp/x'",
            "sh -c -o errexit 'rm -rf /tmp/x'",
            "bash -co pipefail 'rm -rf /tmp/x'",
            "bash -ceuo pipefail 'rm -rf /tmp/x'",
            "bash -c -euo pipefail 'rm -rf /tmp/x'",
            "bash -euo pipefail -c 'rm -rf /tmp/x'",
            "bash -c -- 'rm -rf /tmp/x'",
            "bash -c - 'rm -rf /tmp/x'",
            "bash --norc -c --noprofile 'rm -rf /tmp/x'",
            "su -c'rm -rf /tmp/x' root",
            "su -s/bin/csh root -c 'rm -rf /tmp/x'",
            "su -c 'echo a' -c 'rm -rf /tmp/x' root",
            "su --comm 'rm -rf /tmp/x' root",
            "su user -- -c 'rm -rf /tmp/x'",
            "runuser -c'rm -rf /tmp/x' user",
            "script -qc'rm -rf /tmp/x' /dev/null",
            "flock /tmp/lock -c'rm -rf /tmp/x'",
            "fish -lc 'rm -rf /tmp/x'",
            "fish -C 'rm -rf /tmp/x'",
            "fish --init-command='rm -rf /tmp/x'",
            "eval -- rm -rf /tmp/x",
            "eval -- 'rm -rf /tmp/x'",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                commands.iter().any(|c| command_key(c) == "rm"),
                "rm should be detected in: {input} -> {commands:?}"
            );
        }
        for input in [
            "cmd /c \"del /s x\"",
            "cmd /c\"del /s x\"",
            "cmd /cdel /s x",
            "cmd.exe /d /s /c del x",
            // Git Bash では、`/c` がパスへ書き換えられるのを `//c` で避ける。
            "cmd //c \"del /s x\"",
            "cmd.exe //C del x",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                commands.iter().any(|c| command_key(c) == "del"),
                "del should be detected in: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_env_split_string_forms() {
        // env は `-S` の文字列を自分の引数列へ差し込み、続きを読む。
        let mut parser = ShellParser::new();
        for input in [
            "env -vS 'rm -rf /tmp/x'",
            "env -iS 'rm -rf /tmp/x'",
            "env -S'rm -rf /tmp/x'",
            "env --split 'rm -rf /tmp/x'",
            "env --split-string='rm -rf /tmp/x'",
            // 文字列の先頭が env のオプションや代入になる形。
            "env -S '-i rm -rf /tmp/x'",
            "env -S '-u HOME FOO=1 rm -rf /tmp/x'",
            "env -S '-S \"rm -rf /tmp/x\"'",
            // 文字列の後ろの引数が続きになる形。
            "env -S 'bash -c' 'echo a; rm -rf /tmp/x'",
            "env -S sudo rm -rf /tmp/x",
            "sudo env -vS 'rm -rf /tmp/x'",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                commands.iter().any(|c| command_key(c) == "rm"),
                "rm should be detected in: {input} -> {commands:?}"
            );
        }
        // env が起動するコマンドの `-S` は、env のオプションではない。
        for input in ["env sort -S rm", "env PAGER=cat git log -S rm", "env >"] {
            let commands = parser.extract_commands(input);
            assert!(
                !commands.iter().any(|c| command_key(c) == "rm"),
                "rm must NOT be detected in: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_wrapper_reevaluation_no_false_positive() {
        // ラッパー配下の非再評価系コマンド（echo/printf 等）の引数に危険コマンド名を
        // 含む文字列があっても、それはコマンド位置ではないので検出しない。
        // tail を join して丸ごと再解析する方式ではクォート内の `;` を再トークン化して
        // `rm` を誤検出（false positive / 過剰ブロック）してしまうため、
        // 再評価系ヘルパを直接適用する方式で回避している。
        let mut parser = ShellParser::new();
        for input in [
            "sudo echo '; rm -rf /tmp/x'",
            "sudo echo 'rm -rf /tmp/x'",
            "timeout 10 echo '; rm -rf /'",
            "sudo printf 'rm %s' /tmp/x",
            // xargs と find -exec は、語をシェルに渡さずに起動する。
            "xargs echo '; rm -rf /tmp/x'",
            r"find . -exec echo '; rm -rf /tmp/x' \;",
            // rm が find の -name の値や grep の検索語として現れてもコマンド位置ではない。
            "sudo find . -name rm",
            "sudo grep -r rm /etc",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                !commands.iter().any(|c| command_key(c) == "rm"),
                "rm must NOT be detected (it is a quoted argument) in: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_command_strings_expands_wrappers() {
        // カスタムフィルタ用の文字列抽出経路でもラッパーの内側コマンドを展開する
        // （`^npm install` のようなアンカー付きパターンが `sudo npm install` で
        // 素通りしないこと）。
        let mut parser = ShellParser::new();
        for (input, needle) in [
            ("sudo npm install", "npm install"),
            ("setsid npm run build", "npm run build"),
            ("flock /tmp/lock npm test", "npm test"),
        ] {
            let strings = parser.extract_command_strings(input);
            assert!(
                strings.iter().any(|s| s.contains(needle)),
                "{needle:?} should be extracted from {input:?} -> {strings:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_wrapper_positional_not_overblocked() {
        // 正常なラッパー使用（ディレクトリ／ファイル／マスクが先頭）は過剰ブロックしない。
        let mut parser = ShellParser::new();
        for input in [
            "flock /tmp/lock echo done",
            "chroot /jail ls",
            "taskset -c 0 ls",
            "setsid mycmd --flag",
            // 追加ラッパーの正常系。実コマンドが安全なら過剰ブロックしない。
            "arch",
            "arch -arm64 ls -la",
            "arch -arch arm64 cargo build",
            "arch -e FOO=1 cargo test",
            "systemd-run --uid 0 ls",
            "systemd-run -u myunit echo done",
            // script は先頭の記録先ファイルを消費するため、コマンド未指定なら何も検出しない。
            "script /tmp/typescript",
            "script -q /dev/null ls",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                !commands
                    .iter()
                    .any(|c| matches!(command_key(c).as_str(), "rm" | "kill" | "dd")),
                "must not over-block: {input} -> {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_windows_path_command() {
        // Windows ドライブパスの `\` はコマンド名ではパス区切りとして扱う
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("C:\\Windows\\rm.exe C:\\tmp\\file.txt");
        assert!(commands.iter().any(|c| command_key(c) == "rm"));
    }

    #[test]
    fn test_extract_commands_sudo_nu_cluster() {
        // sudo -nu root rm の cluster short option でも rm が抽出される
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo -nu root rm -rf /tmp/test");
        assert!(commands.iter().any(|c| command_key(c) == "rm"));
    }

    #[test]
    fn test_extract_commands_path_prefixed_sudo_with_value_option() {
        // /usr/bin/sudo のようにラッパーがパス付きでも -u の値を読み飛ばし rm を抽出する
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("/usr/bin/sudo -u root rm -rf /tmp/test");
        assert!(commands.iter().any(|c| command_key(c) == "rm"));
    }

    #[test]
    fn test_extract_commands_path_prefixed_timeout_with_value_option() {
        // /usr/bin/timeout のようにラッパーがパス付きでも -s と duration を読み飛ばす
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("/usr/bin/timeout -s TERM 10 rm -f /tmp/test");
        assert!(commands.iter().any(|c| command_key(c) == "rm"));
    }

    #[test]
    fn test_extract_commands_timeout_vs_cluster() {
        // timeout -vs TERM 10 rm の cluster short option でも rm が抽出される
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("timeout -vs TERM 10 rm -f /tmp/test");
        assert!(commands.iter().any(|c| command_key(c) == "rm"));
    }

    #[test]
    fn test_extract_command_strings_with_bash_c_subshell() {
        let mut parser = ShellParser::new();
        let command_strings = parser.extract_command_strings("bash -c 'npm install'");
        assert!(command_strings.iter().any(|s| s == "npm install"));
    }

    #[test]
    fn test_extract_command_strings_from_command_substitution() {
        let mut parser = ShellParser::new();
        let command_strings = parser.extract_command_strings("echo $(npm install)");
        assert!(command_strings.iter().any(|s| s == "npm install"));
    }

    #[test]
    fn test_extract_command_strings_from_eval() {
        let mut parser = ShellParser::new();
        let command_strings = parser.extract_command_strings("eval 'npm install'");
        assert!(
            command_strings.iter().any(|s| s == "npm install"),
            "eval の内側のコマンド文字列を抽出すべき: {:?}",
            command_strings
        );
    }

    #[test]
    fn test_extract_command_strings_from_find_exec() {
        let mut parser = ShellParser::new();
        let command_strings =
            parser.extract_command_strings(r"find . -name package.json -exec npm install \;");
        assert!(
            command_strings.iter().any(|s| s == "npm install"),
            "find -exec の実行コマンド文字列を抽出すべき: {:?}",
            command_strings
        );
    }

    // === ラッパー・サブシェル検出テスト ===

    #[test]
    fn test_extract_sudo_wrapper() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo rm -rf /tmp/test");
        assert!(commands.contains(&"sudo".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_sudo_with_flags() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo -u root rm -rf /tmp/test");
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_sudo_with_long_user_flag() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo --user root rm -rf /tmp/test");
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_sudo_with_non_interactive_flag() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo -n rm -rf /tmp/test");
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_timeout_with_long_signal_option() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("timeout --signal TERM 10 rm -rf /tmp/test");
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_command_wrapper() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("command rm -rf /tmp/test");
        assert!(commands.contains(&"command".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_exec_wrapper() {
        // exec は現在のシェルを指定コマンドで置き換えて実行する。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("exec rm -rf /tmp/test");
        assert!(commands.contains(&"exec".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_env_wrapper() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("env PATH=/usr/bin rm file.txt");
        assert!(commands.contains(&"env".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_bash_c_subshell() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("bash -c 'rm -rf /tmp/test'");
        assert!(commands.contains(&"bash".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_bash_combined_c_flag() {
        // bash -lc のように -c が他フラグと結合されても内側のコマンドを抽出する。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("bash -lc 'rm -rf /tmp/test'");
        assert!(commands.contains(&"bash".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_sh_c_subshell() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sh -c \"kill -9 1234\"");
        assert!(commands.contains(&"sh".to_string()));
        assert!(commands.contains(&"kill".to_string()));
    }

    #[test]
    fn test_extract_cmd_c_shell() {
        // Windows の cmd /c 経由で del が実行される場合も検出する。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("cmd /c del C:\\tmp\\file.txt");
        assert!(commands.contains(&"cmd".to_string()));
        assert!(commands.contains(&"del".to_string()));
    }

    #[test]
    fn test_powershell_command_reaches_all_parser_consumers() {
        let mut parser = ShellParser::new();
        for (input, expected) in [
            ("powershell -Command 'Remove-Item target'", "remove-item"),
            ("powershell 'Remove-Item target'", "remove-item"),
            (
                "powershell '' -NoProfile -Command 'Remove-Item target'",
                "remove-item",
            ),
            ("powershell -NoProfile ' ' -Command 'rm target'", "rm"),
            ("powershell -Version 3 -Command 'rm target'", "rm"),
            ("pwsh --COMMAND 'rm target'", "rm"),
            ("pwsh /c 'rm target'", "rm"),
            ("pwsh \u{2013}c 'rm target'", "rm"),
            ("pwsh -NonInter -NoProf -Wo /tmp -Com 'rm target'", "rm"),
            (
                "PowerShell.EXE -NoProfile -Co Stop-Process -Id 123",
                "stop-process",
            ),
            (
                "/usr/bin/pwsh -NoLogo -ExecutionPolicy Bypass -c 'rm target'",
                "rm",
            ),
            ("sudo pwsh -Command 'dd if=a of=b'", "dd"),
            (
                "pwsh -Command 'Write-Output ok;' 'Remove-Item target'",
                "remove-item",
            ),
            (
                "pwsh -CommandWithArgs 'Remove-Item target' argument",
                "remove-item",
            ),
            (
                "pwsh -ConfigurationName endpoint -Command 'rm target'",
                "rm",
            ),
        ] {
            // 名前抽出、カスタムフィルター用文字列、判定器用 IR が同じ再評価を使う。
            let commands = parser.extract_commands(input);
            assert!(
                commands.iter().any(|name| command_key(name) == expected),
                "{input}: {commands:?}"
            );
            let strings = parser.extract_command_strings(input);
            assert!(
                strings.iter().any(|text| {
                    parse_shell_tokens(text)
                        .first()
                        .is_some_and(|name| command_key(name) == expected)
                }),
                "{input}: {strings:?}"
            );
            let analysis = parser.extract_invocations(input);
            assert!(
                analysis
                    .invocations
                    .iter()
                    .any(|call| call.command_key().as_deref() == Some(expected)),
                "{input}: {analysis:?}"
            );
        }
    }

    #[test]
    fn test_powershell_arguments_are_not_reparsed_as_commands() {
        let mut parser = ShellParser::new();
        for input in [
            "pwsh -File safe.ps1 -Command 'rm target'",
            "powershell safe.ps1 -Command 'rm target'",
            "pwsh -ConfigurationName -Command 'rm target'",
            "pwsh -CustomPipeName -Command -NoProfile",
            "pwsh -EncodedCommand 'rm target'",
            "pwsh -Command 'Write-Output rm'",
            "pwsh -cwa 'Write-Output $args' 'rm target'",
            "echo pwsh -Command 'rm target'",
            "pwsh -ExecutionPolicy Bypass -Command",
            "pwsh -Command -",
            "pwsh 'rm target'",
            "pwsh '' -Command 'rm target'",
            "pwsh ' ' -Command 'rm target'",
            "pwsh -Version 5 -Command 'rm target'",
        ] {
            let commands = parser.extract_commands(input);
            assert!(
                !commands.iter().any(|name| command_key(name) == "rm"),
                "{input}: {commands:?}"
            );
        }
    }

    #[test]
    fn test_powershell_encoded_command_reaches_all_parser_consumers() {
        let mut parser = ShellParser::new();
        let bytes: Vec<u8> = "Remove-Item target"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        for shell in ["powershell.exe", "pwsh"] {
            for flag in ["-EncodedCommand", "-enc", "-EC"] {
                let input = format!("{shell} -NoProfile {flag} {encoded}");
                let commands = parser.extract_commands(&input);
                assert!(
                    commands
                        .iter()
                        .any(|name| command_key(name) == "remove-item"),
                    "{input}: {commands:?}"
                );
                let strings = parser.extract_command_strings(&input);
                assert!(
                    strings.iter().any(|text| text.starts_with("Remove-Item ")),
                    "{input}: {strings:?}"
                );
                let analysis = parser.extract_invocations(&input);
                assert!(
                    analysis
                        .invocations
                        .iter()
                        .any(|call| call.command_key().as_deref() == Some("remove-item")),
                    "{input}: {analysis:?}"
                );
            }
        }
    }

    #[test]
    fn test_powershell_decoder_matches_utf16_and_base64_boundaries() {
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let bytes: Vec<u8> = "Write-Output 日本語"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let encoded = encode(&bytes);
        assert_eq!(
            ShellParser::decode_powershell_command(&format!(" \t{encoded}\r\n")).as_deref(),
            Some("Write-Output 日本語")
        );
        assert_eq!(
            ShellParser::decode_powershell_command(&encode(&[0x00, 0xd8])).as_deref(),
            Some("\u{fffd}")
        );
        assert_eq!(
            ShellParser::decode_powershell_command(&encode(&[b'r', 0, b'm'])).as_deref(),
            Some("r\u{fffd}")
        );
        assert_eq!(
            ShellParser::decode_powershell_command(""),
            Some(String::new())
        );
        assert_eq!(ShellParser::decode_powershell_command("!"), None);
        assert_eq!(ShellParser::decode_powershell_command("A"), None);
        assert_eq!(
            ShellParser::decode_powershell_command("cgB=").as_deref(),
            Some("r")
        );
    }

    #[test]
    fn test_extract_pkexec_wraps_rm() {
        // Polkit の pkexec は sudo と同じく後続コマンドを昇格権限で実行する。
        // ラッパー認識リストから漏れると `pkexec rm -rf /` が root バイパスになるため、
        // 必ず内側 rm を抽出する。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("pkexec rm -rf /tmp/foo");
        assert!(
            commands.contains(&"rm".to_string()),
            "pkexec ラッパーで rm が検出できていない: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_gosu_wraps_rm() {
        // gosu はコンテナ向けの sudo 代替で `gosu <user> <cmd>` 形式。
        // ラッパー認識リストから漏れると `gosu root rm -rf /` が root バイパスになる。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("gosu root rm -rf /tmp/foo");
        assert!(
            commands.contains(&"rm".to_string()),
            "gosu ラッパーで rm が検出できていない: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_xargs_command() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("find . -name '*.tmp' | xargs rm");
        assert!(commands.contains(&"find".to_string()));
        assert!(commands.contains(&"xargs".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_xargs_with_flags() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("pgrep node | xargs -r kill -9");
        assert!(commands.contains(&"xargs".to_string()));
        assert!(commands.contains(&"kill".to_string()));
    }

    #[test]
    fn test_extract_xargs_with_replace_flag() {
        // -I は次トークンを置換文字列として消費するため、その後の rm が実行対象。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("find . -name '*.tmp' | xargs -I {} rm -rf {}");
        assert!(commands.contains(&"xargs".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_xargs_shell_c_command() {
        // xargs が sh -c を実行する場合は、シェル内のコマンドまで再帰的に抽出する。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo file | xargs sh -c 'rm -f \"$@\"' sh");
        assert!(commands.contains(&"xargs".to_string()));
        assert!(commands.contains(&"sh".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_eval_inner_command() {
        // eval の引数はシェルとして再評価されるため、内側のコマンドも抽出する
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("eval 'rm -rf /tmp/test'");
        assert!(commands.contains(&"eval".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_find_exec_command() {
        // find -exec/-execdir は後続の引数をコマンドとして実行する
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands(r"find . -name '*.tmp' -exec rm -rf {} \;");
        assert!(commands.contains(&"find".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_find_execdir_command_with_plus_terminator() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("find . -type f -execdir kill -9 {} +");
        assert!(commands.contains(&"find".to_string()));
        assert!(commands.contains(&"kill".to_string()));
    }

    #[test]
    fn test_extract_nested_wrappers() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo bash -c 'rm -rf /'");
        assert!(commands.contains(&"sudo".to_string()));
        assert!(commands.contains(&"bash".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_nohup_wrapper() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("nohup kill -9 1234 &");
        assert!(commands.contains(&"nohup".to_string()));
        assert!(commands.contains(&"kill".to_string()));
    }

    #[test]
    fn test_extract_semicolon_with_yarn() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo \"install\"; yarn install");
        assert!(commands.contains(&"echo".to_string()));
        assert!(commands.contains(&"yarn".to_string()));
    }

    #[test]
    fn test_extract_semicolon_with_pnpm() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo \"not yarn install\"; pnpm install");
        assert!(commands.contains(&"echo".to_string()));
        assert!(commands.contains(&"pnpm".to_string()));
        // クォート内の文字列から yarn は抽出しない。
        assert!(!commands.contains(&"yarn".to_string()));
    }

    #[test]
    fn test_extract_commands_in_quotes_not_executed() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo 'rm -rf /'");
        assert!(commands.contains(&"echo".to_string()));
        // rm は引数内クォートなので抽出しない。
        assert!(!commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_extract_command_substitution() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo $(yarn --version)");
        assert!(commands.contains(&"echo".to_string()));
        // $() 内の yarn は実行コマンドとして抽出する。
        assert!(
            commands.contains(&"yarn".to_string()),
            "yarn should be extracted from command substitution: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_command_substitution_backticks() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo `yarn --version`");
        assert!(commands.contains(&"echo".to_string()));
        // バッククォート内の yarn は実行コマンドとして抽出する。
        assert!(
            commands.contains(&"yarn".to_string()),
            "yarn should be extracted from backtick command substitution: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_subshell() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("(cd project && yarn install)");
        assert!(commands.contains(&"cd".to_string()));
        assert!(commands.contains(&"yarn".to_string()));
    }

    // === 境界条件テスト ===

    #[test]
    fn test_extract_commands_empty_input() {
        let mut parser = ShellParser::new();
        assert!(parser.extract_commands("").is_empty());
    }

    #[test]
    fn test_extract_commands_whitespace_only() {
        let mut parser = ShellParser::new();
        assert!(parser.extract_commands("   ").is_empty());
        assert!(parser.extract_commands("\t\n").is_empty());
    }

    #[test]
    fn test_extract_commands_trailing_operator() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("ls &&");
        assert!(commands.contains(&"ls".to_string()));
    }

    #[test]
    fn test_extract_commands_leading_operator() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("&& ls");
        // 先頭が演算子でも ls は抽出する。
        assert!(commands.contains(&"ls".to_string()));
    }

    #[test]
    fn test_parse_shell_tokens_empty() {
        let tokens = parse_shell_tokens("");
        assert!(tokens.is_empty());
    }

    #[test]
    fn test_parse_shell_tokens_whitespace_only() {
        let tokens = parse_shell_tokens("   ");
        assert!(tokens.is_empty());
    }

    #[test]
    fn test_parse_shell_tokens_escaped_space() {
        let tokens = parse_shell_tokens("echo foo\\ bar");
        assert_eq!(tokens, vec!["echo", "foo bar"]);
    }

    #[test]
    fn test_parse_shell_tokens_escaped_quote() {
        let tokens = parse_shell_tokens("echo \"hello\\\"world\"");
        assert_eq!(tokens, vec!["echo", "hello\"world"]);
    }

    #[test]
    fn test_parse_shell_tokens_mixed_quotes() {
        let tokens = parse_shell_tokens("echo 'single' \"double\"");
        assert_eq!(tokens, vec!["echo", "single", "double"]);
    }

    #[cfg(feature = "ast-parser")]
    #[test]
    fn test_extract_commands_ignores_operators_in_quotes() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo \"a && b\" && rm -rf /tmp/test");
        assert!(commands.contains(&"echo".to_string()));
        assert!(commands.contains(&"rm".to_string()));
        // "b" はクォート内部なので抽出しない。
        assert!(!commands.contains(&"b".to_string()));
    }

    #[test]
    fn test_extract_commands_newline_separated() {
        let mut parser = ShellParser::new();
        // セミコロン区切りのコマンドを抽出する（改行はシェル側で解釈）。
        let commands = parser.extract_commands("ls; echo hello");
        assert!(commands.contains(&"ls".to_string()));
        assert!(commands.contains(&"echo".to_string()));
    }

    // === is_env_assignment_token のテスト ===

    #[test]
    fn test_is_env_assignment_valid() {
        assert!(ShellParser::is_env_assignment_token("FOO=bar"));
        assert!(ShellParser::is_env_assignment_token("A_B_C=value"));
        assert!(ShellParser::is_env_assignment_token("_VAR=1"));
        assert!(ShellParser::is_env_assignment_token("X="));
    }

    #[test]
    fn test_is_env_assignment_invalid() {
        assert!(!ShellParser::is_env_assignment_token("=nokey"));
        assert!(!ShellParser::is_env_assignment_token("123=bad"));
        assert!(!ShellParser::is_env_assignment_token(""));
        assert!(!ShellParser::is_env_assignment_token("noequals"));
        assert!(!ShellParser::is_env_assignment_token("a-b=val"));
    }

    // === is_timeout_duration_token のテスト ===

    #[test]
    fn test_is_timeout_duration_valid() {
        assert!(ShellParser::is_timeout_duration_token("10"));
        assert!(ShellParser::is_timeout_duration_token("3.5"));
        assert!(ShellParser::is_timeout_duration_token("30s"));
        assert!(ShellParser::is_timeout_duration_token("5m"));
        assert!(ShellParser::is_timeout_duration_token("1h"));
        assert!(ShellParser::is_timeout_duration_token("2d"));
        assert!(ShellParser::is_timeout_duration_token("0"));
        assert!(ShellParser::is_timeout_duration_token("0.5"));
    }

    #[test]
    fn test_is_timeout_duration_invalid() {
        assert!(!ShellParser::is_timeout_duration_token(""));
        assert!(!ShellParser::is_timeout_duration_token("abc"));
        assert!(!ShellParser::is_timeout_duration_token("10x"));
        assert!(!ShellParser::is_timeout_duration_token("s"));
        assert!(!ShellParser::is_timeout_duration_token("-1"));
        assert!(!ShellParser::is_timeout_duration_token("NaN"));
    }

    // === unwrap_subshell のテスト ===

    // === extract_nested_command_fragments のテスト ===

    // === コマンド置換断片の境界値テスト ===

    // === find_wrapped_command_index のテスト ===

    #[test]
    fn test_find_wrapped_sudo_user() {
        let args: Vec<String> = vec!["-u", "root", "rm", "-rf", "/tmp"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("sudo", &args),
            Some(2)
        );
    }

    #[test]
    fn test_find_wrapped_timeout_duration() {
        let args: Vec<String> = vec!["10", "rm", "-rf", "/tmp"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("timeout", &args),
            Some(1)
        );
    }

    #[test]
    fn test_find_wrapped_timeout_with_signal() {
        let args: Vec<String> = vec!["--signal", "TERM", "10", "dd"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("timeout", &args),
            Some(3)
        );
    }

    #[test]
    fn test_find_wrapped_env_with_assignments() {
        let args: Vec<String> = vec!["VAR=x", "FOO=y", "rm", "-rf"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("env", &args),
            Some(2)
        );
    }

    #[test]
    fn test_find_wrapped_double_dash() {
        let args: Vec<String> = vec!["--", "rm", "-rf"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("sudo", &args),
            Some(1)
        );
    }

    #[test]
    fn test_find_wrapped_empty_args() {
        let args: Vec<String> = vec![];
        assert_eq!(ShellParser::find_wrapped_command_index("sudo", &args), None);
    }

    #[test]
    fn test_find_wrapped_only_flags() {
        let args: Vec<String> = vec!["-n".to_string()];
        assert_eq!(ShellParser::find_wrapped_command_index("sudo", &args), None);
    }

    // === parse_effective_command のテスト ===

    #[test]
    fn test_control_syntax_prefixes_are_not_commands() {
        // 制御構文の予約語や代入を読み飛ばし、内側の実コマンドへ到達する
        for (input, expected) in [
            ("then rm -rf /tmp", "rm"),
            ("do kill -9 1", "kill"),
            ("elif dd if=/dev/zero", "dd"),
            ("else rm -rf /tmp", "rm"),
            ("while kill -9 1", "kill"),
            ("until dd if=/dev/zero", "dd"),
            ("! rm -rf /tmp", "rm"),
            ("then VAR=x\n{ rm -rf /tmp", "rm"),
            ("for f in a; do rm -rf /tmp", "rm"),
            ("case x in x) dd if=/dev/zero", "dd"),
            ("VAR=x FOO=y rm -rf /tmp", "rm"),
        ] {
            assert_eq!(names(input), [expected], "{input}");
        }
    }

    #[test]
    fn test_control_syntax_headers_and_closers_have_no_command() {
        // ループ変数・case の語とパターン・閉じ語・代入だけの行はコマンドではない
        for input in [
            "for rm in a",
            "select kill in a",
            "case x in dd)",
            "fi",
            "done",
            "esac",
            "}",
            "A=1 B=2",
            "",
        ] {
            assert_eq!(names(input), [""; 0], "{input}");
        }
    }

    #[test]
    fn test_control_structures_detect_dangerous_commands() {
        // 制御構文の本体・条件・ヘッダ内コマンド置換の危険コマンドを取りこぼさない。
        for (cmd, expected) in [
            ("if true; then rm -rf /; fi", "rm"),
            ("for f in a; do rm -rf /; done", "rm"),
            ("while true; do kill -9 1; done", "kill"),
            ("case x in x) dd if=/dev/zero of=/dev/sda;; esac", "dd"),
            ("if true; then for f in a; do rm -rf /; done; fi", "rm"),
            ("case w in a) echo ok;; b) kill -9 1;; esac", "kill"),
            ("case w in a|b) echo ok;; c|d) rm -rf /tmp/x;; esac", "rm"),
            ("! rm -rf /tmp/x", "rm"),
            ("until rm -rf /tmp/x; do true; done", "rm"),
            ("for f in $(rm -rf /tmp); do echo; done", "rm"),
            ("case $(rm -rf /tmp) in x) echo;; esac", "rm"),
        ] {
            assert!(names(cmd).contains(&expected.to_string()), "{cmd}");
        }
    }

    #[test]
    fn test_control_syntax_no_false_positive() {
        // ループ変数・case パターン・引数位置のキーワードを危険コマンドと誤検知しない
        for cmd in [
            "for rm in a; do echo safe; done",
            "select kill in a; do echo safe; done",
            "case x in rm) echo safe;; kill) echo safe;; dd) echo safe;; esac",
            "echo then",
            "grep do file",
            "VAR=if echo ok",
        ] {
            let names = names(cmd);
            assert!(
                !names
                    .iter()
                    .any(|name| matches!(name.as_str(), "rm" | "kill" | "dd")),
                "{cmd}: {names:?}"
            );
        }
    }

    // === parse_shell_tokens の追加テスト ===

    #[test]
    fn test_parse_shell_tokens_empty_input() {
        // 空文字列は空のベクタを返す
        let tokens = parse_shell_tokens("");
        assert!(tokens.is_empty());
    }

    #[test]
    fn test_parse_shell_tokens_whitespace_only_mixed() {
        // スペースとタブのみの入力は空のベクタを返す
        let tokens = parse_shell_tokens("  \t  ");
        assert!(tokens.is_empty());
    }

    #[test]
    fn test_parse_shell_tokens_single_quotes() {
        // シングルクォート内のスペースはトークンを分割しない
        let tokens = parse_shell_tokens("echo 'hello world'");
        assert_eq!(tokens, vec!["echo", "hello world"]);
    }

    #[test]
    fn test_parse_shell_tokens_double_quotes() {
        // ダブルクォート内のスペースはトークンを分割しない
        let tokens = parse_shell_tokens("echo \"hello world\"");
        assert_eq!(tokens, vec!["echo", "hello world"]);
    }

    #[test]
    fn test_parse_shell_tokens_escaped_space_in_token() {
        // バックスラッシュでエスケープされたスペースはトークンを分割しない
        let tokens = parse_shell_tokens("echo hello\\ world");
        assert_eq!(tokens, vec!["echo", "hello world"]);
    }

    #[test]
    fn test_parse_shell_tokens_mixed_quotes_separate() {
        // シングルクォートとダブルクォートが混在する場合それぞれ独立したトークンになる
        let tokens = parse_shell_tokens("echo 'hello' \"world\"");
        assert_eq!(tokens, vec!["echo", "hello", "world"]);
    }

    #[test]
    fn test_parse_shell_tokens_unmatched_single_quote() {
        // 閉じられていないシングルクォートでも残りの文字列をトークンとして返す
        let tokens = parse_shell_tokens("echo 'hello");
        assert_eq!(tokens, vec!["echo", "hello"]);
    }

    #[test]
    fn test_parse_shell_tokens_unmatched_double_quote() {
        // 閉じられていないダブルクォートでも残りの文字列をトークンとして返す
        let tokens = parse_shell_tokens("echo \"hello");
        assert_eq!(tokens, vec!["echo", "hello"]);
    }

    #[test]
    fn test_parse_shell_tokens_unicode() {
        // Unicode文字（日本語）を正しくトークン分割する
        let tokens = parse_shell_tokens("echo こんにちは 世界");
        assert_eq!(tokens, vec!["echo", "こんにちは", "世界"]);
    }

    #[test]
    fn test_parse_shell_tokens_consecutive_spaces() {
        // 連続するスペースは無視してトークンを正しく分割する
        let tokens = parse_shell_tokens("echo   hello    world");
        assert_eq!(tokens, vec!["echo", "hello", "world"]);
    }

    // ========================================================================
    // find_wrapped_command_index のテスト
    // ========================================================================

    #[test]
    fn test_find_wrapped_command_index_sudo_rm() {
        // sudo rm -rf / → コマンド位置は 0 ("rm")
        let args: Vec<String> = vec!["rm", "-rf", "/"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("sudo", &args),
            Some(0)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_sudo_u_root_rm() {
        // sudo -u root rm -rf / → コマンド位置は 2 ("rm")
        let args: Vec<String> = vec!["-u", "root", "rm", "-rf", "/"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("sudo", &args),
            Some(2)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_sudo_env_assignment_rm() {
        // sudo VAR=value rm -rf / → sudo が受け取る環境変数代入をスキップ
        let args: Vec<String> = vec!["VAR=value", "rm", "-rf", "/"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("sudo", &args),
            Some(1)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_sudo_double_dash() {
        // sudo -- rm → -- 後の位置
        let args: Vec<String> = vec!["--", "rm"].into_iter().map(String::from).collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("sudo", &args),
            Some(1)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_su_double_dash_user() {
        // su -- root rm → `--` の後に残るユーザ位置引数(root)を消費し rm を指す。
        // `--` 直後を無条件にコマンド扱いすると root を誤検出し rm を見落とす。
        let args: Vec<String> = vec!["--", "root", "rm", "-rf", "/"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("su", &args),
            Some(2)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_gosu_double_dash_user() {
        // gosu -- root rm → gosu もユーザ位置引数を取るため同様に root を消費する。
        let args: Vec<String> = vec!["--", "root", "rm", "-rf", "/"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("gosu", &args),
            Some(2)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_su_double_dash_no_command() {
        // su -- root（コマンドなし）→ ユーザのみで実行コマンドは無いので None。
        let args: Vec<String> = vec!["--", "root"].into_iter().map(String::from).collect();
        assert_eq!(ShellParser::find_wrapped_command_index("su", &args), None);
    }

    #[test]
    fn test_extract_commands_su_double_dash_detects_rm() {
        // エンドツーエンド: `su -- root rm -rf /` から rm が抽出されること。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("su -- root rm -rf /tmp/x");
        assert!(
            commands.iter().any(|c| c == "rm"),
            "rm should be detected behind `su --`: {commands:?}"
        );
    }

    #[test]
    fn test_find_wrapped_command_index_env_assignment() {
        // env VAR=value rm → 環境変数代入をスキップ
        let args: Vec<String> = vec!["VAR=value", "rm"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("env", &args),
            Some(1)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_timeout_numeric() {
        // timeout 10 rm → 制限時間トークンをスキップ
        let args: Vec<String> = vec!["10", "rm"].into_iter().map(String::from).collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("timeout", &args),
            Some(1)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_timeout_with_suffix() {
        // timeout 30s rm → サフィックス付き制限時間
        let args: Vec<String> = vec!["30s", "rm"].into_iter().map(String::from).collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("timeout", &args),
            Some(1)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_timeout_signal_and_duration() {
        // timeout --signal TERM 10 rm → フラグ+制限時間をスキップ
        let args: Vec<String> = vec!["--signal", "TERM", "10", "rm"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            ShellParser::find_wrapped_command_index("timeout", &args),
            Some(3)
        );
    }

    #[test]
    fn test_find_wrapped_command_index_empty_args() {
        // 引数がない場合 → None
        let args: Vec<String> = vec![];
        assert_eq!(ShellParser::find_wrapped_command_index("sudo", &args), None);
    }

    // ========================================================================
    // is_timeout_duration_token のテスト
    // ========================================================================

    #[test]
    fn test_is_timeout_duration_token_integer() {
        // 整数の制限時間
        assert!(ShellParser::is_timeout_duration_token("10"));
    }

    #[test]
    fn test_is_timeout_duration_token_float() {
        // 小数の制限時間
        assert!(ShellParser::is_timeout_duration_token("0.5"));
    }

    #[test]
    fn test_is_timeout_duration_token_suffix_s() {
        // 秒サフィックス
        assert!(ShellParser::is_timeout_duration_token("30s"));
    }

    #[test]
    fn test_is_timeout_duration_token_suffix_m() {
        // 分サフィックス
        assert!(ShellParser::is_timeout_duration_token("5m"));
    }

    #[test]
    fn test_is_timeout_duration_token_suffix_h() {
        // 時間サフィックス
        assert!(ShellParser::is_timeout_duration_token("2h"));
    }

    #[test]
    fn test_is_timeout_duration_token_suffix_d() {
        // 日サフィックス
        assert!(ShellParser::is_timeout_duration_token("1d"));
    }

    #[test]
    fn test_is_timeout_duration_token_empty() {
        // 空文字列は無効
        assert!(!ShellParser::is_timeout_duration_token(""));
    }

    #[test]
    fn test_is_timeout_duration_token_alphabetic() {
        // アルファベット文字列は無効
        assert!(!ShellParser::is_timeout_duration_token("abc"));
    }

    #[test]
    fn test_is_timeout_duration_token_negative() {
        // 負数は無効
        assert!(!ShellParser::is_timeout_duration_token("-1"));
    }

    #[test]
    fn test_is_timeout_duration_token_suffix_only() {
        // サフィックスのみは無効
        assert!(!ShellParser::is_timeout_duration_token("s"));
    }

    // ========================================================================
    // is_env_assignment_token のテスト
    // ========================================================================

    #[test]
    fn test_is_env_assignment_token_valid() {
        // 正常な環境変数代入
        assert!(ShellParser::is_env_assignment_token("VAR=value"));
    }

    #[test]
    fn test_is_env_assignment_token_underscore_prefix() {
        // アンダースコアで始まる変数名
        assert!(ShellParser::is_env_assignment_token("_VAR=value"));
    }

    #[test]
    fn test_is_env_assignment_token_alphanumeric() {
        // 英数字の変数名
        assert!(ShellParser::is_env_assignment_token("A123=x"));
    }

    #[test]
    fn test_is_env_assignment_token_empty_name() {
        // 空の変数名は無効
        assert!(!ShellParser::is_env_assignment_token("=value"));
    }

    #[test]
    fn test_is_env_assignment_token_digit_start() {
        // 数字で始まる変数名は無効
        assert!(!ShellParser::is_env_assignment_token("123=value"));
    }

    #[test]
    fn test_is_env_assignment_token_no_equals() {
        // = がない場合は無効
        assert!(!ShellParser::is_env_assignment_token("rm"));
    }

    // ========================================================================
    // unwrap_subshell のテスト
    // ========================================================================

    // ========================================================================
    // extract_nested_command_fragments のテスト
    // ========================================================================

    // ========================================================================
    // process_wrapper_args の統合テスト（extract_commands 経由）
    // ========================================================================

    #[test]
    fn test_process_wrapper_sudo_rm() {
        // sudo rm -rf / → "sudo" と "rm" の両方を含む
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo rm -rf /");
        assert!(commands.contains(&"sudo".to_string()));
        assert!(commands.contains(&"rm".to_string()));
    }

    #[test]
    fn test_process_wrapper_escaped_sudo_rm() {
        // `s\udo` は quote removal 後に `sudo` なので、内側の rm も抽出する。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands(r"s\udo rm -rf /");
        assert!(
            commands.contains(&"rm".to_string()),
            "escaped sudo wrapper should expose wrapped rm; got {:?}",
            commands
        );
    }

    #[test]
    fn test_process_wrapper_sudo_u_root_bash_c() {
        // sudo -u root bash -c 'rm -rf /' → "rm" を含む（ネストラッパー + shell -c）
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo -u root bash -c 'rm -rf /'");
        assert!(
            commands.contains(&"rm".to_string()),
            "commands should contain 'rm', got: {:?}",
            commands
        );
    }

    #[test]
    fn test_process_wrapper_timeout_signal_rm() {
        // timeout --signal TERM 10 rm -f /tmp/file → "rm" を含む
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("timeout --signal TERM 10 rm -f /tmp/file");
        assert!(
            commands.contains(&"rm".to_string()),
            "commands should contain 'rm', got: {:?}",
            commands
        );
    }

    #[test]
    fn test_process_wrapper_env_command_rm() {
        // env VAR=value command rm -f → "rm" を含む
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("env VAR=value command rm -f");
        assert!(
            commands.contains(&"rm".to_string()),
            "commands should contain 'rm', got: {:?}",
            commands
        );
    }

    // === エッジケーステスト ===

    #[test]
    fn test_extract_commands_empty_string() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("");
        assert!(
            commands.is_empty(),
            "空文字列からはコマンドが抽出されないべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_only_whitespace_and_tabs() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("   \t  ");
        assert!(
            commands.is_empty(),
            "空白のみからはコマンドが抽出されないべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_deeply_nested_subshells() {
        // 3層のネストされたサブシェル
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("bash -c 'sh -c \"bash -c rm\"'");
        assert!(
            commands.contains(&"rm".to_string()),
            "深いネストでも rm を検出すべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_null_byte_in_command() {
        // NULL バイトを含むコマンド（パーサーがクラッシュしないこと）
        let mut parser = ShellParser::new();
        let _commands = parser.extract_commands("echo hello\0world");
        // パニックしなければ成功
    }

    #[test]
    fn test_extract_commands_very_long_pipeline() {
        // 長いパイプライン
        let mut parser = ShellParser::new();
        let cmd = (0..50)
            .map(|i| format!("cmd{}", i))
            .collect::<Vec<_>>()
            .join(" | ");
        let commands = parser.extract_commands(&cmd);
        assert!(
            !commands.is_empty(),
            "長いパイプラインからもコマンドを抽出すべき"
        );
    }

    #[test]
    fn test_extract_commands_mixed_quote_styles() {
        // シングルクォートとダブルクォートの混在
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands(r#"echo "hello 'world'" && rm -f test"#);
        assert!(
            commands.contains(&"rm".to_string()),
            "混合クォートでも rm を検出すべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_consecutive_semicolons() {
        // 連続するセミコロン
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo a ;; echo b ; rm file");
        assert!(
            commands.contains(&"rm".to_string()),
            "連続セミコロンでも rm を検出すべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_heredoc() {
        // ヒアドキュメント内のコマンドは実行されない
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("cat <<EOF\nrm -rf /\nEOF");
        // ヒアドキュメント内の rm は実際のコマンドではない
        // cat のみが抽出されるのが理想
        assert!(
            commands.contains(&"cat".to_string()),
            "ヒアドキュメントで cat を検出すべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_comment_ignored() {
        // コメント後のコマンドは無視されるべき
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("echo hello # rm -rf /");
        assert!(
            !commands.contains(&"rm".to_string()),
            "コメント内の rm は検出すべきでない: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_commands_backgrounded_command() {
        // バックグラウンド実行コマンド
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("rm -f file &");
        assert!(
            commands.contains(&"rm".to_string()),
            "バックグラウンド実行でも rm を検出すべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_command_strings_empty() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_command_strings("");
        assert!(
            commands.is_empty(),
            "空文字列からはコマンド文字列が抽出されないべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_command_strings_with_args() {
        let mut parser = ShellParser::new();
        let commands = parser.extract_command_strings("npm install lodash");
        assert!(
            commands
                .iter()
                .any(|c| c.contains("npm") && c.contains("install")),
            "npm install を含むコマンド文字列が抽出されるべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_command_strings_splits_on_newline() {
        // 改行はトップレベル区切りとして扱う。改行で分割されないと、
        // アンカー付きカスタム正規表現フィルタ（`^rm `）が後続コマンドを取りこぼす。
        let mut parser = ShellParser::new();
        let commands = parser.extract_command_strings("echo ok\nrm -rf /tmp/foo");
        assert!(
            commands.iter().any(|c| c.starts_with("rm")),
            "改行区切り後の rm がコマンド文字列として独立抽出されるべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_extract_command_strings_splits_on_background_amp() {
        // 単独 `&`（バックグラウンド実行）もトップレベル区切り。
        let mut parser = ShellParser::new();
        let commands = parser.extract_command_strings("echo ok & rm -rf /tmp/foo");
        assert!(
            commands.iter().any(|c| c.starts_with("rm")),
            "& 区切り後の rm がコマンド文字列として独立抽出されるべき: {:?}",
            commands
        );
    }

    // --- フォールバックパーサー: ラッパーコマンド展開のテスト ---

    #[test]
    fn test_wrapper_no_duplicate_command() {
        // ラッパー展開でコマンドが二重追加されないことを確認
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo rm -rf /tmp");
        let rm_count = commands.iter().filter(|c| *c == "rm").count();
        assert_eq!(
            rm_count, 1,
            "rm は1回だけ抽出されるべき（二重追加バグの回帰テスト）: {:?}",
            commands
        );
    }

    #[test]
    fn test_nested_wrappers_no_duplicate() {
        // 二重ラッパーでもコマンドが重複しない
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("timeout 10 sudo rm -rf /tmp");
        let rm_count = commands.iter().filter(|c| *c == "rm").count();
        assert_eq!(rm_count, 1, "二重ラッパーでも rm は1回だけ: {:?}", commands);
    }

    #[test]
    fn test_wrapper_shell_c_extracts_inner_command() {
        // wrapper の実行対象が shell -c の場合、内側の危険コマンドまで抽出する
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo -u root bash -c 'rm -rf /tmp'");
        assert!(
            commands.contains(&"rm".to_string()),
            "sudo 経由の bash -c から rm が抽出されるべき: {:?}",
            commands
        );
        let rm_count = commands.iter().filter(|c| *c == "rm").count();
        assert_eq!(rm_count, 1, "rm は1回だけ: {:?}", commands);
    }

    #[test]
    fn test_wrapper_command_only_no_args() {
        // ラッパーの直後にコマンドだけで引数なし（境界ケース）
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo rm");
        assert!(
            commands.contains(&"rm".to_string()),
            "sudo rm から rm が抽出されるべき: {:?}",
            commands
        );
        let rm_count = commands.iter().filter(|c| *c == "rm").count();
        assert_eq!(rm_count, 1, "rm は1回だけ: {:?}", commands);
    }

    #[test]
    fn test_env_wrapper_with_assignment() {
        // env VAR=x を経由したコマンド抽出
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("env HOME=/tmp rm -rf /var/data");
        assert!(
            commands.contains(&"rm".to_string()),
            "env ラッパー経由で rm が抽出されるべき: {:?}",
            commands
        );
    }

    #[test]
    fn test_wrapper_with_remaining_args() {
        // ラッパー展開後の残り引数が正しく処理される
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sudo -u root rm -rf /var");
        assert!(
            commands.contains(&"rm".to_string()),
            "sudo -u root 経由で rm が抽出されるべき: {:?}",
            commands
        );
        let rm_count = commands.iter().filter(|c| *c == "rm").count();
        assert_eq!(rm_count, 1, "rm は1回だけ: {:?}", commands);
    }

    // === parse_shell_tokens の未閉じクォートエッジケース ===

    #[test]
    fn test_parse_shell_tokens_unclosed_single_quote_no_panic() {
        // 未閉じシングルクォートでパニックしないことを確認
        let tokens = parse_shell_tokens("echo 'hello world");
        assert!(!tokens.is_empty(), "未閉じクォートでもトークンが返るべき");
        assert_eq!(tokens[0], "echo");
    }

    #[test]
    fn test_parse_shell_tokens_unclosed_double_quote_no_panic() {
        // 未閉じダブルクォートでパニックしないことを確認
        let tokens = parse_shell_tokens("rm \"unterminated arg");
        assert_eq!(tokens[0], "rm");
    }

    // === split_by_logical_ops のエッジケース ===

    // === split_respecting_quotes: クォート内の区切り文字を保護 ===

    #[test]
    fn test_extract_commands_does_not_split_inside_single_quote_for_rm() {
        // 偽陽性回帰テスト: シングルクォート内に rm 文字列があっても誤ブロックしない。
        // AST/フォールバックの両方で printf が最初のコマンドとして検出され、rm は漏れない。
        let mut parser = ShellParser::new();
        let cmds = parser.extract_commands("printf 'hello; rm -rf /'");
        assert!(
            cmds.iter().any(|c| c == "printf"),
            "printf should be detected, got: {:?}",
            cmds
        );
        assert!(
            !cmds.iter().any(|c| c == "rm"),
            "rm should NOT leak from quoted string, got: {:?}",
            cmds
        );
    }

    #[test]
    fn test_extract_commands_does_not_split_inside_double_quote_for_rm() {
        // 偽陽性回帰テスト: ダブルクォート内のパイプ + rm を誤検出しない。
        let mut parser = ShellParser::new();
        let cmds = parser.extract_commands(r#"echo "safe | rm -rf /""#);
        assert!(
            cmds.iter().any(|c| c == "echo"),
            "echo should be detected, got: {:?}",
            cmds
        );
        assert!(
            !cmds.iter().any(|c| c == "rm"),
            "rm should NOT leak from quoted string, got: {:?}",
            cmds
        );
    }

    // === セキュリティ回帰防止: 危険コマンド検出バイパスの修正 ===

    #[test]
    fn test_extract_commands_number_arg_does_not_swallow_command() {
        // 「値を取るフラグ + 数値」で number ノードが脱落し、フラグが後続コマンドを
        // 消費して検出漏れになるバグの回帰防止。
        let mut parser = ShellParser::new();
        for command in [
            "ls | xargs -n 1 rm -rf",
            "nice -n 10 rm -rf /tmp/x",
            "sudo -u 1000 rm -rf /tmp/x",
        ] {
            let commands = parser.extract_commands(command);
            assert!(
                commands.iter().any(|c| command_key(c) == "rm"),
                "{command}: rm が検出されるべき: {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_bash_c_double_dash() {
        // `bash -c -- 'script'` で -- を挟むとスクリプトを取りこぼすバグの回帰防止。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("bash -c -- 'rm -rf /tmp/x'");
        assert!(
            commands.iter().any(|c| command_key(c) == "rm"),
            "bash -c -- 'rm...' で rm が検出されるべき: {commands:?}"
        );
    }

    #[test]
    fn test_extract_commands_env_split_string() {
        // env -S / --split-string は文字列をコマンドとして再評価するため再帰抽出する。
        let mut parser = ShellParser::new();
        for command in [
            "env -S'rm -rf /tmp/x'",
            "env -S 'rm -rf /tmp/x'",
            "env --split-string='rm -rf /tmp/x'",
            "env --split-string 'rm -rf /tmp/x'",
        ] {
            let commands = parser.extract_commands(command);
            assert!(
                commands.iter().any(|c| command_key(c) == "rm"),
                "{command}: rm が検出されるべき: {commands:?}"
            );
        }
    }

    #[test]
    fn test_extract_commands_env_split_string_is_env_specific() {
        // env 以外の -S（例: sort -S はメモリサイズ指定）は誤ってコマンド抽出しない。
        let mut parser = ShellParser::new();
        let commands = parser.extract_commands("sort -S 1G input.txt");
        assert!(commands.iter().any(|c| command_key(c) == "sort"));
        assert!(
            !commands.iter().any(|c| command_key(c) == "rm"),
            "sort -S を誤ってコマンド抽出してはならない: {commands:?}"
        );
    }

    #[test]
    fn test_extract_commands_pathological_nesting_fails_closed() {
        // 多段ネストのコマンド置換でスタックを溢れさせず、諦めたことを知らせる。
        let mut deep = String::from("echo safe");
        for _ in 0..200 {
            deep = format!("echo $({deep})");
        }
        assert!(analyze_command(&deep).pathological);
    }

    #[test]
    fn test_extract_commands_long_input_fails_closed() {
        // 長すぎる入力は調べずに、諦めたことを知らせる。
        assert!(analyze_command(&format!("echo {}", "a".repeat(70_000))).pathological);
    }

    // === 深いネスト・ラッパー連鎖・ブレースグループ・プロセス置換の回帰テスト ===

    /// rm フィルターが拒否するか（rm が見つかるか、最後まで調べられなかった）。
    fn rm_blocked(cmd: &str) -> bool {
        analyze_command(cmd).pathological || names(cmd).contains(&"rm".to_string())
    }

    /// 長さの上限に収まる && / パイプ / ; の連鎖は、何段あっても rm を取りこぼさない。
    #[test]
    fn test_deep_logical_chains_block_under_len_limit() {
        for sep in ["&& ", "| ", "; "] {
            for n in [400usize, 700] {
                let cmd = format!("true {sep}").repeat(n) + "rm -rf /tmp/x";
                assert!(cmd.len() < 65_536, "sep={sep:?} n={n} len={}", cmd.len());
                assert!(
                    rm_blocked(&cmd),
                    "sep={sep:?} n={n}: 深い連鎖で rm を取りこぼした (fail-open)"
                );
            }
        }
        // 大規模でもクラッシュせずブロック側に倒れること。
        let huge = "true && ".repeat(5000) + "rm -rf /tmp/x";
        assert!(huge.len() < 65_536);
        assert!(rm_blocked(&huge), "大規模な連鎖で rm を取りこぼした");
    }

    /// ブレースコマンドグループ `{ ...; }` 内の危険コマンドを検出すること。
    /// （以前フォールバック経路では先頭 `{` をコマンド名と誤認し rm を取りこぼしていた）
    #[test]
    fn test_brace_command_group_detects_inner_command() {
        for cmd in [
            "{ rm -rf /tmp/x; }",
            "{ rm -rf /tmp/x ; }",
            "true; { rm -rf /a; }",
            "{ echo hi; rm -rf /a; }",
        ] {
            assert!(
                rm_blocked(cmd),
                "{cmd}: ブレースグループ内の rm を取りこぼした"
            );
        }
    }

    /// 深いラッパー連鎖（`sudo sudo ... rm`）でもスタックを溢れさせず、拒否に倒す。
    #[test]
    fn test_deep_wrapper_chain_fails_closed_without_overflow() {
        let cmd = "sudo ".repeat(5000) + "rm -rf /tmp/x";
        assert!(cmd.len() < 65_536, "len={}", cmd.len());
        assert!(rm_blocked(&cmd));
    }

    /// プロセス置換 `<(...)` / `>(...)` 内の危険コマンドを検出すること。
    /// プロセス置換は内側のコマンドを実際に実行するため。
    /// （以前フォールバック経路は `$()`/バッククォートのみ見ており取りこぼしていた）
    #[test]
    fn test_process_substitution_detects_inner_command() {
        for cmd in [
            "diff <(rm -rf /tmp/x) <(ls)",
            "tee >(rm -rf /tmp/x)",
            "cat <(rm -rf /a)",
        ] {
            assert!(rm_blocked(cmd), "{cmd}: プロセス置換内の rm を取りこぼした");
        }
    }

    /// リダイレクト `< file` / `> file` はプロセス置換 `<(` / `>(` と区別され、
    /// 過剰検出しないこと（直後が `(` のときだけプロセス置換として扱う）。
    #[test]
    fn test_redirection_not_misdetected_as_process_substitution() {
        for cmd in ["cat < file.txt", "echo done > out.txt", "echo a >> log"] {
            let mut p = ShellParser::new();
            let cmds = p.extract_commands(cmd);
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(command_key(c).as_str(), "rm" | "kill" | "dd")),
                "{cmd}: リダイレクトを危険コマンドと誤検出した: {cmds:?}"
            );
        }
    }

    // === 実行委譲経路のフェイルオープン回帰テスト ===
    //
    // 以下はいずれも「シェルが確実に実行するのに claw-hooks が検出できず素通しする」
    // 形で見つかったもの。AST 経路とフォールバック経路の双方で塞ぐ必要がある
    // （過去に片方だけ直っていた実績があるため）。

    /// tree-sitter-bash の引数ノード種別を網羅しないと、引数が配列から丸ごと脱落して
    /// (1) 中身が消える (2) 位置がズレて値取得フラグが実コマンドを食う、の 2 通りで
    /// 検出漏れになる。
    #[test]
    fn test_expansion_argument_nodes_do_not_hide_dangerous_command() {
        for cmd in [
            // ansi_c_string: `-c` の次の要素が消えてシェル再評価が走らなくなっていた
            "bash -c $'rm -rf /tmp/x'",
            "eval $'rm -rf /tmp/x'",
            // command_substitution / arithmetic_expansion: 1 語詰まって `-u` が rm を食う
            "sudo -u $(id -un) rm -rf /tmp/x",
            "sudo -u `id -un` rm -rf /tmp/x",
            "nice -n $((5)) rm -rf /tmp/x",
            "strace -o $(mktemp) rm -rf /tmp/x",
            "xargs -n $(echo 1) rm -rf /tmp/x",
        ] {
            assert!(rm_blocked(cmd), "{cmd}: 展開を含む引数で rm を取りこぼした");
        }
    }

    /// 展開トークンはコマンド名に確定できない。確定させると後ろの実コマンドを見失う。
    #[test]
    fn test_expansion_token_is_not_treated_as_command_name() {
        for cmd in [
            "timeout $((5)) rm -rf /tmp/x",
            "sudo $((1)) rm -rf /tmp/x",
            "ionice -c $((2)) rm -rf /tmp/x",
        ] {
            assert!(
                rm_blocked(cmd),
                "{cmd}: 展開トークンの後ろの rm を取りこぼした"
            );
        }
    }

    /// `coproc` は後続をコマンドとして非同期実行する予約語（`time` と同種）。
    #[test]
    fn test_coproc_wrapper_is_expanded() {
        assert!(rm_blocked("coproc rm -rf /tmp/x"));
    }

    /// `trap` に登録した文字列はシグナル受信時にシェルが再評価する（`eval` と同じ）。
    #[test]
    fn test_trap_handler_string_is_reevaluated() {
        assert!(rm_blocked(r#"trap "rm -rf /tmp/x" EXIT"#));
        assert!(rm_blocked("trap 'rm -rf /tmp/x' INT"));
        // ハンドラ解除 (`-`) と無視 (`''`) はコマンドを実行しない。
        assert!(!rm_blocked("trap - EXIT"));
        assert!(!rm_blocked("trap '' EXIT"));
        assert!(!rm_blocked("trap 'echo done' EXIT"));
    }

    /// macOS の `script` は `-t` が値を取り `-F` はブーリアン。逆に登録していると
    /// leading positional の消費と噛み合って実コマンドが消える。
    #[test]
    fn test_script_wrapper_flag_table_matches_macos() {
        for cmd in [
            "script -t 0 /dev/null rm -rf /tmp/x",
            "script -F /tmp/p rm -rf /tmp/x",
            "script -q /tmp/out rm -rf /tmp/x",
        ] {
            assert!(rm_blocked(cmd), "{cmd}: script 配下の rm を取りこぼした");
        }
        assert!(!rm_blocked("script -q /tmp/out echo hi"));
    }

    /// POSIX ではリダイレクトをコマンド語の前に置ける。読み飛ばさないと演算子自体を
    /// コマンド名と誤認して後続の実コマンドを取りこぼす。
    #[test]
    fn test_leading_redirection_does_not_hide_command() {
        for cmd in [
            "> /tmp/f rm -rf /tmp/x",
            ">/tmp/f rm -rf /tmp/x",
            "2>&1 rm -rf /tmp/x",
            ">&2 rm -rf /tmp/x",
        ] {
            assert!(
                rm_blocked(cmd),
                "{cmd}: リダイレクト前置で rm を取りこぼした"
            );
        }
        // 通常のリダイレクトを誤検出しないこと。
        for cmd in ["echo hi > /tmp/f", "ls -la 2>&1", "cat < /tmp/f"] {
            assert!(!rm_blocked(cmd), "{cmd}: リダイレクトを誤検出した");
        }
    }

    /// fd 複製 (`2>&1`) の `&` をバックグラウンド実行の `&` と取り違えて分割すると、
    /// `2>` と `1 rm -rf /` に割れて `1` をコマンド名と誤認する。
    #[test]
    fn test_fd_duplication_is_not_split_as_background() {
        assert!(rm_blocked("2>&1 rm -rf /tmp/x"));
        // 単独の `&`（バックグラウンド実行）の分割は従来どおり効くこと。
        assert!(rm_blocked("echo ok & rm -rf /tmp/x"));
        assert!(!rm_blocked("sleep 1 &"));
    }

    /// シェルへ here-string / heredoc で流し込んだスクリプトは実際に実行される。
    /// リダイレクトなので引数ノードには現れず、専用に拾う必要がある。
    #[test]
    fn test_heredoc_and_herestring_scripts_are_parsed() {
        assert!(rm_blocked(r#"bash <<< "rm -rf /tmp/x""#));
        assert!(rm_blocked(r#"bash -s <<< "rm -rf /tmp/x""#));
        assert!(rm_blocked("bash <<EOF\nrm -rf /tmp/x\nEOF"));
        assert!(!rm_blocked(r#"bash <<< "echo hi""#));
    }

    /// コマンド置換の内側の空白で語が割れると、値を取るフラグが展開の途中を値として
    /// 食い、後ろの実コマンドがコマンド名の位置からずれる（フォールバック経路）。
    #[test]
    fn test_tokenizer_keeps_command_substitution_as_one_token() {
        let tokens = parse_shell_tokens("env -u $(echo FOO) rm -rf /tmp/x");
        assert_eq!(
            tokens,
            vec!["env", "-u", "$(echo FOO)", "rm", "-rf", "/tmp/x"]
        );
        let tokens = parse_shell_tokens("nice -n $((5)) rm");
        assert_eq!(tokens, vec!["nice", "-n", "$((5))", "rm"]);
        let tokens = parse_shell_tokens("sudo -u `id -un` rm");
        assert_eq!(tokens, vec!["sudo", "-u", "`id -un`", "rm"]);
    }

    // === リダイレクト・制御構文・`--` によるバイパスの回帰テスト ===

    /// コマンド語の後ろに置いたリダイレクトが実コマンドを隠す形。
    ///
    /// tree-sitter-bash の `file_redirect` は演算子以降の語をすべて `destination` に
    /// 取り込むため、`rm` がリダイレクトノードに埋もれて引数からも消えていた。
    /// フォールバック側では `2>/dev/null` 自体がコマンド名と誤認されていた。
    #[test]
    fn test_redirect_after_wrapper_does_not_hide_command() {
        let mut parser = ShellParser::new();
        for command in [
            "env 2>/dev/null rm -f /tmp/x",
            "command 2>/dev/null rm -f /tmp/x",
            "nohup 2>/dev/null rm -f /tmp/x",
            "sudo >/dev/null rm -rf /tmp/x",
            "eval 2>/dev/null \"rm -f /tmp/x\"",
            "xargs 2>/dev/null rm",
            "bash 2>/dev/null -c \"rm -rf /tmp/x\"",
        ] {
            assert!(
                parser.extract_commands(command).contains(&"rm".to_string()),
                "リダイレクトでコマンドを隠せてはいけない: {command}"
            );
        }
    }

    /// `--` はオプション解釈だけを打ち切り、ラッパーが取る非オプションオペランドは
    /// その後ろに残る。即座にコマンド位置を返すと最初のオペランドを誤認する。
    #[test]
    fn test_option_terminator_still_consumes_wrapper_operands() {
        let mut parser = ShellParser::new();
        for command in [
            "env -- FOO=1 rm -rf /tmp/x",
            "timeout -- 5 rm -rf /tmp/x",
            "taskset -- 0x1 rm -rf /tmp/x",
            // leading positional を取るラッパーは従来どおり。
            "su -- root rm -rf /tmp/x",
            "gosu -- root rm -rf /tmp/x",
        ] {
            assert!(
                parser.extract_commands(command).contains(&"rm".to_string()),
                "`--` の後のオペランドをコマンドと誤認してはいけない: {command}"
            );
        }
    }

    /// ブレースグループ・サブシェル・制御構文はコマンド名ではない。
    /// `time` がこれらを引数として飲み込むと、読み飛ばさない限り実コマンドを見失う。
    #[test]
    fn test_control_structures_under_wrapper_are_traversed() {
        let mut parser = ShellParser::new();
        for command in [
            "time { rm -f /tmp/x ;}",
            "time ( rm -f /tmp/x )",
            "time if true; then rm -f /tmp/x; fi",
            "time for i in 1; do rm -f /tmp/x; done",
            "time while :; do rm -f /tmp/x; break; done",
            "time case x in x) rm -f /tmp/x;; esac",
        ] {
            assert!(
                parser.extract_commands(command).contains(&"rm".to_string()),
                "制御構文の内側のコマンドを取りこぼしてはいけない: {command}"
            );
        }
    }

    /// here-string / heredoc の本文はシェルが実行する。ラッパーを挟んでも同じ。
    #[test]
    fn test_heredoc_through_wrapper_is_reparsed() {
        let mut parser = ShellParser::new();
        for command in [
            "env bash <<< \"rm -f /tmp/x\"",
            "nohup bash <<< \"rm -f /tmp/x\"",
            "timeout 5 bash <<< \"rm -f /tmp/x\"",
            // 構文エラーに化けるケース（フォールバック併走で拾う）。
            "bash 2>/dev/null <<< \"rm -f /tmp/x\"",
        ] {
            assert!(
                parser.extract_commands(command).contains(&"rm".to_string()),
                "シェルへ流し込まれた本文を再解析すべき: {command}"
            );
        }
    }

    /// 上記の補完で無関係なコマンドを巻き込まないこと。
    #[test]
    fn test_redirect_and_control_fixes_do_not_overblock() {
        let mut parser = ShellParser::new();
        for command in [
            "ls > /dev/null",
            "cat file 2>&1",
            "grep foo bar 2>/dev/null",
        ] {
            assert!(
                !parser.extract_commands(command).contains(&"rm".to_string()),
                "無関係なコマンドを rm と誤検出してはいけない: {command}"
            );
        }
    }

    /// シェル以外へ流す heredoc の本文は実行されない単なるテキスト。
    ///
    /// AST 経路限定のテスト。フォールバックパーサは改行をコマンド区切りとして
    /// 扱うため本文を別コマンドとして拾うが、これは過剰検出（fail-closed 方向）
    /// であり安全側の既知の挙動。
    #[cfg(feature = "ast-parser")]
    #[test]
    fn test_non_shell_heredoc_body_is_not_detected() {
        let mut parser = ShellParser::new();
        assert!(
            !parser
                .extract_commands("cat <<EOF\nrm -rf /\nEOF")
                .contains(&"rm".to_string()),
            "シェル以外への heredoc 本文を実行コマンドと誤検出してはいけない"
        );
    }
}
