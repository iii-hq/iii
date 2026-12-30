locals {
  # 'unsafe-inline' required for inline GTM/Tailwind scripts in index.html.
  # 'unsafe-eval' required by the Tailwind CDN runtime (`new Function()`).
  csp = join("; ", [
    "default-src 'self'",
    "script-src 'self' 'unsafe-inline' 'unsafe-eval' https://www.googletagmanager.com https://cdn.tailwindcss.com https://esm.sh https://cdn.cr-relay.com https://${var.posthog_proxy_domain}",
    "style-src 'self' 'unsafe-inline' https://cdn.tailwindcss.com",
    "img-src 'self' data: https:",
    "font-src 'self' data:",
    "connect-src 'self' https://www.google-analytics.com https://analytics.google.com https://www.googletagmanager.com https://api.cr-relay.com https://${var.posthog_proxy_domain} https://${var.search_api_origin} https://api.github.com https://discord.com",
    # 'self': the landing page embeds its own /console-demo/index.html.
    "frame-src 'self' https://www.googletagmanager.com",
    # blob: for the previews of /components, each app in a worker of its own.
    "worker-src 'self' blob:",
    "form-action 'self'",
    "object-src 'none'",
    "base-uri 'self'",
    # 'self', not 'none': /console-demo/* is framed by the landing page.
    "frame-ancestors 'self'",
    "upgrade-insecure-requests",
  ])
}

resource "aws_cloudfront_origin_access_control" "site" {
  name                              = "iii-website-prod-oac"
  description                       = "OAC for iii.dev website S3 origin"
  origin_access_control_origin_type = "s3"
  signing_behavior                  = "always"
  signing_protocol                  = "sigv4"
}

# Pretty-URL → *.html route map read by the redirects function at the edge.
# Terraform owns the store; the key/value DATA is owned by deploy-website.yml,
# which syncs it from website/*.html on every content deploy. That decoupling is
# the whole point of this resource: adding a page no longer needs a `terraform
# apply` to republish the function (MOT-3669).
resource "aws_cloudfront_key_value_store" "routes" {
  name    = "iii-website-prod-routes"
  comment = "Pretty-URL → .html map for the redirects function; data synced by deploy-website.yml, not Terraform"
}

resource "aws_cloudfront_function" "redirects" {
  name    = "iii-website-prod-redirects"
  runtime = "cloudfront-js-2.0"
  comment = "viewer-request (default behavior only): www->apex, pretty-URL rewrite via KVS, real 404"
  publish = true
  code    = file("${path.module}/cloudfront_functions/redirects.js")

  key_value_store_associations = [aws_cloudfront_key_value_store.routes.arn]
}

resource "aws_cloudfront_response_headers_policy" "site" {
  name    = "iii-website-prod-security-headers"
  comment = "HSTS + CSP + security headers for iii.dev"

  security_headers_config {
    content_type_options {
      override = true
    }

    # SAMEORIGIN, not DENY: the landing page embeds /console-demo/index.html
    # in an iframe, and this policy rides every S3-origin response. DENY made
    # the browser refuse to render the site's own demo. Third-party embedding
    # stays blocked.
    frame_options {
      frame_option = "SAMEORIGIN"
      override     = true
    }

    referrer_policy {
      referrer_policy = "strict-origin-when-cross-origin"
      override        = true
    }

    # preload is a ONE-WAY DOOR — would apply forever to cloud.iii.dev and any
    # *.iii.dev wildcard subdomain. Audit every subdomain first.
    strict_transport_security {
      access_control_max_age_sec = 31536000
      include_subdomains         = true
      preload                    = false
      override                   = true
    }

    xss_protection {
      mode_block = true
      protection = true
      override   = true
    }
  }

  custom_headers_config {
    items {
      header   = var.csp_report_only ? "Content-Security-Policy-Report-Only" : "Content-Security-Policy"
      value    = local.csp
      override = true
    }
  }
}

