// The privacy policy, word for word from the pre-Astro privacy-policy.html
// (see website/src/components/privacy/body.html). Only the design lives in
// page.tsx. `body` is markdown for `renderMarkdown`, which gives each heading
// an id for the contents list.

export const privacy = {
  eyebrow: 'Legal',
  title: 'Privacy policy',
  /** the source's "Last updated" line, surfaced in the page head as well */
  updated: 'December 2026',
  lede: 'Motia LLC operates the iii.dev website and the open-source iii engine. This policy explains what information we collect through the website and through iii engine usage telemetry, how we use it, and the choices you have. The iii engine runs on your own infrastructure and does not send your code or the data your applications process to us.',
} as const

export const body = `
## Information we collect

When you visit the iii.dev website, our hosting and analytics providers record standard log data that your browser sends: your IP address, browser type and version, the pages you view, the date and time of your visit, and similar diagnostics. We use this information to operate and improve the site and to understand how visitors find and use iii.

With your consent, our analytics may also record how you interact with the site's pages (session recordings).

If you sign up for email updates on the website, we collect the email address you provide.

You do not need an account to use iii, and we do not require your name or other contact details to download or run it.

## iii engine usage telemetry

The iii engine, its command-line tools, and its console send usage telemetry to us. This includes a randomly generated identifier stored on your device; events such as installs, project creation (including the project name and template), onboarding steps, and feature usage; your IP address; and basic environment details such as your operating system and engine version. If you choose to enter your email address in the console, we associate it with that identifier. Usage telemetry does not include your code or the data your applications process.

You can turn off usage telemetry at any time by setting the \`III_TELEMETRY_ENABLED\` environment variable to \`false\`. It is turned off automatically in CI environments.

## Cookies and analytics

Non-essential analytics load only after you accept the cookie banner. You can decline at the banner, or clear your choice in your browser at any time, and these services will not load. We use the following providers:

- **Google Tag Manager:** loads and manages the tags listed below.
- **Google Analytics 4:** website analytics, including page views and how visitors arrive at the site.
- **PostHog:** product analytics, including page views and interactions.
- **Common Room:** measures how visitors find and engage with the site.

## How we use information

We use the information we collect to:

- Operate, maintain, and secure the iii.dev website and documentation.
- Understand how visitors find and use the site and iii, including measuring which channels and campaigns lead to installs and usage.
- Respond to questions and requests you send us.
- Detect, prevent, and address technical or security issues.

For these purposes, we may combine information from our analytics providers with engine usage telemetry, for example to understand whether a website visit led to an install.

We do not sell your personal data or use it for advertising.

## Service providers and sharing

We share information only in limited circumstances:

- **Service providers:** third parties that host the site and provide the analytics described above. They may access this information only to perform tasks on our behalf and are obligated not to use it for any other purpose.
- **Legal requirements:** when required by law, or to protect our rights and the safety of users.
- **Business transfers:** in connection with a merger, acquisition, or sale of assets, with notice to affected users.

## Data security

We use commercially reasonable measures to protect the information we hold. No method of transmission or storage over the internet is fully secure, so we cannot guarantee absolute security, but we will notify users of any significant breach as required by law.

## Your rights and choices

Depending on where you live, you may have the right to access, correct, or delete the personal information we hold about you, and you can decline analytics at any time through the cookie banner or turn off engine usage telemetry as described above. To make a request, contact us using the details below.

## International data transfers

Our service providers may process information in countries other than your own. Where that happens, we rely on appropriate safeguards, such as standard contractual clauses, for the transfer.

## Children's privacy

The website is not directed to children under 13, and we do not knowingly collect personal information from them. If you believe a child has provided us with personal information, contact us and we will delete it.

## Changes to this policy

We may update this policy from time to time. We will post any changes on this page and update the "Last updated" date below.

## Contact

Owner and data controller: Motia LLC.

<p class="doc-updated">Last updated: ${privacy.updated}</p>
`
