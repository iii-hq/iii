(function () {
  var STORAGE_KEY = 'iii_cookie_consent';
  var POSTHOG_KEY = 'phc_mmRHNXK6hkykVuxVp3JPn7R7sbo3ckSpEZLUKjofCWn6';
  var POSTHOG_HOST = 'https://e.iii.dev';
  var POSTHOG_UI_HOST = 'https://us.posthog.com';
  // GA4 measurement ID (G-E4G8GW1J2Q) without the `G-` prefix: names the `_ga_<id>` session cookie.
  var GA_STREAM_COOKIE = '_ga_E4G8GW1J2Q';

  // GA4 identifies a browser by the client ID in the `_ga` cookie (`GA1.1.<random>.<timestamp>`); the BigQuery
  // export stores the same value as `user_pseudo_id`, and the session number from `_ga_<id>` as the `ga_session_id`
  // event param. Registering both as PostHog super properties puts them on every website event, so PostHog visitors
  // can be joined to GA4 users and sessions in the data warehouse. GTM sets these cookies asynchronously after
  // consent, so the read is retried for a short while; nothing is sent if they never appear.
  function readGaIds() {
    var c = document.cookie || '';
    var client = c.match(/(?:^|;\s*)_ga=GA\d+\.\d+\.(\d+\.\d+)/);
    var session = c.match(new RegExp('(?:^|;\\s*)' + GA_STREAM_COOKIE + '=GS\\d+\\.\\d+\\.s?(\\d+)'));
    return { client: client && client[1], session: session && session[1] };
  }

  function syncGaIds(ph, attemptsLeft) {
    var ids = readGaIds();
    var props = {};
    if (ids.client) props.ga_client_id = ids.client;
    if (ids.session) props.ga_session_id = ids.session;
    if (ids.client || ids.session) {
      try {
        ph.register(props);
      } catch (_) {
        // best-effort enrichment
      }
    }
    if ((!ids.client || !ids.session) && attemptsLeft > 0) {
      setTimeout(function () {
        syncGaIds(ph, attemptsLeft - 1);
      }, 500);
    }
  }

  window.iiiLoadPostHog = function () {
    if (window.__iiiPostHogLoaded) return;
    try {
      if (localStorage.getItem(STORAGE_KEY) !== 'accepted') return;
    } catch (_) {
      return;
    }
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

    posthog.init(POSTHOG_KEY, {
      api_host: POSTHOG_HOST,
      ui_host: POSTHOG_UI_HOST,
      person_profiles: 'identified_only',
      capture_pageview: true,
      capture_pageleave: true,
      loaded: function (ph) {
        // Up to ~10s of retries while GTM sets the GA cookies on a first, just-consented visit.
        syncGaIds(ph, 20);
        // A new GA session can start while the page stays open; refresh the IDs when the visitor returns to the tab.
        document.addEventListener('visibilitychange', function () {
          if (document.visibilityState === 'visible') syncGaIds(ph, 0);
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
  };

  window.iiiLoadPostHog();
})();