# /components/playground holds a visitor's own API key, in the tab and nowhere
# else: the page may send a request to the three model providers and to no
# other address, iii.dev included. Always enforced, whatever csp_report_only
# says. The same policies are in iii-hq/workers for local runs and previews
# (packages/native-ui-docs/next.config.ts): change both.
locals {
  components_headers = {
    playground = {
      csp = join("; ", [
        "default-src 'self'",
        "connect-src https://api.anthropic.com https://api.openai.com https://api.deepseek.com",
        "script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval' blob:",
        "worker-src 'self' blob:",
        "style-src 'self' 'unsafe-inline'",
        "img-src 'self' data: blob:",
        "font-src 'self' data:",
        "frame-src 'none'",
        "object-src 'none'",
        "base-uri 'none'",
        "form-action 'none'",
        "frame-ancestors 'none'",
      ])
      paths = "/components/playground*"
    }
    # The worker that compiles and first runs what a model wrote: no network.
    # A worker takes its policy from its own response, not from the page's.
    lab = {
      csp   = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'none'"
      paths = "/components/lab/*"
    }
  }
}

resource "aws_cloudfront_response_headers_policy" "components" {
  for_each = local.components_headers

  name    = "iii-website-prod-components-${each.key}"
  comment = "Security headers of iii.dev${each.value.paths}"

  security_headers_config {
    content_security_policy {
      content_security_policy = each.value.csp
      override                = true
    }

    content_type_options {
      override = true
    }

    frame_options {
      frame_option = "DENY"
      override     = true
    }

    referrer_policy {
      referrer_policy = "no-referrer"
      override        = true
    }

    strict_transport_security {
      access_control_max_age_sec = 31536000
      include_subdomains         = true
      preload                    = false
      override                   = true
    }
  }
}

locals {
  cache_policy_optimized_id    = "658327ea-f89d-4fab-a63d-7e88639e58f6" # CachingOptimized
  cache_policy_disabled_id     = "4135ea2d-6df8-44a3-9df3-4b5a84be39ad" # CachingDisabled
  origin_request_cors_s3_id    = "88a5eaf4-2fd4-4709-b370-b4c650ea3fcf" # CORS-S3Origin
  origin_request_all_viewer_id = "216adef6-5c7f-47e4-b989-5492eafa07d3" # AllViewer
  # Vercel routes requests by Host header, so a proxied *.vercel.app origin
  # must receive its own hostname; forwarding the viewer's `Host: iii.dev`
  # there makes CloudFront 502.
  origin_request_all_viewer_except_host_id = "b689b0a8-53d0-40ab-baf2-68738e2966ac" # AllViewerExceptHostHeader
}

