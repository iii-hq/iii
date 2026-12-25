# What the two Terraform roles in iam_github_oidc.tf may do.
#
#   github_tf_read   tf-plan.yml and tf-apply.yml: refresh this module
#   github_tf_write  tf-apply.yml only: change this module, except IAM
#
# Neither can write IAM. The apply role is itself managed here, so a role that
# could edit these policies could give itself administrator access. A person with
# administrator access applies a change to any aws_iam_* resource; tf-apply.yml
# stops before applying one. See GITHUB_ACCESS.md.
#
# A resource of a new kind, or another CloudFront distribution, needs its
# actions added here first.
#
# The IAM policies of this module are written with jsonencode on purpose. An
# aws_iam_policy_document that names a distribution is read again whenever the
# distribution changes, so the policy would show up in that plan as changed and
# tf-apply.yml would stop an apply that touches no permission.

locals {
  account_id = data.aws_caller_identity.current.account_id

  tf_state_bucket_arn = "arn:aws:s3:::iii-terraform-state-prod-us-east-1"
  tf_state_object_arn = "${local.tf_state_bucket_arn}/website/terraform.tfstate"
  tf_lock_table_arn   = "arn:aws:dynamodb:us-east-1:${local.account_id}:table/iii-terraform-locks-prod"

  # A CloudFront distribution's config can hold origin secrets, so other
  # distributions in the account stay out of reach.
  website_distribution_arns = [
    aws_cloudfront_distribution.site.arn,
    aws_cloudfront_distribution.posthog_proxy.arn,
  ]

  # These have generated ids. A replacement gets a new one, and listing exact
  # ARNs would turn that into an IAM change.
  website_cloudfront_part_arns = [
    "arn:aws:cloudfront::${local.account_id}:function/iii-website-prod-*",
    "arn:aws:cloudfront::${local.account_id}:key-value-store/*",
    "arn:aws:cloudfront::${local.account_id}:origin-access-control/*",
    "arn:aws:cloudfront::${local.account_id}:origin-request-policy/*",
    "arn:aws:cloudfront::${local.account_id}:response-headers-policy/*",
  ]
  certificate_arns = ["arn:aws:acm:us-east-1:${local.account_id}:certificate/*"]
  alarm_arns       = ["arn:aws:cloudwatch:us-east-1:${local.account_id}:alarm:iii-website-prod-*"]

  github_role_arns = [
    aws_iam_role.github_deploy_website.arn,
    aws_iam_role.github_tf_apply.arn,
    aws_iam_role.github_tf_plan.arn,
  ]
}

resource "aws_iam_policy" "github_tf_read" {
  name = "iii-website-prod-github-tf-read"
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "StateBucket"
        Effect   = "Allow"
        Action   = ["s3:ListBucket"]
        Resource = [local.tf_state_bucket_arn]
      },
      {
        Sid      = "State"
        Effect   = "Allow"
        Action   = ["s3:GetObject"]
        Resource = [local.tf_state_object_arn]
      },
      {
        Sid      = "StateDigest"
        Effect   = "Allow"
        Action   = ["dynamodb:GetItem"]
        Resource = [local.tf_lock_table_arn]
      },
      {
        Sid    = "SiteBucketConfig"
        Effect = "Allow"
        Action = [
          "s3:GetAccelerateConfiguration",
          "s3:GetBucket*",
          "s3:GetEncryptionConfiguration",
          "s3:GetLifecycleConfiguration",
          "s3:GetReplicationConfiguration",
          "s3:ListBucket",
        ]
        Resource = [aws_s3_bucket.site.arn]
      },
      {
        Sid    = "Distributions"
        Effect = "Allow"
        Action = [
          "cloudfront:GetDistribution",
          "cloudfront:ListTagsForResource",
        ]
        Resource = local.website_distribution_arns
      },
      {
        Sid    = "DistributionParts"
        Effect = "Allow"
        Action = [
          "cloudfront:DescribeFunction",
          "cloudfront:DescribeKeyValueStore",
          "cloudfront:GetFunction",
          "cloudfront:GetOriginAccessControl",
          "cloudfront:GetOriginRequestPolicy",
          "cloudfront:GetResponseHeadersPolicy",
        ]
        Resource = local.website_cloudfront_part_arns
      },
      {
        Sid    = "Certificate"
        Effect = "Allow"
        Action = [
          "acm:DescribeCertificate",
          "acm:ListTagsForCertificate",
        ]
        Resource = local.certificate_arns
      },
      {
        Sid    = "Zone"
        Effect = "Allow"
        Action = [
          "route53:GetHostedZone",
          "route53:ListResourceRecordSets",
          "route53:ListTagsForResource",
        ]
        Resource = [data.aws_route53_zone.iii_dev.arn]
      },
      {
        Sid      = "Alarms"
        Effect   = "Allow"
        Action   = ["cloudwatch:ListTagsForResource"]
        Resource = local.alarm_arns
      },
      {
        Sid    = "AlarmTopic"
        Effect = "Allow"
        Action = [
          "sns:GetTopicAttributes",
          "sns:ListTagsForResource",
        ]
        Resource = [aws_sns_topic.alarms.arn]
      },
      {
        Sid    = "GithubRoles"
        Effect = "Allow"
        Action = [
          "iam:GetRole",
          "iam:ListAttachedRolePolicies",
          "iam:ListRolePolicies",
        ]
        Resource = local.github_role_arns
      },
      {
        Sid    = "GithubPolicies"
        Effect = "Allow"
        Action = [
          "iam:GetPolicy",
          "iam:GetPolicyVersion",
        ]
        Resource = ["arn:aws:iam::${local.account_id}:policy/iii-website-prod-github-*"]
      },
      {
        Sid      = "GithubProvider"
        Effect   = "Allow"
        Action   = ["iam:GetOpenIDConnectProvider"]
        Resource = [aws_iam_openid_connect_provider.github.arn]
      },
      # AWS does not limit these to a resource, or does so only in part.
      {
        Sid    = "Unscoped"
        Effect = "Allow"
        Action = [
          "cloudwatch:DescribeAlarms",
          "route53:ListHostedZones",
          "sns:GetSubscriptionAttributes",
        ]
        Resource = ["*"]
      },
    ]
  })
}

