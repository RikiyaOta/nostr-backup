# nostr-backup

Nostr の自分のイベントを外部リレーから Cloudflare R2 にバックアップするバッチ。

自分の Nostr のデータは、他人が公開している外部リレーにしか存在しない。そこで、自分に関係するイベントを GitHub Actions で定期的に吸い出し、R2 のバケット `nostr-backup-data` に 1 イベント 1 オブジェクトで保存する。Nostr のイベントは署名済みの JSON なので、保存先はただの置き場でよい。復元は、イベントを任意のリレーに送り直すだけで済む（`push`）。

このリポジトリは公開されている。コード、PR、Actions のログはすべて誰でも見られる。

## 何をバックアップするか

| 対象 | フィルタ | 中身 |
| --- | --- | --- |
| 自分が書いたすべてのイベント | A: `authors=[自分]`（kind は指定しない） | 投稿、リアクション、プロフィール、フォローリスト、削除リクエストなど |
| NIP-17 の DM（送受信の両方） | B: `kinds=[1059], #p=[自分]` | gift wrap。使い捨ての鍵で署名されるので A では取れない。自分が送った DM も、自分宛てのコピーが gift wrap として存在するので、これで送受信の両方が取れる |

- 置き換え型のイベント（kind 0、3、10002 など）は、版ごとに id が違うので、全部の版が別のオブジェクトとして残る。履歴として使える
- kind 5（削除リクエスト）を受け取っても、対象のイベントは消さない。kind 5 自体も 1 イベントとして保存する

### バックアップしないもの

