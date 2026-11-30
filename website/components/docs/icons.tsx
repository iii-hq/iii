import type { ComponentType } from 'react'
import {
  IconActivity,
  IconArrowDown,
  IconCategory,
  IconCloud,
  IconCode,
  IconDatabase,
  IconDevices,
  IconDocument,
  IconFlash,
  IconFolder,
  IconGlobe,
  IconGraph,
  IconLayers,
  IconPackage,
  IconPaper,
  IconProfile,
  IconQueue,
  IconRocket,
  IconServer,
  IconSetting,
  IconTerminal,
  IconTickSquare,
  IconTimeCircle,
} from '@/components/icons/iconly'

type Icon = ComponentType<{ className?: string }>

/**
 * Mintlify `icon="…"` values are Font Awesome names. Cards draw the site's own Iconly set instead, so content icons
 * match the header, sidebar and landing page; each name maps to the Iconly glyph with the same meaning.
 */
const FA: Record<string, Icon> = {
  'table-layout': IconCategory,
  terminal: IconTerminal,
  bolt: IconFlash,
  'graduation-cap': IconRocket,
  code: IconCode,
  'file-code': IconCode,
  download: IconArrowDown,
  server: IconServer,
  gear: IconSetting,
  skull: IconActivity,
  'book-open': IconDocument,
  'file-text': IconPaper,
  stream: IconActivity,
  'signal-stream': IconActivity,
  signal: IconActivity,
  'tower-broadcast': IconActivity,
  cubes: IconPackage,
  boxes: IconPackage,
  sitemap: IconLayers,
  'diagram-project': IconLayers,
  globe: IconGlobe,
  'list-check': IconTickSquare,
  'list-ordered': IconQueue,
  'memory-stick': IconDatabase,
  'user-check': IconProfile,
  comments: IconPaper,
  'house-laptop': IconDevices,
  desktop: IconDevices,
  filter: IconFolder,
  clock: IconTimeCircle,
  'chart-line': IconGraph,
  gauge: IconGraph,
  cloud: IconCloud,
}

export const iconFor = (name?: string): Icon => (name && FA[name]) || IconDocument
