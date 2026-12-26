//! カスタムコマンドフィルターの実装。

use regex::{Regex, RegexBuilder};
use tracing::warn;

use super::{Filter, UNINSPECTABLE_COMMAND_MESSAGE};
use crate::config::CustomFilter;
use crate::domain::invocation::Invocation;
use crate::domain::parser::{analyze_command, command_basename, command_key};
use crate::domain::{Decision, HookInput};

/// 規則とコマンドの照合のしかた。
enum FilterMode {
    /// `command` だけの規則。コマンド名から始まる文字列の先頭と照合する。
    Regex {
        regex: Regex,
        /// 書かれたままのパターンと、それを小文字にしたもの。
        pattern: String,
        lower_pattern: String,
    },
    /// `args` もある規則。`command` はコマンド名の全体と、`args` は続く引数と照合する。
    Args { command: Regex, args: Vec<String> },
}

/// 利用者が定義した規則 1 件。
///
/// 2つのモードをサポート:
/// 1. 正規表現モード: `command` のみ指定時、正規表現パターンとして扱う
/// 2. 引数モード: `command` と `args` 両方指定時、正規表現コマンド + いずれかの引数でマッチ
pub struct CustomCommandFilter {
    mode: FilterMode,
    message: String,
}

impl CustomCommandFilter {
    /// 設定の 1 項目から規則を作る。
    ///
    /// 設定の検証もこれを使う。検証と実行で正規表現の組み立て方が違うと、検証を通った規則が
    /// 実行時に作れず、黙って効かなくなる。
    ///
    /// # エラー
    ///
    /// `command` が有効な正規表現でない場合エラーを返す。
    pub fn from_config(filter: &CustomFilter) -> Result<Self, regex::Error> {
        if filter.args.is_empty() {
            Self::new(&filter.command, filter.message.clone())
        } else {
            Self::with_args(&filter.command, filter.args.clone(), filter.message.clone())
        }
    }

    /// 正規表現モードの規則を作る。
    ///
    /// パターンはコマンド文字列の先頭に自動アンカーされ、
    /// 引数ではなくコマンド名にマッチすることを保証する。
    /// 例: パターン "yarn" は "yarn install" にマッチするが "grep yarn" にはマッチしない。
    ///
    /// # エラー
    ///
    /// パターンが有効な正規表現でない場合エラーを返す。
    pub fn new(pattern: &str, message: String) -> Result<Self, regex::Error> {
        Ok(Self {
            mode: FilterMode::Regex {
                regex: anchored(pattern, "", false)?,
                pattern: pattern.to_string(),
                lower_pattern: pattern.to_ascii_lowercase(),
            },
            message,
        })
    }

    /// 引数モードの規則を作る。
    ///
    /// コマンド名が `command` 正規表現にマッチし、かつ `args` のいずれかが
    /// 最初の引数として存在する場合にマッチする。
    ///
    /// # 例
    ///
    /// ```ignore
    /// let filter = CustomCommandFilter::with_args("npm", vec!["install", "i", "add"], "msg")?;
    /// // マッチする: npm install, npm i, npm add package
    /// // マッチしない: npm run, npm test
    ///
    /// let filter = CustomCommandFilter::with_args("pip3?", vec!["install"], "msg")?;
    /// // マッチする: pip install, pip3 install
    /// ```
    ///
    /// # エラー
    ///
    /// コマンドパターンが有効な正規表現でない場合エラーを返す。
    pub fn with_args(
        command: &str,
        args: Vec<String>,
        message: String,
    ) -> Result<Self, regex::Error> {
        Ok(Self {
            mode: FilterMode::Args {
                command: anchored(command, "$", true)?,
                args,
            },
            message,
        })
    }

