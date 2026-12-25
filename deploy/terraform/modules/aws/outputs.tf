output "cluster_name" {
  value = aws_eks_cluster.this.name
}

output "cluster_endpoint" {
  value = aws_eks_cluster.this.endpoint
}

output "cluster_ca_certificate" {
  value = base64decode(aws_eks_cluster.this.certificate_authority[0].data)
}

output "image_registry" {
  description = "Registry host of the repository created for the service image."
  value       = split("/", aws_ecr_repository.this.repository_url)[0]
}

output "image_repository" {
  value = aws_ecr_repository.this.name
}

output "credentials_secret_arn" {
  description = "Secrets Manager secret with the generated credentials, including the first admin's password."
  value       = aws_secretsmanager_secret.this.arn
}

output "secret_data" {
  description = "Content of the Kubernetes Secret."
  ephemeral   = true
  value = merge({
    "database-url"    = "postgres://astrea:${local.stored.db_password}@${aws_db_instance.this.endpoint}/astrea_sda?sslmode=verify-full&sslrootcert=/etc/astrea/ca/ca.pem"
    "redis-url"       = "rediss://:${local.stored.redis_token}@${aws_elasticache_replication_group.this.primary_endpoint_address}:6379/0"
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
