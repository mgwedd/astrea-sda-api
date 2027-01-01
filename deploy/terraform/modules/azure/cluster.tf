resource "azurerm_role_assignment" "cluster_network" {
  scope                = azurerm_virtual_network.this.id
  role_definition_name = "Network Contributor"
  principal_id         = azurerm_user_assigned_identity.this["cluster"].principal_id
}

resource "azurerm_kubernetes_cluster" "this" {
  name                = var.name
  resource_group_name = azurerm_resource_group.this.name
  location            = var.location
  dns_prefix          = var.name
  kubernetes_version  = var.kubernetes_version
  sku_tier            = "Standard"

  automatic_upgrade_channel = "patch"
  node_os_upgrade_channel   = "NodeImage"
  disk_encryption_set_id    = azurerm_disk_encryption_set.this.id

  # Sign-in through Entra ID only; Azure roles decide what an identity may do in the cluster.
  local_account_disabled = true
  azure_active_directory_role_based_access_control {
    azure_rbac_enabled = true
    tenant_id          = data.azurerm_client_config.this.tenant_id
  }

  private_cluster_enabled = length(var.operator_cidrs) == 0
  dynamic "api_server_access_profile" {
    for_each = length(var.operator_cidrs) > 0 ? [1] : []
    content {
      # The nodes reach the public endpoint through the NAT gateway.
      authorized_ip_ranges = concat(var.operator_cidrs, ["${azurerm_public_ip.nat.ip_address}/32"])
    }
  }

  identity {
    type         = "UserAssigned"
    identity_ids = [azurerm_user_assigned_identity.this["cluster"].id]
  }

  default_node_pool {
    name                        = "system"
    temporary_name_for_rotation = "rotate"
    vm_size                     = var.node_vm_size
    vnet_subnet_id              = azurerm_subnet.nodes.id
    zones                       = length(var.zones) > 0 ? var.zones : null
    auto_scaling_enabled        = true
    min_count                   = var.node_count.min
    max_count                   = var.node_count.max
    os_sku                      = "AzureLinux"
    os_disk_type                = "Managed"
    fips_enabled                = var.fips_nodes
    host_encryption_enabled     = var.host_encryption
    upgrade_settings {
      max_surge = "33%"
    }
  }

  node_provisioning_profile {
    mode = "Manual"
  }

  # Cilium enforces the chart's NetworkPolicy.
  network_profile {
    network_plugin      = "azure"
    network_plugin_mode = "overlay"
    network_data_plane  = "cilium"
    network_policy      = "cilium"
    pod_cidr            = var.pod_cidr
    service_cidr        = var.service_cidr
    dns_service_ip      = cidrhost(var.service_cidr, 10)
    outbound_type       = "userAssignedNATGateway"
  }

  # Azure Government only. Elsewhere azapi_update_resource below turns on its successor.
  dynamic "key_management_service" {
    for_each = local.gov ? [1] : []
    content {
      key_vault_key_id         = azurerm_key_vault_key.this["cluster"].id
      key_vault_network_access = "Public"
    }
  }

  lifecycle {
    ignore_changes = [default_node_pool[0].node_count]
  }

  depends_on = [
    azurerm_role_assignment.cluster_disks,
    azurerm_role_assignment.cluster_key,
    azurerm_role_assignment.cluster_network,
    azurerm_role_assignment.cluster_vault,
    azurerm_role_assignment.disks_key,
    azurerm_nat_gateway_public_ip_association.this,
    azurerm_subnet_nat_gateway_association.nodes,
  ]
}

resource "azurerm_role_assignment" "cluster_admin" {
  for_each             = toset(concat([data.azurerm_client_config.this.object_id], var.cluster_admin_group_ids))
  scope                = azurerm_kubernetes_cluster.this.id
  role_definition_name = "Azure Kubernetes Service RBAC Cluster Admin"
  principal_id         = each.key
}

# Settings the azurerm provider does not offer yet.

# Managed Gateway API: the load balancer in front of the service.
resource "azapi_update_resource" "gateway" {
  type        = "Microsoft.ContainerService/managedClusters@2026-03-01"
  resource_id = azurerm_kubernetes_cluster.this.id
  body = {
    properties = {
      ingressProfile = {
        gatewayAPI = { installation = "Standard" }
        webAppRouting = {
          gatewayAPIImplementations = {
            appRoutingIstio = { mode = "Enabled" }
          }
        }
      }
    }
  }
}

# Kubernetes Secrets encrypted with the customer-managed key.
resource "azapi_update_resource" "secrets_encryption" {
  count       = local.gov ? 0 : 1
  type        = "Microsoft.ContainerService/managedClusters@2026-07-01"
  resource_id = azurerm_kubernetes_cluster.this.id
  body = {
    properties = {
      securityProfile = {
        kubernetesResourceObjectEncryptionProfile = { infrastructureEncryption = "Enabled" }
        azureKeyVaultKms = {
          enabled               = true
          keyId                 = azurerm_key_vault_key.this["cluster"].versionless_id
          keyVaultNetworkAccess = "Private"
          keyVaultResourceId    = azurerm_key_vault.this.id
        }
      }
    }
  }
  depends_on = [azapi_update_resource.gateway]
}

# --- Registry for the service image ---

resource "azurerm_container_registry" "this" {
  name                = local.packed
  resource_group_name = azurerm_resource_group.this.name
  location            = var.location
  sku                 = "Premium"
  admin_enabled       = false

  identity {
    type         = "UserAssigned"
    identity_ids = [azurerm_user_assigned_identity.this["data"].id]
  }
  encryption = [{
    key_vault_key_id   = azurerm_key_vault_key.this["data"].versionless_id
    identity_client_id = azurerm_user_assigned_identity.this["data"].client_id
  }]

  # The cluster pulls through the private endpoint; pushes come from operator_cidrs.
  public_network_access_enabled = length(var.operator_cidrs) > 0
  network_rule_set = [{
    default_action = "Deny"
    ip_rule        = [for c in var.operator_cidrs : { action = "Allow", ip_range = c }]
  }]
  depends_on = [azurerm_role_assignment.data_key]
}

resource "azurerm_role_assignment" "pull" {
  scope                = azurerm_container_registry.this.id
  role_definition_name = "AcrPull"
  principal_id         = azurerm_kubernetes_cluster.this.kubelet_identity[0].object_id
}
