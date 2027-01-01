# Installs the chart on a cluster you already run: k3s, RKE2, OpenShift, another cloud.
# The namespace and the Secret exist beforehand (see the chart README), so no credential passes
# through Terraform.

provider "kubernetes" {
  config_path    = var.kubeconfig
  config_context = var.kube_context
}

provider "helm" {
  kubernetes = {
    config_path    = var.kubeconfig
    config_context = var.kube_context
  }
}

module "app" {
  source = "../../modules/app"

  release_name     = var.release_name
  namespace        = var.namespace
  create_namespace = false
  create_secret    = false
  secret_name      = var.secret_name
  secret_revision  = var.secret_revision
  chart            = var.chart
  chart_version    = var.chart_version
  image            = var.image
  values           = concat([for f in var.values_files : file(f)], var.helm_values)
}
