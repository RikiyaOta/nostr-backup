//! REQ の発行とページング。リレー × フィルタの組ごとに独立して取り切る。
//!
//! `until` を過去へずらしながら取得する。`until = min_ts - 1` にはしない。
//! 同じ `created_at` のイベントがページの境目をまたぐと取りこぼすため、`until = min_ts`（その時刻を含む）にして、
//! 重複は `seen` で除く。終了条件は「新しい ID が無い」「since より前」「max_pages」の3つだけ。
//! 返ってきた件数が limit より少なくても終わらない（リレーごとの上限が limit より小さいことがあるため）。

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use futures::StreamExt;
use nostr_sdk::prelude::*;

/// 1回の REQ の結果。途中で失敗しても、それまでに受け取ったイベントは `events` に入れる。
#[derive(Debug, Default)]
pub struct Page {
    pub events: Vec<Event>,
    pub error: Option<String>,
}

/// リレーとの通信。テストでは偽のリレーに差し替える。
pub trait PageSource: Sync {
    /// フィルタを1回 REQ して、EOSE まで（またはタイムアウトまで）受け取る
    fn fetch_page(&self, filter: &Filter) -> impl Future<Output = Page> + Send;
}

#[derive(Debug, Clone, Copy)]
pub struct PagingOptions {
    pub since: Option<Timestamp>,
    pub page_limit: usize,
    pub max_pages: usize,
}

#[derive(Debug, Default)]
pub struct Paged {
    pub events: Vec<Event>,
    pub pages: usize,
    pub error: Option<String>,
    /// max_pages で打ち切った
    pub truncated: bool,
}

/// 1つのリレー × 1つのフィルタを、ページングして取り切る
pub async fn paginate<S: PageSource>(source: &S, base: &Filter, opts: PagingOptions) -> Paged {
    let mut seen: HashSet<EventId> = HashSet::new();
    let mut result = Paged::default();
    let mut until: Option<Timestamp> = None;
    // 同じ時刻のイベントだけのページで止まったときに、1秒だけ戻した時刻（下の説明を参照）
    let mut stepped_past: Option<Timestamp> = None;

    loop {
        if result.pages >= opts.max_pages {
            result.truncated = true;
            break;
        }

        let mut filter = base.clone().limit(opts.page_limit);
        if let Some(since) = opts.since {
            filter = filter.since(since);
        }
        if let Some(until) = until {
            filter = filter.until(until);
        }

        let page = source.fetch_page(&filter).await;
        result.pages += 1;

        let page_len = page.events.len();
        let mut new_min: Option<Timestamp> = None;
        let mut page_all_at_until = true;
        for event in page.events {
            if Some(event.created_at) != until {
                page_all_at_until = false;
            }
            if seen.insert(event.id) {
                new_min = Some(new_min.map_or(event.created_at, |m| m.min(event.created_at)));
                result.events.push(event);
            }
        }

        if let Some(error) = page.error {
            result.error = Some(error);
            break;
        }

        let Some(min_ts) = new_min else {
            // 新しい ID が無い。
            // ただし、ページが「until とちょうど同じ時刻の、取得済みのイベント」だけだったときは、
            // その時刻のイベントがリレーの1回の上限を超えていて、古い側へ進めなくなっている可能性がある。
            // その場合だけ until を1秒戻して続ける（同じ時刻では1回だけ）。取得済みのものしか無ければ、次のページは空になって終わる。
            let stuck_at = until.filter(|_| page_len > 0 && page_all_at_until);
            match stuck_at {
                Some(ts) if ts.as_secs() > 0 && stepped_past != Some(ts) => {
                    let next = Timestamp::from_secs(ts.as_secs() - 1);
                    if opts.since.is_some_and(|since| next < since) {
                        break;
                    }
                    stepped_past = Some(ts);
                    until = Some(next);
                    continue;
                }
                _ => break,
            }
        };

        // since ちょうどの時刻のイベントが、まだ残っているかもしれない（1ページに収まらなかった場合）。
        // そのため、min_ts == since では止めずに until = since でもう一度取る。取得済みのものしか無ければ、
        // 上の「新しい ID が無い」で止まる（since より前には戻らない）
        if opts.since.is_some_and(|since| min_ts < since) {
            break;
        }
        until = Some(min_ts);
    }

    result
}

// ---- 実際のリレー ----

/// 1つのリレーへの接続
pub struct RelaySource {
    pub(crate) relay: Relay,
    pub(crate) req_timeout: Duration,
}

