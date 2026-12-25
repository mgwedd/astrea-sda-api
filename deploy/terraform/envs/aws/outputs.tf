output "image_repository_url" {
  value = "${module.platform.image_registry}/${module.platform.image_repository}"
}

output "credentials_secret_arn" {
  value = module.platform.credentials_secret_arn
}

output "kubeconfig_command" {
  value = "aws eks update-kubeconfig --region ${var.region} --name ${module.platform.cluster_name}"
}

output "load_balancer_command" {
  description = "Prints the DNS name to point the hostname at."
  value       = "kubectl -n ${module.app.namespace} get ingress"
}
