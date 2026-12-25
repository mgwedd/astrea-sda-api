variable "environment" {
  type        = string
  default     = "public"
  description = "Azure cloud: public or usgovernment. Must match the providers."
  validation {
    condition     = contains(["public", "usgovernment"], var.environment)
    error_message = "environment must be public or usgovernment."
  }
}

variable "location" {
  type        = string
  description = "Region name in its short form, such as westeurope or usgovvirginia."
}

variable "name" {
  type        = string
  description = "Prefix of every resource name."
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,13}[a-z0-9]$", var.name))
    error_message = "name: 3-15 lowercase letters, digits and hyphens, starting with a letter."
  }
}

variable "operator_cidrs" {
  type        = list(string)
  default     = []
  description = "Public addresses Terraform and administrators connect from. They may reach the Kubernetes API, Key Vault, the log storage and the registry. Empty: the Kubernetes API gets a private endpoint only, and Terraform has to run from the virtual network or one connected to it."
  validation {
    condition     = !contains(var.operator_cidrs, "0.0.0.0/0")
    error_message = "List specific networks."
  }
}

# --- Network ---

variable "vnet_cidr" {
  type        = string
  default     = "10.40.0.0/16"
  description = "IPv4 range of the virtual network, /16 to /18."
}

variable "pod_cidr" {
  type    = string
  default = "10.244.0.0/16"
}

variable "service_cidr" {
  type    = string
  default = "172.20.0.0/16"
}

variable "zones" {
  type        = list(string)
  default     = ["1", "2", "3"]
  description = "Availability zones for nodes and data. Empty in regions without zones."
}

# --- Cluster ---

variable "kubernetes_version" {
  type        = string
  default     = "1.35"
  description = "In Azure Government stay below 1.37: the only Key Vault integration available there ends with that version."
}

variable "node_vm_size" {
  type        = string
  default     = "Standard_D8s_v5"
  description = "One pod of the service requests 5 CPUs."
}

variable "node_count" {
  type    = object({ min = number, max = number })
  default = { min = 3, max = 6 }
}

variable "fips_nodes" {
  type        = bool
  default     = false
  description = "Node images with FIPS-validated cryptographic modules. Changing it replaces the nodes."
}

variable "host_encryption" {
  type        = bool
  default     = false
  description = "Encrypt temporary disks and caches on the host. The subscription needs the EncryptionAtHost feature registered."
}

variable "cluster_admin_group_ids" {
  type        = list(string)
  default     = []
  description = "Entra ID groups with cluster-admin, besides the identity that runs Terraform."
}

# --- Data stores ---

variable "db_sku" {
  type    = string
  default = "GP_Standard_D2ds_v5"
}

variable "db_storage_mb" {
  type    = number
  default = 65536
}

variable "db_high_availability" {
  type        = bool
  default     = true
  description = "Standby server in another zone, or in the same one where the region has no zones."
}

variable "db_backup_retention_days" {
  type        = number
  default     = 35
  description = "7 to 35."
}

variable "cache_sku" {
  type    = string
  default = "Balanced_B1"
}

variable "deletion_protection" {
  type        = bool
  default     = true
  description = "Lock the resource group against deletion of anything in it."
}

# --- Exposure ---

variable "hostname" {
  type        = string
  description = "DNS name of the service."
}

variable "tls_secret_name" {
  type        = string
  default     = "astrea-tls"
  description = "kubernetes.io/tls Secret with the certificate for hostname, in the release namespace. Create it yourself."
}

variable "internet_facing" {
  type        = bool
  default     = true
  description = "False gives the load balancer an address in the virtual network."
}

variable "allowed_client_cidrs" {
  type        = list(string)
  default     = ["0.0.0.0/0"]
  description = "Networks allowed to reach the load balancer."
}

# --- Logs, secrets ---

variable "log_retention_days" {
  type        = number
  default     = 365
  description = "Retention of control-plane, audit, database and flow logs in the storage account created here."
}

variable "log_analytics_workspace_id" {
  type        = string
  default     = null
  description = "Optional workspace that also receives the control-plane, audit and database logs, for queries and alerts."
}

variable "network_watcher" {
  type        = object({ name = string, resource_group_name = string })
  default     = null
  description = "Network Watcher of the region. Null: the one Azure creates by itself."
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
