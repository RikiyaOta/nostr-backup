//! config.toml と環境変数の読み込み。
//!
//! 設定ファイルには公開してよい値だけを置く。R2 の鍵は環境変数から読み、ログや Debug 出力に出さない。

use std::fmt;
use std::path::Path;

use nostr_sdk::prelude::PublicKey;
use serde::Deserialize;
use thiserror::Error;

use crate::relays::normalize_relay_url;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("設定ファイル {path} を読めない: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("設定ファイルの形式が正しくない: {0}")]
    Parse(String),
    #[error("設定の値が正しくない: {0}")]
    Invalid(String),
    #[error("環境変数が設定されていない: {}", .0.join(", "))]
    MissingEnv(Vec<&'static str>),
}

/// 検証済みの設定
#[derive(Debug, Clone)]
pub struct Config {
    pub pubkey: PublicKey,
    pub relays: RelaysConfig,
    pub fetch: FetchConfig,
    pub storage: StorageConfig,
}

#[derive(Debug, Clone)]
pub struct RelaysConfig {
    /// 正規化済みの seed リレー（設定の順番のまま、重複は除く）
    pub seed: Vec<String>,
    pub use_nip65: bool,
    pub use_dm_relays: bool,
    pub max_relays: usize,
}

#[derive(Debug, Clone)]
pub struct FetchConfig {
    pub window_days: u64,
    pub page_limit: usize,
    pub max_pages: usize,
    pub req_timeout_secs: u64,
    pub concurrency: usize,
}

#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub bucket: String,
}

// ---- ファイルの形（未知のキーはエラーにして、書き間違いに気づけるようにする） ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    pubkey: String,
    relays: RawRelays,
    #[serde(default)]
    fetch: RawFetch,
    storage: RawStorage,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRelays {
    seed: Vec<String>,
    #[serde(default = "default_true")]
    use_nip65: bool,
    #[serde(default = "default_true")]
    use_dm_relays: bool,
    #[serde(default = "default_max_relays")]
    max_relays: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawFetch {
    window_days: i64,
    page_limit: i64,
    max_pages: i64,
    req_timeout_secs: i64,
    concurrency: i64,
}

impl Default for RawFetch {
    fn default() -> Self {
        Self {
            window_days: 7,
            page_limit: 500,
            max_pages: 200,
            req_timeout_secs: 20,
            concurrency: 5,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStorage {
    bucket: String,
}

fn default_true() -> bool {
    true
}

fn default_max_relays() -> i64 {
    20
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;

        let pubkey = parse_pubkey(&raw.pubkey)?;

        if raw.relays.seed.is_empty() {
            return Err(ConfigError::Invalid(
                "relays.seed に1つ以上のリレーを書くこと".into(),
            ));
        }
        let mut seed: Vec<String> = Vec::new();
        for url in &raw.relays.seed {
            let normalized = normalize_relay_url(url).ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "relays.seed の {url:?} は wss:// で始まる URL にすること"
                ))
            })?;
            if !seed.contains(&normalized) {
                seed.push(normalized);
            }
        }

        let max_relays = positive("relays.max_relays", raw.relays.max_relays)?;
        if max_relays < seed.len() {
            return Err(ConfigError::Invalid(format!(
                "relays.max_relays（{max_relays}）は seed の数（{}）以上にすること",
                seed.len()
            )));
        }

        let fetch = FetchConfig {
            window_days: positive("fetch.window_days", raw.fetch.window_days)? as u64,
            page_limit: positive("fetch.page_limit", raw.fetch.page_limit)?,
            max_pages: positive("fetch.max_pages", raw.fetch.max_pages)?,
            req_timeout_secs: positive("fetch.req_timeout_secs", raw.fetch.req_timeout_secs)?
                as u64,
            concurrency: positive("fetch.concurrency", raw.fetch.concurrency)?,
        };

        let bucket = raw.storage.bucket.trim().to_string();
        if bucket.is_empty() {
            return Err(ConfigError::Invalid("storage.bucket を書くこと".into()));
        }

        Ok(Self {
            pubkey,
            relays: RelaysConfig {
                seed,
                use_nip65: raw.relays.use_nip65,
                use_dm_relays: raw.relays.use_dm_relays,
                max_relays,
            },
            fetch,
            storage: StorageConfig { bucket },
        })
    }
}

