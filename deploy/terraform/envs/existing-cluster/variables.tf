variable "kubeconfig" {
  type    = string
  default = "~/.kube/config"
}

variable "kube_context" {
  type        = string
  description = "Context to install into. Required, so that a changed default context cannot redirect the release."
}

variable "release_name" {
  type    = string
  default = "astrea"
}

variable "namespace" {
  type        = string
  default     = "astrea"
  description = "Existing namespace, labelled pod-security.kubernetes.io/enforce=restricted."
}

variable "secret_name" {
  type        = string
  default     = "astrea-sda-api"
  description = "Existing Secret with the keys listed in the chart README."
}

variable "secret_revision" {
  type        = string
  default     = "1"
  description = "Change after editing the Secret, to restart the pods."
}

variable "chart" {
  type        = string
  default     = null
  description = "Null: the chart in this repository. Or a .tgz file or an oci:// reference."
}

variable "chart_version" {
  type    = string
  default = null
}

variable "image" {
  type = object({
    registry   = optional(string, "")
    repository = optional(string, "astrea-sda-api")
    tag        = optional(string, "")
    digest     = optional(string, "")
  })
}

variable "values_files" {
  type        = list(string)
  default     = []
  description = "Values files, later ones win."
}

variable "helm_values" {
  type        = list(string)
  default     = []
  description = "Extra values as YAML documents, merged last."
}
