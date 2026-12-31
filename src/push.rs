//! R2 にある自分のイベントを、1つのリレーに古い順に1件ずつ送る。
//!
//! 送った記録は残さない。もう一度動かすと最初から送り直し、すでにあるものはリレーが `duplicate:` と答える。
//! 新規に入った件数だけを数えて上限で止めるので、繰り返し動かせば続きから入る。

use std::collections::BTreeMap;
use std::fmt::Write;
use std::future::Future;
use std::time::Duration;

use nostr_sdk::prelude::{Event, PublicKey};

use crate::fetch::{RelaySource, short};

/// 送る間隔の下限。リレーの頻度の上限（平均 10 件/秒）を超えないようにする
pub const SEND_INTERVAL: Duration = Duration::from_millis(150);

/// リレーが受け付けないと答えたときに、そのイベントだけを飛ばして続ける理由。
/// ほかの理由（`error:` や `rate-limited:` など）では止まる
const SKIP_PREFIXES: [&str; 3] = ["invalid", "blocked", "restricted"];

/// 1件を送った結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    New,
    Duplicate,
    /// イベントに問題があって拒否された（理由の種類）
    Rejected(&'static str),
    /// 続けても無駄なので止める（理由）
    Stop(String),
}

/// リレーの `OK` を分類する
fn classify(accepted: bool, message: &str) -> Reply {
    let prefix = message.split_once(':').map(|(prefix, _)| prefix.trim());
    if prefix == Some("duplicate") {
        return Reply::Duplicate;
    }
    if accepted {
        return Reply::New;
    }
    match SKIP_PREFIXES.into_iter().find(|p| prefix == Some(*p)) {
        Some(prefix) => Reply::Rejected(prefix),
        None => Reply::Stop(short(message)),
    }
}

/// イベントの送り先。テストでは偽のリレーに差し替える。
pub trait EventSink: Sync {
    /// 1件を送り、`OK` を待つ
    fn send(&self, event: &Event) -> impl Future<Output = Reply> + Send;
}

