# Credentials are generated once per secrets_revision, written to Secrets Manager, and read back from
# there. Everything on this path is ephemeral or write-only: neither plan nor state contains them.

ephemeral "random_password" "this" {
  for_each = toset(["db", "redis", "admin"])
  length   = 40
  special  = false
}

ephemeral "tls_private_key" "jwt" {
  algorithm = "RSA"
  rsa_bits  = 3072
}

resource "aws_secretsmanager_secret" "this" {
  name_prefix             = "${var.name}-app-"
  description             = "Credentials of ${var.name}, written by Terraform"
  kms_key_id              = aws_kms_key.this["data"].arn
  recovery_window_in_days = 30
}

resource "aws_secretsmanager_secret_version" "this" {
  secret_id = aws_secretsmanager_secret.this.id
  secret_string_wo = jsonencode({
    db_password     = ephemeral.random_password.this["db"].result
    redis_token     = ephemeral.random_password.this["redis"].result
    admin_password  = ephemeral.random_password.this["admin"].result
    rsa_private_pem = ephemeral.tls_private_key.jwt.private_key_pem_pkcs8
    rsa_public_pem  = ephemeral.tls_private_key.jwt.public_key_pem
  })
  secret_string_wo_version = var.secrets_revision
}

ephemeral "aws_secretsmanager_secret_version" "this" {
  secret_id = aws_secretsmanager_secret_version.this.secret_id
}

locals {
  stored = jsondecode(ephemeral.aws_secretsmanager_secret_version.this.secret_string)
}
