//! 取得したイベントの検証。次をすべて満たすものだけを保存の対象にする。
//!
//! 1. ID が正しい（NIP-01 のシリアライズから計算したハッシュが `id` と一致する）
//! 2. 署名が正しい（`sig` が `pubkey` に対して有効）
//! 3. どちらかのフィルタに本当に合っている（リレーはフィルタに合わないイベントを返すことがある）
//! 4. `created_at` が未来すぎない（現在時刻 + 1 時間以内）

use std::fmt;

use nostr_sdk::prelude::{Event, Kind, PublicKey, Timestamp};

/// 未来の `created_at` を許す幅（秒）
pub const MAX_FUTURE_SECS: u64 = 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rejection {
    InvalidId,
    InvalidSignature,
    NoMatchingFilter,
    TooFarInFuture,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidId => "ID が正しくない",
            Self::InvalidSignature => "署名が正しくない",
            Self::NoMatchingFilter => "どのフィルタにも合わない",
            Self::TooFarInFuture => "created_at が未来すぎる",
        })
    }
}

/// フィルタ A（authored）: `pubkey == 自分`
pub fn matches_authored(event: &Event, me: &PublicKey) -> bool {
    event.pubkey == *me
}

/// フィルタ B（giftwrap）: `kind == 1059` で、`p` タグのどれかが自分
pub fn matches_giftwrap(event: &Event, me: &PublicKey) -> bool {
    event.kind == Kind::GiftWrap && has_p_tag(event, me)
}

fn has_p_tag(event: &Event, me: &PublicKey) -> bool {
    let me = me.to_hex();
    event.tags.iter().any(|tag| {
        let values = tag.as_slice();
        values.first().map(String::as_str) == Some("p")
            && values.get(1).is_some_and(|v| v.eq_ignore_ascii_case(&me))
    })
}

/// イベントを検証する。`now` はテストで差し替えられるように引数で受け取る。
pub fn verify(event: &Event, me: &PublicKey, now: Timestamp) -> Result<(), Rejection> {
    if !event.verify_id() {
        return Err(Rejection::InvalidId);
    }
    if !event.verify_signature() {
        return Err(Rejection::InvalidSignature);
    }
    if !matches_authored(event, me) && !matches_giftwrap(event, me) {
        return Err(Rejection::NoMatchingFilter);
    }
    if event.created_at.as_secs() > now.as_secs().saturating_add(MAX_FUTURE_SECS) {
        return Err(Rejection::TooFarInFuture);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    //! テスト用のイベントを、その場で作った鍵で署名して作る（鍵をリポジトリに置かない）。
    use nostr_sdk::prelude::*;

    pub fn event_at(keys: &Keys, kind: Kind, created_at: u64, tags: Vec<Tag>) -> Event {
        EventBuilder::new(kind, format!("test {created_at}"))
            .tags(tags)
            .custom_created_at(Timestamp::from_secs(created_at))
            .finalize(keys)
            .unwrap()
    }

    pub fn note(keys: &Keys, created_at: u64) -> Event {
        event_at(keys, Kind::TextNote, created_at, vec![])
    }

    pub fn giftwrap_to(recipient: &PublicKey, created_at: u64) -> Event {
        // gift wrap は使い捨ての鍵で署名される
        event_at(
            &Keys::generate(),
            Kind::GiftWrap,
            created_at,
            vec![Tag::public_key(*recipient)],
        )
    }

    /// 署名済みのイベントの JSON の1項目を書き換える（改ざんの再現）
    pub fn tamper(event: &Event, field: &str, value: &str) -> Event {
        let mut json: serde_json::Value = serde_json::from_str(&event.as_json()).unwrap();
        json[field] = serde_json::Value::String(value.to_string());
        Event::from_json(json.to_string()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::*;

    use super::test_support::*;
    use super::*;

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn accepts_own_event() {
        let me = Keys::generate();
        let event = note(&me, NOW - 10);
        assert_eq!(
            verify(&event, &me.public_key(), Timestamp::from_secs(NOW)),
            Ok(())
        );
    }

    #[test]
    fn accepts_giftwrap_addressed_to_me() {
        let me = Keys::generate();
        let event = giftwrap_to(&me.public_key(), NOW - 10);
        assert_eq!(
            verify(&event, &me.public_key(), Timestamp::from_secs(NOW)),
            Ok(())
        );
    }

    #[test]
    fn rejects_tampered_id() {
        let me = Keys::generate();
        let event = note(&me, NOW - 10);
        let other = note(&me, NOW - 20);
        let tampered = tamper(&event, "id", &other.id.to_hex());
        assert_eq!(
            verify(&tampered, &me.public_key(), Timestamp::from_secs(NOW)),
            Err(Rejection::InvalidId)
        );
    }

    #[test]
    fn rejects_tampered_content() {
        // 中身を書き換えると、ID のハッシュが合わなくなる
        let me = Keys::generate();
        let event = note(&me, NOW - 10);
        let tampered = tamper(&event, "content", "changed");
        assert_eq!(
            verify(&tampered, &me.public_key(), Timestamp::from_secs(NOW)),
            Err(Rejection::InvalidId)
        );
    }

    #[test]
    fn rejects_tampered_signature() {
        let me = Keys::generate();
        let event = note(&me, NOW - 10);
        let other = note(&me, NOW - 20);
        let tampered = tamper(&event, "sig", &other.sig.to_string());
        assert_eq!(
            verify(&tampered, &me.public_key(), Timestamp::from_secs(NOW)),
            Err(Rejection::InvalidSignature)
        );
    }

    #[test]
    fn rejects_other_authors_event() {
        let me = Keys::generate();
        let someone = Keys::generate();
        let event = note(&someone, NOW - 10);
        assert_eq!(
            verify(&event, &me.public_key(), Timestamp::from_secs(NOW)),
            Err(Rejection::NoMatchingFilter)
        );
    }

    #[test]
    fn rejects_giftwrap_without_my_p_tag() {
        let me = Keys::generate();
        let without_p = event_at(&Keys::generate(), Kind::GiftWrap, NOW - 10, vec![]);
        let to_someone = giftwrap_to(&Keys::generate().public_key(), NOW - 10);
        for event in [without_p, to_someone] {
            assert_eq!(
                verify(&event, &me.public_key(), Timestamp::from_secs(NOW)),
                Err(Rejection::NoMatchingFilter)
            );
        }
    }

    #[test]
    fn rejects_p_tag_on_other_kinds() {
        // フィルタ B は kind 1059 だけ。他人が書いた、自分宛ての p タグ付きの投稿は対象外
        let me = Keys::generate();
        let mention = event_at(
            &Keys::generate(),
            Kind::TextNote,
            NOW - 10,
            vec![Tag::public_key(me.public_key())],
        );
        assert_eq!(
            verify(&mention, &me.public_key(), Timestamp::from_secs(NOW)),
            Err(Rejection::NoMatchingFilter)
        );
    }

    #[test]
    fn rejects_created_at_too_far_in_future() {
        let me = Keys::generate();
        let ok = note(&me, NOW + MAX_FUTURE_SECS);
        let too_far = note(&me, NOW + MAX_FUTURE_SECS + 1);
        assert_eq!(
            verify(&ok, &me.public_key(), Timestamp::from_secs(NOW)),
            Ok(())
        );
        assert_eq!(
            verify(&too_far, &me.public_key(), Timestamp::from_secs(NOW)),
            Err(Rejection::TooFarInFuture)
        );
    }
}
