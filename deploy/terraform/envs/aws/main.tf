provider "aws" {
  region            = var.region
  use_fips_endpoint = var.use_fips_endpoint
  default_tags {
    tags = merge({ Application = "astrea-sda-api", ManagedBy = "terraform" }, var.tags)
  }
}

# Short-lived tokens from the AWS CLI; no kubeconfig and no long-lived credential.
locals {
  exec = {
    api_version = "client.authentication.k8s.io/v1beta1"
    command     = "aws"
    args        = ["eks", "get-token", "--cluster-name", module.platform.cluster_name, "--region", var.region]
    env         = { AWS_USE_FIPS_ENDPOINT = tostring(var.use_fips_endpoint) }
  }
}

provider "kubernetes" {
  host                   = module.platform.cluster_endpoint
  cluster_ca_certificate = module.platform.cluster_ca_certificate
  exec {
    api_version = local.exec.api_version
    command     = local.exec.command
    args        = local.exec.args
    env         = local.exec.env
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
  source = "../../modules/aws"

  name                   = var.name
  vpc_cidr               = var.vpc_cidr
  cluster_endpoint_cidrs = var.cluster_endpoint_cidrs
  cluster_admin_arns     = var.cluster_admin_arns
  fips_nodes             = var.fips_nodes
  hostname               = var.hostname
  certificate_arn        = var.certificate_arn
  internet_facing        = var.internet_facing
  allowed_client_cidrs   = var.allowed_client_cidrs
  waf_acl_arn            = var.waf_acl_arn
  access_logs_bucket     = var.access_logs_bucket
  log_retention_days     = var.log_retention_days
  secrets_revision       = var.secrets_revision
  bootstrap_admin_email  = var.bootstrap_admin_email
}

# Turns NetworkPolicy enforcement on in EKS Auto Mode. Without it the chart's policies do nothing.
resource "kubernetes_config_map_v1" "network_policy" {
  metadata {
    name      = "amazon-vpc-cni"
    namespace = "kube-system"
  }
  data = { "enable-network-policy-controller" = "true" }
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

  depends_on = [kubernetes_config_map_v1.network_policy]
}
