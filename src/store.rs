//! R2 への保存と読み出し。
//!
//! - キーは `<pubkey_hex>/<kind>/<event_id>.json`。gift wrap も「自分の」pubkey の下に置く
//! - オブジェクトは変更しない。event id は中身のハッシュなので、キーが同じなら中身も同じ。
//!   書く前に HEAD で存在を確かめ、あれば書かない
//! - 削除は一切しない

use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::HashMap;
use std::future::Future;
#[cfg(test)]
use std::sync::Mutex;

use futures::StreamExt;
use nostr_sdk::prelude::{Event, PublicKey};
use thiserror::Error;

use crate::config::R2Env;

/// 同時に書き込む数
pub const WRITE_CONCURRENCY: usize = 8;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct StoreError(pub String);

/// オブジェクトの置き場所。テストではメモリ上の実装に差し替える。
pub trait Store: Sync {
    /// オブジェクトがあれば true。404 以外のエラーは Err
    fn exists(&self, key: &str) -> impl Future<Output = Result<bool, StoreError>> + Send;
    fn put(&self, key: &str, body: Vec<u8>) -> impl Future<Output = Result<(), StoreError>> + Send;
    /// prefix で始まるキーをすべて返す
    fn list(&self, prefix: &str) -> impl Future<Output = Result<Vec<String>, StoreError>> + Send;
    fn get(&self, key: &str) -> impl Future<Output = Result<Vec<u8>, StoreError>> + Send;
}

/// 自分の pubkey の下の prefix（`<pubkey_hex>/`）
pub fn owner_prefix(me: &PublicKey) -> String {
    format!("{}/", me.to_hex())
}

/// オブジェクトキー。pubkey は（gift wrap であっても）自分のもの
pub fn object_key(me: &PublicKey, event: &Event) -> String {
    format!(
        "{}{}/{}.json",
        owner_prefix(me),
        event.kind.as_u16(),
        event.id.to_hex()
    )
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SaveSummary {
    pub saved: usize,
    pub existing: usize,
    pub errors: usize,
    pub saved_by_kind: BTreeMap<u16, usize>,
}

enum SaveOutcome {
    Saved(u16),
    Existing,
    Error,
}

/// イベントを保存する。すでにあるものは書かない。
pub async fn save_events<S: Store>(store: &S, me: &PublicKey, events: &[Event]) -> SaveSummary {
    let outcomes: Vec<SaveOutcome> = futures::stream::iter(events)
        .map(|event| async move {
            let key = object_key(me, event);
            match store.exists(&key).await {
                Ok(true) => return SaveOutcome::Existing,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(key = %key, error = %e, "存在の確認（HEAD）に失敗した");
                    return SaveOutcome::Error;
                }
            }
            match store.put(&key, event.as_json().into_bytes()).await {
                Ok(()) => SaveOutcome::Saved(event.kind.as_u16()),
                Err(e) => {
                    tracing::warn!(key = %key, error = %e, "書き込みに失敗した");
                    SaveOutcome::Error
                }
            }
        })
        .buffer_unordered(WRITE_CONCURRENCY)
        .collect()
        .await;

    let mut summary = SaveSummary::default();
    for outcome in outcomes {
        match outcome {
            SaveOutcome::Saved(kind) => {
                summary.saved += 1;
                *summary.saved_by_kind.entry(kind).or_default() += 1;
            }
            SaveOutcome::Existing => summary.existing += 1,
            SaveOutcome::Error => summary.errors += 1,
        }
    }
    summary
}

// ---- R2（S3 互換 API） ----

pub struct R2Store {
    client: aws_sdk_s3::Client,
    bucket: String,
}

impl R2Store {
    pub fn new(env: &R2Env, bucket: &str) -> Self {
        use aws_sdk_s3::config::{
            BehaviorVersion, Credentials, Region, RequestChecksumCalculation,
            ResponseChecksumValidation,
        };

        let credentials = Credentials::new(
            env.access_key_id.clone(),
            env.secret_access_key.clone(),
            None,
            None,
            "nostr-backup",
        );
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("auto"))
            .endpoint_url(env.endpoint.clone())
            .credentials_provider(credentials)
            .force_path_style(true)
            // チェックサムは、API が必須にしているときだけ付ける（R2 は S3 の新しい既定値に全部は対応していないため）
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build();

        Self {
            client: aws_sdk_s3::Client::from_conf(config),
            bucket: bucket.to_string(),
        }
    }
}

fn describe<E>(err: aws_sdk_s3::error::SdkError<E>) -> StoreError
where
    E: std::error::Error + 'static,
{
    StoreError(aws_sdk_s3::error::DisplayErrorContext(err).to_string())
}

