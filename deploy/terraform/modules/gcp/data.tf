# --- PostgreSQL ---

# Cloud SQL blocks reuse of a deleted instance's name for a week.
resource "random_id" "db" {
  byte_length = 2
}

resource "google_sql_database_instance" "this" {
  project             = var.project
  name                = "${var.name}-${random_id.db.hex}"
  region              = var.region
  database_version    = "POSTGRES_16"
  encryption_key_name = google_kms_crypto_key.this["data"].id
  deletion_protection = var.deletion_protection

  settings {
    edition                     = "ENTERPRISE"
    tier                        = var.db_tier
    availability_type           = "REGIONAL"
    disk_type                   = "PD_SSD"
    disk_size                   = var.db_storage_gb
    disk_autoresize             = true
    deletion_protection_enabled = var.deletion_protection

    ip_configuration {
      ipv4_enabled    = false
      private_network = google_compute_network.this.id
      ssl_mode        = "ENCRYPTED_ONLY"
      # This CA puts the instance's DNS name into the server certificate, so clients can check it.
      server_ca_mode                   = "GOOGLE_MANAGED_CAS_CA"
      server_certificate_rotation_mode = "AUTOMATIC_ROTATION_DURING_MAINTENANCE"
    }

    backup_configuration {
      enabled                        = true
      location                       = var.region
      point_in_time_recovery_enabled = true
      transaction_log_retention_days = 7
      backup_retention_settings {
        retained_backups = var.db_backup_retention_days
      }
    }

    dynamic "database_flags" {
      for_each = ["log_connections", "log_disconnections"]
      content {
        name  = database_flags.value
        value = "on"
      }
    }
  }

  depends_on = [google_service_networking_connection.data, google_kms_crypto_key_iam_member.this]
}

resource "google_sql_database" "this" {
  project         = var.project
  instance        = google_sql_database_instance.this.name
  name            = "astrea_sda"
  deletion_policy = "ABANDON"
}

resource "google_sql_user" "this" {
  project             = var.project
  instance            = google_sql_database_instance.this.name
  name                = "astrea"
  password_wo         = local.stored.db_password
  password_wo_version = var.secrets_revision
  deletion_policy     = "ABANDON"
}

data "google_sql_ca_certs" "this" {
  project  = var.project
  instance = google_sql_database_instance.this.name
}

# Cloud SQL assigns the name but does not publish it for instances reached over peering.
locals {
  db_fqdn = coalesce(concat(
    [for n in google_sql_database_instance.this.dns_names : n.name if n.connection_type == "PRIVATE_SERVICES_ACCESS"],
    [google_sql_database_instance.this.dns_name],
  )...)
  db_host = trimsuffix(local.db_fqdn, ".")
}

resource "google_dns_managed_zone" "db" {
  project    = var.project
  name       = "${var.name}-db"
  dns_name   = "${local.db_host}."
  visibility = "private"
  private_visibility_config {
    networks {
      network_url = google_compute_network.this.id
    }
  }
}

resource "google_dns_record_set" "db" {
  project      = var.project
  managed_zone = google_dns_managed_zone.db.name
  name         = "${local.db_host}."
  type         = "A"
  ttl          = 60
  rrdatas      = [google_sql_database_instance.this.private_ip_address]
}

# --- Redis ---

resource "google_redis_instance" "this" {
  project                 = var.project
  name                    = var.name
  region                  = var.region
  tier                    = "STANDARD_HA"
  memory_size_gb          = var.cache_memory_gb
  redis_version           = "REDIS_7_2"
  connect_mode            = "PRIVATE_SERVICE_ACCESS"
  authorized_network      = google_compute_network.this.id
  auth_enabled            = true
  transit_encryption_mode = "SERVER_AUTHENTICATION"
  customer_managed_key    = google_kms_crypto_key.this["data"].id

  depends_on = [google_service_networking_connection.data, google_kms_crypto_key_iam_member.this]
}
