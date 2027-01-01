# --- Load balancer parts that live outside the cluster ---

resource "google_compute_global_address" "lb" {
  count      = var.internet_facing ? 1 : 0
  project    = var.project
  name       = "${var.name}-lb"
  depends_on = [google_project_service.this]
}

resource "google_compute_managed_ssl_certificate" "this" {
  count   = var.internet_facing ? 1 : 0
  project = var.project
  name    = "${var.name}-${substr(sha256(var.hostname), 0, 8)}"
  managed {
    domains = [var.hostname]
  }
  lifecycle {
    create_before_destroy = true
  }
  depends_on = [google_project_service.this]
}

resource "google_compute_ssl_policy" "this" {
  count           = var.internet_facing ? 1 : 0
  project         = var.project
  name            = var.name
  profile         = var.ssl_profile
  min_tls_version = "TLS_1_2"
  depends_on      = [google_project_service.this]
}

resource "google_compute_region_ssl_policy" "this" {
  count           = var.internet_facing ? 0 : 1
  project         = var.project
  region          = var.region
  name            = var.name
  profile         = var.ssl_profile
  min_tls_version = "TLS_1_2"
  depends_on      = [google_project_service.this]
}

resource "google_compute_security_policy" "this" {
  count   = var.internet_facing ? 1 : 0
  project = var.project
  name    = var.name

  # A rule holds at most ten ranges.
  dynamic "rule" {
    for_each = chunklist(var.allowed_client_cidrs, 10)
    content {
      action   = "allow"
      priority = 1000 + rule.key
      match {
        versioned_expr = "SRC_IPS_V1"
        config {
          src_ip_ranges = rule.value
        }
      }
    }
  }
  rule {
    action   = "deny(403)"
    priority = 2147483647
    match {
      versioned_expr = "SRC_IPS_V1"
      config {
        src_ip_ranges = ["*"]
      }
    }
  }
  depends_on = [google_project_service.this]
}

locals {
  # The chart renders these as templates, which fills in the name of its Service and Gateway.
  chart_fullname = "{{ include \"astrea.fullname\" . }}"
  service_ref    = { group = "", kind = "Service", name = local.chart_fullname }

  policy_objects = [
    {
      apiVersion = "networking.gke.io/v1"
      kind       = "HealthCheckPolicy"
      metadata   = { name = local.chart_fullname }
      spec = {
        default   = { config = { type = "HTTP", httpHealthCheck = { port = 8080, requestPath = "/ready" } } }
        targetRef = local.service_ref
      }
    },
    {
      apiVersion = "networking.gke.io/v1"
      kind       = "GCPBackendPolicy"
      metadata   = { name = local.chart_fullname }
      spec = {
        default = merge(
          {
            # Longer than the service's own 60 s request timeout.
            timeoutSec         = 75
            connectionDraining = { drainingTimeoutSec = 30 }
            logging            = { enabled = true, sampleRate = 1000000 }
          },
          var.internet_facing ? { securityPolicy = google_compute_security_policy.this[0].name } : {},
        )
        targetRef = local.service_ref
      }
    },
    {
      apiVersion = "networking.gke.io/v1"
      kind       = "GCPGatewayPolicy"
      metadata   = { name = local.chart_fullname }
      spec = {
        default   = { sslPolicy = var.internet_facing ? google_compute_ssl_policy.this[0].name : google_compute_region_ssl_policy.this[0].name }
        targetRef = { group = "gateway.networking.k8s.io", kind = "Gateway", name = local.chart_fullname }
      }
    },
  ]

  helm_values = {
    caCertificates = join("\n", [for c in data.google_sql_ca_certs.this.certs : trimspace(c.cert)])
    # Google's load balancers append to X-Forwarded-For. The chart default
    # RATE_LIMIT_TRUSTED_PROXY_HOPS=0 ignores that header. Set it to the number of appending
    # proxies to rate-limit each client. The retired RATE_LIMIT_TRUST_FORWARDED_FOR stops the process.
    nodeSelector = { "kubernetes.io/arch" = "amd64" }
    # Autopilot accepts between 1 and 6.5 GiB of memory per CPU.
    resources = {
      requests = { cpu = "5", memory = "5Gi" }
      limits   = { cpu = "5", memory = "5Gi" }
    }

    gateway = merge(
      {
        create    = true
        className = var.internet_facing ? "gke-l7-global-external-managed" : "gke-l7-rilb"
      },
      var.internet_facing ? {
        addresses = [{ type = "NamedAddress", value = google_compute_global_address.lb[0].name }]
      } : {},
      { tls = { for k, v in {
        options         = var.internet_facing ? { "networking.gke.io/pre-shared-certs" = google_compute_managed_ssl_certificate.this[0].name } : null
        certificateRefs = var.internet_facing ? null : [{ name = var.tls_secret_name }]
      } : k => v if v != null } },
    )
    httpRoute = { enabled = true, hostnames = [var.hostname] }

    networkPolicy = {
      # Google's documented ranges for load balancers and health checks, and the internal proxies.
      ingressFrom = [for c in concat(["35.191.0.0/16", "130.211.0.0/22"], var.internet_facing ? [] : [var.proxy_cidr]) : { ipBlock = { cidr = c } }]
      postgres    = { to = [{ ipBlock = { cidr = "${google_sql_database_instance.this.private_ip_address}/32" } }] }
      redis       = { port = google_redis_instance.this.port, to = [{ ipBlock = { cidr = "${google_redis_instance.this.host}/32" } }] }
    }

    preStopSleepSeconds           = 15
    terminationGracePeriodSeconds = 45
    extraObjects                  = local.policy_objects
  }
}
