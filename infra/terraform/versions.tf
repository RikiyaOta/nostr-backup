terraform {
  required_version = "~> 1.17.0"

  required_providers {
    cloudflare = {
      source  = "cloudflare/cloudflare"
      version = "5.29.0"
    }
  }

  # state は platform が作った R2 バケット nostr-backup-tfstate に置く。
  # 接続先はワークフローが AWS_ENDPOINT_URL_S3 で渡し、認証情報は AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY で渡す
  # （中身は Secret の TFSTATE_R2_ACCESS_KEY_ID / TFSTATE_R2_SECRET_ACCESS_KEY）
  # （どちらも Environment production。platform が書き込む）。
  backend "s3" {
    bucket       = "nostr-backup-tfstate"
    key          = "terraform.tfstate"
    region       = "auto"
    use_lockfile = true

    # R2 は AWS ではないので、AWS 固有の確認を飛ばす
    skip_credentials_validation = true
    skip_metadata_api_check     = true
    skip_region_validation      = true
    skip_requesting_account_id  = true
    skip_s3_checksum            = true
    use_path_style              = true
  }
}

# 認証は環境変数 CLOUDFLARE_API_TOKEN（platform が発行した nostr-backup-terraform トークン）。
# 中身は Secret の TERRAFORM_CLOUDFLARE_API_TOKEN
provider "cloudflare" {}
