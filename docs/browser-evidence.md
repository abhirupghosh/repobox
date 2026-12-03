# Browser evidence

Claude, Codex, and people can drive an existing Daytona sandbox through Repobox's
persistent Playwright browser. The same application surface supplies browser
interactions, PNG screenshots, and continuous H.264 MP4 recordings with a visible
cursor. `repobox browser skill` prints the bundled agent instructions.

## Before recording

Start the intended stack separately, then select its environment. Browser commands
do not create a sandbox or clone a database. The host needs `DAYTONA_API_KEY` for
that sandbox. Older snapshots can install the pinned capture tools explicitly:

```sh
repobox browser setup -e ENV --json
repobox browser open -e ENV --preset laptop --json
```

Open returns a `bs_UUID` in the final JSONL result. Replace the example IDs below
with the exact returned IDs; mutation commands never infer `latest`.

| Preset | Responsive viewport | Capture dimensions |
| --- | --- | --- |
| `phone` | 390 × 844 CSS pixels, 3× density | 1170 × 2532 pixels |
| `laptop` | 1440 × 900 CSS pixels, 2× density | 2880 × 1800 pixels |

Both presets use Chromium inside Daytona. They exercise responsive layouts, not
physical iPhones, Safari, or macOS. Capture shows the application viewport without
browser chrome. Screenshots do not stitch the entire scrolling document; scroll
through the page or its nested containers to demonstrate content below the fold.
Open a separate session for each layout.

```sh
repobox browser exec bs_UUID -- goto http://localhost:3517
repobox browser exec bs_UUID -- snapshot
repobox browser exec bs_UUID -- click 'role=button[name=Continue]'
```

Use the actual application URL inside your sandbox. Prefer the frontend's own
origin (port 3517 in the example above) over a gateway port: a gateway that drops the
local port from forwarded headers can make frameworks such as Next.js refuse local
form submissions. The snapshot supplies an ARIA
tree; supported selectors include roles, labels, text, placeholders, test IDs,
and CSS. Consult `repobox browser exec --help` for the complete action grammar.
The calling agent chooses the actions; Repobox does not start another AI agent.
Login persists across CLI calls within a browser session.

Authenticate before recording if credentials should not appear in evidence. Pipe
sensitive fill/type values through `--stdin`, rather than putting them in argv:

```sh
repobox browser exec bs_UUID --stdin -- fill 'label=Password' < /path/to/password.txt
```

## Capture a run

```sh
repobox evidence start --session bs_UUID --label 'Save contact on laptop' --json
repobox browser exec bs_UUID --recording ev_UUID -- click 'role=button[name=Save]'
repobox browser exec bs_UUID -- snapshot
repobox evidence screenshot ev_UUID --label 'Contact saved' --json
repobox evidence annotate ev_UUID --text 'Saved successfully' --duration-ms 3000
repobox evidence stop ev_UUID --json
repobox evidence view ev_UUID --exit-status --json
```

A successful start result means capture has produced its first frame. Use
`--recording ev_UUID` for actions that require evidence: the worker checks that
exact recorder before and after the action. If capture stops during an action,
the command reports an interruption and the action may already have occurred.
Observe the page before repeating it.

Recordings request 30 frames per second and run continuously, without automatic
zoom or accelerated idle sections. Actual smoothness depends on sandbox load.
The default duration limit is 180 seconds; `--max-seconds` accepts 1–600. Duration
and output-size limits seal a run; capture never resumes silently. A run supports
49 screenshots plus its video. Optional annotations appear in the recorded page;
screenshot labels are retained for the PR comment.

Stop finalizes the MP4, downloads artifacts, and verifies their SHA-256 hashes.
The browser remains open. The returned paths are local files suitable for visual
inspection. Successful recording is not a test assertion: inspect the UI and
media against the behavior you intended to verify.

## Publish one comment to a specific PR

The host needs GitHub CLI 2.99 or newer, signed in as a user with write, maintain,
or admin access to the target repository. GitHub.com and `*.ghe.com` cloud tenants
are supported; GitHub Enterprise Server attachments are not. GitHub credentials
stay on the host.

```sh
repobox evidence publish ev_UUID --pr https://github.com/OWNER/REPO/pull/NUMBER --dry-run --json
repobox evidence publish ev_UUID --pr https://github.com/OWNER/REPO/pull/NUMBER --body-file notes.md --json
```

Review the media and `notes.md` before publishing. The explicit PR URL selects the
target; it is never inferred from your current checkout. Each run creates one
comment with inline screenshots and a video player. Phone and laptop runs have
separate comments. The comment distinguishes recorded sandbox synchronization
commits from the PR head at publication; these facts do not establish that the
running application contains that PR commit.

GitHub limits images to 10 MB and videos to 10 MB on free plans or 100 MB on paid
plans. Use shorter runs when needed; Repobox does not silently lower resolution.
A dry run validates local files and existing publication intent without writes or
network calls.

## Retry and cleanup

- If an action response is lost, inspect the page before retrying. A timeout does
  not prove the click failed.
- Retry `evidence stop ev_UUID` after a download interruption. Verified local
  files are reused, and the recording is not resumed.
- If publication is partial, the result contains the existing comment URL and
  missing filenames, and the command exits unsuccessfully. Inspect that exact
  comment. Retrying reconciles it; it does not upload again or create a duplicate.
- Concurrent publication of the same run is locked; process exit releases that
  lock automatically, including after interruption.
- If publication outcome is uncertain, the durable intent prevents another POST.
  Restore connectivity and retry the same run and PR to find the existing comment.
  Do not delete the intent or post manually while the outcome remains unknown.
- A run already bound to one PR cannot be redirected to another PR. Record a new
  run for a separate target. Keep failed or incomplete runs for diagnosis; do not
  describe them as successful continuous evidence.
- A sandbox stop/start ends browser processes. Start a new browser session and
  recording after resuming the stack.

```sh
repobox browser close bs_UUID --json
```

Close refuses an unresolved recording. Stop and inspect that run first. Closing
the browser does not stop the Daytona sandbox; follow your stack cleanup plan.
Removing a GitHub comment is separate from local cleanup and is not a guarantee
that previously uploaded attachment bytes are deleted.
