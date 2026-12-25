variable "project" {
  type        = string
  description = "Project ID. Use a project of its own: audit settings and service agents apply to the whole project. For regulated workloads create it inside an Assured Workloads folder first."
}

variable "region" {
  type = string
}

variable "name" {
  type        = string
  description = "Prefix of every resource name."
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,18}[a-z0-9]$", var.name))
    error_message = "name: 3-20 lowercase letters, digits and hyphens, starting with a letter."
  }
}

# --- Network ---

variable "node_cidr" {
  type    = string
  default = "10.40.0.0/20"
}

variable "pod_cidr" {
  type    = string
  default = "10.44.0.0/16"
}

variable "service_cidr" {
  type    = string
  default = "10.48.0.0/20"
}

variable "data_cidr" {
  type        = string
  default     = "10.50.0.0/20"
  description = "Range peered with Google's network for Cloud SQL and Memorystore."
}

variable "proxy_cidr" {
  type        = string
  default     = "10.51.0.0/23"
  description = "Proxy-only subnet of the internal load balancer. Used when internet_facing is false."
}

# --- Cluster ---

variable "cluster_endpoint_cidrs" {
  type        = list(string)
  default     = []
  description = "Networks allowed to reach the public Kubernetes API endpoint. Empty: private endpoint only, so Terraform has to run from a connected network."
  validation {
    condition     = !contains(var.cluster_endpoint_cidrs, "0.0.0.0/0")
    error_message = "List specific networks. Use an empty list for a private endpoint."
  }
}

variable "cluster_private_cidrs" {
  type        = list(string)
  default     = []
  description = "Connected private networks (VPN, bastion) allowed to reach the private Kubernetes API endpoint."
}

variable "release_channel" {
  type    = string
  default = "REGULAR"
}

variable "binary_authorization" {
  type        = bool
  default     = false
  description = "Enforce the project's Binary Authorization policy, which you define separately."
}

# --- Data stores ---

variable "db_tier" {
  type    = string
  default = "db-custom-2-7680"
}

variable "db_storage_gb" {
  type    = number
  default = 50
}

variable "db_backup_retention_days" {
  type    = number
  default = 30
}

variable "cache_memory_gb" {
  type    = number
  default = 1
}

variable "deletion_protection" {
  type        = bool
  default     = true
  description = "Refuse to delete the database and the cluster."
}

# --- Exposure ---

variable "hostname" {
  type        = string
  description = "DNS name of the service."
}

variable "internet_facing" {
  type        = bool
  default     = true
  description = "True: global load balancer with a Google-managed certificate. False: regional internal load balancer, with the certificate from tls_secret_name."
}

variable "tls_secret_name" {
  type        = string
  default     = "astrea-tls"
  description = "Internal load balancer only: kubernetes.io/tls Secret in the release namespace. Create it yourself."
}

variable "allowed_client_cidrs" {
  type        = list(string)
  default     = ["0.0.0.0/0"]
  description = "Networks allowed to reach the public load balancer, enforced by Cloud Armor."
}

variable "ssl_profile" {
  type        = string
  default     = "FIPS_202205"
  description = "TLS profile of the load balancer, always with TLS 1.2 as the minimum. FIPS_202205 or RESTRICTED."
  validation {
    condition     = contains(["FIPS_202205", "RESTRICTED"], var.ssl_profile)
    error_message = "ssl_profile must be FIPS_202205 or RESTRICTED."
  }
}

# --- Logs, secrets ---

variable "log_retention_days" {
  type        = number
  default     = 365
  description = "Retention of the log bucket created here: control plane, audit, flow, database and service logs."
}

variable "data_access_audit_logs" {
  type        = bool
  default     = true
  description = "Record reads as well as changes for the Kubernetes API, Cloud SQL, Secret Manager and Cloud KMS. Sets the audit configuration of these services for the whole project."
}

variable "secrets_revision" {
  type        = number
  default     = 1
  description = "Increase to generate new database, admin and JWT signing credentials."
}

variable "bootstrap_admin_email" {
  type        = string
  default     = null
  description = "First admin account. While set, its password is reset on every start, so set it to null after the first one. The account stays."
}
