export const links = {
  /* Served by this app, so a path: a Vercel preview then links to its own pages and docs, not to iii.dev. */
  quickstart: '/docs/quickstart',
  install: '/docs/install',
  manifesto: '/manifesto',
  docs: '/docs',
  registry: 'https://iii.dev/registry',
  blog: '/blog',
  roadmap: '/roadmap',
  benchmarks: '/benchmarks',
  download: '/download',
  github: 'https://github.com/iii-hq/iii',
  workers: 'https://github.com/iii-hq/workers',
  discord: 'https://discord.gg/iiidev',
  x: 'https://x.com/iiidevs',
  linkedin: 'https://www.linkedin.com/company/iii-dev',
  agentGuide: '/docs/quickstart',
  privacy: '/privacy-policy',
} as const

export const installCommand = 'curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh'

const askPrompt =
  'Read https://iii.dev/llms.txt and explain iii to me: its one primitive Function, as well as call(), observe(), and Workers, what it replaces in a typical backend, and how I would install it and build a first service.'

/** Assistants that accept a prefilled question in the URL, each opened on `prompt`. */
export const askAssistants = (prompt: string) => {
  const q = encodeURIComponent(prompt)
  return [
    { id: 'chatgpt', label: 'ChatGPT', href: `https://chatgpt.com/?q=${q}` },
    { id: 'claude', label: 'Claude', href: `https://claude.ai/new?q=${q}` },
    { id: 'perplexity', label: 'Perplexity', href: `https://www.perplexity.ai/search?q=${q}` },
    { id: 'grok', label: 'Grok', href: `https://grok.com/?q=${q}` },
  ] as const
}

export type AssistantId = ReturnType<typeof askAssistants>[number]['id']

/** The footer's assistants; the question points them at llms.txt. */
export const askAbout = askAssistants(askPrompt)