/// npub 形式と hex 形式（64 文字）だけを受け付ける
pub fn parse_pubkey(value: &str) -> Result<PublicKey, ConfigError> {
    let value = value.trim();
    let parsed = if value.starts_with("npub1") {
        PublicKey::parse(value).ok()
    } else if value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        PublicKey::from_hex(value).ok()
    } else {
        None
    };
    parsed.ok_or_else(|| {
        ConfigError::Invalid(format!(
            "pubkey {value:?} は npub 形式か、64 文字の hex 形式にすること"
        ))
    })
}

fn positive(name: &str, value: i64) -> Result<usize, ConfigError> {
    if value <= 0 {
        return Err(ConfigError::Invalid(format!(
            "{name} は正の整数にすること（{value}）"
        )));
    }
    usize::try_from(value).map_err(|_| ConfigError::Invalid(format!("{name} が大きすぎる")))
}

// ---- R2 の接続情報（環境変数） ----

pub const ENV_R2_ENDPOINT: &str = "R2_ENDPOINT";
pub const ENV_R2_ACCESS_KEY_ID: &str = "R2_ACCESS_KEY_ID";
pub const ENV_R2_SECRET_ACCESS_KEY: &str = "R2_SECRET_ACCESS_KEY";

/// R2 の接続情報。Debug でも値を出さない。
#[derive(Clone)]
pub struct R2Env {
    pub endpoint: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl fmt::Debug for R2Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("R2Env")
            .field("endpoint", &"(redacted)")
            .field("access_key_id", &"(redacted)")
            .field("secret_access_key", &"(redacted)")
            .finish()
    }
}

