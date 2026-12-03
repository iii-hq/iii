'use client'

import { useEffect } from 'react'

import { detectInstallCommandType, trackInstallCommandCopy } from '@/lib/analytics'

function inferCopyLocation(target: EventTarget | null): string {
  const el = target instanceof Element ? target : target instanceof Node ? target.parentElement : null
  const explicit = el?.closest('[data-copy-location]')?.getAttribute('data-copy-location')
  if (explicit) return explicit
  const sectionId = el?.closest('section[id]')?.getAttribute('id')
  if (sectionId) return sectionId
  const path = window.location.pathname
  if (path === '/docs' || path.startsWith('/docs/')) return `docs:${path}`
  if (el?.closest('article')) return `article:${path}`
  return `page:${path}`
}

/**
 * Listens for native `copy` events (`Cmd+C` / right-click Copy) anywhere on the site so highlighting and copying an
 * install command from the hero, a blog post, `/docs`, or any future section records `install_command_copied` without
 * needing per-block wiring. Explicit copy buttons call `navigator.clipboard.writeText(...)` (which does not fire a DOM
 * `copy` event), so the two paths never double-count.
 */
export function InstallCopyListener() {
  useEffect(() => {
    function onCopy(event: ClipboardEvent) {
      const selected = window.getSelection()?.toString() ?? ''
      const commandType = detectInstallCommandType(selected)
      if (!commandType) return
      trackInstallCommandCopy({
        commandType,
        location: inferCopyLocation(event.target),
        method: 'selection',
      })
    }

    document.addEventListener('copy', onCopy)
    return () => document.removeEventListener('copy', onCopy)
  }, [])

  return null
}
