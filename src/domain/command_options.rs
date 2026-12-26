//! 後続の語をコマンドとして実行するプログラムのオプションを、getopt と同じ規則で読む。
//!
//! `sudo -u root rm` や `xargs -0n 1 rm` から `rm` を見つけるには、手前のオプションが次の語を
//! 値に取るかどうかを知る必要がある。取り違えると、実コマンドを値として読み飛ばすか、値を
//! 実コマンドとみなすかのどちらかになり、いずれも危険コマンドの見落とし（フェイルオープン）になる。
//!
//! 束ね書き（`-0n 1`）、付けて書いた値（`-n1` / `--user=root`）、長いオプションの省略形
//! （`--kill` = `--kill-after`）の扱いを使う側ごとに書くと、どれかが漏れる。仕様の表と
//! 読み取りをここに集め、使う側は結果だけを見る。

/// 1 つのプログラムのオプション仕様（[`OPTION_SPECS`] の要素）。
struct OptionSpec {
    /// 対象の正規化済みコマンドキー（`command_key` の出力）。
    keys: &'static [&'static str],
    /// 値を取る短縮フラグ。付けて書かなければ（`-n 1`）、次の語が値になる。
    short: &'static str,
    /// 値を取る長いオプション。`=` で付けなければ（`--user root`）、次の語が値になる。
    ///
    /// `--` で始まる名前は、getopt_long が受け付ける省略形にも一致させる。
    long: &'static [&'static str],
    /// 値を付けて書いたときだけ取る短縮フラグ（`xargs -i{}`）。次の語は値ではない。
    short_attached: &'static str,
    /// 値を取らないが、綴りが `short` の束や `long` の省略形と紛れるフラグ。
    flags: &'static [&'static str],
}

/// 値を取るオプションを持たない仕様。表の要素が省いた項目もこれで埋める。
const NO_OPTIONS: OptionSpec = OptionSpec {
    keys: &[],
    short: "",
    long: &[],
    short_attached: "",
    flags: &[],
};

