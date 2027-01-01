variable "release_name" {
  type        = string
  default     = "astrea"
  description = "Helm release name."
}

variable "namespace" {
  type        = string
  default     = "astrea"
  description = "Namespace of the release."
}

variable "create_namespace" {
  type        = bool
  default     = true
  description = "Create the namespace, labelled so Kubernetes enforces the `restricted` Pod Security Standard. When false, label yours yourself."
}

variable "chart" {
  type        = string
  default     = null
  description = "Chart directory, .tgz file or oci:// reference. Default: the chart in this repository."
}

variable "chart_version" {
  type        = string
  default     = null
  description = "Chart version, for oci:// references."
}

variable "image" {
  type = object({
    registry   = optional(string, "")
    repository = optional(string, "astrea-sda-api")
    tag        = optional(string, "")
    digest     = optional(string, "")
  })
  description = "Image to run. digest (sha256:...) wins over tag; pin it in production."

  validation {
    condition     = var.image.digest == "" || can(regex("^sha256:[0-9a-f]{64}$", var.image.digest))
    error_message = "image.digest must look like sha256:<64 hex digits>."
  }
}

variable "values" {
  type        = list(string)
  default     = []
  description = "YAML documents merged over the chart defaults, later ones win. Lists are replaced, not merged. Kept in the Terraform state: no secrets here."
}

variable "secret_name" {
  type        = string
  default     = "astrea-sda-api"
  description = "Kubernetes Secret the pods read."
}

variable "create_secret" {
  type        = bool
  default     = true
  description = "Write secret_data into the Secret. When false, the Secret must already exist."
}

variable "secret_data" {
  type        = map(string)
  default     = {}
  ephemeral   = true
  description = "Content of the Secret (keys: see the chart README). Never stored in the plan or the state."
}

variable "secret_revision" {
  type        = string
  default     = "1"
  description = "Any non-secret text. Changing it rewrites the Secret from secret_data and restarts the pods."
}

variable "timeout_seconds" {
  type        = number
  default     = 900
  description = "How long Helm waits for the pods to become ready before rolling back."
}
