# Credentials are generated once per secrets_revision, written to Secret Manager, and read back from
# there. Everything on this path is ephemeral or write-only: neither plan nor state contains them.
# The exception is the Redis AUTH string, which Google generates and the provider keeps in the state.

ephemeral "random_password" "this" {
  for_each = toset(["db", "admin"])
  length   = 40
  special  = false
}

ephemeral "tls_private_key" "jwt" {
  algorithm = "RSA"
  rsa_bits  = 3072
}

resource "google_secret_manager_secret" "this" {
  project   = var.project
  secret_id = "${var.name}-app"
  replication {
    user_managed {
      replicas {
        location = var.region
        customer_managed_encryption {
          kms_key_name = google_kms_crypto_key.this["data"].id
        }
      }
    }
  }
  depends_on = [google_kms_crypto_key_iam_member.this]
}

resource "google_secret_manager_secret_version" "this" {
  secret = google_secret_manager_secret.this.id
  secret_data_wo = jsonencode({
    db_password     = ephemeral.random_password.this["db"].result
    admin_password  = ephemeral.random_password.this["admin"].result
    rsa_private_pem = ephemeral.tls_private_key.jwt.private_key_pem_pkcs8
    rsa_public_pem  = ephemeral.tls_private_key.jwt.public_key_pem
  })
  secret_data_wo_version = var.secrets_revision
}

ephemeral "google_secret_manager_secret_version" "this" {
  secret  = google_secret_manager_secret.this.id
  version = google_secret_manager_secret_version.this.version
}

locals {
  stored = jsondecode(ephemeral.google_secret_manager_secret_version.this.secret_data)
}
