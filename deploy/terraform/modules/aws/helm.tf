locals {
  load_balancer_attributes = merge(
    {
      # Longer than the service's own 60 s request timeout.
      "idle_timeout.timeout_seconds"                    = "75"
      "routing.http.drop_invalid_header_fields.enabled" = "true"
    },
    var.access_logs_bucket == null ? {} : {
      "access_logs.s3.enabled" = "true"
      "access_logs.s3.bucket"  = var.access_logs_bucket
      "access_logs.s3.prefix"  = var.name
    },
  )

  # The chart creates these with the release, because Terraform cannot plan custom resources before
  # the cluster exists.
  ingress_objects = [
    {
      apiVersion = "eks.amazonaws.com/v1"
      kind       = "IngressClassParams"
      metadata   = { name = var.name }
      spec = {
        scheme                 = var.internet_facing ? "internet-facing" : "internal"
        certificateARNs        = [var.certificate_arn]
        sslPolicy              = var.ssl_policy
        inboundCIDRs           = var.allowed_client_cidrs
        loadBalancerAttributes = [for k, v in local.load_balancer_attributes : { key = k, value = v }]
      }
    },
    {
      apiVersion = "networking.k8s.io/v1"
      kind       = "IngressClass"
      metadata   = { name = var.name }
      spec = {
        controller = "eks.amazonaws.com/alb"
        parameters = { apiGroup = "eks.amazonaws.com", kind = "IngressClassParams", name = var.name }
      }
    },
  ]

  fips_objects = [for o in [
    {
      apiVersion = "eks.amazonaws.com/v1"
      kind       = "NodeClass"
      metadata   = { name = "${var.name}-fips" }
      spec = {
        role                       = aws_iam_role.node.name
        subnetSelectorTerms        = [for s in aws_subnet.private : { id = s.id }]
        securityGroupSelectorTerms = [{ id = local.cluster_security_group_id }]
        ephemeralStorage           = { size = "80Gi", kmsKeyID = aws_kms_key.this["cluster"].arn }
        advancedSecurity           = { fips = true }
      }
    },
    {
      apiVersion = "karpenter.sh/v1"
      kind       = "NodePool"
      metadata   = { name = "${var.name}-fips" }
      spec = {
        template = {
          spec = {
            nodeClassRef = { group = "eks.amazonaws.com", kind = "NodeClass", name = "${var.name}-fips" }
            requirements = [
              { key = "kubernetes.io/arch", operator = "In", values = ["amd64"] },
              { key = "karpenter.sh/capacity-type", operator = "In", values = ["on-demand"] },
              { key = "eks.amazonaws.com/instance-category", operator = "In", values = ["c", "m"] },
              { key = "eks.amazonaws.com/instance-generation", operator = "Gt", values = ["5"] },
            ]
          }
        }
        limits = { cpu = "200" }
      }
    },
  ] : o if var.fips_nodes]

  helm_values = {
    caCertificates = coalesce(var.rds_ca_bundle, one(data.http.rds_ca[*].response_body))
    # ALB appends the client address. The chart default RATE_LIMIT_TRUSTED_PROXY_HOPS=0 ignores
    # X-Forwarded-For. Set it to the number of appending proxies (ALB, then the ingress) to
    # rate-limit each client. The retired RATE_LIMIT_TRUST_FORWARDED_FOR stops the process.
    nodeSelector = merge({ "kubernetes.io/arch" = "amd64" }, var.fips_nodes ? { "karpenter.sh/nodepool" = "${var.name}-fips" } : {})

    ingress = {
      enabled   = true
      className = var.name
      hosts     = [var.hostname]
      annotations = merge(
        {
          "alb.ingress.kubernetes.io/target-type"             = "ip"
          "alb.ingress.kubernetes.io/listen-ports"            = jsonencode([{ HTTP = 80 }, { HTTPS = 443 }])
          "alb.ingress.kubernetes.io/ssl-redirect"            = "443"
          "alb.ingress.kubernetes.io/healthcheck-path"        = "/ready"
          "alb.ingress.kubernetes.io/target-group-attributes" = "deregistration_delay.timeout_seconds=30"
        },
        var.waf_acl_arn == null ? {} : { "alb.ingress.kubernetes.io/wafv2-acl-arn" = var.waf_acl_arn },
      )
    }

    networkPolicy = {
      ingressFrom = [for c in values(var.internet_facing ? local.public_cidrs : local.private_cidrs) : { ipBlock = { cidr = c } }]
      # Auto Mode runs DNS on the node, behind this fixed address; there are no DNS pods to select.
      dns      = { to = [{ ipBlock = { cidr = "${cidrhost(var.service_cidr, 10)}/32" } }, { ipBlock = { cidr = "169.254.0.0/16" } }] }
      postgres = { to = [for c in values(local.data_cidrs) : { ipBlock = { cidr = c } }] }
      redis    = { to = [for c in values(local.data_cidrs) : { ipBlock = { cidr = c } }] }
    }

    # The load balancer stops sending traffic a few seconds after a pod starts to terminate.
    preStopSleepSeconds           = 15
    terminationGracePeriodSeconds = 45
    extraObjects                  = concat(local.ingress_objects, local.fips_objects)
  }
}
