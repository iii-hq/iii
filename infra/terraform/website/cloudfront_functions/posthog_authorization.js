// Viewer-request handler for the PostHog reverse proxy (e.iii.dev).
// Keeps only PostHog API/project authorization tokens (Bearer phc_, phs_, phx_)
// and strips any other Authorization header before forwarding to PostHog.

// biome-ignore lint/correctness/noUnusedVariables: CloudFront Function entry point
function handler(event) {
  var request = event.request
  var authorization = request.headers.authorization
  if (authorization && !/^Bearer ph[csx]_/.test(authorization.value)) {
    delete request.headers.authorization
  }
  return request
}