impl R2Env {
    /// 環境変数から読む。AWS SDK の認証情報チェーンには頼らない。
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |name: &'static str, missing: &mut Vec<&'static str>| match lookup(name)
            .map(|v| v.trim().to_string())
        {
            Some(v) if !v.is_empty() => v,
            _ => {
                missing.push(name);
                String::new()
            }
        };
        let mut missing = Vec::new();
        let endpoint = get(ENV_R2_ENDPOINT, &mut missing);
        let access_key_id = get(ENV_R2_ACCESS_KEY_ID, &mut missing);
        let secret_access_key = get(ENV_R2_SECRET_ACCESS_KEY, &mut missing);
        if !missing.is_empty() {
            return Err(ConfigError::MissingEnv(missing));
        }
        if !endpoint.starts_with("https://") {
            return Err(ConfigError::Invalid(format!(
                "{ENV_R2_ENDPOINT} は https:// で始まる URL にすること"
            )));
        }
        Ok(Self {
            endpoint,
            access_key_id,
            secret_access_key,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use nostr_sdk::prelude::{Keys, ToBech32};

    fn hex_and_npub() -> (String, String) {
        let pubkey = Keys::generate().public_key();
        (pubkey.to_hex(), pubkey.to_bech32().unwrap())
    }

    fn config_with(pubkey: &str, extra: &str) -> String {
        format!(
            r#"
pubkey = "{pubkey}"

[relays]
seed = ["wss://relay.damus.io", "wss://nos.lol"]
{extra}

[storage]
bucket = "nostr-backup-data"
"#
        )
    }

    #[test]
    fn parses_minimal_config_with_defaults() {
        let (hex, npub) = hex_and_npub();
        let config = Config::parse(&config_with(&npub, "")).unwrap();
        assert_eq!(config.pubkey.to_hex(), hex);
        assert_eq!(
            config.relays.seed,
            vec!["wss://relay.damus.io", "wss://nos.lol"]
        );
        assert!(config.relays.use_nip65);
        assert!(config.relays.use_dm_relays);
        assert_eq!(config.relays.max_relays, 20);
        assert_eq!(config.fetch.window_days, 7);
        assert_eq!(config.fetch.page_limit, 500);
        assert_eq!(config.fetch.max_pages, 200);
        assert_eq!(config.fetch.req_timeout_secs, 20);
        assert_eq!(config.fetch.concurrency, 5);
        assert_eq!(config.storage.bucket, "nostr-backup-data");
    }

    #[test]
    fn accepts_npub_and_hex() {
        let (hex, npub) = hex_and_npub();
        let a = Config::parse(&config_with(&npub, "")).unwrap();
        let b = Config::parse(&config_with(&hex, "")).unwrap();
        assert_eq!(a.pubkey, b.pubkey);
    }

    #[test]
    fn rejects_invalid_pubkeys() {
        for bad in [
            "npub1invalid",
            "nsec1abc",
            "3bf0c63f",
            "zzf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d",
            "",
        ] {
            let err = Config::parse(&config_with(bad, "")).unwrap_err();
            assert!(matches!(err, ConfigError::Invalid(_)), "{bad}: {err}");
        }
    }

    #[test]
    fn reads_all_values() {
        let (hex, _) = hex_and_npub();
        let text = format!(
            r#"
pubkey = "{hex}"

[relays]
seed = ["WSS://Relay.Example.com/", "wss://relay.example.com"]
use_nip65 = false
use_dm_relays = false
max_relays = 3

[fetch]
window_days = 10
page_limit = 100
max_pages = 5
req_timeout_secs = 3
concurrency = 2

[storage]
bucket = "b"
"#
        );
        let config = Config::parse(&text).unwrap();
        assert_eq!(config.relays.seed, vec!["wss://relay.example.com"]);
        assert!(!config.relays.use_nip65);
        assert!(!config.relays.use_dm_relays);
        assert_eq!(config.relays.max_relays, 3);
        assert_eq!(config.fetch.window_days, 10);
        assert_eq!(config.fetch.page_limit, 100);
        assert_eq!(config.fetch.max_pages, 5);
        assert_eq!(config.fetch.req_timeout_secs, 3);
        assert_eq!(config.fetch.concurrency, 2);
    }

    #[test]
    fn rejects_missing_required_fields() {
        let (hex, _) = hex_and_npub();
        let no_pubkey = r#"
[relays]
seed = ["wss://nos.lol"]
[storage]
bucket = "b"
"#;
        assert!(matches!(
            Config::parse(no_pubkey),
            Err(ConfigError::Parse(_))
        ));

        let no_seed =
            format!("pubkey = \"{hex}\"\n[relays]\nmax_relays = 3\n[storage]\nbucket = \"b\"\n");
        assert!(matches!(
            Config::parse(&no_seed),
            Err(ConfigError::Parse(_))
        ));

        let no_storage = format!("pubkey = \"{hex}\"\n[relays]\nseed = [\"wss://nos.lol\"]\n");
        assert!(matches!(
            Config::parse(&no_storage),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn rejects_invalid_values() {
        let (hex, _) = hex_and_npub();
        let cases = [
            "seed = []".to_string(),
            "seed = [\"ws://nos.lol\"]".to_string(),
            "seed = [\"https://nos.lol\"]".to_string(),
        ];
        for relays in cases {
            let text =
                format!("pubkey = \"{hex}\"\n[relays]\n{relays}\n[storage]\nbucket = \"b\"\n");
            assert!(
                matches!(Config::parse(&text), Err(ConfigError::Invalid(_))),
                "{relays}"
            );
        }

        for fetch in [
            "window_days = 0",
            "page_limit = -1",
            "max_pages = 0",
            "req_timeout_secs = 0",
            "concurrency = 0",
        ] {
            let text = config_with(&hex, &format!("\n[fetch]\n{fetch}"));
            assert!(
                matches!(Config::parse(&text), Err(ConfigError::Invalid(_))),
                "{fetch}"
            );
        }

        let too_few = config_with(&hex, "max_relays = 1");
        assert!(matches!(
            Config::parse(&too_few),
            Err(ConfigError::Invalid(_))
        ));

        let empty_bucket = format!(
            "pubkey = \"{hex}\"\n[relays]\nseed = [\"wss://nos.lol\"]\n[storage]\nbucket = \" \"\n"
        );
        assert!(matches!(
            Config::parse(&empty_bucket),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn rejects_unknown_keys() {
        let (hex, _) = hex_and_npub();
        let text = config_with(&hex, "use_nip_65 = true");
        assert!(matches!(Config::parse(&text), Err(ConfigError::Parse(_))));
    }

    #[test]
    fn r2_env_reports_all_missing_variables() {
        let err = R2Env::from_lookup(|_| None).unwrap_err();
        match err {
            ConfigError::MissingEnv(names) => assert_eq!(
                names,
                vec![
                    ENV_R2_ENDPOINT,
                    ENV_R2_ACCESS_KEY_ID,
                    ENV_R2_SECRET_ACCESS_KEY
                ]
            ),
            other => panic!("{other}"),
        }
    }

    #[test]
    fn r2_env_debug_does_not_show_values() {
        let env = R2Env::from_lookup(|name| match name {
            ENV_R2_ENDPOINT => Some("https://example.r2.cloudflarestorage.com".into()),
            ENV_R2_ACCESS_KEY_ID => Some("key-id-value".into()),
            ENV_R2_SECRET_ACCESS_KEY => Some("secret-value".into()),
            _ => None,
        })
        .unwrap();
        let debug = format!("{env:?}");
        assert!(!debug.contains("key-id-value"));
        assert!(!debug.contains("secret-value"));
        assert!(!debug.contains("example"));
    }
}
