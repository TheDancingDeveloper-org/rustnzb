# Changelog

All notable changes to rustnzb are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
uses [Semantic Versioning](https://semver.org/). Pre-releases
(`-beta.N`) are soak builds published to the `:beta` image tag; see
[docs/RELEASING.md](docs/RELEASING.md).

Entries are assembled by the release pull request from the fragments in
[`changes/`](changes/README.md). A change that landed without a fragment is
taken from its conventional-commit subject (`feat` → Added, `fix` → Fixed,
`perf` → Performance, `docs` → Documentation); test, CI and chore commits are
left out. Each entry links its pull request and commits.

## [Unreleased]

## [1.8.2] - 2026-12-26

### Security

- **nzb:** prevented crafted NZB file subjects containing path traversal (`..`) or absolute paths from writing outside a job's work directory, and added `safe_join` checks when registering, renaming, tracking, and inspecting downloaded files (reported by xbmc4lyfe) ([#381](https://github.com/TheDancingDeveloper-org/rustnzb/pull/381), [`f84e2cd`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/f84e2cd2972df962a3be1abdb64588d1cc955f50)).
- **postproc:** sanitized yEnc filenames during deobfuscation and rejected bidi and invisible control characters in archive output paths and externally extracted filenames ([#383](https://github.com/TheDancingDeveloper-org/rustnzb/pull/383), [`4b7b68b`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4b7b68b9d86415fea032a015c330bd5ca1ba5182)).
- **frontend:** redacted `apikey` query parameters from setup import error messages in the welcome wizard ([#382](https://github.com/TheDancingDeveloper-org/rustnzb/pull/382), [`fd7f677`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/fd7f677861a6c5ea1588d9fec088a9cf57451be8)).

### Fixed

- **api:** validated priorities on native API `/api/queue/add`, `/api/queue/add-url`, `/api/queue/bulk`, `/api/history`, `/api/config/*`, newsgroup listing, and SABnzbd import endpoints; accepted `cat`/`nzbname` query aliases, spooled multipart uploads to tempfiles, ignored unknown text fields in multipart uploads (returning `400` when no file is uploaded), stripped ZIP directory prefixes and percent-decoded URL filenames before inline password parsing, preserved `413`/`415` JSON rejection statuses, exposed persisted post-processing options in history, avoided leaking SABnzbd API keys in import errors, released browse permits before header pruning, and documented listing limit caps in OpenAPI ([#385](https://github.com/TheDancingDeveloper-org/rustnzb/pull/385), [`de60169`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/de60169791c6186cf7875cc82679ed7f9bb37b79), [`fc4d8c6`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/fc4d8c635587a532c124591b3a94f9838d29dd6e)).
- **sab:** fixed SABnzbd compatibility endpoints (`mode=retry_all`, `mode=switch`, `mode=warnings`, `mode=addurl`, `mode=queue` POST form sort, and `unpackopts`/`pp` reporting) to remove retried history rows cleanly off the async runtime, preserve unrelated queue order and exclude terminal jobs during ID switches, include `origin` on warnings, forward POST form `sort`/`dir`, scan extracted archive member passwords under name overrides, and report archive-deleting native level-2 jobs as SAB level 3 ([#385](https://github.com/TheDancingDeveloper-org/rustnzb/pull/385), [`de60169`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/de60169791c6186cf7875cc82679ed7f9bb37b79)).
- **core:** `header_list_threads` now selects orphan thread fallback metadata explicitly from the highest `article_num` row rather than relying on SQLite bare columns alongside `MAX(date)`, and `header_prune_group` now prunes by insertion order (`id DESC`) so switching browse servers does not discard newly fetched headers across incompatible article-number spaces ([#383](https://github.com/TheDancingDeveloper-org/rustnzb/pull/383), [`4b7b68b`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4b7b68b9d86415fea032a015c330bd5ca1ba5182)).
- **postproc:** repair-only (`pp=1`) post-processing now removes PAR2 files while retaining archives, unpack-only (`pp=2`) skips PAR2 verification and repair, RAR extraction fallback prefers plugin-capable `7z` over standalone `7zz` when `unrar` is unavailable (keeping `7zz` preferred for 7z/ZIP), and inline job-password parsing matches `http://` and `https://` URL schemes case-insensitively ([#383](https://github.com/TheDancingDeveloper-org/rustnzb/pull/383), [`4b7b68b`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4b7b68b9d86415fea032a015c330bd5ca1ba5182)).
- **queue:** fixed per-server statistics snapshots so concurrent job completions cannot be undercounted and dormant paused or queued jobs are no longer rebucketed into today's totals; preserved the queue row and skipped history log writes when `move_to_history`'s atomic transaction fails; improved graceful shutdown and startup checkpoint restore; updated `pp=0`/`pp=1` delivery, hook ordering, and empty-output failure handling; froze captured post-processing levels during runs; preserved `post_processing` and `delete_archives` on history retries; prevented scheduler preemption from reporting as manual pause; excluded invalid category output overrides from disk-guard paths; and serialized HTTP `413 Payload Too Large` errors as `payload_too_large` ([#384](https://github.com/TheDancingDeveloper-org/rustnzb/pull/384), [`0028e48`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/0028e48a91c1848013ecbb01238b7a202dd53e58)).
- **rss:** rejected blank or comma-containing feed names in RSS rule validation, returned `409 Conflict` when renaming an RSS feed onto an existing name, and keyed RSS schedule tracking by `(name, url)` ([#384](https://github.com/TheDancingDeveloper-org/rustnzb/pull/384), [`0028e48`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/0028e48a91c1848013ecbb01238b7a202dd53e58)).
- **frontend:** prevented out-of-order live log polls from resetting the view, kept History "Clear all" available when filters match zero rows and stabilized CSV export pagination, fixed Usenet Groups pagination and in-place "Mark read", enforced the 1–100 concurrent jobs limit in Settings, and surfaced error toasts for unhandled 401 errors ([#382](https://github.com/TheDancingDeveloper-org/rustnzb/pull/382), [`fd7f677`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/fd7f677861a6c5ea1588d9fec088a9cf57451be8)).

## [1.8.1] - 2026-12-24

### Fixed

- **web:** the Downloads page no longer fails to open from the menu after visiting another page (#377).

## [1.8.0] - 2026-12-23

Stable release of 1.8.0-beta.1, with no further changes.

## [1.8.0-beta.1] - 2026-12-23

### Added

- **postproc:** a content check fails a job when its video is mostly zero bytes or has no valid container header, so Sonarr and Radarr blocklist the fake or broken release and search again. It is on by default and set under `[postproc]` (#369).

### Fixed

- **postproc:** obfuscated posts whose NZB gives every file the same name are now downloaded as separate files, and PAR2 files without a `.par2` extension are recognised, so these jobs are verified, repaired and renamed instead of completing as one corrupt file (#368).

## [1.7.0-beta.8] - 2026-10-23

**Rollback warning:** beta.7 and earlier cannot read the hashed
`credentials.json` and would reopen first-boot setup. Restore the
pre-upgrade backup or set a new password immediately after downgrading. See
[docs/releases/v1.7.0-beta.8.md](docs/releases/v1.7.0-beta.8.md).

### Security

- **auth:** the web-login password is stored as an Argon2id hash, migrated
  from plaintext at startup and verified in constant time
- **auth:** wrong passwords are delayed per client; `X-Forwarded-For` is
  trusted only from `general.trusted_proxies`, which reverse-proxied
  installs must set

### Changed

- **nntp:** the downloader and WebDAV share one tiered connection budget per
  server; `dav.playback_reserve_pct` (default 25) keeps a WebDAV playback
  reserve

### Fixed

- **ci:** crate-export resolves inline-table workspace inheritance

## [1.7.0-beta.7] - 2026-10-22

### Fixed

- **queue:** failed jobs' partial files are deleted on final failure, and
  deleting history removes leftovers
- **admission:** re-grabs of failed or deleted jobs are admitted; only queued
  or completed duplicates are refused, with SABnzbd's refusal response
- **nntp:** a server idle close is logged as a normal disconnect

## [1.7.0-beta.6] - 2026-10-22

### Fixed

- **status:** `/api/status` reports open (`connected`) and transferring
  (`active`) connections, and the GUI pool updates on every refresh
- **ui:** History lists all rows by default; stat cards keep the 7-day window

## [1.7.0-beta.5] - 2026-10-21

### Added

- **ui:** *arr-removed History rows show a "Files removed by" badge, and
  Settings gains a "Keep History when an *arr removes a job" toggle

### Changed

- **sab:** An *arr "Remove Completed" deletes the files but keeps the History
  row, marked with the client, time and file removal. Set
  `general.keep_history_on_arr_delete = false` for the previous behaviour

### Fixed

- **db:** Adding an NZB no longer scans the whole History table; duplicate
  lookups use indexes (migration v22)
- **queue:** The connection pool panel refreshes on the queue poll while
  downloading
- **dispatch:** The connection count reports open sockets rather than worker
  slots, and idle sockets the server closed are dropped

## [1.7.0-beta.4] - 2026-10-21

### Added

- **par2:** Build and verify a per-job slice map while downloading, covering
  late indexes, restarts and obfuscated files
- **par2:** In-flight repair fold driven by the download engine, with a bounded
  disk-prefix fallback
- **par2:** Hold recovery volumes until damage is detected, then fetch only
  enough to cover it
- **par2:** Parity-aware hopeless detection
- **par2:** `trust_inflight_verify` switch, verified recovery packets and
  bounded retention
- **queue:** Wire the damage ledger into the download path and prune rows for
  removed jobs and expired holes
- **api:** Bulk delete and retry for history entries
- **ui:** History multi-select, bulk delete/retry, clear-by-status, and undo
  toasts for destructive actions
- **schedule:** Time-of-day pause, speed cap and server rotation
- **config:** Back up and restore every setting as one TOML file
- **ui:** Global keyboard shortcuts and a `?` help sheet
- **ui:** Drop `.nzb` files or paste a URL anywhere to add a job
- **ui:** Warn before leaving Settings with unsaved changes
- **ui:** PWA web manifest with icons and a theme colour
- **ui:** English i18n catalog and a locale switch
- **notify:** Complete post-processing script environment and background alerts
- **sab:** Accept the API key from an `X-Api-Key` header
- **api:** OpenAPI annotations for the native API
- **packaging:** Linux AppImages and an opt-in unsigned macOS dmg dry run
- **packaging:** Homebrew, Scoop and winget manifests
- **build:** Embed dependency data in release binaries with cargo-auditable
- **docs:** Configuration reference, SABnzbd migration guide and README
  screenshots

### Changed

- **queue:** Leave held PAR2 volumes out of queue size and record volumes
  fetched in history
- **ui:** Bundle Inter locally, follow the OS theme and announce async results
- **webdav:** Drop the PAR2 volume fields from DAV history entries
- **schedule:** Keep overlapping holds, windows and manual resumes independent,
  and make a speed cap of 0 mean unlimited
- **toolchain:** Rust 1.99
- **docs:** Move internal docs and `promtail.yml` under `docs/internal`

### Fixed

- **schedule:** Load pause state without writing it back on boot, restore window
  bookkeeping after a restart, and edge-trigger the pause
- **config:** Keep indexer keys out of a masked backup
- **api:** Only accept terminal statuses for a status-wide history delete
- **ui:** Surface fetch errors with a Retry action instead of empty states
- **ui:** Let a file dropped on a queue row reach the page-wide drop handler,
  and keep shortcuts working while a toast is open
- **db:** Migrate a fresh database in one transaction
- **desktop:** Refresh `Cargo.lock` to match the workspace crates

### Performance

- **history:** Read list columns from a side table, not past the NZB blob
- **ui:** Skip history polls while hidden or still loading
- **http:** Compress API and SPA responses, and leave detail-only fields out of
  history list rows (a 50-row history page drops from 67 KB to 5.2 KB on the
  wire)
- **history:** Aggregate the panel's statistics, categories and page count in
  SQLite over covering indexes (a cold all-time load drops from ~380 ms to
  ~20 ms; a 7-day failure-reason scan from ~32 ms to ~3 ms)
- **dispatch:** Run yEnc decode and file writes on the blocking pool so
  downloads no longer stall the async runtime

## [1.7.0-beta.1] - 2026-10-18

### Added

- **sab:** Run change_complete_action and pass SAB script arguments
- **sab:** List logged warnings and add addlocalfile
- Attest release binaries with provenance and per-artefact SBOMs
- Release supply chain, single version source, OCI labels
- **ui:** Live tab title, quick speed limit, first-run banner, 404 route, statistics retry
- **ui:** Add opt-in browser notifications for downloads and disk pauses
- **notifications:** Add webhook, Apprise and ntfy targets
- **queue:** Detect duplicate NZBs by name and content digest
- **daemon:** Add --check-config, /api/ready, JSON logs and a shutdown timeout
- **config:** Reject unknown keys, validate values, write config 0600
- **ui:** Add DESIGN.md tokens, focus ring and phone breakpoints

### Fixed

- **sab:** Gate addlocalfile and widen change_complete_action triggers
- **ui:** Keep the header speed menu inside the viewport at phone width
- **ui:** Stop header menus clipping and the upload warning flashing
- **desktop:** Sync the desktop lock file with nzb-core
- **desktop:** Add regex to the desktop lock file for nzb-core
- **dispatch:** Bound undeclared yEnc files on the serial worker path
- **ui:** Show a retryable error when the queue or history fetch fails
- **settings:** Block Save until settings load, and show load errors
- **logging:** Write --log-file to a daily-rotating file
- **docker:** Make the compose stack and quickstart work for any host
- Resolve the operator config path once at startup
- Keep override values out of config.toml on every save
- Config writes are atomic, private and never persist overrides
- Mask secrets in config reads
- **a11y:** Name the history filters and the select-all checkbox
- **ui:** Show Offline and placeholder values instead of fake zeros
- **settings:** Replace inline font sizes with role classes
- **ui:** Use the accent-fill token under white text

### Documentation

- Add polish and QoL review (2026-10-17)
- Drop the live hostname and local paths from the UI audit docs
- **ui:** After screenshots and applied fix batch for the 2026-10-16 audit
- Handoff for UI fixes per DESIGN.md
- Add DESIGN.md design guide and point AGENTS.md at it
- Focused Settings typography review in UI audit
- Web UI audit 2026-10-16 with screenshots

## [1.6.0-beta.3] - 2026-10-13

### Fixed

- Recycle workers when server priority or connection parameters change

## [1.6.0-beta.2] - 2026-10-13

### Added

- Per-stage spans and metrics, scoped debug toggle, observability doc
- Live debug-logging toggle in settings

### Fixed

- **queue:** Progress save never writes a stale job status
- **dispatch:** Bound an undeclared file by the first yEnc size=, not the running min
- **dispatch:** Keep the first yEnc size= as the bound when the NZB declares none
- **dispatch:** Log a per-file yEnc size= range instead of warning per segment
- **dispatch:** Stop warning that yEnc size= disagrees with the NZB size
- Lowering concurrent jobs takes effect on active downloads

### Performance

- **queue:** Never hold the job list and DB locks together on progress saves
- **sabnzbd:** Filter SAB history over summary rows, load full rows per page
- **history:** Page, filter and aggregate native /api/history in SQL

## [1.6.0-beta.1] - 2026-10-12

### Added

- Paginate history server-side with filters and stats

### Fixed

- **web:** Point the About source link at the public GitHub repo
- **crates:** Clear lints the standalone CI's stable clippy rejects
- **crates:** Bump nzb-news/nzb-postproc past crates.io, align sibling floors
- **sync:** Standalone-buildable crate export, reviewed overwrite list, nzb-decode leftovers
- **desktop:** Pin nzb-dispatch 0.2.9 in the tauri lockfile
- **frontend:** Stop inlining critical CSS under the page CSP
- **groups:** Return 404 when a group id is unknown
- **web:** Drain progress listeners on shutdown instead of aborting them
- Write history and stats rows in one transaction
- **web:** Send browser security headers and restrict CORS to same-origin
- Make database migrations atomic with transaction wrapping
- **groups:** Pick the observation server by enabled and priority
- **rss:** Validate feed filter regex at save time and auto-download matching items
- **groups:** Page and aggregate group/header queries in SQL off the async threads
- Per-server header watermarks and dedicated browse connections
- **logs:** Reset Logs cursor when the server restarts
- **dav:** Accept the web UI session token on /dav; never refresh on DAV 401s
- **frontend:** Normalise WebDAV hrefs on the Media page
- **frontend:** Sequence queue polls so stale responses can't resurrect rows
- **frontend:** Stop concurrent tabs from logging each other out on refresh
- **frontend:** Shared size/speed formatter to EB; real speed limit on card
- **frontend:** Groups view filter, paging and fetch-poll teardown
- Count each job's server stats once; live progress as today
- Stop retry/restart double-counting downloaded bytes
- **startup:** Refuse second instance on the same data_dir
- **queue:** Flush article checkpoint for active downloads on graceful shutdown
- **api:** Keep multipart read failures as client errors on queue add
- **api:** Return 400 url_rejected for fetch-guard rejections
- **sab:** Keep the archives for pp=2 (repair+unpack without delete)
- **sab:** Implement mode=retry_all
- **core:** Strip bidi controls and zero-width spaces from job and file names
- **import:** Fall back to [[section]] header for SABnzbd INI names
- **sab:** Accept a target nzo_id as mode=switch value2
- **postproc:** Prefer 7zz over 7z when picking the 7-Zip binary
- **api:** Read category/priority/name from /api/queue/add form fields
- **sab:** Report the job's post-processing level as queue unpackopts
- **postproc:** Pass archive passwords to unrar/7z on stdin, not argv
- **config:** Honour general.log_level from config.toml
- **api:** Mask job archive passwords in the native queue response
- **sab:** Parse inline job passwords from job and file names
- **api:** Reject unknown and out-of-range fields on PUT /config/general
- **queue:** Report disk-space holds and lift them when space frees
- **api:** Validate imported categories on SABnzbd import apply
- **api:** 400/409 instead of 500 for bad input on add, browse and RSS download
- **api:** 404/409 for unknown and duplicate config entries; validate categories on save
- **server:** Layer the DAV extension in build_router so tests match prod
- **web:** Treat an RSS rule with no feeds as applying to all feeds
- **web:** Enforce a 60 s floor on RSS feed poll intervals
- **web:** Wake the RSS monitor on config changes and poll feeds per interval
- **web:** Make history retry idempotent per history entry
- **frontend:** Surface server error messages on failed mutations
- **web:** Count unknown ids as failed in bulk queue actions
- **web:** Honour sort field and direction in queue sort
- **postproc:** Deliver archives for download-only and repair-only jobs
- **web:** Close the three security blockers from the batch 2 review
- **queue:** Reclaim retained incomplete work dirs
- **queue:** Give same-named jobs unique complete folders
- **dispatch:** Apply speed-limit changes to parked bandwidth waiters
- **dispatch:** Keep pipelined article errors off the circuit breaker
- **sab:** Answer mode=warnings instead of "Unknown mode"
- **sab:** Give mode=server_stats SABnzbd's response shape
- **sab:** Accept .nzb.gz, .nzb.bz2 and .zip on addfile/addurl
- **watch:** Claim watched NZBs before enqueueing and wait for writes to settle
- **api:** Return 404/400 instead of 500 for unknown ids and invalid input
- **sab:** Honour the pp post-processing override on addfile/addurl
- **nntp:** Mark connection Error on STAT pipeline I/O failures
- **watch:** Import .zip and .nzb.bz2 archives from the watch folder
- **web:** Serialise config read-modify-write to stop lost updates
- **sab:** Honour nzbname and stop naming addurl jobs after the URL
- Close the remaining security blockers from the #158 review
- **config:** Default optional server fields and accept partial server updates
- **api:** Keep the stored server password when an update omits it
- **nzb-core:** Sanitize job names into portable directory names
- **postproc:** Normalise permissions of files extracted by unrar/7z
- **auth:** Revoke the whole session, including access tokens, on logout
- **web:** Allow LAN indexers through the fetch guard and validate RSS feed URLs on save
- **nzb-postproc:** Extract non-RAR archives left behind by direct unpack
- **nzb-postproc:** Only clean up old-style RAR volumes that belong to a set
- **nzb-postproc:** Accept only r..z for old-style RAR volume letters
- **dispatch:** Ignore a zero NZB size and cap per-article outage retries
- **dispatch:** Bound yEnc writes by the NZB size and stop counting outages as tries
- **desktop:** Bump nzb-decode to 0.1.5 in the src-tauri lockfile
- **dispatch:** Do not wait on unavailable optional servers
- **nzb-dispatch:** Drop in-flight serial fetch for an aborted job
- **nzb-dispatch:** Validate yEnc =ypart offset before writing
- **dispatch:** Fail over on article errors instead of retrying forever
- **dispatch:** Do not re-queue articles that already failed on resubmit
- **nzb-decode:** Track declared segment numbers instead of assuming 1..=N
- **web:** Respect max_active_downloads when resuming paused jobs
- **dispatch:** Honour speed limits below one article per second
- **sab:** Clamp timed pauses so a huge duration cannot panic
- **sab:** Never delete a history directory another job still uses
- **sab:** Report real disk space, uptime and servers
- **sab:** Implement mode=config speedlimit and set_pause setters
- **sab:** Fall back to the default category for unknown add categories
- **sab:** Report live speedlimit and pause_int in mode=queue
- **sab:** Support history delete by status and unbounded lookups
- **sab:** Answer mode=version and mode=auth without an API key
- **sab:** Report the default category as "*" in queue and history
- **sab:** Stop queue status flapping to Idle mid-download
- **sab:** Add jobs paused for SABnzbd priority -2
- **sab:** Resolve nzo_ids strictly and fix mode=switch
- **nntp:** Make Downloader use the server's connection pool
- **nntp:** Mark broken connections Error in pipeline and STAT paths
- **nntp:** Keep pool semaphore permits in step with checked-out connections
- **nntp:** Bound socket writes by the read-side timeout
- **nntp:** Parse status lines on bytes so multibyte UTF-8 cannot panic

### Documentation

- **config:** Document max_active_downloads = 0 as unlimited

## [1.5.0-beta.3] - 2026-09-29

### Fixed

- **web:** Confirm session before rendering and recover concurrent 401s

## [1.5.0-beta.2] - 2026-09-28

### Added

- **nzb-postproc:** Publish typed terminal failure codes
- **nzb-web:** Idempotent queue admission via Idempotency-Key
- **nzb-nntp:** Bounded NNTP observation API (ported from fork)

### Fixed

- **nzb-postproc:** Process every PAR2 recovery set, not just the first
- Bound worker shutdown to one deadline

## [1.5.0] - 2026-09-10

Tagged on the same commit as 1.5.0-beta.1, with no further changes.

## [1.5.0-beta.1] - 2026-09-10

### Added

- **nzb-decode:** In-flight PAR2 slice verifier core
- **nzb-core:** Per-article damage ledger
- Complete compatibility and hardening backlog

### Fixed

- **history:** Treat history_retention=0 as keep-all (#136)

## Earlier releases

Releases before 1.5.0 (1.0.0 to 1.4.7) are described on the
[GitHub Releases page](https://github.com/TheDancingDeveloper-org/rustnzb/releases).

[Unreleased]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.2...HEAD
[1.8.2]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.1...v1.8.2
[1.8.1]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.0...v1.8.1
[1.8.0]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.0-beta.1...v1.8.0
[1.8.0-beta.1]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.7.1...v1.8.0-beta.1
[1.7.0-beta.4]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.7.0-beta.1...v1.7.0-beta.4
[1.7.0-beta.1]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.6.0-beta.3...v1.7.0-beta.1
[1.6.0-beta.3]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.6.0-beta.2...v1.6.0-beta.3
[1.6.0-beta.2]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.6.0-beta.1...v1.6.0-beta.2
[1.6.0-beta.1]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.5.0-beta.3...v1.6.0-beta.1
[1.5.0-beta.3]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.5.0-beta.2...v1.5.0-beta.3
[1.5.0-beta.2]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.5.0...v1.5.0-beta.2
[1.5.0]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.5.0-beta.1...v1.5.0
[1.5.0-beta.1]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.4.7...v1.5.0-beta.1
