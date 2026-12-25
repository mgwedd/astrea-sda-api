output "cluster_name" {
  value = google_container_cluster.this.name
}

output "cluster_endpoint" {
  value = "https://${google_container_cluster.this.endpoint}"
}

output "cluster_ca_certificate" {
  value = base64decode(google_container_cluster.this.master_auth[0].cluster_ca_certificate)
}

output "image_registry" {
  description = "Registry host of the repository created for the service image."
  value       = "${var.region}-docker.pkg.dev"
}

output "image_repository" {
  value = "${var.project}/${google_artifact_registry_repository.this.repository_id}/astrea-sda-api"
}

output "load_balancer_ip" {
  description = "Address to point the hostname at. Null for the internal load balancer: read it from the Gateway."
  value       = one(google_compute_global_address.lb[*].address)
}

output "credentials_secret_id" {
  description = "Secret Manager secret with the generated credentials, including the first admin's password."
  value       = google_secret_manager_secret.this.id
}

output "secret_data" {
  description = "Content of the Kubernetes Secret."
  ephemeral   = true
  value = merge({
    "database-url" = "postgres://${google_sql_user.this.name}:${local.stored.db_password}@${local.db_host}:5432/${google_sql_database.this.name}?sslmode=verify-full&sslrootcert=/etc/astrea/ca/ca.pem"
    # Memorystore certificates carry no name the client could verify, and its CA is specific to the
    # instance: the connection is encrypted and password-protected, the server is not authenticated.
    "redis-url"       = "rediss://:${google_redis_instance.this.auth_string}@${google_redis_instance.this.host}:${google_redis_instance.this.port}/0#insecure"
    "rsa-private.pem" = local.stored.rsa_private_pem
    "rsa-public.pem"  = local.stored.rsa_public_pem
    }, var.bootstrap_admin_email == null ? {} : {
    "bootstrap-admin-email"    = var.bootstrap_admin_email
    "bootstrap-admin-password" = local.stored.admin_password
  })
}

output "secret_revision" {
  value = "${var.secrets_revision}/${coalesce(var.bootstrap_admin_email, "-")}"
}

output "helm_values" {
  description = "Chart values that connect the release to this platform."
  value       = yamlencode(local.helm_values)
}
