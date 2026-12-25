variable "name" {
  type        = string
  description = "Prefix of every resource name. It ends up in the public certificate of the cache, so keep it free of sensitive words."
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,28}[a-z0-9]$", var.name))
    error_message = "name: 3-30 lowercase letters, digits and hyphens, starting with a letter."
  }
}

# --- Network ---

variable "vpc_cidr" {
  type        = string
  default     = "10.40.0.0/16"
  description = "IPv4 range of the VPC, /16 to /18."
}

variable "service_cidr" {
  type        = string
  default     = "172.20.0.0/16"
  description = "IPv4 range of Kubernetes Services. Must not overlap networks the pods talk to."
}

variable "nat_gateway_per_zone" {
  type        = bool
  default     = true
  description = "One NAT gateway per zone. False: a single one, cheaper, and a single point of failure for egress."
}

# --- Cluster ---

variable "kubernetes_version" {
  type    = string
  default = "1.35"
}

variable "cluster_endpoint_cidrs" {
  type        = list(string)
  default     = []
  description = "Networks allowed to reach the public Kubernetes API endpoint. Empty: private endpoint only, so Terraform has to run from inside the VPC or a connected network."
  validation {
    condition     = !contains(var.cluster_endpoint_cidrs, "0.0.0.0/0")
    error_message = "List specific networks. Use an empty list for a private endpoint."
  }
}

variable "cluster_admin_arns" {
  type        = list(string)
  default     = []
  description = "IAM roles or users with cluster-admin, besides the identity that creates the cluster."
}

variable "fips_nodes" {
  type        = bool
  default     = false
  description = "Run the service on its own node pool with FIPS-compatible node images (US regions) and node disks encrypted with the customer-managed key."
}

# --- Data stores ---

variable "db_instance_class" {
  type    = string
  default = "db.m7g.large"
}

variable "db_storage_gb" {
  type    = number
  default = 50
}

variable "db_multi_az" {
  type    = bool
  default = true
}

variable "db_backup_retention_days" {
  type    = number
  default = 30
}

variable "rds_ca_bundle" {
  type        = string
  default     = null
  description = "PEM bundle of the RDS root CAs. Null: downloaded from the AWS trust store of the region."
}

variable "cache_node_type" {
  type    = string
  default = "cache.t4g.small"
}

variable "cache_replicas" {
  type        = number
  default     = 1
  description = "Read replicas. 1 or more enables automatic failover over two zones."
}

variable "deletion_protection" {
  type        = bool
  default     = true
  description = "Refuse to delete the database and the cluster."
}

# --- Exposure ---

variable "hostname" {
  type        = string
  description = "Public DNS name of the service. Point it at the load balancer after the first install."
}

variable "certificate_arn" {
  type        = string
  description = "ACM certificate for hostname, in the same region."
}

variable "internet_facing" {
  type        = bool
  default     = true
  description = "False puts the load balancer in the private subnets."
}

variable "allowed_client_cidrs" {
  type        = list(string)
  default     = ["0.0.0.0/0"]
  description = "Networks allowed to reach the load balancer."
}

variable "ssl_policy" {
  type        = string
  default     = "ELBSecurityPolicy-TLS13-1-2-Res-FIPS-2023-04"
  description = "ELB security policy. The default allows TLS 1.2 and 1.3 and uses FIPS 140 validated cryptography on the load balancer."
}

variable "waf_acl_arn" {
  type        = string
  default     = null
  description = "Optional WAFv2 web ACL (regional) to attach."
}

variable "access_logs_bucket" {
  type        = string
  default     = null
  description = "Optional S3 bucket for load balancer access logs. It needs the ELB log-delivery bucket policy."
}

# --- Keys, logs, secrets ---

variable "log_retention_days" {
  type        = number
  default     = 365
  description = "Retention of control-plane, flow and database logs. CloudWatch accepts fixed values only, such as 365, 731, 1096."
}

variable "secrets_revision" {
  type        = number
  default     = 1
  description = "Increase to generate new database, cache, admin and JWT signing credentials."
}

variable "bootstrap_admin_email" {
  type        = string
  default     = null
  description = "First admin account. While set, its password is reset on every start, so set it to null after the first one. The account stays."
}
