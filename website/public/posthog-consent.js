(function () {
  var STORAGE_KEY = 'iii_cookie_consent';
  var POSTHOG_KEY = 'phc_mmRHNXK6hkykVuxVp3JPn7R7sbo3ckSpEZLUKjofCWn6';
  var POSTHOG_HOST = 'https://e.iii.dev';
  var POSTHOG_UI_HOST = 'https://us.posthog.com';
  var GA_MEASUREMENT_ID = 'G-E4G8GW1J2Q';

  // Google's supported way to read GA4's identifiers: gtag('get', ...). `client_id` equals `user_pseudo_id` and
  // `session_id` equals the `ga_session_id` event param in the GA4 BigQuery export. Registering them as PostHog super
  // properties puts them on every later website event, so PostHog visitors can be joined to GA4 users and sessions in
  // the data warehouse. gtag queues the request until the GA4 tag (loaded by GTM after consent) is ready; if GA never
  // loads (blocked), the callbacks never fire and nothing is sent.
  //
  // PostHog captures the first $pageview before GA answers, so that event has no IDs. Once both IDs are known, a
  // separate `ga_ids_linked` event records them, at most once per GA client + session (deduplicated in
  // sessionStorage), so even a single-page visit links to GA without delaying or changing the $pageview.
  var GA_LINK_EVENT = 'ga_ids_linked';
  var GA_LINK_KEY = 'iii_ga_ids_linked';

  function accepted() {
    try { return localStorage.getItem(STORAGE_KEY) === 'accepted'; } catch (_) { return false; }
  }

  function syncGaIds(ph) {
    if (!accepted()) return;
    if (typeof window.gtag !== 'function') return;
    var fields = { client_id: 'ga_client_id', session_id: 'ga_session_id' };
    var names = Object.keys(fields);
    var ids = {};
    var pending = names.length;
    names.forEach(function (field) {
      try {
        window.gtag('get', GA_MEASUREMENT_ID, field, function (value) {
          if (!accepted()) return;
          if (value !== undefined && value !== null && value !== '') {
            ids[fields[field]] = String(value);
            var props = {};
            props[fields[field]] = ids[fields[field]];
            try {
              ph.register(props);
            } catch (_) {
              // best-effort enrichment
            }
          }
          pending -= 1;
          if (pending === 0) recordGaLink(ph, ids);
        });
      } catch (_) {
        // best-effort enrichment
      }
    });
  }

  function recordGaLink(ph, ids) {
    if (!ids.ga_client_id) return;
    var key = ids.ga_client_id + '|' + (ids.ga_session_id || '');
    try {
      if (sessionStorage.getItem(GA_LINK_KEY) === key) return;
      sessionStorage.setItem(GA_LINK_KEY, key);
    } catch (_) {
      // storage unavailable: send it for this page view
    }
    try {
      ph.capture(GA_LINK_EVENT, ids);
    } catch (_) {
      // best-effort enrichment
    }
  }

  window.iiiLoadPostHog = function () {
    if (window.__iiiPostHogLoaded || !accepted()) return;
    window.__iiiPostHogLoaded = true;

    !(function (t, e) {
      var o, n, p, r;
      e.__SV ||
        ((window.posthog = e),
        (e._i = []),
        (e.init = function (i, s, a) {
          function g(t, e) {
            var o = e.split('.');
            2 == o.length && ((t = t[o[0]]), (e = o[1]));
            t[e] = function () {
              t.push([e].concat(Array.prototype.slice.call(arguments, 0)));
            };
          }
          ((p = t.createElement('script')).type = 'text/javascript'),
            (p.crossOrigin = 'anonymous'),
            (p.async = !0),
            (p.src =
              s.api_host
                .replace('.i.posthog.com', '-assets.i.posthog.com')
                .replace(/\/$/, '') + '/static/array.js'),
            (r = t.getElementsByTagName('script')[0]).parentNode.insertBefore(p, r);
          var u = e;
          for (
            void 0 !== a ? (u = e[a] = []) : (a = 'posthog'),
              u.people = u.people || [],
              u.toString = function (t) {
                var e = 'posthog';
                return 'posthog' !== a && (e += '.' + a), t || (e += ' (stub)'), e;
              },
              u.people.toString = function () {
                return u.toString(1) + '.people (stub)';
              },
              o =
                'init capture register register_once register_for_session unregister unregister_for_session getFeatureFlag getFeatureFlagPayload isFeatureEnabled reloadFeatureFlags updateEarlyAccessFeatureEnrollment getEarlyAccessFeatures on onFeatureFlags onSessionId getSurveys getActiveMatchingSurveys renderSurvey canRenderSurvey getNextSurveyStep identify setPersonProperties group resetGroups setPersonPropertiesForFlags resetPersonPropertiesForFlags setGroupPropertiesForFlags resetGroupPropertiesForFlags reset get_distinct_id getGroups get_session_id get_session_replay_url alias set_config startSessionRecording stopSessionRecording sessionRecordingStarted captureException loadToolbar get_property getSessionProperty createPersonProfile opt_in_capturing opt_out_capturing has_opted_in_capturing has_opted_out_capturing clear_opt_in_out_capturing debug'.split(
                  ' ',
                ),
              n = 0;
            n < o.length;
            n++
          )
            g(u, o[n]);
          e._i.push([i, s, a]);
        }),
        (e.__SV = 1));
    })(document, window.posthog || []);

    // Only the delivered HTML identifies an exposure. Never trust a previous
    // assignment for attribution, or persist stale properties in PostHog.
    var marker = document.querySelector('meta[name="iii-experiment"]');
    var match = marker && marker.getAttribute('data-path') === window.location.pathname &&
      /^([a-z][a-z0-9-]{0,39}):([a-z][a-z0-9-]{0,39})$/.exec(marker.content);
    if (match) {
      try {
        document.cookie = '__Host-iii-' + match[1] + '=' + match[2] + '; Path=/; Max-Age=2592000; Secure; SameSite=Lax';
      } catch (_) { /* Storage unavailable: still measure this document. */ }
    }

    posthog.init(POSTHOG_KEY, {
      api_host: POSTHOG_HOST,
      ui_host: POSTHOG_UI_HOST,
      person_profiles: 'identified_only',
      capture_pageview: true,
      capture_pageleave: true,
      // Covers the automatic first pageview and later conversions on this page.
      before_send: function (event) {
        if (!accepted()) return null;
        if (event && match && marker.getAttribute('data-path') === window.location.pathname) {
          event.properties = event.properties || {};
          event.properties['experiment_' + match[1]] = match[2];
        }
        return event;
      },
      loaded: function (ph) {
        var pending = window.__iiiPendingPH || [];
        window.__iiiPendingPH = [];
        if (!accepted()) return;
        if (match && marker.getAttribute('data-path') !== window.location.pathname) match = null;
        if (match) ph.capture('experiment_exposed', { experiment: match[1], variant: match[2] });
        window.__iiiCapture = function (name, props) {
          if (accepted()) ph.capture(name, props);
        };
        pending.forEach(function (entry) {
          if (entry[0] === window.location.pathname) window.__iiiCapture(entry[1], entry[2]);
        });
        syncGaIds(ph);
        // A new GA session can start while the page stays open; refresh the IDs when the visitor returns to the tab.
        document.addEventListener('visibilitychange', function () {
          if (document.visibilityState === 'visible') syncGaIds(ph);
        });
      },
      session_recording: {
        // The landing's graphics mutate the DOM every frame: the growing iii
        // graph in the overview, ownership, live demo, story, proof and
        // use-case sections. Recording those pegs CPU and grows the replay
        // buffer without bound, so their SVGs are blocked from session
        // replay. The live page is unaffected.
        blockSelector: '#overview svg, #ownership svg, #demo svg, #coder svg, #proof svg, #use-cases svg',
      },
    });
    // The PostHog stub now queues captures until the SDK is ready.
    if (window.iiiFlushPostHog) window.iiiFlushPostHog();
  };

  window.iiiLoadPostHog();
})();
