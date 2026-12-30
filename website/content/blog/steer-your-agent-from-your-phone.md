---
title: 'Why your AI agent harness shouldn''t need you at your desk'
seoTitle: 'Steer Your AI Agent From Your Phone Without Exposing It'
description: 'Review a GitHub push from your phone, approve or deny it, and check the trace. Use Tailscale Serve to keep the iii ADE off the public internet.'
pubDate: 2026-12-30
tags: ['agents', 'approvals', 'harness', 'remote', 'tailscale', 'security']
ogImage: ../../assets/blog/steer-your-agent-from-your-phone/og.png
faq:
  - q: 'Do you need Tailscale to do this?'
    a: 'No. An SSH tunnel or VPN can carry the traffic, but you still need an authenticated HTTPS endpoint. Keep the ADE on loopback and restrict direct access to a reverse proxy that enforces authentication and TLS. The ADE''s service worker and microphone access also need a secure browser connection.'
  - q: 'What happens to a held call if you never answer?'
    a: 'A held call doesn''t time out. It stays pending until someone approves or denies it, the turn is canceled, or the session is deleted. Disconnecting your phone doesn''t resolve the call.'
  - q: 'Can you talk to the agent instead of typing?'
    a: 'Yes, if you''ve configured the voice worker and your phone''s browser supports microphone access. Tap Dictate in the chat. By default, the host transcribes the audio locally. If you choose a remote speech backend, it receives the audio. Unless you disable cleanup under stt.cleanup, llm-router sends the transcript to your configured chat model, which may be hosted.'
  - q: 'Is the iii ADE safe to expose on the public internet?'
    a: 'The ADE''s engine proxy has no login layer of its own, so it should never be exposed publicly. Use Tailscale Serve to keep it private to your tailnet. Tailscale Funnel, which makes a service reachable from the public internet, is appropriate only for webhooks or demos that carry their own authentication layer.'
---

