import type { Metadata } from 'next'

import { CloudBetaConfirm } from '@/components/site/cloud-beta-confirm'
import { CloudBetaShell } from '@/components/site/cloud-beta-shell'

/* Reached only from the confirmation email, so it stays out of search (robots.txt disallows /cloud-beta too). */
export const metadata: Metadata = {
  title: { absolute: 'iii / confirm your email' },
  robots: { index: false, follow: true },
}

export default function CloudBetaConfirmPage() {
  return (
    <CloudBetaShell>
      <CloudBetaConfirm />
    </CloudBetaShell>
  )
}
