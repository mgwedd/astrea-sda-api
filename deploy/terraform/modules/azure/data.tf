# --- PostgreSQL ---

resource "azurerm_postgresql_flexible_server" "this" {
  name                = local.unique
  resource_group_name = azurerm_resource_group.this.name
  location            = var.location
  version             = "16"
  sku_name            = var.db_sku
  storage_mb          = var.db_storage_mb
  auto_grow_enabled   = true
  zone                = length(var.zones) > 0 ? var.zones[0] : null

  delegated_subnet_id           = azurerm_subnet.db.id
  private_dns_zone_id           = azurerm_private_dns_zone.this["postgres"].id
  public_network_access_enabled = false

  administrator_login               = "astrea"
  administrator_password_wo         = local.stored.db_password
  administrator_password_wo_version = var.secrets_revision

  backup_retention_days = var.db_backup_retention_days
  dynamic "high_availability" {
    for_each = var.db_high_availability ? [1] : []
    content {
      mode                      = length(var.zones) > 1 ? "ZoneRedundant" : "SameZone"
      standby_availability_zone = length(var.zones) > 1 ? var.zones[1] : null
    }
  }

  identity {
    type         = "UserAssigned"
    identity_ids = [azurerm_user_assigned_identity.this["data"].id]
  }
  customer_managed_key {
    key_vault_key_id                  = azurerm_key_vault_key.this["data"].versionless_id
    primary_user_assigned_identity_id = azurerm_user_assigned_identity.this["data"].id
  }

  lifecycle {
    # They swap in a failover.
    ignore_changes = [zone, high_availability[0].standby_availability_zone]
  }

  depends_on = [
    azurerm_private_dns_zone_virtual_network_link.this,
    azurerm_role_assignment.data_key,
    azurerm_subnet_network_security_group_association.db,
  ]
}

resource "azurerm_postgresql_flexible_server_configuration" "this" {
  for_each = {
    require_secure_transport = "on"
    ssl_min_protocol_version = "TLSv1.2"
    log_connections          = "on"
    log_disconnections       = "on"
  }
  name      = each.key
  server_id = azurerm_postgresql_flexible_server.this.id
  value     = each.value
}

resource "azurerm_postgresql_flexible_server_database" "this" {
  name      = "astrea_sda"
  server_id = azurerm_postgresql_flexible_server.this.id
}

# --- Redis ---
# Azure Managed Redis has no private endpoint zone in Azure Government. There the chart runs its own
# Redis in the cluster, reachable by the service's pods only.

resource "azurerm_managed_redis" "this" {
  count                     = local.gov ? 0 : 1
  name                      = local.unique
  resource_group_name       = azurerm_resource_group.this.name
  location                  = var.location
  sku_name                  = var.cache_sku
  high_availability_enabled = true
  public_network_access     = "Disabled"

  identity {
    type         = "UserAssigned"
    identity_ids = [azurerm_user_assigned_identity.this["data"].id]
  }
  customer_managed_key {
    key_vault_key_id          = azurerm_key_vault_key.this["data"].id
    user_assigned_identity_id = azurerm_user_assigned_identity.this["data"].id
  }
  default_database {
    access_keys_authentication_enabled = true
    client_protocol                    = "Encrypted"
    clustering_policy                  = "NoCluster"
  }
  depends_on = [azurerm_role_assignment.data_key]
}
