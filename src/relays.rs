//! 取得元のリレーを決める。seed + 自分の kind 10002（NIP-65）+ kind 10050（NIP-17 の DM 受信リレー）。

use std::collections::BTreeSet;

use nostr_sdk::prelude::{Event, Kind, PublicKey, Timestamp};

use crate::verify;

/// URL を正規化する。`wss://` 以外（`ws://` も）は None。
/// - スキームとホストを小文字にする
/// - 末尾の `/` を除く
pub fn normalize_relay_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("wss") {
        return None;
    }
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, tail) = rest.split_at(host_end);
    if host.is_empty() || host.contains('@') {
        return None;
    }
    let mut url = format!("wss://{}{}", host.to_ascii_lowercase(), tail);
    while url.ends_with('/') {
        url.pop();
    }
    if url.len() <= "wss://".len() {
        return None;
    }
    Some(url)
}

/// kind 10002 の `r` タグのリレー（read / write のマーカーは区別しない）
pub fn nip65_relays(event: &Event) -> Vec<String> {
    tag_values(event, "r")
}

/// kind 10050 の `relay` タグのリレー
pub fn dm_relays(event: &Event) -> Vec<String> {
    tag_values(event, "relay")
}

fn tag_values(event: &Event, name: &str) -> Vec<String> {
    event
        .tags
        .iter()
        .filter_map(|tag| {
            let values = tag.as_slice();
            (values.first().map(String::as_str) == Some(name))
                .then(|| values.get(1).cloned())
                .flatten()
        })
        .collect()
}

/// 検証を通った、自分の指定 kind のイベントのうち最新のもの。
/// 同じ時刻なら id の小さいほう（NIP-01 の置き換え型イベントの決まり）
pub fn latest_of_kind<'a>(
    events: impl IntoIterator<Item = &'a Event>,
    me: &PublicKey,
    kind: Kind,
    now: Timestamp,
) -> Option<&'a Event> {
    events
        .into_iter()
        .filter(|e| e.kind == kind && e.pubkey == *me && verify::verify(e, me, now).is_ok())
        .min_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub relays: Vec<String>,
    /// max_relays で切り捨てたもの
    pub dropped: Vec<String>,
}

/// seed を優先し、残りは決まった順序（ソート順）で max_relays まで詰める
pub fn select_relays(
    seed: &[String],
    discovered: impl IntoIterator<Item = String>,
    max_relays: usize,
) -> Selection {
    let mut relays: Vec<String> = Vec::new();
    for url in seed.iter().filter_map(|u| normalize_relay_url(u)) {
        if !relays.contains(&url) {
            relays.push(url);
        }
    }
    let others: BTreeSet<String> = discovered
        .into_iter()
        .filter_map(|u| normalize_relay_url(&u))
        .filter(|u| !relays.contains(u))
        .collect();

    let mut dropped = Vec::new();
    for url in others {
        if relays.len() < max_relays {
            relays.push(url);
        } else {
            dropped.push(url);
        }
    }
    // seed だけで上限を超えることは、設定の検証で防いでいる
    relays.truncate(max_relays.max(seed.len()));
    Selection { relays, dropped }
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::*;

    use super::*;
    use crate::verify::test_support::*;

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn normalizes_urls() {
        assert_eq!(
            normalize_relay_url("WSS://Relay.Damus.IO/").as_deref(),
            Some("wss://relay.damus.io")
        );
        assert_eq!(
            normalize_relay_url(" wss://nos.lol ").as_deref(),
            Some("wss://nos.lol")
        );
        // パスの大文字小文字はそのまま
        assert_eq!(
            normalize_relay_url("wss://Example.com/Inbox//").as_deref(),
            Some("wss://example.com/Inbox")
        );
        assert_eq!(
            normalize_relay_url("wss://example.com:4443").as_deref(),
            Some("wss://example.com:4443")
        );
    }

    #[test]
    fn rejects_non_wss_urls() {
        for bad in [
            "ws://nos.lol",
            "https://nos.lol",
            "nos.lol",
            "wss://",
            "wss:///path",
            "wss://user@nos.lol",
            "wss://nos .lol",
            "",
        ] {
            assert_eq!(normalize_relay_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn parses_nip65_and_dm_relay_tags() {
        let me = Keys::generate();
        let relay_list = event_at(
            &me,
            Kind::RelayList,
            NOW,
            vec![
                Tag::parse(["r", "wss://read.example.com", "read"]).unwrap(),
                Tag::parse(["r", "wss://write.example.com", "write"]).unwrap(),
                Tag::parse(["r", "wss://both.example.com"]).unwrap(),
                Tag::parse(["relay", "wss://not-r.example.com"]).unwrap(),
            ],
        );
        assert_eq!(
            nip65_relays(&relay_list),
            vec![
                "wss://read.example.com",
                "wss://write.example.com",
                "wss://both.example.com"
            ]
        );

        let inbox = event_at(
            &me,
            Kind::InboxRelays,
            NOW,
            vec![
                Tag::parse(["relay", "wss://dm1.example.com"]).unwrap(),
                Tag::parse(["relay", "wss://dm2.example.com"]).unwrap(),
                Tag::parse(["r", "wss://not-relay.example.com"]).unwrap(),
            ],
        );
        assert_eq!(
            dm_relays(&inbox),
            vec!["wss://dm1.example.com", "wss://dm2.example.com"]
        );
    }

    #[test]
    fn picks_latest_valid_event_of_kind() {
        let me = Keys::generate();
        let old = event_at(&me, Kind::RelayList, NOW - 100, vec![]);
        let new = event_at(&me, Kind::RelayList, NOW - 10, vec![]);
        let other_kind = event_at(&me, Kind::InboxRelays, NOW, vec![]);
        let someone_else = event_at(&Keys::generate(), Kind::RelayList, NOW, vec![]);
        let forged = tamper(&new, "content", "forged");
        let events = [old, new.clone(), other_kind, someone_else, forged];

        let latest = latest_of_kind(
            &events,
            &me.public_key(),
            Kind::RelayList,
            Timestamp::from_secs(NOW),
        );
        assert_eq!(latest.map(|e| e.id), Some(new.id));
    }

    #[test]
    fn seeds_come_first_and_duplicates_are_removed() {
        let seed = vec![
            "wss://seed-b.example".to_string(),
            "wss://seed-a.example".to_string(),
        ];
        let discovered = vec![
            "wss://Seed-A.example/".to_string(),
            "wss://z.example".to_string(),
            "wss://m.example".to_string(),
            "wss://m.example/".to_string(),
            "ws://insecure.example".to_string(),
        ];
        let selection = select_relays(&seed, discovered, 20);
        assert_eq!(
            selection.relays,
            vec![
                "wss://seed-b.example",
                "wss://seed-a.example",
                "wss://m.example",
                "wss://z.example"
            ]
        );
        assert!(selection.dropped.is_empty());
    }

    #[test]
    fn truncates_at_max_relays_keeping_seeds() {
        let seed = vec![
            "wss://seed-z.example".to_string(),
            "wss://seed-y.example".to_string(),
        ];
        let discovered = vec![
            "wss://c.example".to_string(),
            "wss://a.example".to_string(),
            "wss://b.example".to_string(),
        ];
        let selection = select_relays(&seed, discovered, 3);
        assert_eq!(
            selection.relays,
            vec![
                "wss://seed-z.example",
                "wss://seed-y.example",
                "wss://a.example"
            ]
        );
        assert_eq!(
            selection.dropped,
            vec!["wss://b.example", "wss://c.example"]
        );
    }
}
