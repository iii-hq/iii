import { demo, finalCta, hero, numbers, overview, proof, story } from './content'

// Version B changes the message, not the install paths, metrics or demo data.
export const pas = {
  hero: {
    ...hero,
    headline: ['More backend.', 'Less infrastructure.'],
    copy: 'iii is open unification infrastructure for every service your backend and your agents need. It comes with a growing library of ready-to-use services, runs wherever you choose, and handles integration for you. So you can focus on building.',
  },
  useCases: {
    title: 'Build anything.',
    subtitle: 'Use it to run agents, build apps, or replace infrastructure.',
    infra: 'Replace infrastructure that only moves data between services. Run the workers you need with iii Compose.',
    platform: 'Ship an API, a pipeline, or a scheduled job without provisioning five different systems.',
    harness: 'Give agents tools they can discover and call without writing a custom adapter for each one.',
  },
  numbers: { ...numbers, title: 'A lot more for a lot less.' },
  overview: {
    ...overview,
    title: 'Your stack is mostly cruft.',
    subtitle: 'Gateways, brokers, schedulers, cache, pipelines, containers, and catalogs: all shuffling data.',
    paragraphs: [
      'You wanted to run a job when a customer signed up. Now you have a queue, a worker, and a retry policy to maintain.',
      'Each new capability can mean another SDK to learn, another service to deploy, and another vendor to manage.',
      'When you write a custom integration for every service, switching providers means rewriting those integrations.',
      'With iii, install the services you need as workers. The engine connects them and coordinates the work. You decide where they run.',
    ],
  },
  demo: {
    ...demo,
    title: 'One request. Every service. No cruft.',
    subtitle:
      'Follow a request from start to finish. See where it failed without searching through logs from each service.',
  },
  story: {
    ...story,
    title: 'Take the cruft out of the stack.',
    description: 'Start with HTTP and a database. See what you can leave out as your system grows.',
    compose: {
      ...story.compose,
      title: 'Everything composes with everything else.',
      description:
        'Connect an HTTP worker, a database, and your Python code through one engine. No need to write a separate integration for each pair.',
    },
    observe: {
      ...story.observe,
      title: 'Observability from start to finish.',
      description:
        'Take the guesswork out of debugging. Follow each call across workers, with logs attached to the span that produced them.',
    },
    discover: {
      ...story.discover,
      title: 'A system that knows itself.',
      description:
        'Take the manual inventory out of discovery. Ask the running system which functions are available and what inputs they expect.',
    },
    extend: {
      ...story.extend,
      title: 'An ever-growing library of services.',
      description:
        'Take the setup out of adding a capability. Choose a worker from the registry and let Compose resolve its dependencies.',
    },
    react: {
      ...story.react,
      title: 'Orchestration. Not maintenance.',
      description:
        'Take the polling out of automation. When a pull request opens, observers can start a review, run tests, and notify the team.',
    },
    summary: { ...story.summary, title: 'Five properties. One engine.' },
  },
  proof: {
    ...proof,
    title: 'We built a full agent runtime on it.',
    subtitle: 'Harness and ADE run entirely on iii workers.',
    solution:
      'The agent discovers tools, calls models, and runs code in sandboxes. Each capability is a worker you can replace without rebuilding the runtime.',
  },
  finalCta: {
    title: 'Connect your services. Start building.',
    copy: 'One engine. Every service. Yours.',
    primary: { ...finalCta.primary, label: 'Install iii' },
    secondary: { ...finalCta.secondary, label: 'View on GitHub' },
  },
}