    /// 呼び出しが規則に当てはまるか。
    fn matches_forms(&self, forms: &CommandForms) -> bool {
        match &self.mode {
            FilterMode::Regex {
                regex,
                pattern,
                lower_pattern,
            } => {
                // 大文字小文字だけが違う名前は、パターンの綴りに直して照合する。パターン全体を
                // 大文字小文字の区別なしで照合すると、`-F` と `-f` のような引数まで混同する。
                let respelled = lower_pattern
                    .match_indices(&forms.key)
                    .map(|(start, _)| &pattern[start..start + forms.key.len()])
                    .filter(|_| !forms.key.is_empty());
                forms.names().chain(respelled).any(|name| {
                    forms
                        .tails
                        .iter()
                        .any(|tail| regex.is_match(&format!("{name}{tail}")))
                })
            }
            FilterMode::Args { command, args } => {
                forms.names().any(|name| command.is_match(name))
                    // 引数未指定の場合、コマンドの使用すべてにマッチ
                    && (args.is_empty() || args.iter().any(|arg| forms.starts_with_args(arg)))
            }
        }
    }
}

/// 規則のパターンを、先頭（`suffix` が `$` なら末尾も）を固定した正規表現にする。
///
/// 非キャプチャグループで包むのは、正規表現の交替 `|` がトップレベルで最も優先度が低いため。
/// 包まないと `npm install|yarn add` の右辺にアンカーが掛からず、`git commit -m "fix yarn add"`
/// のような無関係なコマンドまで一致する。
fn anchored(pattern: &str, suffix: &str, ignore_case: bool) -> Result<Regex, regex::Error> {
    // 包む前の形も確かめる。`a)|(b` のように、包んだときだけ括弧が対応するものを弾くため。
    Regex::new(pattern)?;
    let build = |separator: &str| {
        RegexBuilder::new(&format!("^(?:{pattern}{separator}){suffix}"))
            .case_insensitive(ignore_case)
            .build()
    };
    // `(?x)` のパターンがコメントで終わると、閉じ括弧までコメントになる。そのときは改行を挟む。
    build("").or_else(|_| build("\n"))
}

/// 呼び出し 1 つを、規則と照合する形にしたもの。
struct CommandForms {
    /// クォートを外したコマンド名。パスを含む規則（`/usr/bin/npm`）とも照合する。
    name: String,
    /// パスと実行ファイルの拡張子を除いたコマンド名。
    basename: String,
    /// さらに小文字にしたコマンド名。
    key: String,
    /// クォートを外した引数。
    args: Vec<String>,
    /// コマンド名の後ろに続く文字列（空白を含む）。
    tails: Vec<String>,
}

impl CommandForms {
    fn new(invocation: &Invocation) -> Option<Self> {
        let (name, args) = invocation.words.split_first()?;
        // 実行時に足される引数は書かれた文字列ではないので、照合しない。
        let args: Vec<_> = args.iter().filter(|word| !word.raw.is_empty()).collect();
        let tail_of = |words: &mut dyn Iterator<Item = &str>| {
            words.fold(String::new(), |tail, word| tail + " " + word)
        };
        // 照合の対象は、シェルが実際に渡すクォートを外した並び。クォートの中身を除いた並びでも
        // 照合するのは、`git commit -m ".*"$` のように引用の外だけを見る規則のため。
        let mut tails = vec![tail_of(&mut args.iter().map(|word| word.text.as_str()))];
        if args.iter().any(|word| word.raw != word.text) {
            let stripped: Vec<String> = args
                .iter()
                .map(|word| strip_quoted_content(&word.raw))
                .collect();
            tails.push(tail_of(&mut stripped.iter().map(String::as_str)));
        }
        Some(Self {
            basename: command_basename(&name.text).to_string(),
            key: command_key(&name.text),
            name: name.text.clone(),
            args: args.iter().map(|word| word.text.clone()).collect(),
            tails,
        })
    }

    /// コマンド名として照合する綴り。
    fn names(&self) -> impl Iterator<Item = &str> {
        let mut names = vec![self.name.as_str(), &self.basename, &self.key];
        names.dedup();
        names.into_iter()
    }

    /// 引数が `wanted` で始まるか。`wanted` は、複数語のサブコマンド（`system prune`）でもよい。
    fn starts_with_args(&self, wanted: &str) -> bool {
        let words: Vec<&str> = wanted.split_whitespace().collect();
        !words.is_empty()
            && (self.args.first().is_some_and(|arg| arg == wanted)
                || self
                    .args
                    .get(..words.len())
                    .is_some_and(|args| args.iter().eq(words.iter())))
    }
}

