resource "aws_iam_openid_connect_provider" "github" {
  url            = "https://token.actions.githubusercontent.com"
  client_id_list = ["sts.amazonaws.com"]

  # AWS no longer validates these since 2023, but the field is still required.
  thumbprint_list = [
    "6938fd4d98bab03faadb97b34396831e3780aea1",
    "1c58a3a8518e8759bf075b76b750d4f2df264fcd",
  ]
}

data "aws_iam_policy_document" "github_trust" {
  statement {
    effect  = "Allow"
    actions = ["sts:AssumeRoleWithWebIdentity"]

    principals {
      type        = "Federated"
      identifiers = [aws_iam_openid_connect_provider.github.arn]
    }

    condition {
      test     = "StringEquals"
      variable = "token.actions.githubusercontent.com:aud"
      values   = ["sts.amazonaws.com"]
    }

    condition {
      test     = "StringEquals"
      variable = "token.actions.githubusercontent.com:sub"
      values = [
        "repo:${var.github_repo}:ref:refs/heads/main",
        "repo:${var.github_repo}:environment:${var.github_environment}",
      ]
    }
  }
}

resource "aws_iam_role" "github_deploy_website" {
  name                 = "iii-website-prod-github-deploy"
  description          = "Assumed by GitHub Actions from iii-hq/iii main branch + production env to deploy the iii.dev website"
  assume_role_policy   = data.aws_iam_policy_document.github_trust.json
  max_session_duration = 3600
}

resource "aws_iam_policy" "github_deploy_website" {
  name = "iii-website-prod-github-deploy"
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid    = "ListBucket"
        Effect = "Allow"
        Action = [
          "s3:ListBucket",
          "s3:GetBucketLocation",
        ]
        Resource = [aws_s3_bucket.site.arn]
      },
      {
        Sid    = "ReadWriteObjects"
        Effect = "Allow"
        Action = [
          "s3:GetObject",
          "s3:PutObject",
          "s3:DeleteObject",
        ]
        Resource = ["${aws_s3_bucket.site.arn}/*"]
      },
      {
        Sid    = "CloudFrontInvalidation"
        Effect = "Allow"
        Action = [
          "cloudfront:CreateInvalidation",
          "cloudfront:GetInvalidation",
          "cloudfront:ListInvalidations",
        ]
        Resource = [aws_cloudfront_distribution.site.arn]
      },
      # KVS data plane: deploy-website.yml reads the current route map and applies a
      # batch put/delete to keep it in sync with website/*.html. Scoped to the one
      # store; least-privilege (no key reads beyond the list needed to diff).
      {
        Sid    = "CloudFrontKeyValueStoreSync"
        Effect = "Allow"
        Action = [
          "cloudfront-keyvaluestore:DescribeKeyValueStore",
          "cloudfront-keyvaluestore:ListKeys",
          "cloudfront-keyvaluestore:UpdateKeys",
        ]
        Resource = [aws_cloudfront_key_value_store.routes.arn]
      },
    ]
  })
}

resource "aws_iam_role_policy_attachment" "github_deploy_website" {
  role       = aws_iam_role.github_deploy_website.name
  policy_arn = aws_iam_policy.github_deploy_website.arn
}

data "aws_iam_policy_document" "github_tf_apply_trust" {
  statement {
    effect  = "Allow"
    actions = ["sts:AssumeRoleWithWebIdentity"]

    principals {
      type        = "Federated"
      identifiers = [aws_iam_openid_connect_provider.github.arn]
    }

    condition {
      test     = "StringEquals"
      variable = "token.actions.githubusercontent.com:aud"
      values   = ["sts.amazonaws.com"]
    }

    condition {
      test     = "StringEquals"
      variable = "token.actions.githubusercontent.com:sub"
      values = [
        "repo:${var.github_repo}:environment:${var.github_tf_apply_environment}",
      ]
    }
  }
}

resource "aws_iam_role" "github_tf_apply" {
  name                 = "iii-website-prod-github-tf-apply"
  description          = "Assumed by GitHub Actions from the ${var.github_tf_apply_environment} environment to run `terraform apply` against infra/terraform/website. Cannot change IAM: see iam_github_policies.tf."
  assume_role_policy   = data.aws_iam_policy_document.github_tf_apply_trust.json
  max_session_duration = 3600
}

resource "aws_iam_role_policy_attachment" "github_tf_apply_read" {
  role       = aws_iam_role.github_tf_apply.name
  policy_arn = aws_iam_policy.github_tf_read.arn
}

resource "aws_iam_role_policy_attachment" "github_tf_apply_write" {
  role       = aws_iam_role.github_tf_apply.name
  policy_arn = aws_iam_policy.github_tf_write.arn
}

# Read-only role for `tf-plan.yml`. That workflow runs code from a pull request
# nobody has reviewed yet, so treat everything this role can read as readable by
# anyone who can push a branch.
data "aws_iam_policy_document" "github_tf_plan_trust" {
  statement {
    effect  = "Allow"
    actions = ["sts:AssumeRoleWithWebIdentity"]

    principals {
      type        = "Federated"
      identifiers = [aws_iam_openid_connect_provider.github.arn]
    }

    condition {
      test     = "StringEquals"
      variable = "token.actions.githubusercontent.com:aud"
      values   = ["sts.amazonaws.com"]
    }

    condition {
      test     = "StringEquals"
      variable = "token.actions.githubusercontent.com:sub"
      values = [
        "repo:${var.github_repo}:pull_request",
      ]
    }
  }
}

resource "aws_iam_role" "github_tf_plan" {
  name                 = "iii-infra-github-tf-plan"
  description          = "Assumed by GitHub Actions pull_request jobs in iii-hq/iii to run `terraform plan` against infra/terraform/website. Reads that module's resources only."
  assume_role_policy   = data.aws_iam_policy_document.github_tf_plan_trust.json
  max_session_duration = 3600
}

resource "aws_iam_role_policy_attachment" "github_tf_plan_read" {
  role       = aws_iam_role.github_tf_plan.name
  policy_arn = aws_iam_policy.github_tf_read.arn
}
