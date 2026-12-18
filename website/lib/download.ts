/**
 * The iii app downloads, and the device detection that picks one for the visitor on /download.
 *
 * Rules: a phone or tablet never sees the desktop build; a desktop always sees the phone apps too. Detection only
 * chooses which platform is featured first, and the visitor can always pick another (remembered in localStorage).
 */

export type Platform = 'mac' | 'ios' | 'android'

export type DetectedOs = 'mac' | 'ios' | 'ipados' | 'android' | 'windows' | 'linux' | 'chromeos' | 'unknown'

export type Detection = {
  os: DetectedOs
  /** Phones and tablets: only the phone apps are offered. */
  mobile: boolean
  /** The platform featured when the visitor has not picked one. */
  suggested: Platform
}

export const downloads = {
  mac: {
    name: 'Mac',
    system: 'macOS',
    href: 'https://api.workers.iii.dev/download/iii-app/latest/universal-apple-darwin',
    action: 'Download for Mac',
    detail: 'Universal app for Apple silicon and Intel Macs',
  },
  ios: {
    name: 'iPhone',
    system: 'iOS',
    href: 'https://testflight.apple.com/join/cPHh97ns',
    action: 'Join the TestFlight beta',
    detail: 'Beta, installed with Apple’s TestFlight app',
  },
  android: {
    name: 'Android',
    system: 'Android',
    href: 'https://play.google.com/store/apps/details?id=dev.iii&hl=en',
    action: 'Get it on Google Play',
    detail: 'iii Mobile on Google Play',
  },
} as const satisfies Record<Platform, { name: string; system: string; href: string; action: string; detail: string }>

export const osNames: Record<DetectedOs, string> = {
  mac: 'macOS',
  ios: 'iOS',
  ipados: 'iPadOS',
  android: 'Android',
  windows: 'Windows',
  linux: 'Linux',
  chromeos: 'ChromeOS',
  unknown: 'an unknown system',
}

/** localStorage key for the visitor's own pick. */
export const PICK_KEY = 'iii:download-platform'

/**
 * Reads the device from the user agent. Self-contained: it is also stringified into the inline script
 * that runs before first paint (see `detectScript`), so it may not reference anything outside itself.
 */
export function detectDevice(ua: string, maxTouchPoints: number, uaMobile: boolean): Detection {
  let os: DetectedOs = 'unknown'
  if (/iPhone|iPod/.test(ua)) os = 'ios'
  // iPadOS 13+ asks for desktop sites and reports a Mac user agent; a Mac has no touch screen.
  else if (/iPad/.test(ua) || (/Macintosh/.test(ua) && maxTouchPoints > 1)) os = 'ipados'
  else if (/Android/i.test(ua)) os = 'android'
  else if (/CrOS/.test(ua)) os = 'chromeos'
  else if (/Macintosh|Mac OS X/.test(ua)) os = 'mac'
  else if (/Windows/.test(ua)) os = 'windows'
  else if (/Linux|X11/.test(ua)) os = 'linux'
  const mobile = os === 'ios' || os === 'ipados' || os === 'android' || uaMobile || /Mobi/.test(ua)
  const suggested: Platform = os === 'android' ? 'android' : mobile ? 'ios' : 'mac'
  return { os: os, mobile: mobile, suggested: suggested }
}

/** Whether `pick` may be shown on this device (the Mac build never is on a phone or tablet). */
export function allowedOn(pick: string | null, mobile: boolean): pick is Platform {
  return pick === 'ios' || pick === 'android' || (pick === 'mac' && !mobile)
}

/** Whether `pick` is the app for the system this browser runs on (an iPad counts as iPhone: it runs the iPhone app). */
export function matchesOs(pick: Platform, os: DetectedOs): boolean {
  return pick === 'mac' ? os === 'mac' : pick === 'ios' ? os === 'ios' || os === 'ipados' : os === 'android'
}

/**
 * Attributes on the page root that the CSS reads; the server renders the desktop default.
 * data-dl-match: the picked platform is this device's own. data-dl-choice: the visitor picked it (user) or we did.
 */
export const rootDefaults = {
  'data-dl-os': 'unknown',
  'data-dl-device': 'desktop',
  'data-dl-pick': 'mac',
  'data-dl-match': 'no',
  'data-dl-choice': 'auto',
} as const

/**
 * Runs inline as the page root's first child, before anything below it paints, so the right platform shows on the
 * first frame instead of flashing the desktop default on a phone.
 */
export const detectScript = `(function(){try{
var r=document.currentScript&&document.currentScript.parentElement;if(!r)return;
var n=navigator,d=(${detectDevice.toString()})(n.userAgent||"",n.maxTouchPoints||0,!!(n.userAgentData&&n.userAgentData.mobile));
var p=d.suggested,c="auto";try{var s=localStorage.getItem(${JSON.stringify(PICK_KEY)});if(s==="ios"||s==="android"||(s==="mac"&&!d.mobile)){p=s;c="user"}}catch(e){}
r.setAttribute("data-dl-os",d.os);r.setAttribute("data-dl-device",d.mobile?"mobile":"desktop");r.setAttribute("data-dl-pick",p);
r.setAttribute("data-dl-match",(${matchesOs.toString()})(p,d.os)?"yes":"no");r.setAttribute("data-dl-choice",c);
}catch(e){}})()`
