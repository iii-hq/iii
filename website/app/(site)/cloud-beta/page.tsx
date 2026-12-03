import type { Metadata } from 'next'

import { CloudBetaForm } from '@/components/site/cloud-beta-form'
import { CloudBetaIntro } from '@/components/site/cloud-beta-intro'
import { CloudBetaShell } from '@/components/site/cloud-beta-shell'
import { pageMetadata } from '@/lib/seo'

const description =
  'Join the iii Cloud beta waitlist. iii Cloud runs your engine and workers for you and deploys them from git.'

/* Shared by link only: robots.txt disallows /cloud-beta, and the page asks not to be indexed. */
export const metadata: Metadata = {
  ...pageMetadata({ title: 'iii / cloud beta', description, path: '/cloud-beta' }),
  robots: { index: false, follow: true },
}

/** The iii Cloud beta waitlist: what it is in two sentences, then the signup (double opt-in, lib/cloud-beta.ts). */
export default function CloudBetaPage() {
  return (
    <CloudBetaShell>
      <CloudBetaIntro title="iii Cloud">
        <p>
          <span className="text-foreground">Private beta.</span> iii Cloud runs your engine and workers for you and
          deploys them from git. We're letting teams in over the next few weeks.
        </p>
      </CloudBetaIntro>
      <CloudBetaForm className="mt-8" />
    </CloudBetaShell>
  )
}
