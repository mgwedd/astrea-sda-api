output "resource_group_name" {
  value = azurerm_resource_group.this.name
}

output "cluster_name" {
  value = azurerm_kubernetes_cluster.this.name
}

output "cluster_endpoint" {
  value = azurerm_kubernetes_cluster.this.kube_config[0].host
  # Role assignments and the Gateway API have to exist before anything is installed.
  depends_on = [
    azurerm_role_assignment.cluster_admin,
    azurerm_role_assignment.pull,
    azurerm_private_endpoint.registry,
    azapi_update_resource.gateway,
    azapi_update_resource.secrets_encryption,
  ]
}

output "cluster_ca_certificate" {
  value = base64decode(azurerm_kubernetes_cluster.this.kube_config[0].cluster_ca_certificate)
}

output "image_registry" {
  description = "Registry host of the repository created for the service image."
  value       = azurerm_container_registry.this.login_server
}

output "image_repository" {
  value = "astrea-sda-api"
}

output "credentials_secret_id" {
  description = "Key Vault secret with the generated credentials, including the first admin's password."
  value       = azurerm_key_vault_secret.this.versionless_id
}

output "secret_data" {
  description = "Content of the Kubernetes Secret."
  ephemeral   = true
  value = merge(
    {
      "database-url"    = "postgres://astrea:${local.stored.db_password}@${azurerm_postgresql_flexible_server.this.fqdn}:5432/${azurerm_postgresql_flexible_server_database.this.name}?sslmode=verify-full"
      "rsa-private.pem" = local.stored.rsa_private_pem
      "rsa-public.pem"  = local.stored.rsa_public_pem
    },
    { for r in azurerm_managed_redis.this : "redis-url" =>
    "rediss://:${urlencode(r.default_database[0].primary_access_key)}@${r.hostname}:${r.default_database[0].port}/0" },
    { for k, v in { "redis-password" = local.stored.redis_password } : k => v if local.gov },
    var.bootstrap_admin_email == null ? {} : {
      "bootstrap-admin-email"    = var.bootstrap_admin_email
      "bootstrap-admin-password" = local.stored.admin_password
    },
  )
}

output "secret_revision" {
  value = "${var.secrets_revision}/${coalesce(var.bootstrap_admin_email, "-")}"
}

output "helm_values" {
  description = "Chart values that connect the release to this platform."
  value       = yamlencode(local.helm_values)
}
