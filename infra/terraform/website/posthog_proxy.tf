# IPv4-only CloudFront reverse proxy for PostHog (e.iii.dev).
# IPv6 is disabled (is_ipv6_enabled = false, Route53 A alias only) so browser
# events share the same IPv4 space as CLI/engine telemetry.

resource "aws_cloudfront_origin_request_policy" "posthog_proxy" {
  name    = "iii-website-prod-posthog-origin-request"
  comment = "Forward all viewer headers except Host and all query strings to PostHog; never forward cookies"

  cookies_config {
    cookie_behavior = "none"
  }

  headers_config {
    header_behavior = "allExcept"
    headers {
      items = ["Host"]
    }
  }

  query_strings_config {
    query_string_behavior = "all"
  }
}

locals {
  posthog_origins = {
    posthog-api    = var.posthog_api_origin
    posthog-assets = var.posthog_assets_origin
  }
  response_headers_cors_preflight_security_id = "eaab4381-ed33-4a86-88ca-d9558dc6cd63" # CORS-with-preflight-and-SecurityHeadersPolicy
}

resource "aws_cloudfront_distribution" "posthog_proxy" {
  enabled         = true
  is_ipv6_enabled = false
  comment         = "PostHog IPv4-only reverse proxy (${var.posthog_proxy_domain})"
  http_version    = "http2and3"
  price_class     = var.price_class

  aliases = [var.posthog_proxy_domain]

  dynamic "origin" {
    for_each = local.posthog_origins
    content {
      origin_id   = origin.key
      domain_name = origin.value

      custom_origin_config {
        http_port                = 80
        https_port               = 443
        origin_protocol_policy   = "https-only"
        origin_ssl_protocols     = ["TLSv1.2"]
        origin_keepalive_timeout = 5
        origin_read_timeout      = 30
      }
    }
  }

  default_cache_behavior {
    target_origin_id       = "posthog-api"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"]
    cached_methods         = ["GET", "HEAD", "OPTIONS"]
    compress               = true

    cache_policy_id          = local.cache_policy_disabled_id
    origin_request_policy_id = aws_cloudfront_origin_request_policy.posthog_proxy.id
  }

  dynamic "ordered_cache_behavior" {
    for_each = ["/static/*", "/array/*"]
    content {
      path_pattern           = ordered_cache_behavior.value
      target_origin_id       = "posthog-assets"
      viewer_protocol_policy = "redirect-to-https"
      allowed_methods        = ["GET", "HEAD", "OPTIONS"]
      cached_methods         = ["GET", "HEAD", "OPTIONS"]
      compress               = true

      cache_policy_id            = local.cache_policy_optimized_id
      origin_request_policy_id   = aws_cloudfront_origin_request_policy.posthog_proxy.id
      response_headers_policy_id = local.response_headers_cors_preflight_security_id
    }
  }

  viewer_certificate {
    acm_certificate_arn      = aws_acm_certificate_validation.site.certificate_arn
    ssl_support_method       = "sni-only"
    minimum_protocol_version = "TLSv1.2_2021"
  }

  restrictions {
    geo_restriction {
      restriction_type = "none"
    }
  }
}

# IPv4-only DNS: A alias record only (no AAAA record).
resource "aws_route53_record" "posthog_proxy_a" {
  zone_id = data.aws_route53_zone.iii_dev.zone_id
  name    = var.posthog_proxy_domain
  type    = "A"

  alias {
    name                   = aws_cloudfront_distribution.posthog_proxy.domain_name
    zone_id                = aws_cloudfront_distribution.posthog_proxy.hosted_zone_id
    evaluate_target_health = false
  }
}
