//! 実行結果の集計とサマリ。ログと `$GITHUB_STEP_SUMMARY` に出す。
//! 出すのは id、kind、件数、リレーの URL まで。イベントの content は出さない。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use nostr_sdk::prelude::Timestamp;

use crate::verify::Rejection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Daily,
    Sweep,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Sweep => "sweep",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilterName {
    Authored,
    Giftwrap,
}

impl FilterName {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Authored => "A: authored",
            Self::Giftwrap => "B: giftwrap",
        }
    }
}

/// リレー × フィルタの結果
#[derive(Debug, Clone)]
pub struct FetchStat {
    pub relay: String,
    pub filter: FilterName,
    pub events: usize,
    pub pages: usize,
    pub error: Option<String>,
    pub truncated: bool,
}

impl FetchStat {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Totals {
    /// 全リレーの結果から重複を除いた件数
    pub fetched_unique: usize,
    pub rejected: BTreeMap<Rejection, usize>,
    /// 保存の候補（検証を通ったもの）
    pub candidates: usize,
    pub candidates_by_kind: BTreeMap<u16, usize>,
    pub saved: usize,
    pub existing: usize,
    pub store_errors: usize,
    pub saved_by_kind: BTreeMap<u16, usize>,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub mode: Mode,
    pub dry_run: bool,
    pub since: Option<Timestamp>,
    pub elapsed: Duration,
    pub relays: Vec<String>,
    pub dropped_relays: Vec<String>,
    pub stats: Vec<FetchStat>,
    pub totals: Totals,
}

impl Report {
    /// 少なくとも1つのリレーで、両方のフィルタが成功したか
    pub fn any_relay_fully_succeeded(&self) -> bool {
        self.relays.iter().any(|relay| {
            let mine: Vec<&FetchStat> = self.stats.iter().filter(|s| &s.relay == relay).collect();
            [FilterName::Authored, FilterName::Giftwrap]
                .iter()
                .all(|f| mine.iter().any(|s| s.filter == *f && s.ok()))
        })
    }

    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        let t = &self.totals;
        let _ = writeln!(md, "## nostr-backup の実行結果\n");
        let _ = writeln!(md, "| 項目 | 値 |\n| --- | --- |");
        let mode = if self.dry_run {
            format!("{}（dry-run: R2 には書き込まない）", self.mode.as_str())
        } else {
            self.mode.as_str().to_string()
        };
        let _ = writeln!(md, "| モード | {mode} |");
        let since = match self.since {
            Some(ts) => format!("{}（unix 秒）", ts.as_secs()),
            None => "なし（全期間）".into(),
        };
        let _ = writeln!(md, "| since | {since} |");
        let _ = writeln!(md, "| 実行時間 | {:.1} 秒 |", self.elapsed.as_secs_f64());
        let _ = writeln!(md, "| 取得（重複除去後） | {} |", t.fetched_unique);
        let rejected: usize = t.rejected.values().sum();
        let detail = if rejected == 0 {
            String::new()
        } else {
            let parts: Vec<String> = t
                .rejected
                .iter()
                .map(|(r, n)| format!("{r}: {n}"))
                .collect();
            format!("（{}）", parts.join("、"))
        };
        let _ = writeln!(md, "| 検証失敗 | {rejected}{detail} |");
        if self.dry_run {
            let _ = writeln!(md, "| 保存の候補 | {} |", t.candidates);
        } else {
            let _ = writeln!(md, "| 新規保存 | {} |", t.saved);
            let _ = writeln!(md, "| 既存スキップ | {} |", t.existing);
            let _ = writeln!(md, "| 保存のエラー | {} |", t.store_errors);
        }

        let by_kind = if self.dry_run {
            &t.candidates_by_kind
        } else {
            &t.saved_by_kind
        };
        let heading = if self.dry_run {
            "kind ごとの保存の候補"
        } else {
            "kind ごとの新規保存"
        };
        let _ = writeln!(md, "\n### {heading}\n");
        if by_kind.is_empty() {
            let _ = writeln!(md, "なし");
        } else {
            let _ = writeln!(md, "| kind | 件数 |\n| --- | --- |");
            for (kind, n) in by_kind {
                let _ = writeln!(md, "| {kind} | {n} |");
            }
        }

