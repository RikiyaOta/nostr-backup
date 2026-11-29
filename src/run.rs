//! `run` サブコマンドの流れ。取得元の決定 → 取得 → 検証 → 保存 → 集計。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use futures::StreamExt;
use nostr_sdk::prelude::*;

use crate::config::Config;
use crate::fetch::{PageSource, PagingOptions, RelaySource, paginate};
use crate::relays;
use crate::report::{FetchStat, FilterName, Mode, Report, Totals};
use crate::store::{Store, save_events};
use crate::verify;

pub async fn run<S: Store>(config: &Config, mode: Mode, store: Option<&S>) -> Report {
    let started = Instant::now();
    let me = config.pubkey;
    let now = Timestamp::now();
    let since = match mode {
        Mode::Daily => Some(Timestamp::from_secs(
            now.as_secs()
                .saturating_sub(config.fetch.window_days * 24 * 60 * 60),
        )),
        Mode::Sweep => None,
    };
    let req_timeout = Duration::from_secs(config.fetch.req_timeout_secs);
    tracing::info!(
        mode = mode.as_str(),
        dry_run = store.is_none(),
        since = since.map(|s| s.as_secs()),
        pubkey = %me.to_hex(),
        "開始"
    );

    // 1. 取得元のリレーを決める
    let discovered = discover(config, req_timeout, now).await;
    let selection =
        relays::select_relays(&config.relays.seed, discovered, config.relays.max_relays);
    if !selection.dropped.is_empty() {
        tracing::warn!(
            max_relays = config.relays.max_relays,
            dropped = ?selection.dropped,
            "取得元のリレーが max_relays を超えたので切り詰めた"
        );
    }
    tracing::info!(relays = ?selection.relays, "取得元のリレー");

    // 2. 各リレーから取得する
    let filters = [
        (FilterName::Authored, Filter::new().author(me)),
        (
            FilterName::Giftwrap,
            Filter::new().kind(Kind::GiftWrap).pubkey(me),
        ),
    ];
    let paging = PagingOptions {
        since,
        page_limit: config.fetch.page_limit,
        max_pages: config.fetch.max_pages,
    };
    let per_relay: Vec<(Vec<FetchStat>, Vec<Event>)> = futures::stream::iter(&selection.relays)
        .map(|url| fetch_relay(url, &filters, paging, req_timeout))
        .buffer_unordered(config.fetch.concurrency)
        .collect()
        .await;

    // 全リレーの結果から、event id で重複を除く（最初に受け取ったリレーを覚えておく）
    let mut stats = Vec::new();
    let mut unique: HashMap<EventId, (Event, String)> = HashMap::new();
    for (relay_stats, events) in per_relay {
        let relay = relay_stats
            .first()
            .map(|s| s.relay.clone())
            .unwrap_or_default();
        stats.extend(relay_stats);
        for event in events {
            unique
                .entry(event.id)
                .or_insert_with(|| (event, relay.clone()));
        }
    }
    stats.sort_by(|a, b| a.relay.cmp(&b.relay).then(a.filter.cmp(&b.filter)));

    // 3. 検証
    let mut totals = Totals {
        fetched_unique: unique.len(),
        ..Totals::default()
    };
    let now = Timestamp::now();
    let mut candidates: Vec<Event> = Vec::new();
    for (event, relay) in unique.into_values() {
        match verify::verify(&event, &me, now) {
            Ok(()) => candidates.push(event),
            Err(reason) => {
                tracing::warn!(relay = %relay, id = %event.id, reason = %reason, "検証に失敗したので保存しない");
                *totals.rejected.entry(reason).or_default() += 1;
            }
        }
    }
    candidates.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    totals.candidates = candidates.len();
    for event in &candidates {
        *totals
            .candidates_by_kind
            .entry(event.kind.as_u16())
            .or_default() += 1;
    }

    // 4. 保存（dry-run では書かない。HEAD もしない）
    if let Some(store) = store {
        let saved = save_events(store, &me, &candidates).await;
        totals.saved = saved.saved;
        totals.existing = saved.existing;
        totals.store_errors = saved.errors;
        totals.saved_by_kind = saved.saved_by_kind;
    }

    Report {
        mode,
        dry_run: store.is_none(),
        since,
        elapsed: started.elapsed(),
        relays: selection.relays,
        dropped_relays: selection.dropped,
        stats,
        totals,
    }
}

