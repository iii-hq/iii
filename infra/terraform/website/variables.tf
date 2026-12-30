variable "bucket_name" {
  description = "Name of the S3 bucket that stores the iii.dev website build output"
  type        = string
  default     = "iii-website-prod-us-east-1"
}

variable "apex_domain" {
  description = "Apex domain for the marketing site"
  type        = string
  default     = "iii.dev"
}

variable "www_domain" {
  description = "www subdomain (301s to apex via CloudFront Function)"
  type        = string
  default     = "www.iii.dev"
}

variable "preview_domain" {
  description = "Preview subdomain used for the 24h staging window before apex cutover. Remove after cutover stabilizes."
  type        = string
  default     = "iii-preview.iii.dev"
}

variable "docs_domain" {
  description = "Hostname of the k8s edge origin (iii-edge-proxy) that /registry* and /.well-known/vercel/* are proxied to"
  type        = string
  default     = "docs.iii.dev"
}

variable "search_api_origin" {
  description = "Custom origin hostname that /api/search* is proxied to (temporarily, until docs migration)"
  type        = string
  default     = "iii-docs.vercel.app"
}

variable "subscribe_origin" {
  description = "iii Cloud hostname of the email signup API (services/subscribe) that /api/subscribe is proxied to"
  type        = string
  default     = "iii.iii.cloud"
}

variable "components_origin" {
  description = "Vercel hostname of the native-ui component library (iii-hq/workers, packages/native-ui-docs) that /components* is proxied to"
  type        = string
  default     = "native-ui-docs-three.vercel.app"
}

variable "alarm_email" {
  description = "Email address that receives SNS notifications for production alarms"
  type        = string
}

variable "price_class" {
  description = "CloudFront price class"
  type        = string
  default     = "PriceClass_All"
}

variable "github_repo" {
  description = "GitHub repo allowed to assume the deploy role via OIDC"
  type        = string
  default     = "iii-hq/iii"
}

variable "github_environment" {
  # Must match the env name in GitHub repo settings EXACTLY — OIDC sub claim is case-sensitive.
  description = "GitHub environment scoping the deploy role."
  type        = string
  default     = "iii-website-prod"
}

variable "github_tf_apply_environment" {
  # Distinct from github_environment so the apply env can be configured with
  # required reviewers without gating routine S3 deploys.
  description = "GitHub environment scoping the tf-apply role. Configure required reviewers on this env in repo settings to gate applies."
  type        = string
  default     = "iii-website-prod-tf-apply"
}

variable "csp_report_only" {
  description = "Send CSP as report-only instead of enforcing."
  type        = bool
  default     = true
}

variable "manage_apex_records" {
  # Cutover is done: the iii.dev apex A/AAAA records have been imported and are now
  # managed by this module (they exist in state at index [0]). Kept as a variable
  # so it can be flipped off for a teardown, but it must stay true in prod —
  # setting it false marks the live apex records for destruction.
  description = "Whether Terraform manages the iii.dev apex A/AAAA Route53 records."
  type        = bool
  default     = true
}

variable "manage_www_records" {
  # Cutover is done: the www.iii.dev A/AAAA records have been imported and are now
  # managed by this module (they exist in state at index [0]). Decoupled from apex
  # so the two can be torn down independently, but it must stay true in prod —
  # setting it false marks the live www records for destruction.
  description = "Whether Terraform manages the www.iii.dev A/AAAA Route53 records."
  type        = bool
  default     = true
}

variable "posthog_proxy_domain" {
  description = "IPv4-only first-party subdomain for the PostHog reverse proxy"
  type        = string
  default     = "e.iii.dev"
}

variable "posthog_api_origin" {
  description = "PostHog ingestion/API origin hostname"
  type        = string
  default     = "us.i.posthog.com"
}

variable "posthog_assets_origin" {
  description = "PostHog static assets origin hostname"
  type        = string
  default     = "us-assets.i.posthog.com"
}
