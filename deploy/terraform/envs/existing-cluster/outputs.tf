output "test_command" {
  value = "helm --kube-context ${var.kube_context} -n ${module.app.namespace} test ${module.app.release_name}"
}