/// seed から自分の kind 10002 / 10050 を取り、そこに載っているリレーを返す
async fn discover(config: &Config, req_timeout: Duration, now: Timestamp) -> Vec<String> {
    let me = config.pubkey;
    let mut kinds = Vec::new();
    if config.relays.use_nip65 {
        kinds.push(Kind::RelayList);
    }
    if config.relays.use_dm_relays {
        kinds.push(Kind::InboxRelays);
    }
    if kinds.is_empty() {
        return Vec::new();
    }
    let filter = Filter::new().author(me).kinds(kinds.clone());

    let fetched: Vec<Event> = futures::stream::iter(&config.relays.seed)
        .map(|url| {
            let filter = filter.clone();
            async move {
                let source = match RelaySource::connect(url, req_timeout).await {
                    Ok(source) => source,
                    Err(e) => {
                        tracing::warn!(relay = %url, error = %e, "seed リレーから 10002 / 10050 を取れなかった");
                        return Vec::new();
                    }
                };
                let page = source.fetch_page(&filter).await;
                source.disconnect();
                if let Some(e) = &page.error {
                    tracing::warn!(relay = %url, error = %e, "seed リレーから 10002 / 10050 を取れなかった");
                }
                page.events
            }
        })
        .buffer_unordered(config.fetch.concurrency)
        .flat_map(futures::stream::iter)
        .collect()
        .await;

    let mut found = Vec::new();
    for kind in kinds {
        match relays::latest_of_kind(&fetched, &me, kind, now) {
            Some(event) => {
                let urls = if kind == Kind::RelayList {
                    relays::nip65_relays(event)
                } else {
                    relays::dm_relays(event)
                };
                tracing::info!(kind = kind.as_u16(), id = %event.id, relays = urls.len(), "リレーの一覧を見つけた");
                found.extend(urls);
            }
            None => {
                tracing::warn!(
                    kind = kind.as_u16(),
                    "seed のどれからも見つからなかった（seed と、見つかった一覧だけで続ける）"
                );
            }
        }
    }
    found
}

/// 1つのリレーについて、フィルタ A・B を順に取り切る
async fn fetch_relay(
    url: &str,
    filters: &[(FilterName, Filter)],
    paging: PagingOptions,
    req_timeout: Duration,
) -> (Vec<FetchStat>, Vec<Event>) {
    let source = match RelaySource::connect(url, req_timeout).await {
        Ok(source) => source,
        Err(e) => {
            let stats = filters
                .iter()
                .map(|(name, _)| FetchStat {
                    relay: url.to_string(),
                    filter: *name,
                    events: 0,
                    pages: 0,
                    error: Some(e.clone()),
                    truncated: false,
                })
                .collect();
            return (stats, Vec::new());
        }
    };

    let mut stats = Vec::new();
    let mut events = Vec::new();
    for (name, filter) in filters {
        let paged = paginate(&source, filter, paging).await;
        if paged.truncated {
            tracing::warn!(
                relay = %url,
                filter = name.as_str(),
                max_pages = paging.max_pages,
                "max_pages に達したので打ち切った"
            );
        }
        tracing::info!(
            relay = %url,
            filter = name.as_str(),
            events = paged.events.len(),
            pages = paged.pages,
            "ページングが終わった"
        );
        stats.push(FetchStat {
            relay: url.to_string(),
            filter: *name,
            events: paged.events.len(),
            pages: paged.pages,
            error: paged.error,
            truncated: paged.truncated,
        });
        events.extend(paged.events);
    }
    source.disconnect();
    (stats, events)
}