impl RelaySource {
    /// 接続する。失敗したら理由を返す
    pub async fn connect(url: &str, req_timeout: Duration) -> Result<Self, String> {
        let url = RelayUrl::parse(url).map_err(|e| format!("URL が正しくない: {e}"))?;
        let opts = RelayOptions::new()
            // 切断されたら、そのリレー × フィルタは失敗として扱う。黙って再接続しない
            .reconnect(false)
            .connect_timeout(req_timeout)
            // バックアップでは、タグの多いイベント（フォローの多い kind 3 など）も捨てずに受け取る。
            // メッセージ全体の上限（既定 5 MB）は残す
            .limits(RelayLimits {
                messages: RelayMessageLimits::default(),
                events: RelayEventLimits::disable(),
            });
        let relay = Relay::builder(url).opts(opts).build();
        relay
            .try_connect()
            .timeout(req_timeout)
            .await
            .map_err(|e| format!("接続できない: {}", short(&e.to_string())))?;
        Ok(Self { relay, req_timeout })
    }

    pub fn disconnect(&self) {
        self.relay.disconnect();
    }
}

impl PageSource for RelaySource {
    async fn fetch_page(&self, filter: &Filter) -> Page {
        let mut events = Vec::new();

        // SDK のタイムアウトは使わない。SDK はタイムアウトや切断を EOSE と区別せずにストリームを閉じるので、
        // 自分のタイムアウトで包み、終わったあとに接続状態を確かめる
        let collect = async {
            let mut stream = self
                .relay
                .stream_events(filter.clone())
                .policy(ReqExitPolicy::ExitOnEOSE)
                .await
                .map_err(|e| format!("REQ を送れない: {}", short(&e.to_string())))?;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(event) => events.push(event),
                    // CLOSED（machine-readable prefix 付き）や認証の失敗
                    Err(e) => return Err(format!("CLOSED: {}", short(&e.to_string()))),
                }
            }
            Ok(())
        };

        let error = match tokio::time::timeout(self.req_timeout, collect).await {
            Err(_) => Some(format!(
                "{} 秒以内に EOSE が来なかった",
                self.req_timeout.as_secs()
            )),
            Ok(Err(e)) => Some(e),
            Ok(Ok(())) => match self.relay.status() {
                RelayStatus::Connected => None,
                status => Some(format!("途中で接続が切れた（{status}）")),
            },
        };

        Page { events, error }
    }
}