/// クォートされた中身と、エスケープした文字を除く。
fn strip_quoted_content(s: &str) -> String {
    let mut result = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut chars = s.chars();

    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single_quote => {
                chars.next();
            }
            '\'' if !in_double_quote => in_single_quote = !in_single_quote,
            '"' if !in_single_quote => in_double_quote = !in_double_quote,
            _ if in_single_quote || in_double_quote => {}
            _ => result.push(c),
        }
    }

    result
}

/// 利用者が定義した規則を、設定に書かれた順に調べるフィルター。
///
/// 規則ごとに別のフィルターにすると、同じコマンドを規則の数だけ照合用の形に直すことになる。
pub struct CustomCommandFilters {
    rules: Vec<CustomCommandFilter>,
}

impl CustomCommandFilters {
    /// 設定の規則からフィルターを作る。
    pub fn new(filters: &[CustomFilter]) -> Self {
        let rules = filters
            .iter()
            .filter_map(|filter| match CustomCommandFilter::from_config(filter) {
                Ok(rule) => Some(rule),
                // 設定の検証で弾くので通常は起きない。設定はユーザー由来なので、エラー
                // （パターンを含み得る）もログに残す。
                Err(e) => {
                    warn!(
                        "⚠️ 無効なカスタムフィルターをスキップしました: command={:?}, error={}",
                        filter.command, e
                    );
                    None
                }
            })
            .collect();
        Self { rules }
    }

    /// 拒否する理由を返す。拒否しないなら `None`。
    fn block_message(&self, input: &HookInput) -> Option<&str> {
        // コマンド実行前/承認前イベントのシェルツール（Bash / PowerShell）にのみ適用
        if self.rules.is_empty() || !input.event.gates_command() || !input.is_shell_tool() {
            return None;
        }
        let analysis = analyze_command(input.bash_command()?);
        let commands: Vec<CommandForms> = analysis
            .invocations
            .iter()
            .filter_map(CommandForms::new)
            .collect();
        self.rules
            .iter()
            .find(|rule| commands.iter().any(|command| rule.matches_forms(command)))
            .map(|rule| rule.message.as_str())
            .or_else(|| {
                analysis
                    .pathological
                    .then_some(UNINSPECTABLE_COMMAND_MESSAGE)
            })
    }
}

impl Filter for CustomCommandFilters {
    fn applies_to(&self, input: &HookInput) -> bool {
        self.block_message(input).is_some()
    }

    fn execute(&self, input: &HookInput) -> Decision {
        match self.block_message(input) {
            Some(message) => Decision::Block {
                message: message.to_string(),
            },
            None => Decision::allow(),
        }
    }

