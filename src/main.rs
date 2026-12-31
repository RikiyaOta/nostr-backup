//! nostr-backup: Nostr の自分のイベントを外部リレーから R2 にバックアップする。
//! 秘密鍵（nsec）は扱わない。使うのは公開鍵だけ。

mod config;
mod export;
mod fetch;
mod push;
mod relays;
mod report;
mod run;
mod store;
mod verify;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::prelude::*;

use crate::config::{Config, R2Env};
use crate::report::Mode;
use crate::store::R2Store;

/// 終了コード
mod exit {
    pub const OK: u8 = 0;
    /// 設定・環境変数のエラー
    pub const CONFIG: u8 = 2;
    /// すべてのリレーで失敗した
    pub const ALL_RELAYS_FAILED: u8 = 3;
    /// R2 の読み書きでエラーがあった
    pub const STORE: u8 = 4;
    /// リレーへの送信が途中で止まった
    pub const PUSH: u8 = 5;
}

#[derive(Parser)]
#[command(
    version,
    about = "Nostr の自分のイベントを外部リレーから R2 にバックアップする"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// リレーからイベントを取得して R2 に保存する
    Run {
        #[arg(long, value_enum)]
        mode: ModeArg,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
        /// 取得と検証まで行い、R2 には書き込まない（R2 の環境変数は不要）
        #[arg(long)]
        dry_run: bool,
    },
    /// R2 にある自分のイベントを JSONL で書き出す
    Export {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
        /// この kind だけを書き出す（複数指定できる）
        #[arg(long = "kind")]
        kinds: Vec<u16>,
    },
    /// R2 にある自分のイベントを、1つのリレーに古い順に送る
    Push {
        /// 送り先のリレー（wss:// だけ）
        #[arg(long)]
        to: String,
        /// 新規に入った件数がこれに達したら止める。もう一度動かせば続きから入る
        #[arg(long, default_value_t = 2000)]
        max_new: usize,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    /// window_days だけ遡る
    Daily,
    /// 全期間
    Sweep,
}

fn init_logging() {
    // nostr-sdk のログは止める。不正なイベントを受け取ったときなどに、イベントの content を含むメッセージをそのまま出すため
    let filter = Targets::new()
        .with_default(LevelFilter::WARN)
        .with_target("nostr_backup", LevelFilter::INFO)
        .with_target("nostr_sdk", LevelFilter::OFF)
        .with_target("nostr", LevelFilter::OFF)
        .with_target("nostr_database", LevelFilter::OFF)
        .with_target("nostr_gossip", LevelFilter::OFF)
        .with_target("async_wsocket", LevelFilter::OFF)
        .with_target("tungstenite", LevelFilter::OFF)
        .with_target("tokio_tungstenite", LevelFilter::OFF);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal())
                .with_target(false),
        )
        .with(filter)
        .init();
}

/// rustls（TLS）が使う暗号処理の実装を、プロセス全体の既定として選ぶ。
///
/// rustls 0.23 は、`ring` と `aws-lc-rs` の両方の feature が有効だと、既定の実装を自動では決められず、
/// 最初の TLS 接続で panic する。このツールでは、nostr-sdk（async-wsocket）が `ring` を、
/// aws-sdk-s3（aws-smithy-http-client）が `aws-lc-rs` を有効にするので、両方が入る。
/// nostr-sdk の既定に合わせて `ring` を選ぶ。すでに選ばれていれば何もしない。
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    install_crypto_provider();
    init_logging();
    ExitCode::from(match cli.command {
        Command::Run {
            mode,
            config,
            dry_run,
        } => run_command(mode, &config, dry_run).await,
        Command::Export { out, config, kinds } => export_command(&out, &config, &kinds).await,
        Command::Push {
            to,
            max_new,
            config,
        } => push_command(&to, max_new, &config).await,
    })
}

fn load_config(path: &std::path::Path) -> Option<Config> {
    match Config::load(path) {
        Ok(config) => Some(config),
        Err(e) => {
            tracing::error!("{e}");
            None
        }
    }
}

fn load_store(config: &Config) -> Option<R2Store> {
    match R2Env::from_env() {
        Ok(env) => Some(R2Store::new(&env, &config.storage.bucket)),
        Err(e) => {
            tracing::error!("{e}");
            None
        }
    }
}

