# The settings most installs touch. modules/gcp/variables.tf has the rest (sizes, network ranges)
# with descriptions; add them to the module call in main.tf as needed.

variable "project" {
  type        = string
  description = "Project ID, a project of its own. For regulated workloads: created inside an Assured Workloads folder."
}

variable "region" {
  type = string
}

variable "name" {
  type    = string
  default = "astrea"
}

variable "labels" {
  type    = map(string)
  default = {}
}

variable "cluster_endpoint_cidrs" {
  type        = list(string)
  default     = []
  description = "Networks allowed to reach the Kubernetes API over the internet. Empty: private endpoint only."
}

variable "cluster_private_cidrs" {
  type        = list(string)
  default     = []
  description = "Connected private networks allowed to reach the private endpoint."
}

variable "hostname" {
  type = string
}

variable "internet_facing" {
  type    = bool
  default = true
}

variable "tls_secret_name" {
  type        = string
  default     = "astrea-tls"
  description = "Internal load balancer only: TLS Secret in the astrea namespace, created by you."
}

variable "allowed_client_cidrs" {
  type    = list(string)
  default = ["0.0.0.0/0"]
}

variable "log_retention_days" {
  type    = number
  default = 365
}

variable "secrets_revision" {
  type    = number
  default = 1
}

variable "bootstrap_admin_email" {
  type    = string
  default = null
}

variable "image_registry" {
  type        = string
  default     = null
  description = "Null: the Artifact Registry created here."
}

variable "image_repository" {
  type        = string
  default     = null
  description = "Null: the Artifact Registry repository created here."
}

variable "image_tag" {
  type    = string
  default = ""
}

variable "image_digest" {
  type        = string
  default     = ""
  description = "sha256:... Preferred over the tag."
}

variable "helm_values" {
  type        = list(string)
  default     = []
  description = "Extra chart values as YAML documents, merged last. A list such as extraObjects replaces the platform's list."
}
