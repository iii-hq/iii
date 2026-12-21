import { hero } from '@/components/landing/content'
import type { CliVariant } from '@/lib/download'
import { type CodeLine, tokenize } from '@/lib/highlight'

export type CliCommand = {
  /** The plain command, for the clipboard. */
  command: string
  /** The same command tokenized by Shiki (Vesper on dark), for the screen. */
  tokens: CodeLine
}

export type CliTab = {
  variant: CliVariant
  /** Who the command is for, in plain words: the shell names alone (curl, powershell) don't say. */
  label: string
  /** One line under the command: what it does and what to expect. */
  note: string
  /** The shell prompt before each command: `$`, or `PS>` for PowerShell. */
  prompt: string
  commands: CliCommand[]
}

const labels: Record<CliVariant, string> = { curl: 'macOS & Linux', powershell: 'Windows', ci: 'CI' }

const notes: Record<CliVariant, string> = {
  curl: 'Press Enter at the prompt and the installer sets up the harness too.',
  powershell: 'Run it in PowerShell. Press Enter at the prompt to set up the harness too.',
  ci: 'For Docker builds, CI jobs and scripts: installs the engine, asks nothing.',
}

/** The install commands from the landing content, each tokenized once on the server. */
export async function cliTabs(): Promise<CliTab[]> {
  return Promise.all(
    hero.install.tabs.map(async (tab) => {
      const commands = tab.steps.flatMap((step) => ('command' in step ? [step.command] : []))
      const lang = 'lang' in tab ? tab.lang : 'bash'
      const tokens = await Promise.all(commands.map((command) => tokenize(command, lang)))
      const variant = (tab.id === 'non-interactive' ? 'ci' : tab.id) as CliVariant
      return {
        variant,
        label: labels[variant],
        note: notes[variant],
        prompt: 'prompt' in tab ? tab.prompt : '$',
        commands: commands.map((command, i) => ({ command, tokens: tokens[i].flat() })),
      }
    }),
  )
}
