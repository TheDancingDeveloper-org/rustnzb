# Contributing to rustnzb

Thanks for helping improve rustnzb. GitHub is the canonical project home for
issues, pull requests, releases, and source code.

## Before opening an issue

1. Search existing [issues](https://github.com/TheDancingDeveloper-org/rustnzb/issues).
2. Include the rustnzb version, operating system, installation method, and
   relevant non-secret logs.
3. Remove provider credentials, API keys, NZB URLs, and personal paths from
   reports.

Security-sensitive reports must follow [SECURITY.md](SECURITY.md), not the
public issue tracker.

<!-- BEGIN managed section: triage (synced from the standard templates; local edits are overwritten) -->
## How reports are triaged

New issues and pull requests, and new comments on them, are first read by an
automated assistant. It applies labels, works out whether a report is a bug or
a feature request, and may ask for missing details or review submitted code. A
maintainer reviews its work, and decides on every feature request and every
larger change.

- If you send code, the pull request stays yours: the assistant and the
  maintainers give feedback, and you drive it to completion. Behaviour changes
  need tests, including a GUI test where the change is visible in the UI.
- To reach a person, say so in the issue or pull request. It is then labelled
  `needs-maintainer` and passed to a maintainer.
- Security reports do not go through the assistant or the public tracker:
  follow [SECURITY.md](SECURITY.md).
- Conduct concerns: see [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
<!-- END managed section: triage -->

## Development setup

```bash
git clone https://github.com/TheDancingDeveloper-org/rustnzb.git
cd rustnzb
cargo build -p rustnzb
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

For the Angular frontend:

```bash
cd apps/rustnzb/frontend
npm ci --no-audit --no-fund
npm test -- --watch=false
npm run build -- --configuration=production
```

Compatibility and security regression tests are deterministic and must remain
network-independent. Use the focused harness gates while iterating:

```bash
cargo test -p nzb-web --tests --locked
cargo test -p rustnzb --tests --locked
cargo test -p nzb-postproc --tests --locked
```

Golden responses are reviewed as API contract changes: keep dynamic type
markers for timestamps, rates, paths, and generated identifiers, and update
the fixture README when the capture source changes. Do not add credentials,
provider URLs, private hostnames, or personal paths to fixtures or logs.

The containerized task interface in [`ci/run`](ci/run) provides local parity
with selected build tasks. See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) for
the supported commands.

## AI-assisted contributions

AI coding agents and other AI-assisted tools are welcome contributors to this
project. They are held to the same engineering and community standards as any
other contribution.

The person submitting or merging an AI-assisted change remains responsible for:

- reviewing and understanding the complete change;
- running the required tests and accurately reporting their results;
- ensuring the change does not include credentials, private infrastructure
  details, personal data, generated artifacts, or copied material without an
  appropriate license; and
- responding to review feedback and maintaining the contribution after merge.

Use of AI does not require a co-author trailer or a contributor-credit entry.
When it materially helps reviewers—for example, for a broad refactor or a
generated test matrix—briefly describe the tool's role in the pull-request
body. Do not present unverified AI output as tested or production-ready.

## Pull requests

- Branch from current `main` and keep each pull request focused.
- Add or update tests for behavior changes.
- For a user-visible change, add a changelog fragment under
  [`changes/`](changes/README.md). Do not edit `CHANGELOG.md`; the release
  pull request assembles the fragments.
- Run the relevant Rust and frontend checks above before requesting review.
- Describe user-visible behavior, compatibility implications, and test
  coverage in the pull request.
- Do not include credentials, generated build output, or `node_modules`.

## How changes land

Changes land through graft, batched.

- Workers `g land` on graft line `backlog-1` and stop. They don't push
  branches or open pull requests.
- Oversight cuts one batch PR from the line (`graft-mirror pr-batch`) and
  merges it with `land-pr --method rebase`, so each land keeps its own commit.
- When a backlog of work is under way, all of it goes into a single batch PR.
  Batch rules: workspace `.claude/rules/delivery-process.md` ("Landing").

- Graft line: `backlog-1`; mirror: `graft-dev-mirror-rustnzb`
- Required checks: `policy` (`.github/workflows/policy.yml`) and `rust`
  (`.github/workflows/ci.yml`)
- Merge queue: yes. The queue runs the full workspace, the frontend and
  `container-smoke`.
- External contributors' GitHub PRs are imported with `graft-mirror import-pr`
  (co-author credit) rather than merged directly.

By contributing, you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
