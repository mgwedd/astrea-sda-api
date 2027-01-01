output "image_repository_url" {
  value = "${module.platform.image_registry}/${module.platform.image_repository}"
}

output "credentials_secret_id" {
  value = module.platform.credentials_secret_id
}

output "gateway_address_command" {
  description = "Prints the load balancer's address. Create a DNS record for the hostname with it."
  value       = "kubectl -n ${module.app.namespace} get gateway"
}

output "kubeconfig_command" {
  value = "az aks get-credentials --resource-group ${module.platform.resource_group_name} --name ${module.platform.cluster_name} && kubelogin convert-kubeconfig -l azurecli"
}
