provider "google" {
  project        = var.project
  region         = var.region
  default_labels = merge({ application = "astrea-sda-api", managed-by = "terraform" }, var.labels)
}

provider "google-beta" {
  project = var.project
  region  = var.region
}

# Short-lived token of whoever runs Terraform; it is not stored.
ephemeral "google_client_config" "this" {}

provider "kubernetes" {
  host                   = module.platform.cluster_endpoint
  cluster_ca_certificate = module.platform.cluster_ca_certificate
  token                  = ephemeral.google_client_config.this.access_token
}

provider "helm" {
  kubernetes = {
    host                   = module.platform.cluster_endpoint
    cluster_ca_certificate = module.platform.cluster_ca_certificate
    token                  = ephemeral.google_client_config.this.access_token
  }
}

module "platform" {
  source = "../../modules/gcp"

  project                = var.project
  region                 = var.region
  name                   = var.name
  cluster_endpoint_cidrs = var.cluster_endpoint_cidrs
  cluster_private_cidrs  = var.cluster_private_cidrs
  hostname               = var.hostname
  internet_facing        = var.internet_facing
  tls_secret_name        = var.tls_secret_name
  allowed_client_cidrs   = var.allowed_client_cidrs
  log_retention_days     = var.log_retention_days
  secrets_revision       = var.secrets_revision
  bootstrap_admin_email  = var.bootstrap_admin_email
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
