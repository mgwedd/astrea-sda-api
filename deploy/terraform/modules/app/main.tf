# Installs the chart. Cloud-agnostic: the caller configures the helm and kubernetes providers.

locals {
  namespace = var.create_namespace ? kubernetes_namespace_v1.this[0].metadata[0].name : var.namespace
  revision  = substr(sha256(var.secret_revision), 0, 8)
}

resource "kubernetes_namespace_v1" "this" {
  count = var.create_namespace ? 1 : 0

  metadata {
    name = var.namespace
    labels = {
      "pod-security.kubernetes.io/enforce" = "restricted"
      "pod-security.kubernetes.io/warn"    = "restricted"
      "pod-security.kubernetes.io/audit"   = "restricted"
    }
  }
}

resource "kubernetes_secret_v1" "this" {
  count = var.create_secret ? 1 : 0

  metadata {
    name      = var.secret_name
    namespace = local.namespace
  }

  # Write-only: Terraform sends the content when the revision changes and never records it.
  data_wo          = var.secret_data
  data_wo_revision = parseint(local.revision, 16)
}

resource "helm_release" "this" {
  name      = var.release_name
  namespace = local.namespace
  chart     = coalesce(var.chart, "${path.module}/../../../helm/astrea-sda-api")
  version   = var.chart_version

  values = concat([yamlencode({
    image = var.image
    secrets = {
      existingSecret = var.secret_name
      revision       = local.revision
    }
  })], var.values)

  # A failed upgrade returns to the previous release. Database migrations are not undone.
  atomic          = true
  cleanup_on_fail = true
  wait            = true
  timeout         = var.timeout_seconds

  depends_on = [kubernetes_secret_v1.this]
}
