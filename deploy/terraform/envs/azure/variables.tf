# See modules/azure/variables.tf for details and further settings.

variable "environment" {
  type        = string
  default     = "public"
  description = "public or usgovernment."
}

variable "subscription_id" {
  type = string
}

variable "location" {
  type        = string
  description = "Short form, such as westeurope or usgovvirginia."
}

variable "name" {
  type    = string
  default = "astrea"
}

variable "zones" {
  type        = list(string)
  default     = ["1", "2", "3"]
  description = "Empty in regions without availability zones."
}

variable "operator_cidrs" {
  type        = list(string)
  default     = []
  description = "Public addresses Terraform and administrators connect from. Empty: private endpoints only."
}

variable "cluster_admin_group_ids" {
  type    = list(string)
  default = []
}

variable "kubernetes_version" {
  type    = string
  default = "1.35"
}

variable "fips_nodes" {
  type    = bool
  default = false
}

variable "host_encryption" {
  type        = bool
  default     = false
  description = "Needs the EncryptionAtHost feature registered in the subscription."
}

variable "hostname" {
  type        = string
  description = "DNS name of the service."
}

variable "tls_secret_name" {
  type        = string
  default     = "astrea-tls"
  description = "kubernetes.io/tls Secret with the certificate, which you create in the namespace."
}

variable "internet_facing" {
  type    = bool
  default = true
}

variable "allowed_client_cidrs" {
  type    = list(string)
  default = ["0.0.0.0/0"]
}

variable "log_analytics_workspace_id" {
  type    = string
  default = null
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
  description = "Null: the registry created here."
}

variable "image_repository" {
  type        = string
  default     = null
  description = "Null: astrea-sda-api."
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