/// プログラムごとの、値を取るオプションの表。
///
/// 各ツールの getopt の定義と macOS の man に合わせる。値を取るフラグの漏れも、値の省略が可能な
/// フラグ（`env --ignore-signal[=SIG]`）の混入も検査漏れになるので、推測で足さない。
/// ここに無いプログラム（setsid / nohup / command / gosu / busybox など）は、値を取るフラグを
/// 持たない扱いになる。
const OPTION_SPECS: &[OptionSpec] = &[
    OptionSpec {
        keys: &["sudo"],
        short: "CDRTUacghprtu",
        long: &[
            "--auth-type",
            "--chdir",
            "--chroot",
            "--close-from",
            "--command-timeout",
            "--group",
            "--host",
            "--login-class",
            "--other-user",
            "--prompt",
            "--role",
            "--type",
            "--user",
        ],
        // `-i` の長い名前。`--login-class` の省略形ではない。
        flags: &["--login"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["env"],
        // `-P` は macOS / FreeBSD の実行パスの指定。
        short: "CPSau",
        long: &[
            "--argv0",
            "--chdir",
            "--env0-from",
            "--quoting-style",
            "--split-string",
            "--unset",
        ],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["timeout"],
        short: "ks",
        long: &["--kill-after", "--signal"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["nice"],
        short: "n",
        long: &["--adjustment"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["ionice"],
        short: "cn",
        long: &["--class", "--classdata"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["doas"],
        short: "Cau",
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["pkexec"],
        short: "u",
        long: &["--user"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["exec"],
        short: "a",
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["stdbuf"],
        short: "eio",
        long: &["--error", "--input", "--output"],
        ..NO_OPTIONS
    },
    // `-c` / `-p` 自体は値を取らないが、直後に CPU の一覧か PID が必ず来るので、値として読む。
    OptionSpec {
        keys: &["taskset"],
        short: "cp",
        long: &["--cpu-list", "--pid"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["watch"],
        short: "nqs",
        long: &["--equexit", "--interval", "--shotsdir"],
        short_attached: "d",
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["nsenter"],
        short: "GNSt",
        long: &["--net-socket", "--setgid", "--setuid", "--target"],
        short_attached: "CTUWimnpruw",
        flags: &["--net"],
    },
    OptionSpec {
        keys: &["unshare"],
        short: "GRSlw",
        long: &[
            "--boottime",
            "--load-interp",
            "--map-group",
            "--map-groups",
            "--map-user",
            "--map-users",
            "--monotonic",
            "--owner",
            "--propagation",
            "--root",
            "--setgid",
            "--setgroups",
            "--setuid",
            "--wd",
            "--whitelist-env",
        ],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["runuser"],
        short: "Gcgsuw",
        long: &[
            "--command",
            "--group",
            "--session-command",
            "--shell",
            "--supp-group",
            "--user",
            "--whitelist-environment",
        ],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["su"],
        short: "Gcgsw",
        long: &[
            "--command",
            "--group",
            "--session-command",
            "--shell",
            "--supp-group",
            "--whitelist-environment",
        ],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["chroot"],
        // 短縮フラグは macOS / FreeBSD、長いオプションは GNU の仕様。
        short: "Ggu",
        long: &["--groups", "--userspec"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["setpriv"],
        long: &[
            "--ambient-caps",
            "--apparmor-profile",
            "--bounding-set",
            "--egid",
            "--euid",
            "--groups",
            "--inh-caps",
            "--landlock-access",
            "--landlock-rule",
            "--pdeathsig",
            "--ptracer",
            "--regid",
            "--reuid",
            "--rgid",
            "--ruid",
            "--seccomp-filter",
            "--securebits",
            "--selinux-label",
        ],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["flock"],
        short: "Ecw",
        long: &[
            "--command",
            "--conflict-exit-code",
            "--fd",
            "--length",
            "--start",
            "--timeout",
            "--wait",
        ],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["time"],
        short: "fo",
        long: &["--format", "--output-file"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["strace"],
        short: "EIOPSUXabeopsu",
        long: &[
            "--abbrev",
            "--argv0",
            "--attach",
            "--color",
            "--columns",
            "--const-print-style",
            "--decode-pids",
            "--detach-on",
            "--env",
            "--fault",
            "--inject",
            "--interruptible",
            "--kvm",
            "--output",
            "--raw",
            "--read",
            "--signals",
            "--stack-trace-frame-limit",
            "--status",
            "--string-limit",
            "--summary-columns",
            "--summary-sort-by",
            "--summary-syscall-overhead",
            "--syscall-limit",
            "--trace",
            "--trace-fds",
            "--trace-path",
            "--user",
            "--verbose",
            "--write",
        ],
        flags: &["--stack-trace", "--summary"],
        ..NO_OPTIONS
    },
    // strace と綴りが同じでも意味が違うフラグがある（`-S` / `-b` は値を取らない）ので、分けて持つ。
    OptionSpec {
        keys: &["ltrace"],
        short: "ADFXadelnopsuwx",
        long: &[
            "--align",
            "--config",
            "--debug",
            "--indent",
            "--library",
            "--max-depth",
            "--output",
            "--where",
        ],
        ..NO_OPTIONS
    },
    // macOS の `arch(1)`。ダッシュ 1 つの `-arch <name>` だけが値を取り、`-arm64e` のような
    // アーキテクチャ名は値を取らない。末尾の `e` を環境変数の `-e` と取り違えないようにする。
    OptionSpec {
        keys: &["arch"],
        short: "de",
        long: &["-arch"],
        flags: &["-arm64e"],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["systemd-run"],
        short: "CEHMpu",
        long: &[
            "--background",
            "--capsule",
            "--description",
            "--expand-environment",
            "--gid",
            "--host",
            "--job-mode",
            "--json",
            "--machine",
            "--nice",
            "--on-active",
            "--on-boot",
            "--on-calendar",
            "--on-startup",
            "--on-unit-active",
            "--on-unit-inactive",
            "--path-property",
            "--property",
            "--service-type",
            "--setenv",
            "--slice",
            "--socket-property",
            "--timer-property",
            "--uid",
            "--unit",
            "--working-directory",
        ],
        ..NO_OPTIONS
    },
    // systemd-run と同じ実行ファイルだが、オプションは sudo に寄せた別の体系になっている。
    OptionSpec {
        keys: &["run0"],
        short: "Dgu",
        long: &[
            "--area",
            "--background",
            "--chdir",
            "--description",
            "--group",
            "--lightweight",
            "--machine",
            "--nice",
            "--property",
            "--setenv",
            "--shell-prompt-prefix",
            "--slice",
            "--unit",
            "--user",
        ],
        ..NO_OPTIONS
    },
    // macOS の `caffeinate [-disu] [-t timeout] [-w pid] [utility …]`
    OptionSpec {
        keys: &["caffeinate"],
        short: "tw",
        ..NO_OPTIONS
    },
    // macOS / BSD は `script [-aeFkqr] [-t time] [file [command …]]` で、`-t` が値を取り、`-F` は
    // 取らない。util-linux の `-t` は値の省略が可能だが、`script -t file cmd` という書き方が
    // 成立しないので、macOS に合わせても取りこぼさない。
    OptionSpec {
        keys: &["script"],
        short: "BEIOTcmot",
        long: &[
            "--command",
            "--echo",
            "--log-in",
            "--log-io",
            "--log-out",
            "--log-timing",
            "--logging-format",
            "--output-limit",
        ],
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["xargs"],
        // `-J` / `-R` / `-S` は macOS / FreeBSD、`-a` / `-d` は GNU の仕様。
        short: "EIJLPRSadns",
        long: &[
            "--arg-file",
            "--delimiter",
            "--max-args",
            "--max-chars",
            "--max-procs",
            "--process-slot-var",
        ],
        short_attached: "eil",
        ..NO_OPTIONS
    },
    OptionSpec {
        keys: &["fish"],
        short: "CDcdfop",
        long: &[
            "--command",
            "--debug",
            "--debug-output",
            "--debug-stack-frames",
            "--features",
            "--init-command",
            "--profile",
            "--profile-startup",
        ],
        ..NO_OPTIONS
    },
];

impl OptionSpec {
    /// 正規化済みのコマンドキーに対応する仕様を返す。
    fn find(key: &str) -> &'static Self {
        OPTION_SPECS
            .iter()
            .find(|spec| spec.keys.contains(&key))
            .unwrap_or(&NO_OPTIONS)
    }

    /// 長いオプション `flag`（`=` を含まない）が、次の語を値に取るか。
    fn long_takes_next(&self, flag: &str) -> bool {
        !self.flags.contains(&flag)
            && self
                .long
                .iter()
                .any(|long| *long == flag || flag.starts_with("--") && long.starts_with(flag))
    }
}

/// `flag` が次の語を値に取るかを返す（`-u root` / `--user root`）。
///
/// 値を付けて書いた形（`-uroot` / `-nuroot` / `--user=root`）は、次の語を取らない。
pub(super) fn takes_next_value(key: &str, flag: &str) -> bool {
    if !flag.starts_with('-') || matches!(flag, "-" | "--") {
        return false;
    }
    let spec = OptionSpec::find(key);
    if flag.starts_with("--") || spec.long.contains(&flag) {
        return spec.long_takes_next(flag);
    }
    if spec.flags.contains(&flag) {
        return false;
    }
    // 束は、値を取る最初のフラグまで読む。その後ろに残りがあれば、残りが値になる。
    for (index, short) in flag.char_indices().skip(1) {
        if spec.short.contains(short) {
            return index + short.len_utf8() == flag.len();
        }
        if spec.short_attached.contains(short) {
            return false;
        }
    }
    false
}

/// 読み取ったオプションの名前。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OptionName<'a> {
    Short(char),
    /// `--` を除いた、書かれたままの名前。省略形のこともある。
    Long(&'a str),
}

impl OptionName<'_> {
    /// 長いオプション `long`（`--` を除いた名前）か、その省略形か。
    pub(super) fn is_long(&self, long: &str) -> bool {
        matches!(self, Self::Long(name) if !name.is_empty() && long.starts_with(name))
    }
}

/// オプションを先頭から 1 つずつ、`(名前, 値)` で読む。
///
/// 束ねた短縮フラグはばらして返す。最初の非オプション語の手前か、`--` の直後で止まる。
/// 単独の `-`（`env -` / `su -`）は、値の無いフラグとして返す。
pub(super) struct OptionReader<'a> {
    spec: &'static OptionSpec,
    args: &'a [String],
    position: usize,
    /// 読みかけの束の残り（`-0n` の `0` を読んだ後なら `n`）。
    cluster: &'a str,
}

impl<'a> OptionReader<'a> {
    pub(super) fn new(key: &str, args: &'a [String]) -> Self {
        Self {
            spec: OptionSpec::find(key),
            args,
            position: 0,
            cluster: "",
        }
    }

    /// 次に読む語の位置。オプションを読み終えた後は、最初の非オプション語を指す。
    pub(super) fn index(&self) -> usize {
        self.position
    }

    /// 非オプション語を読み飛ばす。続けて反復すると、その後ろのオプションを読める。
    pub(super) fn skip_words(&mut self, count: usize) {
        self.position += count;
    }

    fn take_word(&mut self) -> Option<&'a str> {
        let word = self.args.get(self.position)?;
        self.position += 1;
        Some(word)
    }
}

impl<'a> Iterator for OptionReader<'a> {
    type Item = (OptionName<'a>, Option<&'a str>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.cluster.is_empty() {
            let word = self.args.get(self.position)?.as_str();
            if !word.starts_with('-') {
                return None;
            }
            self.position += 1;
            if word == "--" {
                return None;
            }
            if word == "-" {
                return Some((OptionName::Short('-'), None));
            }
            if let Some(long) = word.strip_prefix("--") {
                if let Some((name, value)) = long.split_once('=') {
                    return Some((OptionName::Long(name), Some(value)));
                }
                let takes_next = self.spec.long_takes_next(word);
                let value = takes_next.then(|| self.take_word()).flatten();
                return Some((OptionName::Long(long), value));
            }
            self.cluster = &word[1..];
        }

        let short = self.cluster.chars().next()?;
        let rest = &self.cluster[short.len_utf8()..];
        let attached = (!rest.is_empty()).then_some(rest);
        let value = if self.spec.short.contains(short) {
            self.cluster = "";
            attached.or_else(|| self.take_word())
        } else if self.spec.short_attached.contains(short) {
            self.cluster = "";
            attached
        } else {
            self.cluster = rest;
            None
        };
        Some((OptionName::Short(short), value))
    }
}

/// 語の並びを、シェルが同じ並びへ戻せる 1 つの文字列にする。
///
/// 空白で連結するだけだと、引用で守られていた空白や `;` が区切りに変わる。
/// `time git commit -m "fix; git push"` の `git push` をコマンドと取り違えたり、
/// `"/opt/my tools/yarn"` のコマンド名を見失ったりする。
pub(super) fn join_words(words: &[String]) -> String {
    let mut joined = String::new();
    for word in words {
        if !joined.is_empty() {
            joined.push(' ');
        }
        push_quoted_word(&mut joined, word);
    }
    joined
}

/// `word` を、必要なときだけ単一引用符で囲んで `out` に足す。
fn push_quoted_word(out: &mut String, word: &str) {
    // ブレースは囲まない。`sudo {rm,-rf,x}` の展開を、再解析する側に任せるため。
    // 単独の `{` `}` はコマンドグループと取り違えられるので囲む。
    let is_plain = !matches!(word, "" | "{" | "}")
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "_-./:=@%+,{}~^".contains(c));
    if is_plain {
        out.push_str(word);
        return;
    }
    out.push('\'');
    out.push_str(&word.replace('\'', r"'\''"));
    out.push('\'');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    /// オプションを読み終えた位置にある語を返す。
    fn command_after_options(key: &str, args: &str) -> Option<String> {
        let args = words(args);
        let mut options = OptionReader::new(key, &args);
        options.by_ref().for_each(drop);
        args.get(options.index()).cloned()
    }

    #[test]
    fn test_takes_next_value_separate_and_attached() {
        for (key, flag, expected) in [
            ("sudo", "-u", true),
            ("sudo", "-uroot", false),
            ("sudo", "--user", true),
            ("sudo", "--user=root", false),
            // 束の最後が値を取るフラグなら次の語が値になり、途中なら残りが値になる。
            ("sudo", "-nu", true),
            ("sudo", "-nv", false),
            ("sudo", "-unroot", false),
            ("timeout", "-vs", true),
            // `=` も値の一部。GNU time の `-o=file` は `=file` へ書き、次の語を取らない。
            ("time", "-o=file", false),
            ("xargs", "-d=", false),
            // オプションではない語と、終端・標準入力の記号。
            ("sudo", "root", false),
            ("sudo", "-", false),
            ("sudo", "--", false),
            // 表に無いプログラムは、値を取るフラグを持たない。
            ("setsid", "-u", false),
        ] {
            assert_eq!(takes_next_value(key, flag), expected, "{key} {flag}");
        }
    }

    #[test]
    fn test_takes_next_value_long_abbreviation() {
        // getopt_long は、一意に決まる省略形を受け付ける。
        assert!(takes_next_value("timeout", "--kill"));
        assert!(takes_next_value("stdbuf", "--out"));
        assert!(takes_next_value("time", "--output"));
        assert!(!takes_next_value("timeout", "--kill=5"));
        assert!(!takes_next_value("timeout", "--preserve-status"));
        // 値を取るオプションの先頭と同じ名前でも、値を取らないもの。
        assert!(!takes_next_value("sudo", "--login"));
        assert!(!takes_next_value("run0", "--slice-inherit"));
        assert!(!takes_next_value("nsenter", "--net"));
        assert!(!takes_next_value("strace", "--summary"));
    }

    #[test]
    fn test_takes_next_value_optional_argument_is_not_next_word() {
        // 値の省略が可能なオプションは、付けて書いた値だけを取る。
        for (key, flag) in [
            ("env", "--ignore-signal"),
            ("env", "--default-signal"),
            ("env", "--block-signal"),
            ("nsenter", "--root"),
            ("nsenter", "--wd"),
            ("xargs", "--replace"),
            ("xargs", "--eof"),
            ("xargs", "--max-lines"),
            ("xargs", "-i"),
            ("xargs", "-ein"),
            ("watch", "-d"),
        ] {
            assert!(!takes_next_value(key, flag), "{key} {flag}");
        }
    }

    #[test]
    fn test_takes_next_value_script_follows_macos() {
        // `script [-aeFkqr] [-t time] [file [command …]]`。`-F` を値付きとみなすと、続く
        // ファイル名と実コマンドの位置がずれて `script -F /tmp/p rm -rf /` を見落とす。
        assert!(takes_next_value("script", "-t"));
        assert!(takes_next_value("script", "-o"));
        assert!(!takes_next_value("script", "-F"));
        assert!(!takes_next_value("script", "-q"));
    }

    #[test]
    fn test_takes_next_value_arch_single_dash_long_flag() {
        for (flag, expected) in [
            ("-arch", true),
            ("-e", true),
            ("-d", true),
            ("-arm64", false),
            ("-arm64e", false),
            ("-x86_64", false),
            ("-32", false),
            ("-c", false),
        ] {
            assert_eq!(takes_next_value("arch", flag), expected, "{flag}");
        }
    }

    #[test]
    fn test_option_reader_agrees_with_takes_next_value() {
        // 2 つの入口が同じ仕様を読むことを、全仕様の全フラグで確かめる。
        for spec in OPTION_SPECS {
            let key = spec.keys[0];
            let shorts = spec.short.chars().chain(spec.short_attached.chars());
            let mut flags: Vec<String> = shorts.map(|c| format!("-{c}")).collect();
            flags.extend(spec.long.iter().chain(spec.flags).map(|f| f.to_string()));
            for flag in flags.iter().filter(|f| f.starts_with("--") || f.len() == 2) {
                let args = vec![flag.clone(), "value".to_string()];
                let (_, value) = OptionReader::new(key, &args).next().unwrap();
                assert_eq!(value.is_some(), takes_next_value(key, flag), "{key} {flag}");
            }
        }
    }

    #[test]
    fn test_option_reader_splits_clusters() {
        let args = words("-0rI {} --max-procs=4 -n1 --replace rm -rf");
        let mut options = OptionReader::new("xargs", &args);
        let read: Vec<_> = options.by_ref().collect();
        assert_eq!(
            read,
            [
                (OptionName::Short('0'), None),
                (OptionName::Short('r'), None),
                (OptionName::Short('I'), Some("{}")),
                (OptionName::Long("max-procs"), Some("4")),
                (OptionName::Short('n'), Some("1")),
                (OptionName::Long("replace"), None),
            ]
        );
        assert_eq!(args[options.index()], "rm");
    }

    #[test]
    fn test_option_reader_stops_at_command() {
        for (key, args) in [
            ("xargs", "-0n 1 rm"),
            ("xargs", "-0 -- rm"),
            ("xargs", "-J % rm %"),
            ("env", "- rm"),
            ("env", "-iu NAME rm"),
        ] {
            assert_eq!(
                command_after_options(key, args).as_deref(),
                Some("rm"),
                "{key} {args}"
            );
        }
        // 値を取るフラグで終わる、またはオプションだけの引数列。
        assert_eq!(command_after_options("xargs", "-0 -n"), None);
        assert_eq!(command_after_options("xargs", ""), None);
    }

    #[test]
    fn test_option_reader_continues_after_skipped_word() {
        let args = words("user -c script");
        let mut options = OptionReader::new("su", &args);
        assert_eq!(options.next(), None);
        options.skip_words(1);
        assert_eq!(
            options.next(),
            Some((OptionName::Short('c'), Some("script")))
        );
        assert_eq!(options.next(), None);
    }

    #[test]
    fn test_option_name_is_long_accepts_abbreviation() {
        assert!(OptionName::Long("split-string").is_long("split-string"));
        assert!(OptionName::Long("split").is_long("split-string"));
        assert!(!OptionName::Long("split-strings").is_long("split-string"));
        assert!(!OptionName::Long("").is_long("split-string"));
        assert!(!OptionName::Short('s').is_long("split-string"));
    }

    #[test]
    fn test_join_words_round_trips_through_shell_tokens() {
        for words in [
            vec!["git", "commit", "-m", "fix; git push later"],
            vec!["/opt/my tools/yarn", "add", "x"],
            vec![r"C:\Program Files\nodejs\yarn.cmd", "add"],
            vec!["echo", "it's", "", "$HOME", "`id`", "#x", "a\nb"],
            vec!["{", "}", "{}", "日本語", "2>/dev/null"],
        ] {
            let words: Vec<String> = words.into_iter().map(str::to_string).collect();
            let joined = join_words(&words);
            assert_eq!(
                crate::domain::parse_shell_tokens(&joined),
                words,
                "{joined}"
            );
        }
    }

    #[test]
    fn test_join_words_leaves_plain_words_unquoted() {
        let words = words("npm install lodash@^4 --prefix=/tmp/a {} {a,b}");
        assert_eq!(join_words(&words), words.join(" "));
    }
}
