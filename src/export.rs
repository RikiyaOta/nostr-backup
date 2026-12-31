//! R2 にある自分の pubkey 配下の全オブジェクトを読み、1行1イベントの JSONL を出す。
//! `created_at` の昇順（同じ時刻なら id の順）。strfry への import や、nak などでの再送信に使う。

use std::io::Write;

use futures::StreamExt;
use nostr_sdk::prelude::{Event, PublicKey, Timestamp};

use crate::store::{Store, object_key, owner_prefix};
use crate::verify;

/// 同時に読み出す数
const READ_CONCURRENCY: usize = 16;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExportSummary {
    pub written: usize,
    /// 読めたが、検証に通らなかった（または置き場所が中身と合わない）オブジェクト
    pub invalid: usize,
    /// 読み出しに失敗したオブジェクト
    pub errors: usize,
}

enum Loaded {
    Ok(Box<Event>),
    Invalid,
    Error,
}

/// R2 から読み、検証に通ったイベント。`created_at` の昇順（同じ時刻なら id の順）
#[derive(Debug, Default)]
pub struct LoadedEvents {
    pub events: Vec<Event>,
    /// 読めたが、検証に通らなかった（または置き場所が中身と合わない）オブジェクト
    pub invalid: usize,
    /// 読み出しに失敗したオブジェクト
    pub errors: usize,
}

pub async fn export<S: Store, W: Write>(
    store: &S,
    me: &PublicKey,
    kinds: &[u16],
    out: &mut W,
) -> anyhow::Result<ExportSummary> {
    let loaded = load(store, me, kinds).await?;
    for event in &loaded.events {
        writeln!(out, "{}", event.as_json())?;
    }
    out.flush()?;
    Ok(ExportSummary {
        written: loaded.events.len(),
        invalid: loaded.invalid,
        errors: loaded.errors,
    })
}

/// 自分の pubkey 配下のイベントをすべて読む。`kinds` が空でなければ、その kind だけを読む
pub async fn load<S: Store>(
    store: &S,
    me: &PublicKey,
    kinds: &[u16],
) -> anyhow::Result<LoadedEvents> {
    let prefixes: Vec<String> = if kinds.is_empty() {
        vec![owner_prefix(me)]
    } else {
        let mut kinds = kinds.to_vec();
        kinds.sort_unstable();
        kinds.dedup();
        kinds
            .iter()
            .map(|k| format!("{}{k}/", owner_prefix(me)))
            .collect()
    };

    let mut keys = Vec::new();
    for prefix in &prefixes {
        keys.extend(store.list(prefix).await?);
    }
    tracing::info!(objects = keys.len(), "読み出すオブジェクトを数えた");

    let loaded: Vec<Loaded> = futures::stream::iter(keys)
        .map(|key| async move {
            let body = match store.get(&key).await {
                Ok(body) => body,
                Err(e) => {
                    tracing::warn!(key = %key, error = %e, "読み出しに失敗した");
                    return Loaded::Error;
                }
            };
            let event = match Event::from_json(&body) {
                Ok(event) => event,
                Err(_) => {
                    tracing::warn!(key = %key, "イベントとして読めない");
                    return Loaded::Invalid;
                }
            };
            // 時刻の検査は保存時に済んでいるので、ここでは id・署名・フィルタだけを見る
            if let Err(reason) = verify::verify(&event, me, Timestamp::max()) {
                tracing::warn!(key = %key, reason = %reason, "検証に通らない");
                return Loaded::Invalid;
            }
            if object_key(me, &event) != key {
                tracing::warn!(key = %key, id = %event.id, "置き場所が中身と合わない");
                return Loaded::Invalid;
            }
            Loaded::Ok(Box::new(event))
        })
        .buffer_unordered(READ_CONCURRENCY)
        .collect()
        .await;

    let mut summary = LoadedEvents::default();
    for item in loaded {
        match item {
            Loaded::Ok(event) => summary.events.push(*event),
            Loaded::Invalid => summary.invalid += 1,
            Loaded::Error => summary.errors += 1,
        }
    }

    summary
        .events
        .sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::*;

    use super::*;
    use crate::store::{MemoryStore, save_events};
    use crate::verify::test_support::*;

    async fn setup() -> (Keys, MemoryStore, Vec<Event>) {
        let me = Keys::generate();
        let store = MemoryStore::default();
        let events = vec![
            note(&me, 3_000),
            event_at(&me, Kind::Reaction, 1_000, vec![]),
            giftwrap_to(&me.public_key(), 2_000),
            note(&me, 1_000),
        ];
        save_events(&store, &me.public_key(), &events).await;
        (me, store, events)
    }

    fn lines(out: &[u8]) -> Vec<Event> {
        String::from_utf8(out.to_vec())
            .unwrap()
            .lines()
            .map(|l| Event::from_json(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn exports_in_created_at_order() {
        let (me, store, events) = setup().await;
        let mut out = Vec::new();
        let summary = export(&store, &me.public_key(), &[], &mut out)
            .await
            .unwrap();
        assert_eq!(summary.written, 4);
        assert_eq!(summary.invalid, 0);

        let got = lines(&out);
        let times: Vec<u64> = got.iter().map(|e| e.created_at.as_secs()).collect();
        assert_eq!(times, vec![1_000, 1_000, 2_000, 3_000]);
        // 同じ時刻なら id の順
        assert!(got[0].id < got[1].id);
        for event in &got {
            assert!(event.verify().is_ok());
            assert!(events.contains(event));
        }
    }

    #[tokio::test]
    async fn filters_by_kind() {
        let (me, store, _) = setup().await;
        let mut out = Vec::new();
        let summary = export(&store, &me.public_key(), &[1059, 7], &mut out)
            .await
            .unwrap();
        assert_eq!(summary.written, 2);
        let kinds: Vec<u16> = lines(&out).iter().map(|e| e.kind.as_u16()).collect();
        assert_eq!(kinds, vec![7, 1059]);
    }

    #[tokio::test]
    async fn skips_and_counts_invalid_objects() {
        let (me, store, events) = setup().await;
        // 中身と置き場所が合わないオブジェクトと、改ざんされたオブジェクト
        let moved = format!(
            "{}1/{}.json",
            owner_prefix(&me.public_key()),
            "0".repeat(64)
        );
        store
            .put(&moved, events[0].as_json().into_bytes())
            .await
            .unwrap();
        let forged = tamper(&events[3], "content", "forged");
        store
            .put(
                &object_key(&me.public_key(), &events[3]),
                forged.as_json().into_bytes(),
            )
            .await
            .unwrap();

        let mut out = Vec::new();
        let summary = export(&store, &me.public_key(), &[], &mut out)
            .await
            .unwrap();
        assert_eq!(summary.written, 3);
        assert_eq!(summary.invalid, 2);
    }
}
