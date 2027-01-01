provider "azurerm" {
  environment         = var.environment
  subscription_id     = var.subscription_id
  storage_use_azuread = true
  features {}
}

provider "azapi" {
  environment     = var.environment
  subscription_id = var.subscription_id
}

# Short-lived tokens from kubelogin and the Azure CLI; no kubeconfig and no long-lived credential.
locals {
  exec = {
    api_version = "client.authentication.k8s.io/v1beta1"
    command     = "kubelogin"
    # The server id is the same for every AKS cluster.
    args = ["get-token", "--login", "azurecli", "--server-id", "6dae42f8-4368-4678-94ff-3960e28e3630"]
  }
}

provider "kubernetes" {
  host                   = module.platform.cluster_endpoint
  cluster_ca_certificate = module.platform.cluster_ca_certificate
  exec {
    api_version = local.exec.api_version
    command     = local.exec.command
    args        = local.exec.args
  }
}

provider "helm" {
  kubernetes = {
    host                   = module.platform.cluster_endpoint
    cluster_ca_certificate = module.platform.cluster_ca_certificate
    exec                   = local.exec
  }
}

module "platform" {
  source = "../../modules/azure"

  environment                = var.environment
  location                   = var.location
  name                       = var.name
  zones                      = var.zones
  operator_cidrs             = var.operator_cidrs
  cluster_admin_group_ids    = var.cluster_admin_group_ids
  kubernetes_version         = var.kubernetes_version
  fips_nodes                 = var.fips_nodes
  host_encryption            = var.host_encryption
  hostname                   = var.hostname
  tls_secret_name            = var.tls_secret_name
  internet_facing            = var.internet_facing
  allowed_client_cidrs       = var.allowed_client_cidrs
  log_analytics_workspace_id = var.log_analytics_workspace_id
  log_retention_days         = var.log_retention_days
  secrets_revision           = var.secrets_revision
  bootstrap_admin_email      = var.bootstrap_admin_email
}

module "app" {
  source = "../../modules/app"

  image = {
    registry   = coalesce(var.image_registry, module.platform.image_registry)
    repository = coalesce(var.image_repository, module.platform.image_repository)
    tag        = var.image_tag
    digest     = var.image_digest
  }
  secret_data     = module.platform.secret_data
  secret_revision = module.platform.secret_revision
  values          = concat([module.platform.helm_values], var.helm_values)
}