        let _ = writeln!(md, "\n### リレー × フィルタ\n");
        let _ = writeln!(
            md,
            "| リレー | フィルタ | 取得 | ページ | 結果 |\n| --- | --- | --- | --- | --- |"
        );
        for s in &self.stats {
            let result = match (&s.error, s.truncated) {
                (Some(e), _) => format!("❌ 失敗: {e}"),
                (None, true) => "⚠️ max_pages で打ち切り".to_string(),
                (None, false) => "✅ 成功".to_string(),
            };
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} |",
                s.relay,
                s.filter.as_str(),
                s.events,
                s.pages,
                result
            );
        }

        if !self.dropped_relays.is_empty() {
            let _ = writeln!(md, "\n### max_relays で切り捨てたリレー\n");
            for relay in &self.dropped_relays {
                let _ = writeln!(md, "- {relay}");
            }
        }
        md
    }

    /// ログに出す
    pub fn log(&self) {
        let t = &self.totals;
        for s in &self.stats {
            match &s.error {
                Some(e) => tracing::warn!(
                    relay = %s.relay, filter = s.filter.as_str(), events = s.events, pages = s.pages,
                    error = %e, "リレー × フィルタの取得に失敗した"
                ),
                None => tracing::info!(
                    relay = %s.relay, filter = s.filter.as_str(), events = s.events, pages = s.pages,
                    truncated = s.truncated, "リレー × フィルタの取得が終わった"
                ),
            }
        }
        tracing::info!(
            mode = self.mode.as_str(),
            dry_run = self.dry_run,
            since = self.since.map(|s| s.as_secs()),
            elapsed_secs = self.elapsed.as_secs(),
            fetched_unique = t.fetched_unique,
            rejected = t.rejected.values().sum::<usize>(),
            candidates = t.candidates,
            saved = t.saved,
            existing = t.existing,
            store_errors = t.store_errors,
            "実行結果"
        );
        let by_kind = if self.dry_run {
            &t.candidates_by_kind
        } else {
            &t.saved_by_kind
        };
        for (kind, n) in by_kind {
            tracing::info!(kind, count = n, "kind ごとの件数");
        }
    }

    /// `$GITHUB_STEP_SUMMARY` があれば追記する
    pub fn write_step_summary(&self) {
        append_step_summary(&self.to_markdown());
    }
}

/// GitHub Actions のサマリに書き足す。Actions の外では何もしない
pub fn append_step_summary(markdown: &str) {
    let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") else {
        return;
    };
    use std::io::Write;
    let result = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .and_then(|mut f| f.write_all(markdown.as_bytes()));
    if let Err(e) = result {
        tracing::warn!(error = %e, "GITHUB_STEP_SUMMARY に書けなかった");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(relay: &str, filter: FilterName, ok: bool) -> FetchStat {
        FetchStat {
            relay: relay.into(),
            filter,
            events: 1,
            pages: 1,
            error: (!ok).then(|| "timeout".into()),
            truncated: false,
        }
    }

    fn report(stats: Vec<FetchStat>) -> Report {
        Report {
            mode: Mode::Daily,
            dry_run: false,
            since: Some(Timestamp::from_secs(1)),
            elapsed: Duration::from_secs(1),
            relays: vec!["wss://a".into(), "wss://b".into()],
            dropped_relays: vec![],
            stats,
            totals: Totals::default(),
        }
    }

    #[test]
    fn success_needs_both_filters_on_one_relay() {
        let r = report(vec![
            stat("wss://a", FilterName::Authored, true),
            stat("wss://a", FilterName::Giftwrap, false),
            stat("wss://b", FilterName::Authored, false),
            stat("wss://b", FilterName::Giftwrap, true),
        ]);
        assert!(!r.any_relay_fully_succeeded());

        let r = report(vec![
            stat("wss://a", FilterName::Authored, false),
            stat("wss://a", FilterName::Giftwrap, false),
            stat("wss://b", FilterName::Authored, true),
            stat("wss://b", FilterName::Giftwrap, true),
        ]);
        assert!(r.any_relay_fully_succeeded());
    }

    #[test]
    fn markdown_lists_failures() {
        let r = report(vec![stat("wss://a", FilterName::Authored, false)]);
        let md = r.to_markdown();
        assert!(md.contains("| wss://a | A: authored | 1 | 1 | ❌ 失敗: timeout |"));
        assert!(md.contains("| 新規保存 | 0 |"));
    }
}
