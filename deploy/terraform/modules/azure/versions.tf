terraform {
  required_version = ">= 1.12"
  required_providers {
    azapi   = { source = "azure/azapi", version = "~> 2.14" }
    azurerm = { source = "hashicorp/azurerm", version = "~> 5.16" }
    random  = { source = "hashicorp/random", version = "~> 3.9" }
    tls     = { source = "hashicorp/tls", version = "~> 4.4" }
  }
}