async fn run_command(mode: ModeArg, config_path: &std::path::Path, dry_run: bool) -> u8 {
    let Some(config) = load_config(config_path) else {
        return exit::CONFIG;
    };
    let mode = match mode {
        ModeArg::Daily => Mode::Daily,
        ModeArg::Sweep => Mode::Sweep,
    };

    let report = if dry_run {
        run::run::<R2Store>(&config, mode, None).await
    } else {
        let Some(store) = load_store(&config) else {
            return exit::CONFIG;
        };
        run::run(&config, mode, Some(&store)).await
    };

    report.log();
    report.write_step_summary();

    if report.totals.store_errors > 0 {
        tracing::error!(
            errors = report.totals.store_errors,
            "R2 の読み書きでエラーがあった"
        );
        exit::STORE
    } else if !report.any_relay_fully_succeeded() {
        tracing::error!("両方のフィルタが成功したリレーが1つもなかった");
        exit::ALL_RELAYS_FAILED
    } else {
        exit::OK
    }
}

async fn export_command(out: &std::path::Path, config_path: &std::path::Path, kinds: &[u16]) -> u8 {
    let Some(config) = load_config(config_path) else {
        return exit::CONFIG;
    };
    let Some(store) = load_store(&config) else {
        return exit::CONFIG;
    };
    let file = match std::fs::File::create(out) {
        Ok(file) => file,
        Err(e) => {
            tracing::error!(path = %out.display(), error = %e, "出力先を作れない");
            return exit::CONFIG;
        }
    };
    let mut writer = std::io::BufWriter::new(file);
    match export::export(&store, &config.pubkey, kinds, &mut writer).await {
        Ok(summary) => {
            tracing::info!(
                path = %out.display(),
                written = summary.written,
                invalid = summary.invalid,
                errors = summary.errors,
                "書き出した"
            );
            if summary.invalid > 0 || summary.errors > 0 {
                exit::STORE
            } else {
                exit::OK
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "書き出しに失敗した");
            exit::STORE
        }
    }
}

async fn push_command(to: &str, max_new: usize, config_path: &std::path::Path) -> u8 {
    let Some(config) = load_config(config_path) else {
        return exit::CONFIG;
    };
    let Some(url) = relays::normalize_relay_url(to) else {
        tracing::error!("--to には wss:// の URL を指定する");
        return exit::CONFIG;
    };
    let Some(store) = load_store(&config) else {
        return exit::CONFIG;
    };
    let loaded = match export::load(&store, &config.pubkey, &[]).await {
        Ok(loaded) => loaded,
        Err(e) => {
            tracing::error!(error = %e, "R2 から読み出せない");
            return exit::STORE;
        }
    };
    let timeout = std::time::Duration::from_secs(config.fetch.req_timeout_secs);
    let relay = match fetch::RelaySource::connect(&url, timeout).await {
        Ok(relay) => relay,
        Err(e) => {
            tracing::error!(relay = %url, error = %e, "リレーに接続できない");
            return exit::PUSH;
        }
    };
    let summary = push::push(
        &relay,
        &config.pubkey,
        &loaded.events,
        max_new,
        push::SEND_INTERVAL,
    )
    .await;
    relay.disconnect();
    report::append_step_summary(&summary.to_markdown(&url, loaded.invalid, loaded.errors));
    summary.log(&url);

    if summary.stopped.is_some() {
        exit::PUSH
    } else if loaded.invalid > 0 || loaded.errors > 0 {
        tracing::error!(
            invalid = loaded.invalid,
            errors = loaded.errors,
            "R2 に、読めないか検証に通らないオブジェクトがあった"
        );
        exit::STORE
    } else {
        exit::OK
    }
}

#[cfg(test)]
mod tests {
    use super::install_crypto_provider;

    // 既定の実装が選ばれていないと、TLS の設定を作る時点で panic する（初回の sweep で実際に起きた）
    #[test]
    fn 既定の暗号処理の実装を選べば_tls_の設定を作れる() {
        install_crypto_provider();
        // 2 回呼んでも panic しない
        install_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        let _ = rustls::ClientConfig::builder();
    }
}