    fn priority(&self) -> u32 {
        super::priority::CUSTOM // 中優先度
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{HookEvent, ToolInput};

    impl CustomCommandFilter {
        /// この規則だけで、コマンド文字列を判定する。
        fn matches(&self, command: &str) -> bool {
            analyze_command(command)
                .invocations
                .iter()
                .filter_map(CommandForms::new)
                .any(|forms| self.matches_forms(&forms))
        }
    }

    /// 規則 1 件だけのフィルター。
    fn single(rule: CustomCommandFilter) -> CustomCommandFilters {
        CustomCommandFilters { rules: vec![rule] }
    }

    #[test]
    fn test_pip_policy_keeps_uv_subcommand_allowed() {
        let filters = [
            CustomCommandFilter::new("pip install", "use uv".into()).unwrap(),
            CustomCommandFilter::with_args("pip", vec!["install".into()], "use uv".into()).unwrap(),
        ];
        for filter in filters {
            for command in [
                "uv pip install pyyaml",
                "uv venv --python 3.12 /tmp/tool-check-venv; uv pip install --python /tmp/tool-check-venv/bin/python ansible-core pyyaml",
                "uv venv /tmp/test-venv && uv pip install pyyaml",
                "echo 'pip install pyyaml'",
            ] {
                assert!(!filter.matches(command), "{command}");
            }
            for command in [
                "pip install pyyaml",
                "uv venv /tmp/test-venv; pip install pyyaml",
            ] {
                assert!(filter.matches(command), "{command}");
            }
        }

        // 明示的な uv 用の拒否設定は、そのまま尊重する。
        let explicit = CustomCommandFilter::new("uv pip install", "blocked".into()).unwrap();
        assert!(explicit.matches("uv pip install pyyaml"));
    }

    #[test]
    fn test_maintenance_regex_explicit_anchor_alternation() {
        let filter = CustomCommandFilter::new("^npm install|yarn add", "blocked".into()).unwrap();
        assert!(filter.matches("yarn add package"));
        assert!(filter.matches("npm install package"));
        assert!(!filter.matches("echo yarn add"));
        assert!(!filter.matches("git commit -m 'fix yarn add'"));
    }

    #[test]
    fn test_maintenance_args_command_alternation() {
        let filter =
            CustomCommandFilter::with_args("pip|pip3", vec!["install".into()], "blocked".into())
                .unwrap();
        for input in ["pip install black", "pip3 install black"] {
            assert!(filter.matches(input), "{input}");
        }
        for input in [
            "pipx install black",
            "pip-audit install",
            "otherpip3 install black",
        ] {
            assert!(!filter.matches(input), "{input}");
        }
    }

    #[test]
    fn test_maintenance_args_subcommand_sequence() {
        let filter = CustomCommandFilter::with_args(
            "docker",
            vec!["rm".into(), "system prune".into()],
            "blocked".into(),
        )
        .unwrap();
        for input in [
            "docker system prune -af",
            "docker 'system' 'prune' -af",
            "sudo docker system prune",
            "docker rm container",
        ] {
            assert!(filter.matches(input), "{input}");
        }
        for input in [
            "docker system df",
            "docker system",
            "docker system prune-extra",
            "echo docker system prune",
        ] {
            assert!(!filter.matches(input), "{input}");
        }
        let blank =
            CustomCommandFilter::with_args("docker", vec!["  ".into()], "blocked".into()).unwrap();
        assert!(!blank.matches("docker system prune"));
    }

    #[test]
    fn test_maintenance_custom_filter_line_continuation() {
        let filter = CustomCommandFilter::new("npm install", "blocked".into()).unwrap();
        assert!(filter.matches("n\\\npm install package"));
        assert!(!filter.matches("echo 'n\\\npm install package'"));
    }

    // 正規表現モードのテスト
    #[test]
    fn test_custom_filter_regex() {
        let filter = CustomCommandFilter::new("python", "Use uv instead".to_string()).unwrap();
        assert!(filter.matches("python script.py"));
        assert!(filter.matches("python"));
        assert!(!filter.matches("ls"));
    }

    #[test]
    fn test_custom_filter_regex_with_semicolon() {
        let filter = CustomCommandFilter::new("yarn", "Use pnpm instead".to_string()).unwrap();

        // セミコロン後の yarn も検出する
        assert!(filter.matches("echo \"install\"; yarn install"));

        // クォート内の yarn はコマンドではないため検出しない
        assert!(!filter.matches("echo \"not yarn install\"; pnpm install"));

        // 直接のyarnコマンド
        assert!(filter.matches("yarn install"));
        assert!(filter.matches("yarn add react"));

        // pnpm は許可する
        assert!(!filter.matches("pnpm install"));
    }

    #[test]
    fn test_custom_filter_regex_with_chained_commands() {
        let filter = CustomCommandFilter::new("python", "Use uv instead".to_string()).unwrap();

        // 連結コマンド内の python も検出する
        assert!(filter.matches("cd /app && python script.py"));
        assert!(filter.matches("echo done; python main.py"));
        assert!(filter.matches("ls | python filter.py"));

        // クォート内の python は検出しない
        assert!(!filter.matches("echo \"python is great\""));
    }

    // 引数モードのテスト
    #[test]
    fn test_custom_filter_args_basic() {
        let filter = CustomCommandFilter::with_args(
            "npm",
            vec!["install".to_string(), "i".to_string(), "add".to_string()],
            "Use pnpm instead".to_string(),
        )
        .unwrap();

        // マッチするべき
        assert!(filter.matches("npm install"));
        assert!(filter.matches("npm i"));
        assert!(filter.matches("npm add react"));
        assert!(filter.matches("npm install lodash"));

        // 異なるサブコマンドにはマッチしない
        assert!(!filter.matches("npm run build"));
        assert!(!filter.matches("npm test"));
        assert!(!filter.matches("npm --version"));

        // 異なるコマンドにはマッチしない
        assert!(!filter.matches("pnpm install"));
        assert!(!filter.matches("yarn add"));
    }

    #[test]
    fn test_custom_filter_args_in_chained_commands() {
        let filter = CustomCommandFilter::with_args(
            "npm",
            vec!["install".to_string(), "i".to_string()],
            "Use pnpm instead".to_string(),
        )
        .unwrap();

        // チェーンされたコマンド内でマッチするべき
        assert!(filter.matches("echo done; npm install"));
        assert!(filter.matches("cd /app && npm i lodash"));

        // クォート内ではマッチしないべき
        assert!(!filter.matches("echo \"npm install\""));

        // チェーン内で異なるサブコマンドにはマッチしないべき
        assert!(!filter.matches("npm run build && echo done"));
    }

    #[test]
    fn test_custom_filter_args_empty_args() {
        // 空の引数はコマンドのすべての使用にマッチする
        let filter =
            CustomCommandFilter::with_args("yarn", vec![], "Use pnpm instead".to_string()).unwrap();

        // すべてのyarnコマンドにマッチするべき
        assert!(filter.matches("yarn"));
        assert!(filter.matches("yarn install"));
        assert!(filter.matches("yarn add react"));
        assert!(filter.matches("yarn run build"));

        // 他のコマンドにはマッチしないべき
        assert!(!filter.matches("npm install"));
    }

    #[test]
    fn test_custom_filter_args_with_flags() {
        let filter = CustomCommandFilter::with_args(
            "hoge",
            vec!["--fuga".to_string(), "-f".to_string()],
            "Block!!!".to_string(),
        )
        .unwrap();

        // マッチするべき
        assert!(filter.matches("hoge --fuga"));
        assert!(filter.matches("hoge -f value"));

        // マッチしないべき
        assert!(!filter.matches("hoge --other"));
        assert!(!filter.matches("hoge run"));
    }

    #[test]
    fn test_custom_filter_args_with_regex_command() {
        // コマンドフィールドの正規表現パターンを引数モードでテスト
        let filter = CustomCommandFilter::with_args(
            "pip3?",
            vec!["install".to_string(), "uninstall".to_string()],
            "Use uv pip instead".to_string(),
        )
        .unwrap();

        // pip と pip3 の両方にマッチする
        assert!(filter.matches("pip install requests"));
        assert!(filter.matches("pip3 install requests"));
        assert!(filter.matches("pip uninstall requests"));
        assert!(filter.matches("pip3 uninstall requests"));

        // 他のサブコマンドにはマッチしないべき
        assert!(!filter.matches("pip list"));
        assert!(!filter.matches("pip3 --version"));

        // 他のコマンドにはマッチしないべき
        assert!(!filter.matches("python install"));
    }

    // === コマンド名の正規化（絶対パス経由の回避防止）のテスト ===

    #[test]
    fn test_custom_filter_args_mode_matches_absolute_path() {
        // 組み込みフィルターは command_key で /bin/rm を捕まえるのに、カスタムフィルターだけ
        // 生の文字列で照合していたため、絶対パスを付けるだけで回避できていた。
        let filter = CustomCommandFilter::with_args(
            "npm",
            vec!["install".to_string(), "i".to_string()],
            "Use pnpm instead".to_string(),
        )
        .unwrap();

        assert!(filter.matches("npm install x"));
        assert!(filter.matches("/usr/bin/npm install x"));
        assert!(filter.matches("/usr/local/bin/npm i x"));
        assert!(filter.matches("./npm install x"));
        // 実行拡張子と大文字も command_key が畳む
        assert!(filter.matches("npm.cmd install x"));
        assert!(filter.matches("NPM install x"));

        // 引数が対象外なら従来どおりマッチしない（過剰ブロックしない）
        assert!(!filter.matches("/usr/bin/npm run build"));
    }

    #[test]
    fn test_custom_filter_regex_mode_matches_absolute_path() {
        let filter = CustomCommandFilter::new("yarn", "Use pnpm instead".to_string()).unwrap();

        assert!(filter.matches("yarn add react"));
        assert!(filter.matches("/usr/local/bin/yarn add react"));
        assert!(filter.matches("cd /app && /opt/homebrew/bin/yarn install"));

        // コマンド名の位置以外に現れる場合は従来どおりマッチしない
        assert!(!filter.matches("echo /usr/local/bin/yarn"));
        assert!(!filter.matches("which yarn"));
    }

    #[test]
    fn test_custom_filter_keeps_matching_path_qualified_patterns() {
        // 利用者がパス込みのパターンを書いている場合に取りこぼさないよう、
        // 元の文字列でも照合し続ける（正規化側だけに寄せると緩和方向の変更になる）。
        let regex_filter =
            CustomCommandFilter::new("/usr/bin/npm", "path pattern".to_string()).unwrap();
        assert!(regex_filter.matches("/usr/bin/npm install x"));

        let args_filter = CustomCommandFilter::with_args(
            "/usr/bin/npm",
            vec!["install".to_string()],
            "path pattern".to_string(),
        )
        .unwrap();
        assert!(args_filter.matches("/usr/bin/npm install x"));
    }

    // === エッジケースのテスト ===

    #[test]
    fn test_custom_filter_invalid_regex_returns_error() {
        // 無効な正規表現パターンはエラーを返すべき
        assert!(CustomCommandFilter::new("[", "msg".to_string()).is_err());
        assert!(CustomCommandFilter::new("(unclosed", "msg".to_string()).is_err());
    }

    #[test]
    fn test_custom_filter_args_ignores_flags_before_arg() {
        // 引数モードは最初の引数を照合し、前置フラグは対象外とする
        let filter = CustomCommandFilter::with_args(
            "npm",
            vec!["install".to_string()],
            "Use pnpm instead".to_string(),
        )
        .unwrap();

        // installが最初の非フラグ引数の場合にマッチするべき
        assert!(filter.matches("npm install"));
        assert!(filter.matches("npm install lodash"));

        // installが最初の引数でない場合はマッチしないべき
        // --silent は対象引数ではないため、最初の引数が install でないことを確認する
        assert!(!filter.matches("npm --silent install"));
    }

    #[test]
    fn test_custom_filter_with_sudo_wrapper() {
        // CustomFilter は extract_command_strings を使う。実行委譲ラッパー（sudo/env/...）の
        // 内側コマンド文字列も展開されるため、ビルトイン rm/kill フィルタと同様に
        // ラッパー越しのコマンドにもマッチする（`sudo npm install` 等の素通りを防ぐ）。
        let filter = CustomCommandFilter::new("npm", "Use pnpm instead".to_string()).unwrap();

        // 直接のnpmコマンドはマッチする
        assert!(filter.matches("npm install"));

        // env の VAR=value 接頭辞があっても npm をコマンドとして扱う
        // extract_command_stringsがenv接頭辞を処理するため動作する
        assert!(filter.matches("NODE_ENV=prod npm install"));

        // sudo ラッパー越しでもマッチする（内側コマンドを展開するため）。
        assert!(filter.matches("sudo npm install"));

        // ただしパターンはコマンド名先頭にアンカーされるため、npm が引数の位置にある
        // 場合（別コマンドの実行）は誤検知しない。
        assert!(!filter.matches("sudo apt install npm"));
    }

    #[test]
    fn test_custom_filter_with_bash_c_subshell() {
        let filter = CustomCommandFilter::new("npm", "Use pnpm instead".to_string()).unwrap();

        // bash -c内のnpmにマッチするべき
        assert!(filter.matches("bash -c 'npm install'"));
        assert!(filter.matches("sh -c \"npm install\""));
    }

    // === strip_quoted_content のエッジケース ===

    #[test]
    fn test_strip_quoted_content_nested_quotes() {
        // ダブルクォート内のシングルクォート: 内部コンテンツが除去される
        let result = strip_quoted_content(r#"echo "it's fine""#);
        assert_eq!(result, "echo ");
    }

    #[test]
    fn test_strip_quoted_content_escaped_chars() {
        // \" は実際の引用符ではなくエスケープ表現なので、hello は残る
        let result = strip_quoted_content(r#"echo \"hello\""#);
        assert_eq!(result, "echo hello");
    }

    #[test]
    fn test_strip_quoted_content_empty_quotes() {
        let result = strip_quoted_content("echo '' \"\"");
        assert_eq!(result, "echo  ");
    }

    #[test]
    fn test_strip_quoted_content_no_quotes() {
        let result = strip_quoted_content("ls -la /tmp");
        assert_eq!(result, "ls -la /tmp");
    }

    #[test]
    fn test_strip_quoted_content_backslash_at_end() {
        // 文字列末尾のバックスラッシュにはエスケープ対象がない
        let result = strip_quoted_content("echo \\");
        assert_eq!(result, "echo ");
    }

    // === strip_quoted_content 個別テストケース ===

    #[test]
    fn test_strip_quoted_content_double_quotes() {
        // ダブルクォート内の内容が除去される
        let result = strip_quoted_content(r#"echo "hello world""#);
        assert_eq!(result, "echo ");
    }

    #[test]
    fn test_strip_quoted_content_single_quotes() {
        // シングルクォート内の内容が除去される
        let result = strip_quoted_content("echo 'hello world'");
        assert_eq!(result, "echo ");
    }

    #[test]
    fn test_strip_quoted_content_mixed_quotes() {
        // ダブルクォートとシングルクォートが混在する場合、両方の内容が除去される
        let result = strip_quoted_content(r#"echo "hello" 'world'"#);
        assert_eq!(result, "echo  ");
    }

    #[test]
    fn test_strip_quoted_content_escaped_quote() {
        // エスケープされたダブルクォートはクォート開始とみなされない
        let result = strip_quoted_content(r#"echo \"hello"#);
        assert_eq!(result, "echo hello");
    }

    #[test]
    fn test_strip_quoted_content_unmatched_single_quote() {
        // 閉じられていないシングルクォート以降の内容はすべて消費される
        let result = strip_quoted_content("echo 'hello");
        assert_eq!(result, "echo ");
    }

    #[test]
    fn test_strip_quoted_content_unmatched_double_quote() {
        // 閉じられていないダブルクォート以降の内容はすべて消費される
        let result = strip_quoted_content(r#"echo "hello"#);
        assert_eq!(result, "echo ");
    }

    #[test]
    fn test_strip_quoted_content_empty_quotes_both() {
        // 空のダブルクォートとシングルクォートが除去される
        let result = strip_quoted_content("echo \"\" ''");
        assert_eq!(result, "echo  ");
    }

    #[test]
    fn test_strip_quoted_content_nested_single_in_double() {
        // ダブルクォート内のシングルクォートはクォート開始とみなされない
        let result = strip_quoted_content(r#"echo "it's ok""#);
        assert_eq!(result, "echo ");
    }

    #[test]
    fn test_strip_quoted_content_no_quotes_passthrough() {
        // クォートが存在しない場合、入力がそのまま返される
        let result = strip_quoted_content("echo hello");
        assert_eq!(result, "echo hello");
    }

    #[test]
    fn test_strip_quoted_content_backslash_at_end_of_string() {
        // 文字列末尾のバックスラッシュはエスケープ対象なしでスキップされる
        let result = strip_quoted_content("echo \\");
        assert_eq!(result, "echo ");
    }

    // === 優先度と Filter トレイトのテスト ===

    #[test]
    fn test_custom_filter_priority() {
        assert_eq!(CustomCommandFilters::new(&[]).priority(), 50);
    }

    #[test]
    fn test_custom_filter_does_not_apply_to_non_bash_tool() {
        let filter = single(CustomCommandFilter::new("npm", "msg".to_string()).unwrap());
        let input = HookInput {
            event: HookEvent::BeforeCommand,
            tool_name: "Write".to_string(),
            tool_input: ToolInput::File(crate::domain::FileOperationInput {
                file_path: "/tmp/npm.txt".to_string(),
                content: None,
            }),
            session_id: None,
        };
        assert!(!filter.applies_to(&input));
    }

    #[test]
    fn test_custom_filter_does_not_apply_to_after_file_edit() {
        let filter = single(CustomCommandFilter::new("npm", "msg".to_string()).unwrap());
        let input = HookInput {
            event: HookEvent::AfterFileEdit,
            tool_name: "Bash".to_string(),
            tool_input: ToolInput::Bash(crate::domain::BashInput {
                command: "npm install".to_string(),
                timeout: None,
                cwd: None,
            }),
            session_id: None,
        };
        assert!(!filter.applies_to(&input));
    }

    #[test]
    fn test_custom_filter_execute_returns_block_with_message() {
        let filter =
            single(CustomCommandFilter::new("npm", "Use pnpm instead".to_string()).unwrap());
        let input = HookInput {
            event: HookEvent::BeforeCommand,
            tool_name: "Bash".to_string(),
            tool_input: ToolInput::Bash(crate::domain::BashInput {
                command: "npm install".to_string(),
                timeout: None,
                cwd: None,
            }),
            session_id: None,
        };
        match filter.execute(&input) {
            Decision::Block { message } => {
                assert_eq!(message, "Use pnpm instead");
            }
            _ => panic!("Expected Block"),
        }
    }

    // === クォート／エスケープによる回避 ===

    #[test]
    fn test_args_mode_is_not_bypassed_by_quoting() {
        // シェルは `npm "install" lodash` を argv `npm install lodash` として実行する。
        // クォートの中身ごと落とす正規化だけで判定すると `npm  lodash` に潰れ、
        // 引用符を 1 組足すだけでフィルターを回避できていた。
        let filter = CustomCommandFilter::with_args(
            "npm",
            vec!["install".to_string(), "i".to_string(), "add".to_string()],
            "Use pnpm instead".to_string(),
        )
        .unwrap();

        for command in [
            "npm install lodash",
            r#"npm "install" lodash"#,
            "npm 'install' lodash",
            r"npm in\stall lodash",
            r#"npm "i" lodash"#,
        ] {
            assert!(
                filter.matches(command),
                "クォートで回避できてはいけない: {command}"
            );
        }
    }

    #[test]
    fn test_regex_mode_is_not_bypassed_by_quoting() {
        let filter =
            CustomCommandFilter::new("yarn add", "Use pnpm add instead".to_string()).unwrap();

        for command in [r#"yarn "add" left-pad"#, "yarn 'add' left-pad"] {
            assert!(
                filter.matches(command),
                "クォートで回避できてはいけない: {command}"
            );
        }
    }

    #[test]
    fn test_quote_removal_does_not_introduce_false_positives() {
        // quote removal 後の文字列でも照合するようにしたが、パターンはコマンド名の
        // 先頭にアンカーされるため、引用内の語が引数位置にあるだけでは一致しない。
        let filter = CustomCommandFilter::new("npm", "Use pnpm instead".to_string()).unwrap();
        for command in [
            r#"echo "npm install""#,
            r#"git commit -m "bump npm deps""#,
            "which npm",
        ] {
            assert!(
                !filter.matches(command),
                "引数位置の語を誤検知してはいけない: {command}"
            );
        }
    }

    // === 交替 `|` とアンカーの優先度 ===

    #[test]
    fn test_alternation_stays_anchored_to_command_name() {
        // `^npm install|yarn add` は `(^npm install)|(yarn add)` と解釈されるため、
        // 非キャプチャグループで包まないと右辺のアンカーが失われ、
        // コミットメッセージ中の語まで一致して誤ブロックになる。
        let filter =
            CustomCommandFilter::new("npm install|yarn add", "Use pnpm".to_string()).unwrap();

        for command in ["npm install lodash", "yarn add left-pad"] {
            assert!(
                filter.matches(command),
                "コマンド名先頭の一致は従来どおり: {command}"
            );
        }
        for command in [
            "echo please yarn add something",
            r#"git commit -m "fix yarn add""#,
        ] {
            assert!(
                !filter.matches(command),
                "交替の右辺もコマンド名にアンカーされるべき: {command}"
            );
        }
    }

    #[test]
    fn test_args_mode_alternation_stays_anchored() {
        // `with_args` の `^{}$` も同じ理由で包む必要がある（`^npm|yarn$`）。
        let filter = CustomCommandFilter::with_args(
            "npm|yarn",
            vec!["install".to_string()],
            "Use pnpm".to_string(),
        )
        .unwrap();

        assert!(
            filter.matches("npm install x"),
            "左辺は完全一致でマッチする"
        );
        assert!(filter.matches("yarn install"), "右辺も完全一致でマッチする");
        assert!(
            !filter.matches("yarnpkg install"),
            "右辺の末尾アンカーが失われてはいけない"
        );
    }
}
