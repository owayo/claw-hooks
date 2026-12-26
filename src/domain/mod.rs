//! コアビジネスロジックを含むドメイン層。
//!
//! このモジュールには以下が含まれる:
//! - フック処理用の入出力データ型
//! - Filter トレイトとその実装
//! - シェルコマンドの字句解析とパーサー、コマンドを起動するプログラムのオプションの読み取り
//! - ローテーション付きロガー
//! - フック呼び出しをまたいで残す状態の置き場所
//! - 祖先プロセスの情報（親の PID と argv）の読み取り

pub mod command;
mod command_options;
pub mod filters;
pub mod invocation;
pub mod logger;
pub mod normalize;
pub mod parser;
pub mod process_tree;
pub(crate) mod shell_lexer;
pub mod state_store;
#[cfg(test)]
pub mod test_helpers;
mod types;

pub use filters::FilterChain;
pub use types::{AgentProfile, Decision, HookEvent, HookInput, ToolInput};

#[allow(unused)]
pub use types::{
    BashInput, FileOperationInput, HookOutput, StopInput, StopSessionKind, SubagentInput,
};

pub use normalize::{
    is_noop_success_output, join_tool_outputs, normalize_lint_output, truncate_output,
};
pub use parser::parse_shell_tokens;
