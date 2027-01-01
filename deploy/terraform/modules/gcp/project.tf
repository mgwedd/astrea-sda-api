data "google_project" "this" {
  project_id = var.project
}

resource "google_project_service" "this" {
  for_each = toset([
    "artifactregistry.googleapis.com",
    "cloudkms.googleapis.com",
    "cloudresourcemanager.googleapis.com",
    "compute.googleapis.com",
    "container.googleapis.com",
    "dns.googleapis.com",
    "iam.googleapis.com",
    "logging.googleapis.com",
    "redis.googleapis.com",
    "secretmanager.googleapis.com",
    "servicenetworking.googleapis.com",
    "sqladmin.googleapis.com",
  ])
  project            = var.project
  service            = each.key
  disable_on_destroy = false
}

# Creates the Google-managed accounts that use the encryption keys on behalf of each service.
resource "google_project_service_identity" "this" {
  provider = google-beta
  for_each = toset(["artifactregistry", "container", "redis", "secretmanager", "sqladmin"])
  project  = var.project
  service  = "${each.key}.googleapis.com"

  depends_on = [google_project_service.this]
}

data "google_logging_project_cmek_settings" "this" {
  project    = var.project
  depends_on = [google_project_service.this]
}

# --- Keys ---
#   cluster: Kubernetes Secrets and node disks
#   data:    database, cache, Secret Manager, container registry
#   logs:    log bucket
locals {
  number = data.google_project.this.number
  kms_users = {
    cluster = {
      gke     = "service-${local.number}@container-engine-robot.iam.gserviceaccount.com"
      compute = "service-${local.number}@compute-system.iam.gserviceaccount.com"
    }
    data = {
      sql      = "service-${local.number}@gcp-sa-cloud-sql.iam.gserviceaccount.com"
      redis    = "service-${local.number}@cloud-redis.iam.gserviceaccount.com"
      secrets  = "service-${local.number}@gcp-sa-secretmanager.iam.gserviceaccount.com"
      registry = "service-${local.number}@gcp-sa-artifactregistry.iam.gserviceaccount.com"
    }
    logs = {
      logging = data.google_logging_project_cmek_settings.this.service_account_id
    }
  }
  kms_grants = merge([for key, users in local.kms_users : { for user, email in users : "${key}-${user}" => { key = key, email = email } }]...)
}

# Google never deletes key rings: after a destroy, pick another name or import the old one.
resource "google_kms_key_ring" "this" {
  project    = var.project
  name       = var.name
  location   = var.region
  depends_on = [google_project_service.this]
}

resource "google_kms_crypto_key" "this" {
  for_each        = local.kms_users
  name            = each.key
  key_ring        = google_kms_key_ring.this.id
  rotation_period = "7776000s" # 90 days
  version_template {
    algorithm        = "GOOGLE_SYMMETRIC_ENCRYPTION"
    protection_level = "HSM"
  }
}

resource "google_kms_crypto_key_iam_member" "this" {
  for_each      = local.kms_grants
  crypto_key_id = google_kms_crypto_key.this[each.value.key].id
  role          = "roles/cloudkms.cryptoKeyEncrypterDecrypter"
  member        = "serviceAccount:${each.value.email}"
  depends_on    = [google_project_service_identity.this]
}