- 秘密鍵（nsec）。このツールは公開鍵しか使わない。nsec はコード、設定、Secrets のどこにも置かない
- DM の中身の復号。gift wrap は暗号化されたまま保存する
- 画像などのメディア
- 他人が書いた、自分宛てのメンションやリプライ（フィルタ A・B のどちらにも入らない）
- NIP-40 の期限（`expiration` タグ）が過ぎたイベント（[設計メモ](#設計メモ)）
- 自分のリレー（`wss://relay.rikiyaota.kyoto`）で、daily や sweep の合間に置き換わった版。リレーは置き換え・削除されたイベントを配信しないので、R2 には入らず、リレーの Durable Object にだけ残る。Cloudflare の管理画面の Data Studio で見られる

### DM（gift wrap）の取りこぼし

今は NIP-17 の DM を使っていないので、gift wrap が 0 件でも問題ない（初回の sweep でも 0 件だった）。DM を使い始めるときは、次の 2 点に注意する。

- **AUTH が要るリレーからは取れない。** DM を受け取るリレーの多くは、gift wrap を読むのに NIP-42 の AUTH（イベントへの署名＝nsec）を求める（初回の sweep では yabu.me が `auth-required` を返した）。このツールは nsec を扱わないので、そういうリレーにある DM はバックアップできない
- **DM 用リレーの一覧（kind 10050）を、最初の段階で見つけられないことがある。** 10002 / 10050 は seed のリレーにしか問い合わせないので、seed が落ちていたり持っていなかったりすると、DM 用リレーは取得元に加わらない（初回の sweep では damus が 503 で、nos.lol に 10050 がなかった）

## インフラの分担

| 何を | どこで管理するか |
| --- | --- |
| GitHub リポジトリ、main のブランチ保護、Environment `production`（main だけが使える） | platform（`module "nostr_backup_github"`） |
| tfstate 用バケット `nostr-backup-tfstate` と、そのバケット専用の R2 キー | platform（`module "nostr_backup_cloudflare"`） |
| Terraform 用の Cloudflare トークン `nostr-backup-terraform`（権限は `Workers R2 Storage Write` だけ） | platform（`api_tokens`） |
| バックアップ用バケット `nostr-backup-data` だけに届く R2 キー（日次処理用） | platform（`r2_keys`） |
| バックアップ用バケット `nostr-backup-data` | このリポジトリの `infra/terraform/` |
| Rust のコード、設定、GitHub Actions | このリポジトリ |

- アプリが使うバケットは、プロジェクト側の Terraform で作る（platform の decisions 10）
- このリポジトリの Terraform では、API トークン、R2 キー、パスワードなどの秘密を作らない。秘密が state に入ると、他のプロジェクトから読まれうるため（platform の AGENTS.md）

### 鍵の一覧

鍵はすべて platform が Environment `production` に書き込む。**このリポジトリでは手で登録しない。**

| 種類 | 名前 | 中身 | 使ってよいジョブ |
| --- | --- | --- | --- |
| Secret | `TFSTATE_R2_ACCESS_KEY_ID` / `TFSTATE_R2_SECRET_ACCESS_KEY` | `nostr-backup-tfstate` だけを読み書きできる R2 キー | Terraform の plan / apply だけ |
| Secret | `TERRAFORM_CLOUDFLARE_API_TOKEN` | Terraform 用トークン（`Workers R2 Storage Write`。アカウント内の全バケットに効く） | Terraform の plan / apply だけ |
| Secret | `BACKUP_R2_ACCESS_KEY_ID` / `BACKUP_R2_SECRET_ACCESS_KEY` | `nostr-backup-data` のオブジェクトの読み書きだけができる R2 キー | backup / sweep / push だけ |
| Variable | `CLOUDFLARE_ACCOUNT_ID` | メインアカウントのアカウント ID | どれでも |

Secret の名前は platform の決まり（`<用途>_<サービス>_<種類>`）。ワークフローで、ツールが読む環境変数の名前に読み替える。

backup / sweep / push のジョブには `BACKUP_R2_*` だけを渡し、`TERRAFORM_CLOUDFLARE_API_TOKEN` と `TFSTATE_R2_*` は渡さない。日次処理では nostr-sdk や aws-sdk などの外部クレートが動く。万一そのどれかが乗っ取られても、被害がバックアップ用バケットの範囲で収まるようにするため。

## 設定ファイル（`config.toml`）

公開してよい値だけを置く。

| 項目 | 既定値 | 内容 |
| --- | --- | --- |
| `pubkey` | （必須） | 自分の公開鍵。npub 形式と hex 形式（64 文字）の両方を受け付ける |
| `relays.seed` | （必須） | 最初に問い合わせるリレー。`wss://` だけ |
| `relays.use_nip65` | `true` | 自分の kind 10002（使っているリレーの一覧）の `r` タグのリレーも取得元に加える。read / write は区別しない |
| `relays.use_dm_relays` | `true` | 自分の kind 10050（DM を受け取るリレーの一覧）の `relay` タグのリレーも取得元に加える |
| `relays.max_relays` | `20` | 取得元リレーの上限。seed を優先し、残りはソート順で切り詰める。seed の数以上にすること |
| `fetch.window_days` | `7` | daily モードで遡る日数 |
| `fetch.page_limit` | `500` | 1 回の REQ の limit |
| `fetch.max_pages` | `200` | 1 リレー × 1 フィルタあたりの最大ページ数 |
| `fetch.req_timeout_secs` | `20` | 1 回の REQ で EOSE を待つ秒数（接続のタイムアウトにも使う） |
| `fetch.concurrency` | `5` | 同時に問い合わせるリレー数 |
| `storage.bucket` | （必須） | 保存先のバケット |

- 起動時に検証する。不正な値や未知のキーがあれば、終了コード 2 で止まる
- リレーの URL は、スキームとホストを小文字にし、末尾の `/` を除いて重複を除く。`ws://` は使わない

### 環境変数

| 変数 | 内容 | ワークフローでの渡し方 |
| --- | --- | --- |
| `R2_ENDPOINT` | `https://<account_id>.r2.cloudflarestorage.com` | `https://${{ vars.CLOUDFLARE_ACCOUNT_ID }}.r2.cloudflarestorage.com` |
| `R2_ACCESS_KEY_ID` | バックアップ用バケットの R2 キー | `${{ secrets.BACKUP_R2_ACCESS_KEY_ID }}` |
| `R2_SECRET_ACCESS_KEY` | 同上 | `${{ secrets.BACKUP_R2_SECRET_ACCESS_KEY }}` |

- 変数名を `AWS_*` にしないのは、Terraform 用の鍵と取り違えないようにするため。AWS SDK の既定の認証情報チェーンも使わない
- どれかが欠けていたら、変数名を示して終了コード 2 で止まる（`--dry-run` のときは不要）
- 値はログにも Debug 出力にも出さない

## R2 のキーの構造

```
<pubkey_hex>/<kind>/<event_id>.json
```

- pubkey は自分の公開鍵の小文字の hex。gift wrap も、外側の pubkey ではなく自分の pubkey の下に置く
- 例: `3bf0c63f…/1/a1b2….json`、`3bf0c63f…/1059/c3d4….json`
- 中身は NIP-01 の標準フィールド（`id`、`pubkey`、`created_at`、`kind`、`tags`、`content`、`sig`）を持つイベントの JSON。`Content-Type: application/json`
- オブジェクトは変更しない。event id は中身のハッシュなので、キーが同じなら中身も同じ。書く前に HEAD で存在を確かめ、あれば書かない（「既存スキップ」）
- 削除は一切しない

## 処理の流れ

```
nostr-backup run --mode daily|sweep
  1. seed から自分の kind 10002 / 10050 を取り、取得元のリレーを広げる
  2. 各リレーから、フィルタ A・B のイベントをページングして取り切る（リレー × フィルタの組ごとに独立）
  3. 検証する: ID（ハッシュ）、署名、フィルタに本当に合っているか、created_at が未来すぎないか（+1 時間まで）
  4. R2 に保存する
  5. 結果をログと $GITHUB_STEP_SUMMARY に出す
```

- daily は `since = 今 - window_days`、sweep は全期間
- ページングは `until` を過去へずらしながら行う。`until = 最古の時刻 - 1` にはせず、`until = 最古の時刻` にして、重複は ID で除く（同じ時刻のイベントがページの境目をまたいでも取りこぼさないため）
- 一部のリレーの失敗は外部要因でよく起きるので、Actions を失敗にしない。サマリには必ず出す

### 終了コード

| 状況 | 終了コード |
| --- | --- |
| 正常（一部のリレーが失敗していても、少なくとも 1 つのリレーで両方のフィルタが成功した） | 0 |
| 設定・環境変数のエラー | 2 |
| すべてのリレーで失敗した | 3 |
| R2 の読み書きでエラーが 1 件でもあった。`export` と `push` では、検証に通らないオブジェクトがあった場合も含む | 4 |
| `push` で、リレーに接続できないか、送信が途中で止まった | 5 |

## 初回の手順

本人がやること。

1. platform に `module "nostr_backup_github"` と `module "nostr_backup_cloudflare"` が入っている（リポジトリ、tfstate、Terraform 用トークン）
2. このリポジトリの `infra/terraform/` が入った PR で `/plan` → マージ → apply で、`nostr-backup-data` ができる
3. platform で `r2_keys`（`BACKUP_R2_*`）を入れる PR を `/plan` → マージする
4. `backup.yml` と `sweep.yml` が入ったら、Actions › sweep › Run workflow で、初回の全件取得を行う（月 1 回の定期実行を待たない）
5. ログとサマリで、ページングが働いていること（ページ数が 2 以上のリレー × フィルタがあること）と、新規保存の件数を確かめる

## 手動実行

GitHub Actions では、Actions の画面から backup（daily）または sweep を選んで Run workflow を押す。

| ワークフロー | モード | 定期実行 |
| --- | --- | --- |
| `backup.yml` | daily（直近 `window_days` 日） | 毎日 04:23（JST） |
| `sweep.yml` | sweep（全期間） | 毎月 1 日 05:41（JST） |
| `push.yml` | 自分のリレーに送る（[push](#push)） | なし（手動だけ） |

- 終了コードが 0 以外のとき（[終了コード](#終了コード)）は、ジョブが失敗して GitHub から通知が届く
- backup、sweep、push は同時に動かない（`concurrency` が同じ）

手元では、Rust を mise で入れてから実行する。

```sh
mise install
cargo build --release --locked

# R2 に書き込まずに、取得と検証だけを試す（R2 の環境変数は不要）
./target/release/nostr-backup run --mode daily --dry-run

# 書き込む（R2 の環境変数が必要）
R2_ENDPOINT=https://<account_id>.r2.cloudflarestorage.com \
R2_ACCESS_KEY_ID=... R2_SECRET_ACCESS_KEY=... \
./target/release/nostr-backup run --mode daily
```

`--config <path>` で設定ファイルを変えられる（既定は `./config.toml`）。

## export と復元

```sh
# 全部
./target/release/nostr-backup export --out events.jsonl
# kind を絞る（複数指定できる）
./target/release/nostr-backup export --out profile-and-follows.jsonl --kind 0 --kind 3
```

- R2 にある自分の pubkey 配下の全オブジェクトを読み、1 行 1 イベントの JSONL を `created_at` の昇順で出す
- 書き出す前に、各イベントの ID・署名と、置き場所（キー）が中身と合っているかを確かめる。合わないものは書き出さず、終了コード 4 にする
- R2 の環境変数が必要

復元の例（概略）:

- **strfry に取り込む**: `strfry import < events.jsonl`（strfry は JSONL を標準入力から読む）。取り込んだ strfry を自分のリレーとして公開すれば、そこから読める
- **リレーに送り直す**: 下の `push` を使う。イベントは署名済みなので、送り直しても中身は変わらない
- 置き換え型のイベント（kind 0、3、10002 など）は、全部の版を送っても、リレーは最新の版だけを残す

## push

```sh
./target/release/nostr-backup push --to wss://relay.rikiyaota.kyoto --max-new 2000
```

R2 にある自分のイベントを検証し、`created_at` の昇順で 1 件ずつ送って、リレーの `OK` を待つ。R2 の環境変数が必要。ふだんは Actions の `push` を手動で動かす。

- 新規に入った件数が `--max-new`（既定 2000）に達したら止まる。もう一度動かすと最初から送り直し、すでにあるものは `duplicate:` になって数に入らないので、続きから入る。新規が 0 件になったら完了
- gift wrap など、自分の署名ではないものは送らず、件数だけを出す
- `invalid:`、`blocked:`、`restricted:` で拒否されたものは、件数に数えて続ける。ほかの理由（`error:`、`rate-limited:` など）、時間切れ、切断では、終了コード 5 で止まる
- リレーの頻度の上限（平均 10 件/秒）を超えないように、150 ミリ秒以上の間隔を空ける

## gift wrap の `created_at` のずれと `window_days`

NIP-59 では、gift wrap の `created_at` は最大 2 日ほど過去にずらされる。daily モードは `since = 今 - window_days` で取るので、`window_days` が 2 日より十分大きければ、ずらされた gift wrap も取りこぼさない。既定の 7 日なら問題ない。`window_days` を小さくするときは、3 日以上にしておく。

月 1 回の sweep は全期間を取るので、daily で取りこぼしたものも拾える。

## 60 日の自動停止

公開リポジトリの `schedule` は、リポジトリに 60 日間動きがないと GitHub が自動で止める。main は保護されているので、ワークフローからコミットして「動き」を作ることはできない。

- backup / sweep のワークフローに、自分自身のワークフローを API で有効にし直すジョブ（`keepalive`）を置いている。`actions: write` が要るので、外部のクレートが動くジョブとは分け、コードもチェックアウトしない
- それでも止まったら、Actions の画面でそのワークフローを開き、「Enable workflow」を押して有効にし直す

## 設計メモ

実装中に下した判断。

### nostr-sdk のバージョン

- nostr-sdk 0.45.7（nostr 0.45.8）を使う。0.45.0〜0.45.6 は、2026-11 のセキュリティ修正（GitHub の security advisories に公開されている）に合わせてすべて yank されていて、yank されていない 0.45 系はこれだけ
- 0.45.7 は 2026-11-28 公開で、公開から 3 日たっていない。これまでの版と同じメンテナが、advisory の公開と同じ時刻に出しているので、まとめて出したセキュリティ修正の版と判断した。マージは、公開から 3 日たつ 2026-12-01 以降にする
- 既定の feature（`ring`、`rustls-tls-webpki-roots`）だけを使う。nostr 本体も既定は `std` だけなので、DM の復号（NIP-04 / NIP-44）、NIP-46、ウォレットなどは入らない。advisory の対象になっていた機能はコンパイルされない
- 推移的な依存のうち、公開から 3 日たっていなかったもの（arrayvec、cc、find-msvc-tools、ipnet、opaquerr）は、`cargo update --precise` で 3 日以上前の版に下げた

### TLS の暗号処理の実装

- rustls 0.23 は、`ring` と `aws-lc-rs` の両方の feature が有効だと、既定の実装を自動では決められず、最初の TLS 接続で panic する。このツールでは nostr-sdk（async-wsocket）が `ring` を、aws-sdk-s3 が `aws-lc-rs` を有効にするので、両方が入る
- そこで、起動時に `ring` をプロセス全体の既定として選ぶ（`src/main.rs` の `install_crypto_provider`）。nostr-sdk の既定に合わせた
- テストのリレー（MockRelay）は `ws://` なので TLS を使わず、テストでは気づけなかった。初回の sweep で panic して分かった

### 1 ページの取得

- nostr-sdk の `Relay::fetch_events` は使わない。SDK は、タイムアウトや切断のときも、EOSE を受け取ったときと同じようにストリームを閉じる。そのため、失敗を記録できず、何も届かないうちにタイムアウトすると「新しい ID がない」としてページングを打ち切ってしまう
- 代わりに `Relay::stream_events` を使い、自分の `tokio::time::timeout`（`req_timeout_secs`）で包む。タイムアウトしたら失敗にする。ストリームが終わったあとにリレーが接続中でなければ、途中で切断されたものとして失敗にする。CLOSED（machine-readable prefix 付き）はストリームのエラーとして届くので、失敗にする
- 再接続は無効にする。切断を黙って取り繕わず、そのリレー × フィルタの失敗として記録するため
- `Relay::notifications()` を自分で読む方法も考えたが、使わない。SDK は通知があふれたとき（lagged）に黙って読み飛ばすので、取りこぼしに気づけない。`stream_events` は送り手を待たせるので、あふれて捨てられることがない
- 途中のページで失敗しても、それまでに取れた分（失敗したページで受け取れた分も）は結果に入れる
- prefix の付いていない CLOSED は、SDK が「正常に終わった」として扱う（リレーによっては、送り終えたあとに CLOSED を送るため）。これはそのまま受け入れる

### イベントの上限

- SDK は既定で、タグの多いイベント（2,000 個超。kind 3 は 10,000 個超）を捨てる。バックアップでは捨てたくないので、イベントの上限は無効にした。メッセージ全体の上限（5 MB）は、悪意のあるリレーへの備えとして残した
- SDK は NIP-40 の期限が過ぎたイベントを受け取らない。リレーも通常は返さないので、これは受け入れた

### 同じ時刻のイベントが 1 ページに収まらないとき

- 依頼の方法（`until = 最古の時刻` にして、新しい ID がなければ終わる）では、同じ時刻のイベントがリレーの 1 回の上限より多いと、その時刻から古い側へ進めなくなり、それより古いイベントを全部取りこぼす
- そこで、「新しい ID がない」ページが「`until` とちょうど同じ時刻の、取得済みのイベント」だけだったときに限り、`until` を 1 秒戻して続ける（同じ時刻では 1 回だけ）。その時刻のイベントのうち、リレーが返さなかった分は取れないが、古い側は取りこぼさない
- 普通に終わるとき（古いイベントがもうないとき）も同じ形のページになるので、リレー × フィルタごとに REQ が 1 回増える。次のページは空になって終わる
- 依頼の終了条件（新しい ID がない、since より古い、max_pages）は変えていない。データを失わない方を選んだ
- 「since より古い」は、最古の時刻が since より**前**のときだけ止める。since ちょうどのときは止めずに `until = since` でもう一度取る。since ちょうどの時刻のイベントが 1 ページに収まらなかった場合に、残りを取りこぼさないため。取得済みのものしかなければ「新しい ID がない」で止まる

### 検証

- SDK も ID と署名を検証していて、通らないイベントは届く前に捨てられる。そのため「検証失敗」の件数は、多くの場合 0 になる。それでも、フィルタに合っているかと時刻の検査は SDK では行われないので、自分でもすべて検証する
- SDK のログは止めた。不正なイベントを受け取ったときなどに、イベントの content を含むメッセージをそのまま error ログに出すため。リレーの失敗は、このツールが自分でログとサマリに出す
- リレーから返ってきたエラーの文字列は、改行と `|` を除き、200 文字に切り詰めてから出す

### R2

- aws-config は使わない。認証情報は 3 つの環境変数から明示的に組み立てる
- チェックサムは、API が必須にしているときだけ付ける（`WhenRequired`）。R2 が S3 の新しい既定値に全部は対応していないため
- HEAD してから PUT するので、同じイベントを同時に書くと二重に書くことがある。キーが同じなら中身も同じなので、問題にならない

### 設定と終了コード

- `max_relays` が seed の数より小さいときは、設定のエラーにする（seed を切り詰めない）
- R2 のエラーと、全リレーの失敗が両方あるときは、4 を返す（保存できなかったことを優先して知らせる）
- 実行の流れは `src/run.rs` にまとめた（依頼の構成にはないが、`main.rs` を CLI の入口だけにするため）

### ツールと CI

- Rust は `rust-toolchain.toml` ではなく mise で管理する（PR #1 のレビュー）。`mise.toml` で 1.100.0 に固定している
- キャッシュは、鍵を持たない `ci.yml` だけで使う（mise のツールと、cargo の依存・ビルド結果）。鍵を持つジョブ（backup / sweep / push / terraform-plan / terraform-apply）はキャッシュを読まない
  - GitHub Actions のキャッシュは、main のスコープで動くジョブなら、どのキーにも書き込める（ジョブの `permissions` では止められず、キーは早い者勝ち）。このリポジトリでは、`/plan`（`issue_comment` なので main のスコープで、PR のコードが動く）と backup / sweep（外部のクレートが動く）がそれに当たる
  - 鍵を持つジョブが、仕込まれたキャッシュ（偽のツールなど）を読まないようにするため。キャッシュから戻したツールは、`mise.lock` のチェックサムの検証も通らない
  - `ci.yml` のキャッシュが汚されても、鍵は漏れない（CI の結果をごまかされる可能性は残る）
- Dependabot は今は入れない
