# AI エージェント向けルール

このリポジトリは、Nostr の自分のイベントを外部リレーから Cloudflare R2 にバックアップするバッチ `nostr-backup` と、その実行に必要な Terraform と GitHub Actions を置いている。

作業の前に、次のものを読むこと。

- このリポジトリの [README](README.md)
- インフラの土台を管理している platform リポジトリの [AGENTS.md](https://github.com/RikiyaOta/platform/blob/main/AGENTS.md)

## 絶対に守ること

- **公開リポジトリなので、秘密や個人情報をコミットしない。** コード、PR、Actions のログはすべて誰でも見られる。
- **nsec（秘密鍵）を扱わない。** このツールは公開鍵しか使わない。コード、設定、Secrets のどこにも nsec を置かない。nsec を求める機能も作らない。
- **`infra/terraform/` で秘密を作らない。** 次のものは書かない。
  - `cloudflare_account_token`、`cloudflare_api_token`、`random_password` など、秘密を作るリソース
  - 秘密を出す `output`
  - `data "external"`、`local-exec`、`remote-exec`、`http` data source
  - バケットのライフサイクルルール（自動で消える設定）
- **backup / sweep / push のジョブに渡す鍵は `BACKUP_R2_*` だけにする。** `TERRAFORM_CLOUDFLARE_API_TOKEN` と `TFSTATE_R2_*` は Terraform の plan / apply だけで使う。日次処理では外部のクレートが動くので、依存が乗っ取られても、被害がバックアップ用バケットの範囲で収まるようにするため。
- **イベントの content をログ、サマリ、artifact に出さない。** 出してよいのは id、kind、件数、リレーの URL まで。artifact は作らない（公開リポジトリの artifact は誰でもダウンロードできる）。
- **R2 のオブジェクトを消さない。** kind 5（削除リクエスト）を受け取っても、対象のイベントは消さない。

## 作業の進め方

- **`.github/workflows/` を push できるかは、動かし方で変わる。** 公式の Claude GitHub App 経由（web 版の Claude Code など）なら push できるので、自分で push して PR を作る。自作の AI 用 App は Workflows 権限がなく拒否されるので、変更はコミットまでにして、push は本人に依頼する。
- **`.github/` を変更する場合は、PR の説明の冒頭でそのことを明記する。**
- **新しい provider、依存クレート、action を追加する場合は、PR の説明で理由を書く。**
- **`infra/terraform/` を変える PR には、期待する plan の内容（追加・変更・削除の件数と対象）を書く。** `destroy` や `replace` が起きる場合は、その理由を書く。
- **`terraform apply` は、削除か作り直しがあると何も変えずに止まる。** 意図どおりなら、オーナーが `terraform-apply.yml` を手動で実行し、`allow_destroy` にチェックを付ける。AI は `allow_destroy` を使わず、止まった理由と対象のリソースを本人に伝える。
- 1 つの PR では 1 つの目的だけを扱う。

## ツールと依存

- ツール（Rust、Terraform）は mise で管理する。バージョンは `mise.toml` で固定し、変えたら `mise lock --platform linux-x64` で `mise.lock` を更新する。
- 公開から 3 日たっていないバージョンは選ばない（`mise.toml` の `minimum_release_age` と同じ考え方）。クレートも同じにする。
- action はタグで書き、`gh actions-lock` で `.github/workflows/actions.lock` を更新する。中身を自分で考えて書き換えない。
- `gh actions-lock` を実行できない環境（web 版の Claude Code など）では、ワークフローの変更を PR に push する。CI の `actions-lock` が公式ツールで生成してログに出すので、その中身を変えずにコミットし、ログの SHA-256 と同じことを確かめる。
- 確認は `cargo fmt --check`、`cargo clippy --locked --all-targets -- -D warnings`、`cargo test --locked`、`terraform fmt -check -recursive infra/terraform`。
