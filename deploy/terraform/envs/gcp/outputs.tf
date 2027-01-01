output "image_repository_url" {
  value = "${module.platform.image_registry}/${module.platform.image_repository}"
}

output "credentials_secret_id" {
  value = module.platform.credentials_secret_id
}

output "load_balancer_ip" {
  description = "Create an A record for the hostname with this address. The managed certificate is issued once the record resolves."
  value       = module.platform.load_balancer_ip
}

output "kubeconfig_command" {
  value = "gcloud container clusters get-credentials ${module.platform.cluster_name} --region ${var.region} --project ${var.project}"
}
