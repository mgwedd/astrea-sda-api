# Customer-managed keys, rotated yearly by KMS.
#   cluster: Kubernetes Secrets, and node disks with fips_nodes
#   data:    database, cache, Secrets Manager, container registry
#   logs:    CloudWatch log groups
locals {
  kms_keys = toset(["cluster", "data", "logs"])
}

resource "aws_kms_key" "this" {
  for_each                = local.kms_keys
  description             = "${var.name} ${each.key}"
  enable_key_rotation     = true
  deletion_window_in_days = 30
}

resource "aws_kms_alias" "this" {
  for_each      = local.kms_keys
  name          = "alias/${var.name}-${each.key}"
  target_key_id = aws_kms_key.this[each.key].key_id
}

data "aws_iam_policy_document" "kms" {
  for_each = local.kms_keys

  # Hands access control over to IAM policies in this account.
  statement {
    actions   = ["kms:*"]
    resources = ["*"]
    principals {
      type        = "AWS"
      identifiers = ["arn:${local.partition}:iam::${local.account}:root"]
    }
  }

  dynamic "statement" {
    for_each = each.key == "logs" ? [1] : []
    content {
      actions   = ["kms:Encrypt*", "kms:Decrypt*", "kms:ReEncrypt*", "kms:GenerateDataKey*", "kms:Describe*"]
      resources = ["*"]
      principals {
        type        = "Service"
        identifiers = ["logs.${local.region}.amazonaws.com"]
      }
      condition {
        test     = "ArnLike"
        variable = "kms:EncryptionContext:aws:logs:arn"
        values   = ["arn:${local.partition}:logs:${local.region}:${local.account}:log-group:*"]
      }
    }
  }

  # Node disks: EC2 uses the key for the cluster role, which launches the nodes.
  dynamic "statement" {
    for_each = each.key == "cluster" && var.fips_nodes ? [1] : []
    content {
      actions   = ["kms:Encrypt", "kms:Decrypt", "kms:ReEncrypt*", "kms:GenerateDataKey*", "kms:CreateGrant", "kms:DescribeKey"]
      resources = ["*"]
      principals {
        type        = "AWS"
        identifiers = [aws_iam_role.cluster.arn]
      }
      condition {
        test     = "StringEquals"
        variable = "kms:ViaService"
        values   = ["ec2.${local.region}.amazonaws.com"]
      }
    }
  }
}

resource "aws_kms_key_policy" "this" {
  for_each = local.kms_keys
  key_id   = aws_kms_key.this[each.key].key_id
  policy   = data.aws_iam_policy_document.kms[each.key].json
}