impl EventSink for RelaySource {
    async fn send(&self, event: &Event) -> Reply {
        match self
            .relay
            .send_event(event)
            .ok_timeout(self.req_timeout)
            .await
        {
            Ok(output) => classify(true, output.status().message().unwrap_or_default()),
            // `OK false` の理由も、切断や時間切れも、ここに文字列で届く。知らない文字列なら止まる
            Err(e) => classify(false, &e.to_string()),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PushSummary {
    /// 新規に入った
    pub new: usize,
    /// リレーにすでにあった
    pub duplicate: usize,
    /// 拒否された（理由の種類ごと）
    pub rejected: BTreeMap<&'static str, usize>,
    /// 自分の署名ではないので送らなかった（gift wrap など）
    pub not_mine: usize,
    /// 上限か中断のために、まだ送っていない
    pub remaining: usize,
    /// 途中で止まった理由
    pub stopped: Option<String>,
}

/// `events` を並んでいる順に送る。新規が `max_new` 件になるか、続けられなくなったら止める
pub async fn push<S: EventSink>(
    sink: &S,
    me: &PublicKey,
    events: &[Event],
    max_new: usize,
    interval: Duration,
) -> PushSummary {
    let mine: Vec<&Event> = events.iter().filter(|e| e.pubkey == *me).collect();
    let mut summary = PushSummary {
        not_mine: events.len() - mine.len(),
        remaining: mine.len(),
        ..PushSummary::default()
    };

    for event in mine {
        if summary.new >= max_new {
            break;
        }
        // 応答が遅いリレーを余計に待たないように、待ち時間は送信と並行に数える
        let (reply, ()) = tokio::join!(sink.send(event), tokio::time::sleep(interval));
        match reply {
            Reply::New => summary.new += 1,
            Reply::Duplicate => summary.duplicate += 1,
            Reply::Rejected(reason) => {
                tracing::warn!(id = %event.id, kind = event.kind.as_u16(), reason, "拒否された");
                *summary.rejected.entry(reason).or_default() += 1;
            }
            Reply::Stop(reason) => {
                tracing::error!(id = %event.id, kind = event.kind.as_u16(), reason = %reason, "送信を止めた");
                summary.stopped = Some(reason);
                break;
            }
        }
        summary.remaining -= 1;
    }
    summary
}

impl PushSummary {
    pub fn log(&self, relay: &str) {
        tracing::info!(
            relay,
            new = self.new,
            duplicate = self.duplicate,
            rejected = self.rejected.values().sum::<usize>(),
            not_mine = self.not_mine,
            remaining = self.remaining,
            "送信の結果"
        );
    }

    /// `invalid` と `errors` は、R2 で検証に通らなかった件数と、読めなかった件数
    pub fn to_markdown(&self, relay: &str, invalid: usize, errors: usize) -> String {
        let mut out = format!("## push: {relay}\n\n| 項目 | 件数 |\n| --- | ---: |\n");
        let mut row = |name: &str, count: usize| {
            let _ = writeln!(out, "| {name} | {count} |");
        };
        row("新規に入った", self.new);
        row("すでにあった", self.duplicate);
        for (reason, count) in &self.rejected {
            row(&format!("拒否された（{reason}）"), *count);
        }
        row("自分の署名ではないので送らない", self.not_mine);
        row("まだ送っていない", self.remaining);
        row("R2 で検証に通らない", invalid);
        row("R2 から読めない", errors);
        if let Some(reason) = &self.stopped {
            let _ = writeln!(out, "\n途中で止まった: {reason}");
        } else if self.remaining > 0 {
            out.push_str("\n新規の上限に達した。もう一度動かすと続きから入る。\n");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use futures::{SinkExt, StreamExt};
    use nostr_sdk::prelude::*;

    use super::*;
    use crate::verify::test_support::*;

    /// 受け取ったものを覚えて `duplicate:` を返す、偽のリレー
    #[derive(Default)]
    struct FakeSink {
        stored: Mutex<Vec<EventId>>,
        /// このイベントには決まった応答を返す
        scripted: Vec<(EventId, Reply)>,
    }

    impl EventSink for FakeSink {
        async fn send(&self, event: &Event) -> Reply {
            if let Some((_, reply)) = self.scripted.iter().find(|(id, _)| *id == event.id) {
                return reply.clone();
            }
            let mut stored = self.stored.lock().unwrap();
            if stored.contains(&event.id) {
                return Reply::Duplicate;
            }
            stored.push(event.id);
            Reply::New
        }
    }

    fn notes(me: &Keys, n: u64) -> Vec<Event> {
        (0..n).map(|i| note(me, 1_000 + i)).collect()
    }

    #[test]
    fn classifies_ok_messages() {
        assert_eq!(classify(true, ""), Reply::New);
        assert_eq!(classify(true, "duplicate: have it"), Reply::Duplicate);
        assert_eq!(classify(true, "info: replaced"), Reply::New);
        assert_eq!(classify(false, "invalid: x"), Reply::Rejected("invalid"));
        assert_eq!(classify(false, "blocked: x"), Reply::Rejected("blocked"));
        assert_eq!(
            classify(false, "restricted: x"),
            Reply::Rejected("restricted")
        );
        for message in [
            "error: x",
            "rate-limited: x",
            "auth-required: x",
            "timeout",
            "invalid",
            "",
        ] {
            assert_eq!(classify(false, message), Reply::Stop(message.into()));
        }
    }

    #[tokio::test]
    async fn resumes_where_it_stopped_and_ends_with_zero_new() {
        let me = Keys::generate();
        let mut events = notes(&me, 5);
        events.push(giftwrap_to(&me.public_key(), 9_000));
        let sink = FakeSink::default();

        let mut results = Vec::new();
        for _ in 0..4 {
            let s = push(&sink, &me.public_key(), &events, 2, Duration::ZERO).await;
            assert_eq!(s.not_mine, 1);
            assert_eq!(s.stopped, None);
            results.push((s.new, s.duplicate, s.remaining));
        }
        assert_eq!(results, [(2, 0, 3), (2, 2, 1), (1, 4, 0), (0, 5, 0)]);

        // 渡した順のまま、自分のイベントだけが入っている
        let expected: Vec<EventId> = events[..5].iter().map(|e| e.id).collect();
        assert_eq!(*sink.stored.lock().unwrap(), expected);
    }

    #[tokio::test]
    async fn skips_rejected_events_but_stops_on_relay_errors() {
        let me = Keys::generate();
        let events = notes(&me, 5);
        let sink = FakeSink {
            scripted: vec![
                (events[1].id, Reply::Rejected("invalid")),
                (events[3].id, Reply::Stop("error: down".into())),
            ],
            ..FakeSink::default()
        };
        let s = push(&sink, &me.public_key(), &events, 100, Duration::ZERO).await;
        assert_eq!(s.new, 2);
        assert_eq!(s.rejected, BTreeMap::from([("invalid", 1)]));
        assert_eq!(s.stopped.as_deref(), Some("error: down"));
        // 止まったイベントは「まだ送っていない」に数える
        assert_eq!(s.remaining, 2);
        assert!(
            s.to_markdown("wss://r.example", 0, 0)
                .contains("途中で止まった: error: down")
        );
    }

    #[tokio::test]
    async fn keeps_the_interval_between_events() {
        let me = Keys::generate();
        let started = std::time::Instant::now();
        let interval = Duration::from_millis(30);
        push(
            &FakeSink::default(),
            &me.public_key(),
            &notes(&me, 4),
            100,
            interval,
        )
        .await;
        assert!(started.elapsed() >= interval * 4);
    }

    // ---- 本物の WebSocket を使うテスト ----

    /// kind ごとに決まった `OK` を返すリレーを立てる。kind 5 では何も答えずに切断する
    async fn scripted_relay() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut seen = HashSet::new();
            while let Some(Ok(message)) = ws.next().await {
                let Ok(text) = message.to_text() else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                    continue;
                };
                let id = value[1]["id"].as_str().unwrap().to_string();
                let (ok, reason) = match value[1]["kind"].as_u64().unwrap() {
                    5 => return,
                    6 => (false, "restricted: no"),
                    7 => (false, "rate-limited: slow down"),
                    _ if !seen.insert(id.clone()) => (true, "duplicate: have it"),
                    _ => (true, ""),
                };
                let reply = serde_json::json!(["OK", id, ok, reason]).to_string();
                ws.send(reply.into()).await.unwrap();
            }
        });
        url
    }

    #[tokio::test]
    async fn reads_ok_messages_from_a_websocket_relay() {
        let me = Keys::generate();
        let relay = RelaySource::connect(&scripted_relay().await, Duration::from_secs(5))
            .await
            .unwrap();
        let first = note(&me, 1);
        assert_eq!(relay.send(&first).await, Reply::New);
        assert_eq!(relay.send(&first).await, Reply::Duplicate);
        assert_eq!(
            relay.send(&event_at(&me, Kind::Repost, 2, vec![])).await,
            Reply::Rejected("restricted")
        );
        assert_eq!(
            relay.send(&event_at(&me, Kind::Reaction, 3, vec![])).await,
            Reply::Stop("rate-limited: slow down".into())
        );
        // 切断されたら止まる
        let reply = relay
            .send(&event_at(&me, Kind::EventDeletion, 4, vec![]))
            .await;
        assert!(matches!(reply, Reply::Stop(_)), "{reply:?}");
    }
}
