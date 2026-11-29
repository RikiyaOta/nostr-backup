# Nostr のイベントのバックアップ先。中身はバックアップそのものなので、消えると困る。
# - 秘密（API トークン、R2 キーなど）はここでは作らない。バックアップ処理用の R2 キーは platform が発行する
# - 自動で消えるライフサイクルルールは付けない
resource "cloudflare_r2_bucket" "data" {
  account_id    = var.account_id
  name          = "nostr-backup-data"
  jurisdiction  = "default"
  storage_class = "Standard"

  lifecycle {
    prevent_destroy = true
  }
}
