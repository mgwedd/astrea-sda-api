terraform {
  required_version = ">= 1.12"
  required_providers {
    google      = { source = "hashicorp/google", version = "~> 8.12" }
    google-beta = { source = "hashicorp/google-beta", version = "~> 8.12" }
    helm        = { source = "hashicorp/helm", version = "~> 3.3" }
    kubernetes  = { source = "hashicorp/kubernetes", version = "~> 3.6" }
    random      = { source = "hashicorp/random", version = "~> 3.9" }
    tls         = { source = "hashicorp/tls", version = "~> 4.4" }
  }
}
