# IPv4-only CloudFront reverse proxy for PostHog (e.iii.dev).
# Follows PostHog's AWS CloudFront reverse proxy configuration with IPv6
# disabled (is_ipv6_enabled = false, Route53 A alias only, no AAAA) so browser
# events share the same IPv4 space as CLI/engine telemetry.

resource "aws_acm_certificate" "posthog_proxy" {
  domain_name       = var.posthog_proxy_domain
  validation_method = "DNS"

  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_route53_record" "posthog_proxy_cert_validation" {
  for_each = {
    for dvo in aws_acm_certificate.posthog_proxy.domain_validation_options : dvo.domain_name => {
      name   = dvo.resource_record_name
      record = dvo.resource_record_value
      type   = dvo.resource_record_type
    }
  }

  zone_id         = data.aws_route53_zone.iii_dev.zone_id
  name            = each.value.name
  type            = each.value.type
  records         = [each.value.record]
  ttl             = 60
  allow_overwrite = true
}

resource "aws_acm_certificate_validation" "posthog_proxy" {
  certificate_arn         = aws_acm_certificate.posthog_proxy.arn
  validation_record_fqdns = [for record in aws_route53_record.posthog_proxy_cert_validation : record.fqdn]
}

resource "aws_cloudfront_cache_policy" "posthog_proxy" {
  name        = "iii-website-prod-posthog-cache"
  comment     = "Cache policy for PostHog reverse proxy (Origin + Authorization headers, all query strings, no cookies)"
  default_ttl = 86400
  max_ttl     = 31536000
  min_ttl     = 0

  parameters_in_cache_key_and_forwarded_to_origin {
    enable_accept_encoding_brotli = true
    enable_accept_encoding_gzip   = true

    cookies_config {
      cookie_behavior = "none"
    }

    headers_config {
      header_behavior = "whitelist"
      headers {
        items = ["Origin", "Authorization"]
      }
    }

    query_strings_config {
      query_string_behavior = "all"
    }
  }
}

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

resource "aws_cloudfront_function" "posthog_authorization" {
  name    = "iii-website-prod-posthog-authorization"
  runtime = "cloudfront-js-2.0"
  comment = "viewer-request (e.iii.dev): keep only PostHog Bearer ph[csx]_ authorization tokens"
  publish = true
  code    = file("${path.module}/cloudfront_functions/posthog_authorization.js")
}

locals {
  response_headers_cors_preflight_security_id = "eaab4381-ed33-4a86-88ca-d9558dc6cd63" # CORS-with-preflight-and-SecurityHeadersPolicy
}

resource "aws_cloudfront_distribution" "posthog_proxy" {
  enabled         = true
  is_ipv6_enabled = false
  comment         = "PostHog IPv4-only reverse proxy (${var.posthog_proxy_domain})"
  http_version    = "http2and3"
  price_class     = var.price_class

  aliases = [var.posthog_proxy_domain]

  origin {
    origin_id   = "posthog-api"
    domain_name = var.posthog_api_origin

    custom_origin_config {
      http_port                = 80
      https_port               = 443
      origin_protocol_policy   = "https-only"
      origin_ssl_protocols     = ["TLSv1.2"]
      origin_keepalive_timeout = 5
      origin_read_timeout      = 30
    }
  }

  origin {
    origin_id   = "posthog-assets"
    domain_name = var.posthog_assets_origin

    custom_origin_config {
      http_port                = 80
      https_port               = 443
      origin_protocol_policy   = "https-only"
      origin_ssl_protocols     = ["TLSv1.2"]
      origin_keepalive_timeout = 5
      origin_read_timeout      = 30
    }
  }

  default_cache_behavior {
    target_origin_id       = "posthog-api"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"]
    cached_methods         = ["GET", "HEAD", "OPTIONS"]
    compress               = true

    cache_policy_id          = aws_cloudfront_cache_policy.posthog_proxy.id
    origin_request_policy_id = aws_cloudfront_origin_request_policy.posthog_proxy.id

    function_association {
      event_type   = "viewer-request"
      function_arn = aws_cloudfront_function.posthog_authorization.arn
    }
  }

  ordered_cache_behavior {
    path_pattern           = "/static/*"
    target_origin_id       = "posthog-assets"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS"]
    cached_methods         = ["GET", "HEAD", "OPTIONS"]
    compress               = true

    cache_policy_id            = aws_cloudfront_cache_policy.posthog_proxy.id
    origin_request_policy_id   = aws_cloudfront_origin_request_policy.posthog_proxy.id
    response_headers_policy_id = local.response_headers_cors_preflight_security_id

    function_association {
      event_type   = "viewer-request"
      function_arn = aws_cloudfront_function.posthog_authorization.arn
    }
  }

  ordered_cache_behavior {
    path_pattern           = "/array/*"
    target_origin_id       = "posthog-assets"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS"]
    cached_methods         = ["GET", "HEAD", "OPTIONS"]
    compress               = true

    cache_policy_id            = aws_cloudfront_cache_policy.posthog_proxy.id
    origin_request_policy_id   = aws_cloudfront_origin_request_policy.posthog_proxy.id
    response_headers_policy_id = local.response_headers_cors_preflight_security_id

    function_association {
      event_type   = "viewer-request"
      function_arn = aws_cloudfront_function.posthog_authorization.arn
    }
  }

  viewer_certificate {
    acm_certificate_arn      = aws_acm_certificate_validation.posthog_proxy.certificate_arn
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