/// リレーが返す文字列は長さを抑えてからログやサマリに出す
pub fn short(s: &str) -> String {
    const MAX: usize = 200;
    let s = s.replace(['\n', '\r', '|'], " ");
    if s.chars().count() <= MAX {
        s
    } else {
        let mut t: String = s.chars().take(MAX).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! 偽のリレー。持っているイベントを、フィルタに従って新しい順に、上限付きで返す。
    use std::sync::Mutex;

    use super::*;

    pub struct FakeRelay {
        pub events: Vec<Event>,
        /// リレー側の1回の上限（フィルタの limit より小さいことがある）
        pub cap: usize,
        /// n 回目（0 始まり）の REQ で失敗させる。失敗するページでも、先頭の half 件は返す
        pub fail_on_page: Option<usize>,
        pub requests: Mutex<Vec<Filter>>,
    }

    impl FakeRelay {
        pub fn new(events: Vec<Event>, cap: usize) -> Self {
            Self {
                events,
                cap,
                fail_on_page: None,
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl PageSource for FakeRelay {
        async fn fetch_page(&self, filter: &Filter) -> Page {
            let n = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(filter.clone());
                requests.len() - 1
            };
            let mut matched: Vec<Event> = self
                .events
                .iter()
                .filter(|e| filter.match_event(e, MatchEventOptions::default()))
                .cloned()
                .collect();
            // 新しい順。同じ時刻なら id の順（リレーによって違うが、どれでも取りこぼさないこと）
            matched.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
            let limit = filter.limit.unwrap_or(usize::MAX).min(self.cap);
            matched.truncate(limit);

            if self.fail_on_page == Some(n) {
                matched.truncate(matched.len() / 2);
                return Page {
                    events: matched,
                    error: Some("injected failure".into()),
                };
            }
            Page {
                events: matched,
                error: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::fake::FakeRelay;
    use super::*;
    use crate::verify::test_support::*;

    fn ids(events: &[Event]) -> BTreeSet<EventId> {
        events.iter().map(|e| e.id).collect()
    }

    fn opts(page_limit: usize, max_pages: usize) -> PagingOptions {
        PagingOptions {
            since: None,
            page_limit,
            max_pages,
        }
    }

    #[tokio::test]
    async fn fetches_across_multiple_pages() {
        let me = Keys::generate();
        let events: Vec<Event> = (0..25).map(|i| note(&me, 1_000 + i * 10)).collect();
        let relay = FakeRelay::new(events.clone(), 100);
        let base = Filter::new().author(me.public_key());

        let got = paginate(&relay, &base, opts(10, 100)).await;
        assert_eq!(ids(&got.events), ids(&events));
        assert!(got.error.is_none());
        assert!(!got.truncated);
        assert!(got.pages >= 3, "pages = {}", got.pages);
    }

    #[tokio::test]
    async fn does_not_miss_events_with_same_created_at_across_page_boundary() {
        let me = Keys::generate();
        // 1ページ 5 件。境目（5〜6件目）を同じ時刻のイベントがまたぐ
        let mut events: Vec<Event> = (0..4).map(|i| note(&me, 2_000 - i)).collect();
        events.extend((0..4).map(|i| {
            event_at(
                &me,
                Kind::Reaction,
                1_000,
                vec![Tag::hashtag(format!("same-{i}"))],
            )
        }));
        events.extend((0..3).map(|i| note(&me, 900 - i)));
        let relay = FakeRelay::new(events.clone(), 5);
        let base = Filter::new().author(me.public_key());

        let got = paginate(&relay, &base, opts(5, 100)).await;
        assert_eq!(ids(&got.events), ids(&events));
        assert_eq!(got.events.len(), events.len(), "重複がある");
    }

    #[tokio::test]
    async fn steps_past_a_timestamp_with_more_events_than_one_page() {
        // 同じ時刻のイベントが、リレーの1回の上限より多い
        let me = Keys::generate();
        let mut events: Vec<Event> = (0..7)
            .map(|i| {
                event_at(
                    &me,
                    Kind::Reaction,
                    1_000,
                    vec![Tag::hashtag(format!("same-{i}"))],
                )
            })
            .collect();
        let older: Vec<Event> = (0..3).map(|i| note(&me, 900 - i)).collect();
        events.extend(older.clone());
        let relay = FakeRelay::new(events, 5);
        let base = Filter::new().author(me.public_key());

        let got = paginate(&relay, &base, opts(5, 100)).await;
        // 同じ時刻の 7 件のうち、リレーが返さない 2 件は取れないが、古い側のイベントは取りこぼさない
        for event in &older {
            assert!(ids(&got.events).contains(&event.id));
        }
        assert!(got.error.is_none());
    }

    #[tokio::test]
    async fn stops_when_no_new_ids() {
        let me = Keys::generate();
        let events: Vec<Event> = (0..3).map(|i| note(&me, 1_000 + i)).collect();
        let relay = FakeRelay::new(events.clone(), 100);
        let base = Filter::new().author(me.public_key());

        let got = paginate(&relay, &base, opts(10, 100)).await;
        assert_eq!(ids(&got.events), ids(&events));
        // 1回目: 3 件。2回目（until = 最古）: 取得済みの 1 件だけ → 1秒戻す。3回目: 空 → 終わり
        assert_eq!(got.pages, 3);
        assert!(!got.truncated);
    }

    #[tokio::test]
    async fn stops_on_empty_relay() {
        let me = Keys::generate();
        let relay = FakeRelay::new(vec![], 100);
        let got = paginate(
            &relay,
            &Filter::new().author(me.public_key()),
            opts(10, 100),
        )
        .await;
        assert!(got.events.is_empty());
        assert_eq!(got.pages, 1);
        assert!(got.error.is_none());
    }

    #[tokio::test]
    async fn stops_at_since() {
        let me = Keys::generate();
        let events: Vec<Event> = (0..30).map(|i| note(&me, 1_000 + i * 10)).collect();
        let relay = FakeRelay::new(events.clone(), 100);
        let base = Filter::new().author(me.public_key());
        let since = Timestamp::from_secs(1_150);

        let got = paginate(
            &relay,
            &base,
            PagingOptions {
                since: Some(since),
                page_limit: 5,
                max_pages: 100,
            },
        )
        .await;
        let expected: Vec<Event> = events
            .iter()
            .filter(|e| e.created_at >= since)
            .cloned()
            .collect();
        assert_eq!(ids(&got.events), ids(&expected));
        // since より前のイベントを要求していない
        for filter in relay.requests.lock().unwrap().iter() {
            assert_eq!(filter.since, Some(since));
        }
        assert!(got.error.is_none());
    }

    #[tokio::test]
    async fn does_not_miss_events_at_exactly_since_across_page_boundary() {
        // since ちょうどの時刻のイベントが、ページの境目をまたぐ
        let me = Keys::generate();
        let since = Timestamp::from_secs(1_000);
        let mut events: Vec<Event> = (0..3).map(|i| note(&me, 1_010 + i)).collect();
        events.extend((0..4).map(|i| {
            event_at(
                &me,
                Kind::Reaction,
                since.as_secs(),
                vec![Tag::hashtag(format!("since-{i}"))],
            )
        }));
        // since より前（取らない）
        events.extend((0..2).map(|i| note(&me, 990 - i)));
        let relay = FakeRelay::new(events.clone(), 5);
        let base = Filter::new().author(me.public_key());

        let got = paginate(
            &relay,
            &base,
            PagingOptions {
                since: Some(since),
                page_limit: 5,
                max_pages: 100,
            },
        )
        .await;
        let expected: Vec<Event> = events
            .iter()
            .filter(|e| e.created_at >= since)
            .cloned()
            .collect();
        assert_eq!(ids(&got.events), ids(&expected));
        assert_eq!(got.events.len(), expected.len(), "重複がある");
        assert!(got.error.is_none());
        // 1回目: 新しい 3 件と since ちょうどの 2 件。2回目（until = since）: 残りの 2 件。3回目: 新しい ID が無い → 終わり
        assert_eq!(got.pages, 3);
        for filter in relay.requests.lock().unwrap().iter() {
            assert_eq!(filter.since, Some(since));
        }
    }

    #[tokio::test]
    async fn truncates_at_max_pages() {
        let me = Keys::generate();
        let events: Vec<Event> = (0..50).map(|i| note(&me, 1_000 + i)).collect();
        let relay = FakeRelay::new(events, 100);
        let base = Filter::new().author(me.public_key());

        let got = paginate(&relay, &base, opts(5, 3)).await;
        assert!(got.truncated);
        assert_eq!(got.pages, 3);
        assert_eq!(got.events.len(), 5 + 4 + 4);
        assert_eq!(relay.requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn keeps_events_fetched_before_a_failed_page() {
        let me = Keys::generate();
        let events: Vec<Event> = (0..20).map(|i| note(&me, 1_000 + i * 10)).collect();
        let mut relay = FakeRelay::new(events.clone(), 100);
        relay.fail_on_page = Some(1);
        let base = Filter::new().author(me.public_key());

        let got = paginate(&relay, &base, opts(5, 100)).await;
        assert_eq!(got.error.as_deref(), Some("injected failure"));
        assert_eq!(got.pages, 2);
        // 1ページ目の 5 件と、失敗したページで受け取れた分（境目の重複を除いて 1 件）
        assert_eq!(got.events.len(), 5 + 1);
        for event in &got.events {
            assert!(ids(&events).contains(&event.id));
        }
    }

    // ---- 本物の WebSocket（プロセス内のリレー）を使うテスト ----

    #[tokio::test]
    async fn relay_source_pages_through_a_websocket_relay() {
        let mock = MockRelay::run().await.unwrap();
        let me = Keys::generate();
        let mut events: Vec<Event> = (0..9).map(|i| note(&me, 1_700_000_000 + i)).collect();
        // ページの境目をまたぐ、同じ時刻のイベント
        events.extend((0..4).map(|i| {
            event_at(
                &me,
                Kind::Reaction,
                1_700_000_004,
                vec![Tag::hashtag(format!("same-{i}"))],
            )
        }));
        for event in &events {
            mock.add_event(event.clone()).await.unwrap();
        }
        // 他人のイベントは返ってこない
        mock.add_event(note(&Keys::generate(), 1_700_000_005))
            .await
            .unwrap();

        let url = mock.url().await.to_string();
        let source = RelaySource::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let got = paginate(
            &source,
            &Filter::new().author(me.public_key()),
            opts(5, 100),
        )
        .await;
        source.disconnect();

        assert!(got.error.is_none(), "{:?}", got.error);
        assert_eq!(ids(&got.events), ids(&events));
        assert!(got.pages >= 3, "pages = {}", got.pages);
    }

    #[tokio::test]
    async fn relay_source_reports_disconnection() {
        let mock = MockRelay::run().await.unwrap();
        let url = mock.url().await.to_string();
        let source = RelaySource::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        mock.shutdown();
        tokio::time::sleep(Duration::from_millis(500)).await;

        let page = source
            .fetch_page(&Filter::new().author(Keys::generate().public_key()))
            .await;
        assert!(page.error.is_some());
    }

    #[tokio::test]
    async fn relay_source_reports_connection_failure() {
        // 何も待ち受けていないポート
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let result =
            RelaySource::connect(&format!("ws://127.0.0.1:{port}"), Duration::from_secs(2)).await;
        assert!(result.is_err());
    }

    #[test]
    fn short_truncates_and_strips_newlines() {
        assert_eq!(short("a\nb|c"), "a b c");
        let long = "x".repeat(300);
        assert_eq!(short(&long).chars().count(), 201);
    }
}