impl Store for R2Store {
    async fn exists(&self, key: &str) -> Result<bool, StoreError> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(err) => {
                if err.as_service_error().is_some_and(|e| e.is_not_found()) {
                    Ok(false)
                } else {
                    Err(describe(err))
                }
            }
        }
    }

    async fn put(&self, key: &str, body: Vec<u8>) -> Result<(), StoreError> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type("application/json")
            .body(body.into())
            .send()
            .await
            .map(|_| ())
            .map_err(describe)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        let mut keys = Vec::new();
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(describe)?;
            keys.extend(
                page.contents()
                    .iter()
                    .filter_map(|o| o.key().map(String::from)),
            );
        }
        Ok(keys)
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, StoreError> {
        let object = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(describe)?;
        let body = object
            .body
            .collect()
            .await
            .map_err(|e| StoreError(e.to_string()))?;
        Ok(body.into_bytes().to_vec())
    }
}

// ---- メモリ上の実装（テスト用） ----

#[cfg(test)]
#[derive(Default)]
pub struct MemoryStore {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    /// この prefix で始まるキーの操作を失敗させる（エラーの再現用）
    fail_prefix: Option<String>,
}

#[cfg(test)]
impl MemoryStore {
    pub fn failing(prefix: &str) -> Self {
        Self {
            objects: Mutex::default(),
            fail_prefix: Some(prefix.to_string()),
        }
    }

    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.objects.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    fn check(&self, key: &str) -> Result<(), StoreError> {
        match &self.fail_prefix {
            Some(prefix) if key.starts_with(prefix.as_str()) => {
                Err(StoreError("injected failure".into()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
impl Store for MemoryStore {
    async fn exists(&self, key: &str) -> Result<bool, StoreError> {
        self.check(key)?;
        Ok(self.objects.lock().unwrap().contains_key(key))
    }

    async fn put(&self, key: &str, body: Vec<u8>) -> Result<(), StoreError> {
        self.check(key)?;
        self.objects.lock().unwrap().insert(key.to_string(), body);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        let mut keys: Vec<String> = self
            .objects
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        keys.sort();
        Ok(keys)
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, StoreError> {
        self.check(key)?;
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or_else(|| StoreError(format!("not found: {key}")))
    }
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::*;

    use super::*;
    use crate::verify::test_support::*;

    #[test]
    fn key_format() {
        let me = Keys::generate();
        let event = note(&me, 1_700_000_000);
        assert_eq!(
            object_key(&me.public_key(), &event),
            format!("{}/1/{}.json", me.public_key().to_hex(), event.id.to_hex())
        );
    }

    #[test]
    fn giftwrap_key_uses_my_pubkey() {
        let me = Keys::generate();
        let wrap = giftwrap_to(&me.public_key(), 1_700_000_000);
        assert_ne!(wrap.pubkey, me.public_key());
        let key = object_key(&me.public_key(), &wrap);
        assert_eq!(
            key,
            format!(
                "{}/1059/{}.json",
                me.public_key().to_hex(),
                wrap.id.to_hex()
            )
        );
        assert!(!key.contains(&wrap.pubkey.to_hex()));
    }

    #[tokio::test]
    async fn saves_new_and_skips_existing() {
        let me = Keys::generate();
        let store = MemoryStore::default();
        let a = note(&me, 1_700_000_000);
        let b = note(&me, 1_700_000_001);
        let wrap = giftwrap_to(&me.public_key(), 1_700_000_002);

        let first = save_events(&store, &me.public_key(), &[a.clone(), wrap.clone()]).await;
        assert_eq!(first.saved, 2);
        assert_eq!(first.existing, 0);
        assert_eq!(first.errors, 0);
        assert_eq!(first.saved_by_kind, BTreeMap::from([(1, 1), (1059, 1)]));

        let second = save_events(&store, &me.public_key(), &[a.clone(), b.clone(), wrap]).await;
        assert_eq!(second.saved, 1);
        assert_eq!(second.existing, 2);
        assert_eq!(second.saved_by_kind, BTreeMap::from([(1, 1)]));

        // 中身は NIP-01 のイベントの JSON
        let body = store.get(&object_key(&me.public_key(), &b)).await.unwrap();
        let parsed = Event::from_json(&body).unwrap();
        assert_eq!(parsed, b);
        assert_eq!(store.keys().len(), 3);
    }

    #[tokio::test]
    async fn counts_store_errors() {
        let me = Keys::generate();
        let store = MemoryStore::failing(&owner_prefix(&me.public_key()));
        let summary = save_events(&store, &me.public_key(), &[note(&me, 1)]).await;
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.saved, 0);
    }
}
