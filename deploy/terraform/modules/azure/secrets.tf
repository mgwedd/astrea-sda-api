# Credentials are generated once per secrets_revision, written to Key Vault, and read back from there.
# Everything on this path is ephemeral or write-only: neither plan nor state contains them. The
# exception is the access key of Azure Managed Redis, which the provider keeps in the state.

ephemeral "random_password" "this" {
  for_each = toset(["db", "redis", "admin"])
  length   = 40
  special  = false
  # Azure asks for three kinds of characters.
  min_lower   = 1
  min_upper   = 1
  min_numeric = 1
}

ephemeral "tls_private_key" "jwt" {
  algorithm = "RSA"
  rsa_bits  = 3072
}

resource "azurerm_key_vault_secret" "this" {
  name         = "astrea-app"
  key_vault_id = azurerm_key_vault.this.id
  content_type = "application/json"
  value_wo = jsonencode({
    db_password     = ephemeral.random_password.this["db"].result
    redis_password  = ephemeral.random_password.this["redis"].result
    admin_password  = ephemeral.random_password.this["admin"].result
    rsa_private_pem = ephemeral.tls_private_key.jwt.private_key_pem_pkcs8
    rsa_public_pem  = ephemeral.tls_private_key.jwt.public_key_pem
  })
  value_wo_version = var.secrets_revision
  depends_on       = [azurerm_role_assignment.vault_operator, azurerm_private_endpoint.vault]
}

ephemeral "azurerm_key_vault_secret" "this" {
  name         = azurerm_key_vault_secret.this.name
  key_vault_id = azurerm_key_vault_secret.this.key_vault_id
}

locals {
  stored = jsondecode(ephemeral.azurerm_key_vault_secret.this.value)
}
