import type { ComponentType } from 'react'
import {
  IconActivity,
  IconArrowUpSquare,
  IconBot,
  IconCategory,
  IconCloud,
  IconCode,
  IconDanger,
  IconDatabase,
  IconDevices,
  IconDiscovery,
  IconDocument,
  IconDownload,
  IconFilter,
  IconFlash,
  IconFolder,
  IconGlobe,
  IconGraph,
  IconHome,
  IconLayers,
  IconLock,
  IconMonitor,
  IconPackage,
  IconPaper,
  IconQueue,
  IconRocket2,
  IconSend,
  IconServer,
  IconSetting,
  IconShieldDone,
  IconShow,
  IconSwap,
  IconTerminal,
  IconTickSquare,
  IconTimeCircle,
  IconWork,
} from '@/components/icons/iconly'
import { BrandMark } from './brand-marks'

type Icon = ComponentType<{ className?: string }>

/** Language-specific reference pages wear their language's mark (drawn in the text colour, like the rest). */
const LANGUAGE: [RegExp, string][] = [
  [/(sdk|helpers)-node|node-sdk/, 'typescript'],
  [/(sdk|helpers)-python|python-sdk/, 'python'],
  [/(sdk|helpers)-rust|rust-sdk/, 'rust'],
  [/(sdk|helpers)-go|go-sdk/, 'go'],
  [/sdk-browser|browser-sdk/, 'javascript'],
]

/**
 * One filled Iconly glyph per page, picked from the page's path in docs.json (the last segment, then its folder).
 * First match wins, so the specific rules sit above the general ones. Covers every version's navigation; anything
 * unmatched gets the document glyph.
 */
const RULES: [RegExp, Icon][] = [
  [/(^|\/)install$/, IconDownload],
  [/quickstart|hello-world/, IconRocket2],
  [/troubleshoot/, IconDanger],
  [/changelog/, IconTimeCircle],
  [/^upgrading\/|from-0-|migrate/, IconArrowUpSquare],
  [/worker-manager|rbac|disable-telemetry/, IconLock],
  [/manifest/, IconPaper],
  [/registry|lockfile|reproduce-worker-installs/, IconPackage],
  [/protocol|engine-sdk|bridge|adapter/, IconSwap],
  [/(^|\/)cli($|-)|from-cli|(^|[/-])exec$/, IconTerminal],
  [/(^|\/)ade$|console/, IconMonitor],
  [/deploy/, IconCloud],
  [/compose|explicit-vm/, IconLayers],
  [/configur|configure/, IconSetting],
  [/namespace/, IconFolder],
  [/observability|telemetry|logs/, IconGraph],
  [/filters|conditions/, IconFilter],
  [/observ/, IconShow],
  [/trigger/, IconFlash],
  [/stream|channel|realtime/, IconActivity],
  [/queue|dead-letter/, IconQueue],
  [/cron|schedule/, IconTimeCircle],
  [/state|database|persistence/, IconDatabase],
  [/http|request-response|middleware/, IconGlobe],
  [/sandbox|vm-worker|durable/, IconShieldDone],
  [/agentic|agent/, IconBot],
  [/frontend|browser/, IconDevices],
  [/pubsub|topic/, IconSend],
  [/engine/, IconServer],
  [/function/, IconCode],
  [/worker|container|ephemeral|module/, IconWork],
  [/pattern|reactive/, IconSwap],
  [/todo|examples|multi-trigger/, IconTickSquare],
  [/overview|foundations|architecture|discovery|primitives|understanding-iii\/index/, IconDiscovery],
  [/creating-workers\/index|\/index$/, IconCategory],
]

/** For nested groups in the sidebar ("Common Workers", "Language SDKs"), by title. */
const GROUPS: Record<string, Icon> = {
  'common workers': IconPackage,
  patterns: IconSwap,
  'language sdks': IconCode,
  helpers: IconSetting,
}

export function PageIcon({ path, className }: { path: string; className?: string }) {
  // Every version's home is `index` at its root; the rules below match the path without the version folder
  if (/^((next|\d+-\d+-\d+)\/)?index$/.test(path)) return <IconHome className={className} />
  const p = path.replace(/^(next|\d+-\d+-\d+)\//, '')
  const lang = LANGUAGE.find(([re]) => re.test(p))
  if (lang) return <BrandMark title={lang[1]} mono className={className} />
  const Icon = RULES.find(([re]) => re.test(p))?.[1] ?? IconDocument
  return <Icon className={className} />
}

export function GroupIcon({ title, className }: { title: string; className?: string }) {
  const Icon = GROUPS[title.trim().toLowerCase()]
  return Icon ? <Icon className={className} /> : null
}
