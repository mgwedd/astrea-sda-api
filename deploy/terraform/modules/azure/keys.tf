data "azurerm_client_config" "this" {}

# Suffix for names that are unique across all of Azure.
resource "random_id" "this" {
  byte_length = 3
}

locals {
  gov    = var.environment == "usgovernment"
  unique = "${var.name}-${random_id.this.hex}"
  packed = "${replace(var.name, "-", "")}${random_id.this.hex}"
  dns = local.gov ? {
    postgres = "privatelink.postgres.database.usgovcloudapi.net"
    registry = "privatelink.azurecr.us"
    vault    = "privatelink.vaultcore.usgovcloudapi.net"
    } : {
    postgres = "privatelink.postgres.database.azure.com"
    registry = "privatelink.azurecr.io"
    vault    = "privatelink.vaultcore.azure.net"
    redis    = "privatelink.redis.azure.net"
  }
}

resource "azurerm_resource_group" "this" {
  name     = var.name
  location = var.location
}

resource "azurerm_management_lock" "this" {
  count      = var.deletion_protection ? 1 : 0
  name       = "no-delete"
  scope      = azurerm_resource_group.this.id
  lock_level = "CanNotDelete"
  # Last to be created, first to go.
  depends_on = [
    azurerm_kubernetes_cluster.this,
    azurerm_postgresql_flexible_server_database.this,
    azurerm_managed_redis.this,
    azurerm_key_vault_secret.this,
  ]
}

# --- Key Vault: customer-managed keys and the generated credentials ---

resource "azurerm_key_vault" "this" {
  name                       = local.unique
  resource_group_name        = azurerm_resource_group.this.name
  location                   = var.location
  tenant_id                  = data.azurerm_client_config.this.tenant_id
  sku_name                   = "premium"
  rbac_authorization_enabled = true
  purge_protection_enabled   = true
  soft_delete_retention_days = 90

  # In Azure Government AKS has to reach the vault from outside this network and is not on the list of
  # trusted services, which leaves role assignments as the only control there.
  network_acls {
    bypass         = "AzureServices"
    default_action = local.gov ? "Allow" : "Deny"
    ip_rules       = var.operator_cidrs
  }
}

resource "azurerm_role_assignment" "vault_operator" {
  scope                = azurerm_key_vault.this.id
  role_definition_name = "Key Vault Administrator"
  principal_id         = data.azurerm_client_config.this.object_id
}

#   cluster: Kubernetes Secrets          disks: node and volume disks
#   data:    database, cache, registry   logs:  log storage
resource "azurerm_key_vault_key" "this" {
  for_each     = toset(["cluster", "disks", "data", "logs"])
  name         = each.key
  key_vault_id = azurerm_key_vault.this.id
  key_type     = "RSA-HSM"
  key_size     = 3072
  key_opts     = ["decrypt", "encrypt", "sign", "unwrapKey", "verify", "wrapKey"]

  # Two keys are not rotated automatically. A new version of "logs" stops virtual network flow logs
  # until they are turned off and on again; in Azure Government AKS is tied to one version of "cluster".
  dynamic "rotation_policy" {
    for_each = each.key == "logs" || (local.gov && each.key == "cluster") ? [] : [1]
    content {
      automatic {
        time_after_creation = "P1Y"
      }
    }
  }

  depends_on = [azurerm_role_assignment.vault_operator, azurerm_private_endpoint.vault]
}

# --- Identities that use the keys ---

resource "azurerm_user_assigned_identity" "this" {
  for_each            = toset(["cluster", "data", "logs"])
  name                = "${var.name}-${each.key}"
  resource_group_name = azurerm_resource_group.this.name
  location            = var.location
}

resource "azurerm_role_assignment" "data_key" {
  for_each             = toset(["data", "logs"])
  scope                = azurerm_key_vault_key.this[each.key].resource_versionless_id
  role_definition_name = "Key Vault Crypto Service Encryption User"
  principal_id         = azurerm_user_assigned_identity.this[each.key].principal_id
}

resource "azurerm_role_assignment" "cluster_key" {
  scope                = azurerm_key_vault_key.this["cluster"].resource_versionless_id
  role_definition_name = "Key Vault Crypto User"
  principal_id         = azurerm_user_assigned_identity.this["cluster"].principal_id
}

# AKS asks for this role to connect to a vault with a firewall. It does not open keys or secrets.
resource "azurerm_role_assignment" "cluster_vault" {
  scope                = azurerm_key_vault.this.id
  role_definition_name = "Key Vault Contributor"
  principal_id         = azurerm_user_assigned_identity.this["cluster"].principal_id
}

resource "azurerm_disk_encryption_set" "this" {
  name                      = "${var.name}-disks"
  resource_group_name       = azurerm_resource_group.this.name
  location                  = var.location
  key_vault_key_id          = azurerm_key_vault_key.this["disks"].versionless_id
  auto_key_rotation_enabled = true
  identity {
    type = "SystemAssigned"
  }
}

resource "azurerm_role_assignment" "disks_key" {
  scope                = azurerm_key_vault_key.this["disks"].resource_versionless_id
  role_definition_name = "Key Vault Crypto Service Encryption User"
  principal_id         = azurerm_disk_encryption_set.this.identity[0].principal_id
}

resource "azurerm_role_assignment" "cluster_disks" {
  scope                = azurerm_disk_encryption_set.this.id
  role_definition_name = "Reader"
  principal_id         = azurerm_user_assigned_identity.this["cluster"].principal_id
}
