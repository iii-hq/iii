import { encode } from 'uqr'

import { cn } from '@/lib/utils'

/**
 * A QR code drawn at build time as one SVG path (each row's runs of dark modules merged into rectangles). Black on a
 * white tile whatever the theme: phone cameras read dark-on-light codes most reliably.
 */
export function QrCode({ value, label, className }: { value: string; label: string; className?: string }) {
  const { data, size } = encode(value, { ecc: 'M', border: 0 })
  let d = ''
  data.forEach((row, y) => {
    let x = 0
    while (x < size) {
      if (!row[x]) {
        x++
        continue
      }
      const start = x
      while (x < size && row[x]) x++
      d += `M${start} ${y}h${x - start}v1h${start - x}z`
    }
  })
  // Two modules of quiet zone inside the tile, plus the tile's own padding, keep the finder patterns clear.
  const box = size + 4
  return (
    <div className={cn('shrink-0 rounded-xl bg-white p-1.5', className)}>
      <svg viewBox={`-2 -2 ${box} ${box}`} role="img" aria-label={label} className="block size-full">
        <path d={d} fill="#000" shapeRendering="crispEdges" />
      </svg>
    </div>
  )
}
