# All platform logs go to one storage account encrypted with the customer-managed key.

resource "azurerm_storage_account" "logs" {
  name                            = local.packed
  resource_group_name             = azurerm_resource_group.this.name
  location                        = var.location
  account_tier                    = "Standard"
  account_replication_type        = length(var.zones) > 0 ? "ZRS" : "LRS"
  min_tls_version                 = "TLS1_2"
  https_traffic_only_enabled      = true
  allow_nested_items_to_be_public = false
  local_user_enabled              = false

  identity {
    type         = "UserAssigned"
    identity_ids = [azurerm_user_assigned_identity.this["logs"].id]
  }
  customer_managed_key {
    key_vault_key_id          = azurerm_key_vault_key.this["logs"].id
    user_assigned_identity_id = azurerm_user_assigned_identity.this["logs"].id
  }
  network_rules {
    default_action = "Deny"
    bypass         = ["AzureServices"]
    # Storage takes single addresses without a prefix length.
    ip_rules = [for c in var.operator_cidrs : trimsuffix(c, "/32")]
  }
  depends_on = [azurerm_role_assignment.data_key]
}

resource "azurerm_storage_management_policy" "logs" {
  storage_account_id = azurerm_storage_account.logs.id
  rule {
    name    = "expire"
    enabled = true
    filters {
      blob_types = ["blockBlob", "appendBlob"]
    }
    actions {
      base_blob {
        delete_after_days_since_creation_greater_than = var.log_retention_days
      }
    }
  }
}

resource "azurerm_network_watcher_flow_log" "this" {
  name                 = var.name
  network_watcher_name = var.network_watcher == null ? "NetworkWatcher_${var.location}" : var.network_watcher.name
  resource_group_name  = var.network_watcher == null ? "NetworkWatcherRG" : var.network_watcher.resource_group_name
  location             = var.location
  target_resource_id   = azurerm_virtual_network.this.id
  storage_account_id   = azurerm_storage_account.logs.id
  enabled              = true
  version              = 2
  # The storage account's own rule deletes old logs; this one is limited to a year.
  retention_policy {
    enabled = false
    days    = 0
  }
}

locals {
  diagnostics = {
    cluster  = { id = azurerm_kubernetes_cluster.this.id, categories = ["kube-apiserver", "kube-audit", "kube-audit-admin", "kube-controller-manager", "kube-scheduler", "cloud-controller-manager", "guard"], groups = [] }
    db       = { id = azurerm_postgresql_flexible_server.this.id, categories = ["PostgreSQLLogs"], groups = [] }
    vault    = { id = azurerm_key_vault.this.id, categories = [], groups = ["audit"] }
    registry = { id = azurerm_container_registry.this.id, categories = [], groups = ["audit"] }
  }
}

resource "azurerm_monitor_diagnostic_setting" "this" {
  for_each                   = local.diagnostics
  name                       = var.name
  target_resource_id         = each.value.id
  storage_account_id         = azurerm_storage_account.logs.id
  log_analytics_workspace_id = var.log_analytics_workspace_id
  dynamic "enabled_log" {
    for_each = each.value.categories
    content {
      category = enabled_log.value
    }
  }
  dynamic "enabled_log" {
    for_each = each.value.groups
    content {
      category_group = enabled_log.value
    }
  }
}