resource "aws_iam_policy" "github_tf_write" {
  name = "iii-website-prod-github-tf-write"
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "State"
        Effect   = "Allow"
        Action   = ["s3:PutObject"]
        Resource = [local.tf_state_object_arn]
      },
      {
        Sid    = "StateLock"
        Effect = "Allow"
        Action = [
          "dynamodb:DeleteItem",
          "dynamodb:PutItem",
        ]
        Resource = [local.tf_lock_table_arn]
      },
      {
        Sid    = "SiteBucketConfig"
        Effect = "Allow"
        Action = [
          "s3:PutBucketPolicy",
          "s3:PutBucketPublicAccessBlock",
          "s3:PutBucketTagging",
          "s3:PutBucketVersioning",
          "s3:PutEncryptionConfiguration",
        ]
        Resource = [aws_s3_bucket.site.arn]
      },
      {
        Sid    = "Distributions"
        Effect = "Allow"
        Action = [
          "cloudfront:TagResource",
          "cloudfront:UntagResource",
          "cloudfront:UpdateDistribution",
        ]
        Resource = local.website_distribution_arns
      },
      {
        Sid    = "DistributionParts"
        Effect = "Allow"
        Action = [
          "cloudfront:DeleteFunction",
          "cloudfront:DeleteKeyValueStore",
          "cloudfront:DeleteOriginAccessControl",
          "cloudfront:DeleteOriginRequestPolicy",
          "cloudfront:DeleteResponseHeadersPolicy",
          "cloudfront:PublishFunction",
          "cloudfront:UpdateFunction",
          "cloudfront:UpdateKeyValueStore",
          "cloudfront:UpdateOriginAccessControl",
          "cloudfront:UpdateOriginRequestPolicy",
          "cloudfront:UpdateResponseHeadersPolicy",
        ]
        Resource = local.website_cloudfront_part_arns
      },
      {
        Sid    = "Certificate"
        Effect = "Allow"
        Action = [
          "acm:AddTagsToCertificate",
          "acm:DeleteCertificate",
          "acm:RemoveTagsFromCertificate",
          "acm:UpdateCertificateOptions",
        ]
        Resource = local.certificate_arns
      },
      {
        Sid      = "Zone"
        Effect   = "Allow"
        Action   = ["route53:ChangeResourceRecordSets"]
        Resource = [data.aws_route53_zone.iii_dev.arn]
      },
      {
        Sid      = "ZoneChange"
        Effect   = "Allow"
        Action   = ["route53:GetChange"]
        Resource = ["arn:aws:route53:::change/*"]
      },
      {
        Sid    = "Alarms"
        Effect = "Allow"
        Action = [
          "cloudwatch:DeleteAlarms",
          "cloudwatch:PutMetricAlarm",
          "cloudwatch:TagResource",
          "cloudwatch:UntagResource",
        ]
        Resource = local.alarm_arns
      },
      {
        Sid    = "AlarmTopic"
        Effect = "Allow"
        Action = [
          "sns:SetTopicAttributes",
          "sns:Subscribe",
          "sns:TagResource",
          "sns:UntagResource",
        ]
        Resource = [aws_sns_topic.alarms.arn]
      },
      # AWS does not limit these to a resource.
      {
        Sid    = "Create"
        Effect = "Allow"
        Action = [
          "acm:RequestCertificate",
          "cloudfront:CreateFunction",
          "cloudfront:CreateKeyValueStore",
          "cloudfront:CreateOriginAccessControl",
          "cloudfront:CreateOriginRequestPolicy",
          "cloudfront:CreateResponseHeadersPolicy",
        ]
        Resource = ["*"]
      },
    ]
  })
}
