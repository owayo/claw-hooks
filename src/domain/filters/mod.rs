//! コマンドフィルタリングシステム。

/// 各フィルターの優先度定数。
///
/// 値が小さいほど優先度が高く、`FilterChain` は昇順で実行するため、
/// 危険コマンド系（kill/dd/rm）が先に評価され、最初のブロックが勝つ。
/// `EXTENSION` と `STOP` は意図的に同値（100）だが、両者は互いに排他的な
/// イベント（AfterFileEdit と Stop）にしか適用されないため、両者間の順序は
/// 結果に影響しない。
pub(crate) mod priority {
    /// kill/pkill/killall/taskkill
    pub(crate) const KILL: u32 = 10;
    /// dd
    pub(crate) const DD: u32 = 15;
    /// rm/rmdir/del/erase
    pub(crate) const RM: u32 = 20;
    /// ユーザー定義のカスタムフィルター
    pub(crate) const CUSTOM: u32 = 50;
    /// command hooks（外部の判定器）。組み込み rm/kill/dd とカスタムフィルターの後に置き、
    /// それらが拒否したコマンドでは判定器を起動しない（無駄な待ちと副作用を生まないため）。
    pub(crate) const COMMAND_HOOK: u32 = 60;
    /// サブエージェント通知（観測用）
    pub(crate) const SUBAGENT: u32 = 90;
    /// 拡張子フック（AfterFileEdit のみ）。STOP と同値だがイベントが排他のため順序は無関係。
    pub(crate) const EXTENSION: u32 = 100;
    /// ストップフック（Stop のみ）。EXTENSION と同値だがイベントが排他のため順序は無関係。
    pub(crate) const STOP: u32 = 100;
}

/// 長すぎる・入れ子が深すぎるなどで最後まで調べられないコマンドを拒否するときの文言。
///
/// 見落としたコマンドがあるかもしれないので、組み込みとカスタムのフィルターは拒否に倒す。
/// 規則ごとの文言を返すと、書いた覚えのない `rm` などを疑わせることになる。
const UNINSPECTABLE_COMMAND_MESSAGE: &str = "🚫 Command blocked for safety: it is too long or too deeply nested to inspect. Split it into smaller commands.";

pub mod builtin_filter;
mod chain;
mod command_hook_filter;
mod custom_filter;
mod dd_filter;
mod extension_filter;
mod filter_trait;
mod kill_filter;
mod rm_filter;
mod stop_filter;
mod subagent_filter;

pub use chain::FilterChain;
pub use command_hook_filter::CommandHookFilter;
pub use custom_filter::{CustomCommandFilter, CustomCommandFilters};
pub use dd_filter::new_dd_filter;
pub use extension_filter::ExtensionHookFilter;
pub use filter_trait::Filter;
pub use kill_filter::new_kill_filter;
pub use rm_filter::new_rm_filter;
pub use stop_filter::StopHookFilter;
pub use subagent_filter::SubagentFilter;
