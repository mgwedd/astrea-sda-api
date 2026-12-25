# The project's _Default bucket also keeps its own copy for 30 days under Google-managed keys, and
# _Required keeps admin activity for 400 days; both exist in every project.
resource "google_logging_project_bucket_config" "this" {
  project        = var.project
  location       = var.region
  bucket_id      = var.name
  retention_days = var.log_retention_days
  cmek_settings {
    kms_key_name = google_kms_crypto_key.this["logs"].id
  }
  depends_on = [google_kms_crypto_key_iam_member.this]
}

resource "google_logging_project_sink" "this" {
  project                = var.project
  name                   = var.name
  destination            = "logging.googleapis.com/${google_logging_project_bucket_config.this.id}"
  unique_writer_identity = true
  filter = join(" OR ", [
    "log_id(\"cloudaudit.googleapis.com/activity\")",
    "log_id(\"cloudaudit.googleapis.com/data_access\")",
    "log_id(\"cloudaudit.googleapis.com/system_event\")",
    "log_id(\"cloudaudit.googleapis.com/policy\")",
    "log_id(\"compute.googleapis.com/vpc_flows\")",
    "log_id(\"requests\")",
    "resource.labels.cluster_name=\"${var.name}\"",
    "resource.type=\"cloudsql_database\"",
    "resource.type=\"redis_instance\"",
    "resource.type=\"nat_gateway\"",
  ])
}

resource "google_project_iam_audit_config" "this" {
  for_each = toset(var.data_access_audit_logs ? ["container", "cloudsql", "secretmanager", "cloudkms"] : [])
  project  = var.project
  service  = "${each.key}.googleapis.com"
  dynamic "audit_log_config" {
    for_each = ["ADMIN_READ", "DATA_READ", "DATA_WRITE"]
    content {
      log_type = audit_log_config.value
    }
  }
}