resource "aws_cloudfront_distribution" "site" {
  enabled             = true
  is_ipv6_enabled     = true
  comment             = "iii.dev marketing site (${var.apex_domain})"
  default_root_object = "index.html"
  http_version        = "http2and3"
  price_class         = var.price_class

  aliases = [
    var.apex_domain,
    var.www_domain,
    var.preview_domain,
  ]

  origin {
    origin_id                = "s3-site"
    domain_name              = aws_s3_bucket.site.bucket_regional_domain_name
    origin_access_control_id = aws_cloudfront_origin_access_control.site.id
  }

  origin {
    origin_id   = "search-api"
    domain_name = var.search_api_origin

    custom_origin_config {
      http_port                = 80
      https_port               = 443
      origin_protocol_policy   = "https-only"
      origin_ssl_protocols     = ["TLSv1.2"]
      origin_keepalive_timeout = 5
      origin_read_timeout      = 30
    }
  }

  # Email signup API, hosted on iii Cloud (services/subscribe).
  origin {
    origin_id   = "subscribe-api"
    domain_name = var.subscribe_origin

    custom_origin_config {
      http_port                = 80
      https_port               = 443
      origin_protocol_policy   = "https-only"
      origin_ssl_protocols     = ["TLSv1.2"]
      origin_keepalive_timeout = 5
      origin_read_timeout      = 30
    }
  }

  # domain_name is docs.iii.dev so origin TLS SNI matches iii-dev-tls-docs at
  # ingress-nginx; the /registry* behaviors forward Host: iii.dev via
  # AllViewer, which reaches the iii-edge-proxy nginx server block for iii.dev.
  # (/docs used to go here too, to Mintlify; it is now served from S3.)
  # Coupled to docs.iii.dev staying on the k8s NLB (see NEXT-STEPS.md item 13).
  origin {
    origin_id   = "docs-nlb"
    domain_name = var.docs_domain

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
    target_origin_id       = "s3-site"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS"]
    cached_methods         = ["GET", "HEAD"]
    compress               = true

    cache_policy_id            = local.cache_policy_optimized_id
    origin_request_policy_id   = local.origin_request_cors_s3_id
    response_headers_policy_id = aws_cloudfront_response_headers_policy.site.id

    function_association {
      event_type   = "viewer-request"
      function_arn = aws_cloudfront_function.redirects.arn
    }
  }

  ordered_cache_behavior {
    path_pattern           = "/api/search*"
    target_origin_id       = "search-api"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"]
    cached_methods         = ["GET", "HEAD"]
    compress               = true

    cache_policy_id            = local.cache_policy_disabled_id
    origin_request_policy_id   = local.origin_request_all_viewer_except_host_id
    response_headers_policy_id = aws_cloudfront_response_headers_policy.site.id

    # No function_association: SPA fallback must not rewrite /api/search responses.
  }

  # Email signup: POST /api/subscribe and POST /api/subscribe/confirm, both
  # from iii.dev pages. CloudFront accepts only three method sets (GET+HEAD,
  # +OPTIONS, or all seven), so allowing POST means listing all seven; the
  # origin answers only those two POST routes (any other method or path is a
  # 404 or 405 from the http worker). iii Cloud routes by Host, so the viewer's
  # Host: iii.dev must not be forwarded (same reason as the search origin
  # above). No caching.
  ordered_cache_behavior {
    path_pattern           = "/api/subscribe*"
    target_origin_id       = "subscribe-api"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"]
    cached_methods         = ["GET", "HEAD"]
    compress               = true

    cache_policy_id            = local.cache_policy_disabled_id
    origin_request_policy_id   = local.origin_request_all_viewer_except_host_id
    response_headers_policy_id = aws_cloudfront_response_headers_policy.site.id
  }

  # /docs and /docs/* have no behavior of their own: the docs are part of the
  # static site (website/app/(docs)), served from S3 by the default behavior
  # with the site's security headers. The redirects function maps
  # /docs/<page> to /docs/<page>.html and applies the docs.json redirects.

  # Checkpoint assets and verification POSTs must reach the docs origin.
  # CloudFront requires the full method set to allow POST.
  ordered_cache_behavior {
    path_pattern           = "/.well-known/vercel/*"
    target_origin_id       = "docs-nlb"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"]
    cached_methods         = ["GET", "HEAD"]
    compress               = true

    cache_policy_id          = local.cache_policy_disabled_id
    origin_request_policy_id = local.origin_request_all_viewer_id

    # The function preserves /.well-known/ requests and canonicalizes www.
    function_association {
      event_type   = "viewer-request"
      function_arn = aws_cloudfront_function.redirects.arn
    }
  }

  # Workers registry: iii-edge-proxy strips /registry and proxies to
  # workers.iii.dev (iii-hq/iii-argocd-values, apps/site/manifests/iii-dev.yaml).
  # Two behaviors because CloudFront path patterns are literal (/registry
  # matches only the exact path, /registry/* everything under it). No function
  # (it would 404 the registry's paths) and no response headers policy (the
  # site CSP is for the static site, not the registry app). The full method set is needed because the
  # registry's Next.js server actions POST to the page URL.
  ordered_cache_behavior {
    path_pattern           = "/registry"
    target_origin_id       = "docs-nlb"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"]
    cached_methods         = ["GET", "HEAD"]
    compress               = true

    cache_policy_id          = local.cache_policy_disabled_id
    origin_request_policy_id = local.origin_request_all_viewer_id
  }

  ordered_cache_behavior {
    path_pattern           = "/registry/*"
    target_origin_id       = "docs-nlb"
    viewer_protocol_policy = "redirect-to-https"
    allowed_methods        = ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"]
    cached_methods         = ["GET", "HEAD"]
    compress               = true

    cache_policy_id          = local.cache_policy_disabled_id
    origin_request_policy_id = local.origin_request_all_viewer_id
  }

  # /components is part of the static site (S3, the default behavior). Only the
  # paths with a Content-Security-Policy of their own are here: the same origin,
  # cache and function as the default behavior, other headers.
  dynamic "ordered_cache_behavior" {
    for_each = local.components_headers

    content {
      path_pattern           = ordered_cache_behavior.value.paths
      target_origin_id       = "s3-site"
      viewer_protocol_policy = "redirect-to-https"
      allowed_methods        = ["GET", "HEAD", "OPTIONS"]
      cached_methods         = ["GET", "HEAD"]
      compress               = true

      cache_policy_id            = local.cache_policy_optimized_id
      origin_request_policy_id   = local.origin_request_cors_s3_id
      response_headers_policy_id = aws_cloudfront_response_headers_policy.components[ordered_cache_behavior.key].id

      function_association {
        event_type   = "viewer-request"
        function_arn = aws_cloudfront_function.redirects.arn
      }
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
