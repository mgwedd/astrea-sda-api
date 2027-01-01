locals {
  gateway_annotations = var.internet_facing ? {} : {
    "service.beta.kubernetes.io/azure-load-balancer-internal" = "true"
  }

  # Adjusts what Azure generates for the Gateway.
  gateway_options = {
    apiVersion = "v1"
    kind       = "ConfigMap"
    metadata   = { name = "${var.name}-gateway" }
    data = {
      # The namespace enforces the restricted Pod Security Standard, which wants this set.
      deployment = yamlencode({
        spec = { template = { spec = { securityContext = { seccompProfile = { type = "RuntimeDefault" } } } } }
      })
      # Local keeps the client's address, which the gateway appends to X-Forwarded-For. The health
      # probe settings Azure adds only fit the other mode, so they are removed.
      service = yamlencode({
        metadata = {
          annotations = {
            for s in ["port", "protocol", "request-path"] : "service.beta.kubernetes.io/port_443_health-probe_${s}" => null
          }
        }
        spec = {
          externalTrafficPolicy    = "Local"
          loadBalancerSourceRanges = var.allowed_client_cidrs
        }
      })
    }
  }

  helm_values = merge(
    {
      # The Gateway's proxy appends the client address to X-Forwarded-For.
      config       = { RATE_LIMIT_TRUSTED_PROXY_HOPS = "1" }
      nodeSelector = { "kubernetes.io/arch" = "amd64" }

      gateway = {
        create    = true
        className = "approuting-istio"
        infrastructure = {
          annotations   = local.gateway_annotations
          parametersRef = { group = "", kind = "ConfigMap", name = local.gateway_options.metadata.name }
        }
        tls = { certificateRefs = [{ name = var.tls_secret_name }] }
      }
      httpRoute = { enabled = true, hostnames = [var.hostname] }

      networkPolicy = {
        # The Gateway's proxy pods, which run in the release namespace.
        ingressFrom = [{ podSelector = { matchExpressions = [{ key = "gateway.networking.k8s.io/gateway-name", operator = "Exists" }] } }]
        postgres    = { to = [for c in azurerm_subnet.db.address_prefixes : { ipBlock = { cidr = c } }] }
        redis       = { port = 10000, to = [for c in azurerm_subnet.endpoints.address_prefixes : { ipBlock = { cidr = c } }] }
      }

      preStopSleepSeconds           = 15
      terminationGracePeriodSeconds = 45
      extraObjects                  = [local.gateway_options]
    },
    { for k, v in { redis = { mode = "bundled" } } : k => v if local.gov },
  )
}
