---
name: repobox-browser
description: Drive an existing Repobox Daytona sandbox browser, record responsive app walkthroughs and sharp screenshots, and attach evidence to an explicitly selected GitHub PR. Use for browser verification and PR evidence from Claude or Codex sessions.
---

# Repobox browser evidence

You drive the browser; Repobox owns its persistent Playwright session and recorder.
Run `repobox browser exec --help` for current actions and selectors. No extra agent
or generated Playwright script is needed.

## Select the sandbox and layout

Work from the workspace whose Daytona stack you intend to test. Inspect
`repobox stack status -e ENV --json` first. Browser open uses that existing stack;
it does not provision a new one. Start the stack separately if necessary. If browser tools are absent in an older
snapshot, run `repobox browser setup -e ENV --json` once; it installs pinned tools
inside that sandbox.

```sh
repobox browser open -e ENV --preset laptop --json
```

Read the exact `bs_UUID` from the final JSONL `result`. Phone is 390 × 844 CSS
pixels at 3× density; laptop is 1440 × 900 at 2×. These are responsive Chromium
layouts, not physical iOS or macOS tests. Open a separate session/run for each
layout. The browser begins on about:blank. Navigate to the application inside
the sandbox, `http://localhost:3517` for the Neura frontend. Its gateway on 8080
strips the port when forwarding local Server Actions requests, so use the direct
frontend origin for local browser forms.

```sh
repobox browser exec bs_UUID -- goto http://localhost:3517
repobox browser exec bs_UUID -- snapshot
repobox browser exec bs_UUID -- click 'role=button[name=Continue]'
```

Observe the ARIA snapshot and choose native Playwright selectors: CSS,
`role=button[name=Save]`, `label=Email`, `placeholder=Search`, `testid=submit`,
or `text=Continue`. Snapshot has no invented element-number references.

Authenticate before recording when credentials should not appear in evidence.
Pipe secret values through `browser exec bs_UUID --stdin -- fill 'label=Password'`;
never put them in arguments, screenshots, captions, or PR text. Use the project's
normal sign-in flow; a browser session preserves its login between CLI commands.

## Record and verify the actual actions

```sh
repobox evidence start --session bs_UUID --label 'Save contact on laptop' --json
repobox browser exec bs_UUID --recording ev_UUID -- click 'role=button[name=Save]'
repobox browser exec bs_UUID -- snapshot
repobox evidence screenshot ev_UUID --label 'Contact saved' --json
repobox evidence stop ev_UUID --json
```

Use the exact `ev_UUID` returned by start. Start succeeds only after the first
video frame is captured. Use `--recording ev_UUID` on actions that must appear in
the video: an inactive or different run refuses the action before clicking.
Actions, cursor movement, navigation, and screenshots
use the same browser surface. Video records the viewport; scroll the page or its
nested container to demonstrate content below it. A screenshot captures the
visible application viewport, not an entire scrolling document.

The default limit is 180 seconds, configurable with `--max-seconds` (1–600).
Reaching it seals the run; it never silently starts another segment. Check
`repobox browser status bs_UUID --json` before continuing if the limit may have
expired. Optional captions use
`repobox evidence annotate ev_UUID --text 'Save the contact' --duration-ms 3000`.

Assert the requested behavior from the UI after acting. Merely recording a click
does not prove success. Stop seals the MP4, checks the media, downloads artifacts,
and verifies their hashes; the browser stays open. Inspect the returned absolute
paths and manifest with `repobox evidence view ev_UUID --exit-status --json`.

## Publish to the specified PR

Review the downloaded media for readable content, intended behavior, and secrets.
Use the explicit PR supplied by the user or already authorized in the task:

```sh
repobox evidence publish ev_UUID --pr https://github.com/OWNER/REPO/pull/NUMBER --json
repobox browser close bs_UUID --json
```

Publishing requires this host's GitHub CLI 2.99+ login. It uploads real attachments
and creates one comment per run. `--body-file notes.md` adds the verification
criteria and observed result. The sandbox's recorded synced commits and the PR's
head at publication are separate facts; do not claim they match unless verified.

A repeated publish to the same PR reconciles the run's comment. A partial upload
returns the existing comment URL and a failure; inspect that comment rather than
creating another run to hide the failure. Publishing one run to a different PR
is refused. Phone and laptop runs each get their own comment.

## Recover without repeating application mutations

- `latest` is accepted only for browser status and evidence view. Mutations use
  exact IDs, so concurrent agents cannot accidentally act on each other's session.
- After an action timeout or interrupted response, observe the page before
  repeating it: the click may already have succeeded.
- Repeat `evidence stop ev_UUID` after a failed download. Verified local files are
  reused; it never resumes the video or clicks again.
- If the browser or encoder died, the run is incomplete. Retain it for diagnosis;
  do not describe it as continuous successful evidence.
- A sandbox stop/start invalidates browser processes. Open a new session and run.
  Closing a browser does not stop the sandbox; follow the task's stack cleanup plan.
