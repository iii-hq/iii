/**
 * Ways to get iii (the CLI, the Mac app, the iPhone and Android apps) and the device detection that picks one for the
 * visitor, on the landing hero and on /download.
 *
 * Rules: a phone or tablet never sees a desktop option (the CLI or the Mac app); a desktop always sees the phone apps
 * too. Detection only chooses which option shows first, and the visitor can always pick another (remembered in
 * localStorage). Windows and Linux get the CLI, with the install command for their shell.
 */

/** The native apps, each with a download link. */
export type App = 'mac' | 'ios' | 'android'

/** Every option in the switcher, in display order: the CLI first. */
export type Platform = 'cli' | App

/** The CLI install commands (the tabs in the landing content). */
export type CliVariant = 'curl' | 'powershell' | 'ci'

export type DetectedOs = 'mac' | 'ios' | 'ipados' | 'android' | 'windows' | 'linux' | 'chromeos' | 'unknown'

export type Detection = {
  os: DetectedOs
  /** Phones and tablets: only the phone apps are offered. */
  mobile: boolean
  /** The option shown when the visitor has not picked one. */
  suggested: Platform
  /** The install command shown first under the CLI: PowerShell on Windows, curl everywhere else. */
  cli: CliVariant
}

export const platformNames: Record<Platform, string> = {
  cli: 'CLI',
  mac: 'Mac',
  ios: 'iPhone',
  android: 'Android',
}

export const downloads = {
  mac: {
    name: 'Mac',
    title: 'iii for Mac',
    href: 'https://api.workers.iii.dev/download/iii-app/latest/universal-apple-darwin',
    action: 'Download for macOS',
    detail: 'One universal app for Apple silicon and Intel Macs.',
  },
  ios: {
    name: 'iPhone',
    title: 'iii Mobile for iPhone',
    href: 'https://testflight.apple.com/join/cPHh97ns',
    action: 'Join the TestFlight beta',
    detail: 'In beta on Apple’s TestFlight.',
  },
  android: {
    name: 'Android',
    title: 'iii Mobile for Android',
    href: 'https://play.google.com/store/apps/details?id=dev.iii&hl=en',
    action: 'Get it on Google Play',
    detail: 'On Google Play.',
  },
} as const satisfies Record<App, { name: string; title: string; href: string; action: string; detail: string }>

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
  const suggested: Platform = os === 'android' ? 'android' : mobile ? 'ios' : os === 'mac' ? 'mac' : 'cli'
  const cli: CliVariant = os === 'windows' ? 'powershell' : 'curl'
  return { os: os, mobile: mobile, suggested: suggested, cli: cli }
}

/** Whether `pick` may be shown on this device (the CLI and the Mac app never are on a phone or tablet). */
export function allowedOn(pick: string | null, mobile: boolean): pick is Platform {
  return pick === 'ios' || pick === 'android' || ((pick === 'cli' || pick === 'mac') && !mobile)
}

/** Attributes on the switcher's root that the CSS reads; the server renders the desktop default, the CLI with curl. */
export const rootDefaults = {
  'data-dl-os': 'unknown',
  'data-dl-device': 'desktop',
  'data-dl-pick': 'cli',
  'data-dl-cli': 'curl',
} as const

/**
 * Runs inline as the root's first child, before anything below it paints, so the right option shows on the first
 * frame instead of flashing the desktop default on a phone.
 */
export const detectScript = `(function(){try{
var r=document.currentScript&&document.currentScript.parentElement;if(!r)return;
var n=navigator,d=(${detectDevice.toString()})(n.userAgent||"",n.maxTouchPoints||0,!!(n.userAgentData&&n.userAgentData.mobile));
var p=d.suggested;try{var s=localStorage.getItem(${JSON.stringify(PICK_KEY)});if((${allowedOn.toString()})(s,d.mobile))p=s}catch(e){}
r.setAttribute("data-dl-os",d.os);r.setAttribute("data-dl-device",d.mobile?"mobile":"desktop");
r.setAttribute("data-dl-pick",p);r.setAttribute("data-dl-cli",d.cli);
}catch(e){}})()`
