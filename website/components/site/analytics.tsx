import { ANALYTICS_ENABLED, CONSENT_KEY, GA_MEASUREMENT_ID } from '@/lib/analytics'

// Consent-gated loaders for GTM/GA4, Common Room and PostHog, ported from the
// Astro site's AnalyticsHead. Rendered as plain inline <script>s in <head> so
// they run before hydration, exactly like the original. Each loader is a
// no-op until the visitor accepts the cookie banner (see writeConsent).
const GTM_ID = 'GTM-N8DCTFB8'
const COMMON_ROOM_SITE = 'da18833a-8f00-4ad0-9833-6608b59a713a'

// Events already forwarded to GA4 by GTM-N8DCTFB8 tag #39's Custom Event trigger.
// For those events we only push to `dataLayer` (avoiding double-counting in GA4);
// for newer events (e.g. `install_command_copied`, `ask_ai_click`, `email_signup_confirmed`)
// we dispatch directly via `gtag('event', ...)` so no GTM container edits are needed.
const GTM_FORWARDED_RE =
  '/^(?:cta_click|tab_switch|flow_control|nav_click|experience_start|experience_step_reveal|experience_step_advance|experience_complete|experience_restart|email_submit)$/'

// Window-level bridge:
// 1. Pushes `{ event, ...params }` to `dataLayer` so existing GTM Custom Event triggers fire.
// 2. Calls `gtag('event', name, { send_to: GA_MEASUREMENT_ID, ...params })` for events not already
//    forwarded by GTM tag #39 so every custom event lands in GA4 exactly once (with session UTMs attached).
// 3. Calls `posthog.capture(name, { ...params, ...posthogOnlyParams })` so PostHog receives both shared params and
//    any PostHog-only properties (e.g. `email` on `email_submit`) without ever sending PII to GA4/dataLayer.
export const loaders = `(function(){
var K=${JSON.stringify(CONSENT_KEY)},G=${JSON.stringify(GA_MEASUREMENT_ID)},F=${GTM_FORWARDED_RE};
function ok(){try{return localStorage.getItem(K)==="accepted"}catch(e){return false}}
window.dataLayer=window.dataLayer||[];
window.gtag=window.gtag||function(){window.dataLayer.push(arguments)};
window.iiiTrack=function(n,p,ph){if(!ok())return;var o={event:n},c={};if(p)for(var k in p)if(Object.prototype.hasOwnProperty.call(p,k)&&p[k]!==undefined){o[k]=p[k];c[k]=p[k]}window.dataLayer.push(o);if(!F.test(n)){try{window.gtag("event",n,Object.assign({send_to:G},c))}catch(_){}}
if(window.__iiiAwaitExposure||!window.posthog||typeof window.posthog.capture!=="function"){
  if(pendingPostHog.length>=100)pendingPostHog.shift();
  pendingPostHog.push([n,c,window.location&&window.location.pathname]);
  return;
}
try{var pc=Object.assign({},c);if(ph)for(var j in ph)if(Object.prototype.hasOwnProperty.call(ph,j)&&ph[j]!==undefined)pc[j]=ph[j];window.posthog.capture(n,pc)}catch(_){}
};
// GA already received these events. Only keep shared fields for the async PostHog bootstrap.
var pendingPostHog=[];
window.iiiClearPendingPostHog=function(){pendingPostHog.length=0};
window.iiiFlushPostHog=function(){
  if(!ok()){window.iiiClearPendingPostHog();return}
  if(window.__iiiAwaitExposure||!window.posthog||typeof window.posthog.capture!=="function")return;
  pendingPostHog.splice(0).forEach(function(args){if(args[2]&&args[2]!==window.location.pathname)return;try{window.posthog.capture(args[0],args[1])}catch(_){}});
};
window.iiiLoadGTM=function(){if(window.__iiiGTMLoaded||!ok())return;window.__iiiGTMLoaded=true;
window.dataLayer.push({"gtm.start":Date.now(),event:"gtm.js"});
var s=document.createElement("script");s.async=true;s.src="https://www.googletagmanager.com/gtm.js?id=${GTM_ID}";document.head.appendChild(s)};
window.iiiLoadCommonRoomSignals=function(){if(typeof window.signals!=="undefined"||!ok())return;
var s=document.createElement("script");s.async=true;s.src="https://cdn.cr-relay.com/v1/site/${COMMON_ROOM_SITE}/signals.js";
window.signals=Object.assign([],{_opts:{apiHost:"https://api.cr-relay.com"}},["page","identify","form"].reduce(function(a,m){a[m]=function(){window.signals.push([m,arguments]);return window.signals};return a},{}));
document.head.appendChild(s)};
window.iiiNotifyCommonRoomEmail=function(e){try{if(e&&ok()&&window.signals&&window.signals.form)window.signals.form({email:e})}catch(_){}};
window.iiiLoadGTM();window.iiiLoadCommonRoomSignals();
})();`

export function AnalyticsHead() {
  if (!ANALYTICS_ENABLED) return null
  return (
    <>
      {/* biome-ignore lint/security/noDangerouslySetInnerHtml: static first-party loader */}
      <script dangerouslySetInnerHTML={{ __html: loaders }} />
      <script src="/posthog-consent.js" async />
    </>
  )
}

export function AnalyticsNoScript() {
  if (!ANALYTICS_ENABLED) return null
  return (
    <noscript>
      <iframe
        title="Google Tag Manager"
        src={`https://www.googletagmanager.com/ns.html?id=${GTM_ID}`}
        sandbox=""
        height="0"
        width="0"
        style={{ display: 'none', visibility: 'hidden' }}
      />
    </noscript>
  )
}
