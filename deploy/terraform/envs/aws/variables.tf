# The settings most installs touch. modules/aws/variables.tf has the rest (sizes, versions, network
# ranges) with descriptions; add them to the module call in main.tf as needed.

variable "region" {
  type        = string
  description = "AWS region with at least three availability zones."
}

variable "use_fips_endpoint" {
  type        = bool
  default     = false
  description = "Call the AWS APIs through their FIPS endpoints."
}

variable "name" {
  type    = string
  default = "astrea"
}

variable "tags" {
  type    = map(string)
  default = {}
}

variable "vpc_cidr" {
  type    = string
  default = "10.40.0.0/16"
}

variable "cluster_endpoint_cidrs" {
  type        = list(string)
  default     = []
  description = "Networks allowed to reach the Kubernetes API over the internet. Empty: private endpoint only."
}

variable "cluster_admin_arns" {
  type    = list(string)
  default = []
}

variable "fips_nodes" {
  type    = bool
  default = false
}

variable "hostname" {
  type = string
}

variable "certificate_arn" {
  type = string
}

variable "internet_facing" {
  type    = bool
  default = true
}

variable "allowed_client_cidrs" {
  type    = list(string)
  default = ["0.0.0.0/0"]
}

variable "waf_acl_arn" {
  type    = string
  default = null
}

variable "access_logs_bucket" {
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
  description = "Null: the ECR registry created here."
}

variable "image_repository" {
  type        = string
  default     = null
  description = "Null: the ECR repository created here."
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