![Your agent harness shouldn't need you at your desk: a phone showing a held github::push call with its remote and branch, and Approve and Deny buttons.](../../assets/blog/steer-your-agent-from-your-phone/banner.png)

Suppose you ask a coding agent to fix a failing test and open a pull request. A few minutes after you leave your desk, the agent is ready to push the branch. You've set a rule that requires your approval before it can push. If you can only approve the request from your laptop, the agent waits until you get back.

You can keep that rule and review the push from your phone. Open the conversation in the ADE, iii's web interface. The pending card shows the held call, a request the agent can't execute without your approval. You can see the branch and remote. The gate redacts values under credential-named keys. If the details match what you expected, approve the push and the agent can keep working.

If you've already reviewed the diff, checking the branch and remote may be enough. If you still need to read a large diff, review a new tool, or check a change to credentials or permissions, leave the call on hold until you're back at your desk.

The iii harness is part of the application you build. It runs on your host, not on your phone. The ADE connects to the same engine, so you can inspect a pending call in its conversation and follow the work in the trace. A private connection lets you do that without exposing the ADE to the public internet.

Several tools already let you steer an agent from your phone. The differences are in what you can see and whose network carries the traffic.

*Tested with iii engine 0.28.0, iii harness 1.23.1, ADE 1.16.0, approval-gate 1.2.2, and tailscale worker 0.2.5. These are the registry versions we checked on December 16, 2026. The running binaries reported lower versions. For example, ADE reported 1.15.0.*

## What a phone should and shouldn't do in an agent workflow

A phone works well for 4 tasks:

- **Check progress.** Open the conversation and read what ran in the traces.
- **Review a pending call.** Read the held call's arguments and approve or deny it.
- **Send a short correction.** Redirect the agent's next step.
- **Stop the turn.** Cancel it if something looks wrong, before it goes further.

Save these tasks for your desk:

- **Reviewing a large diff before it merges.** A larger screen makes it easier to compare changes across files.
- **Changing approval rules, credentials, or network access.** Use a second terminal to check that the new settings allow only the access you intended.
- **Adding or configuring workers.** Check which functions each worker exposes and what permissions it needs.

Decide which calls need your approval before you step away. The agent can keep doing routine work on its own, but a call you've chosen to review should stay on hold even if your phone disconnects.

## How other tools reach your phone

The approaches differ in where the agent loop runs and whose network carries the connection between that loop and your phone.

| Approach | Where the agent runs | How the phone connects |
| --- | --- | --- |
| Relay to a local session | Your computer | Through the vendor's servers, which pass messages to the local session |
| Session in the vendor's cloud | A cloud VM or runner the vendor manages | The vendor's web or mobile app |
| Agent loop in the vendor's cloud, tools on your machine | The loop and inference in the vendor's cloud, with file edits and commands on hardware you manage | The vendor's web or mobile app |
| Server you run and reach yourself | Your machine or server | A password-protected web UI over your own network, an SSH tunnel, or a tunnel relay |

**Examples from vendor documentation (checked December 16, 2026).**

**Claude Code.** [Remote Control](https://code.claude.com/docs/en/remote-control) keeps execution on your computer but routes the connection through Anthropic's servers, which store the connected session's transcript. While Remote Control is active, Claude Code can send push notifications to the Claude app on iOS and Android, including when it needs a decision.

**Codex on mobile.** [Codex](https://learn.chatgpt.com/docs/remote-connections) shows approval requests in the ChatGPT app on your phone. The connected Mac or Windows computer must stay awake and online.

**Codex Cloud.** [Codex Cloud](https://learn.chatgpt.com/docs/cloud) can keep working when your laptop sleeps, because the agent loop itself runs in the vendor's infrastructure.

**GitHub Copilot.** [GitHub Copilot in the cloud](https://docs.github.com/en/copilot/concepts/copilot-surfaces/copilot-on-github) likewise keeps working when your laptop sleeps, because the agent loop runs in GitHub's infrastructure.

**Grok Build.** With [Self-Hosted Machines](https://docs.grok.com/build/agents-window/help/ai-features/self-hosted-machines), the agent loop runs in Grok Build's cloud while file edits and commands run on hardware you manage. Grok Build's separate [Remote Control](https://docs.grok.com/build/features/remote-control) feature keeps the session on your computer and lets you start, follow, and answer it from Grok Build for iOS.

**OpenCode.** [OpenCode's web UI](https://opencode.ai/docs/cli/web/) is password-protected and listens on localhost by default. `opencode pair` prints a one-time link and QR code. You can connect over an SSH tunnel or run `opencode pair --remote` to use the OpenTunnel relay at `opentunnel.xyz` or a relay you specify.

With a vendor relay, messages pass through the vendor's servers even when the agent runs on your computer. A vendor-hosted agent can keep working while your laptop sleeps, but it runs on hardware the vendor manages.

If you run the agent on your own host, you can control which devices reach it over a private network, even when a relay carries the encrypted traffic.

## Steering a real iii system from a phone

The iii harness and the ADE come with the harness template. Each is a worker: a service that connects to the iii engine and registers functions. Add 2 more workers with `iii call compose::add worker=approval-gate` and `iii call compose::add worker=tailscale`.

- **The harness** runs the agent's turns and dispatches each function call.
- **The approval-gate worker** checks those calls against your rules and pauses the ones that need your approval.
- **The ADE** is the web interface where you review conversations, pending calls, and traces. It binds to the host's loopback address by default.
- **The tailscale worker** uses Tailscale Serve to make the ADE available on your tailnet, the private network Tailscale creates between authorized devices. The ADE stays off the public internet.

Your tailnet policy controls who can reach the ADE. Your approval rules control which calls the agent can make without asking you.

We built this example around a throwaway GitHub repository with a failing test. The agent's job is to fix the test and open a pull request. From your phone, you'll decide whether to let it push the branch and check the result in the trace.

Before you publish the ADE, keep it bound to its default loopback address (127.0.0.1). Enable MagicDNS and HTTPS certificates for your tailnet. Restrict access to the host's HTTPS port to your account or the devices you've tagged for this purpose.

On Linux, `Access denied: serve config denied` means the account running `tailscale::share` lacks permission to change the Serve configuration. To make your current account the Tailscale operator, run `sudo tailscale set --operator=$USER` once. Check `tailscale::serve::list` before you publish. The command below serves `/` on HTTPS port 443. If that route is taken, choose a different path or another port, such as 8443.

| Step | Where you are | What runs on the host | What the phone shows |
| --- | --- | --- | --- |
| Start the task | At your desk | In the ADE, ask the agent to fix a failing test in a throwaway GitHub repository and open a pull request | Nothing yet |
| Publish the ADE | At your desk | After access is restricted, the tailscale worker publishes the ADE's loopback address with Serve mode. The Tailscale page in the ADE shows a private HTTPS link and QR code. | On a phone already signed in to the allowed tailnet, scan the QR code and open the link. If your browser offers the option, add the ADE to your home screen. Its web app manifest specifies `display: standalone`, so it can open in its own window. |
| Reach a held call | Away | The iii harness requests a push, and the approval gate holds the call for review. The gate only sees calls dispatched through the harness, not commands run on the host by other means. | The held call in this conversation, its arguments (branch, remote, and what will change; values under credential-named keys appear as `<redacted>`), and its approve, deny, and approve-always controls. |
| Approve | Away | Only the approved push can proceed. If opening the pull request requires a separate write, that call appears under its own rule. | The call's result and the agent's next step in the same conversation. |
| Read what ran | Away | Nothing new runs | Open the conversation's traces, choose the tested turn, and match the session and turn IDs to the call shown. The trace explorer needs the engine's OpenTelemetry export enabled. |

The `tailscale::share` call that publishes the ADE looks like this:

```bash
iii call tailscale::share mode=serve https_port=443 path=/
```

Publish the ADE yourself from its Tailscale page or your terminal. If you ask the agent to publish it, that call will itself need approval. The worker returns a private HTTPS link and a QR code. Scan the code with a phone already signed in to your tailnet.

When a call is held, the pending card in the conversation shows approve, deny, and approve-always controls. Choose approve for this test so only this push can run. Approve-always lets the same function run again without asking for the rest of the session. Reserve it for functions you've tested and trust. The ADE labels it "approve always (potentially destructive)".

Keep all `approval::*` and `configuration::*` functions off the agent's allow-list so it can't approve its own calls or expand its permissions. The gate always blocks `approval::*` calls. It blocks `configuration::*` writes automatically only when `never` or `always_ask` has at least 1 entry. If both lists are empty, the usual rules apply to configuration writes.

On your phone, open the conversation in the ADE to see the pending call and its arguments. To check for holds across conversations, run `approval::list-pending` from the CLI or the ADE's command input.

Use Tailscale Serve for local development. For production, we recommend [iii Cloud](https://iii.dev/cloud-beta), which is in private beta; you can sign up for early access.

[Install iii, publish the ADE to your own devices, and answer your next held call from your phone.](https://iii.dev/docs/install)

## What should wait for approval while you're away

| Kind of call | While you're away | Why |
| --- | --- | --- |
| Reading task-scoped, nonsensitive files or status with no external side effects | Let it run | Allow only the reads needed for the task. Logs and traces can expose secrets even when nothing changes. |
| Edits inside the task's own workspace | Let it run if you review the diff before it lands | Easy to check and redo later |
| Pushes, pull-request creation, and other external writes | Hold | The change leaves your machine and other people see it |
| Deploys, payments, and deletes | Hold or deny | Hard or impossible to undo |
| Changes to network access, credentials, or approval rules | Deny | An agent should never widen its own access |

Anthony Lusardi, our Principal Developer Advocate, uses a different rule for his own work: *"I let everything up until merging PRs run unattended. Merging a PR is the only thing I do manually."*

A hold pauses the call until you decide. If you deny it, you can tell the agent why using the `reason` argument to `approval::resolve`. The agent can then try another approach. If you never want an irreversible action to run, deny it outright. A hold has no expiration date.

The walkthrough used `!approval::*` and `!configuration::*` to deny access changes, plus 2 `allow` rules for specific low-risk reads. With no policy function configured, the gate held unmatched calls from the iii harness. In the test, the gate returned `allow` for the reads, `needs_approval` for `github::push`, and `deny` for `configuration::set` and `approval::resolve`.

To get alerts, set up an observer for `approval::on-pending-created`. It can forward the event to the email worker. The `slack` and `telegram-bot` workers can also post approval prompts in the conversation. Telegram offers Approve, Reject, and Approve always. The Slack bridge requires a public endpoint with `signing_secret` and `public_base_url` set. The gate delivers each event to matching observers at most once, so it won't retry a missed event. After any gap in connectivity, run `approval::list-pending` to check for calls that still need a decision.

For more on how approval rules interact with specific call types and what the gate protects against, see [What stops your coding agent from doing something it can't undo?](https://iii.dev/blog/what-stops-your-coding-agent-doing-something-it-cant-undo/)

## Keep the ADE private to your own devices

The ADE's default loopback address (127.0.0.1) is local only. For remote use, authentication and TLS need to sit in front of it. Binding the ADE to all interfaces (`http_host: 0.0.0.0`) exposes its unauthenticated engine proxy to anyone who can reach that address.

Tailscale Serve is private to permitted tailnet users and devices. Before publishing, narrow any broad grants in your ACL that allow access to the host's HTTPS port. A smaller allow rule doesn't cancel a broader one that already exists. Review device shares on the tailnet as well, since users a device is shared with can reach Serve routes under the permissions you've granted. Serve adds `Tailscale-User-Login` and `Tailscale-User-Name` headers to identify the user. Serve leaves them empty for tagged devices, and Funnel omits them entirely. The ADE doesn't use these headers and has no login of its own.

Tailscale Funnel makes a service reachable from the public internet without requiring tailnet membership. The tailscale worker requires both `allow_funnel: true` in its configuration and `confirm_public: true` on the request to publish a Funnel route. A tailnet admin must approve Funnel once. It listens only on ports 443, 8443, and 10000. Use Serve for the ADE. Reserve Funnel and the tunnel worker for webhooks or demos that handle their own authentication. Never expose the ADE's unauthenticated engine proxy to the public internet.

When you get an HTTPS certificate for a machine on your tailnet, its fully qualified DNS name appears in a public [Certificate Transparency](https://certificate.transparency.dev/) log. A tailnet name like `yak-bebop.ts.net` obscures who owns the network, but the machine name is still public. Tailscale advises against enabling HTTPS if any machine name contains sensitive information, so choose a nonsensitive hostname before issuance. The name appearing in a CT log doesn't make the ADE publicly reachable, since Serve routes still require tailnet membership.

## What stays on your machine

The iii harness runs on the host, where you keep the working copy. Your phone opens the ADE in a browser and connects to the host over WebSocket through the tailnet. A phone running a thin client can also [join the system as a worker](https://iii.dev/blog/the-harness-is-the-backend/), but in this walkthrough you only use the browser.

A hosted model receives the context the iii harness sends it. GitHub receives the push and pull request the agent opens. If you've configured a telemetry exporter, traces can go to an external collector. Running the harness locally doesn't keep all your data on the host.

If your phone drops off the tailnet, the iii harness can keep working. If the host goes to sleep, work stops until it wakes up. The ADE's service worker caches the application shell, so the installed app can still open while disconnected. Reconnect and check which calls are still pending before you act.

Tailscale encrypts traffic between your phone and the host. If they can't connect directly, Tailscale's DERP servers relay the traffic but can't decrypt it.

## What else to know about steering agents from your phone

A few questions come up once the basic setup is working.

### Do you need Tailscale to do this?

No. An SSH tunnel or VPN can carry the traffic, but you still need an authenticated HTTPS endpoint. Keep the ADE on loopback and restrict direct access to a reverse proxy that enforces authentication and TLS. The ADE's service worker and microphone access also need a secure browser connection.

### What happens to a held call if you never answer?

A held call doesn't time out. It stays pending until someone approves or denies it, the turn is canceled, or the session is deleted. Disconnecting your phone doesn't resolve the call.

### Can you talk to the agent instead of typing?

Yes, if you've configured the voice worker and your phone's browser supports microphone access. Tap Dictate in the chat. By default, the host transcribes the audio locally. If you choose a remote speech backend, it receives the audio. Unless you disable cleanup under `stt.cleanup`, llm-router sends the transcript to your configured chat model, which may be hosted.

### Is the iii ADE safe to expose on the public internet?

The ADE's engine proxy has no login layer of its own, so it should never be exposed publicly. Use Tailscale Serve to keep it private to your tailnet. Tailscale Funnel, which makes a service reachable from the public internet, is appropriate only for webhooks or demos that carry their own authentication layer.

*For help reading a trace, see [8 AI agent observability best practices](https://iii.dev/blog/ai-agent-observability-best-practices/). For how approval compares across tools, see [OpenCode vs Claude Code vs iii for human in the loop workflows](https://iii.dev/blog/opencode-vs-claude-code-vs-iii/).*
