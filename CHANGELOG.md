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

## [1.8.4] - 2027-01-01

Stable release of [1.8.4-beta.1].

## [1.8.4-beta.1] - 2027-01-01

### Security

- PAR2 sets that name files outside the download folder are refused. ([#503](https://github.com/TheDancingDeveloper-org/rustnzb/pull/503), [`0abc8da`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/0abc8da982198d30fe2508327eb47fd52e951019))

### Fixed

- Downloads no longer stall for two minutes when a news server refuses one extra connection; connections that are already open keep downloading. ([#501](https://github.com/TheDancingDeveloper-org/rustnzb/pull/501), [`a25b42e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/a25b42e4cf0dc813a3d064d769418b9df6669dd6))
- Reconnecting to a news server no longer sends one DNS lookup per connection: lookups are shared and cached, the last known addresses stay in use while a lookup fails, and an address that does not answer is given up after five seconds. ([#487](https://github.com/TheDancingDeveloper-org/rustnzb/pull/487), [#503](https://github.com/TheDancingDeveloper-org/rustnzb/pull/503), [`e931452`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e931452db0229fbd560f32ed9805de5d5cd63720), [`f4e31a5`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/f4e31a51e6ee8f07213950901d4fb15bc2f50bc5))
- PAR2 posts without a readable index file are now verified and repaired from their recovery volumes, even when some volumes are damaged or the job also contains another PAR2 set. ([#490](https://github.com/TheDancingDeveloper-org/rustnzb/pull/490), [#503](https://github.com/TheDancingDeveloper-org/rustnzb/pull/503), [`5e9797a`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/5e9797a6c6cc2b26537348f554ab6f501e59dfbf), [`0abc8da`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/0abc8da982198d30fe2508327eb47fd52e951019))
- A missing NFO or checksum file no longer fails a download whose content is complete. ([#489](https://github.com/TheDancingDeveloper-org/rustnzb/pull/489), [#503](https://github.com/TheDancingDeveloper-org/rustnzb/pull/503), [`d0f1fc7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/d0f1fc73492d902c071b3b153d894c42b7fe872d), [`a1f1d21`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/a1f1d215eadfb10ac72dbf16f9d9123bb93d223a))
- Obfuscated files that are damaged at the start now get their PAR2 names, so the download can be repaired instead of counting each of them as missing. (reported by @brookesy2 in [#460](https://github.com/TheDancingDeveloper-org/rustnzb/issues/460), [#502](https://github.com/TheDancingDeveloper-org/rustnzb/pull/502), [`619165b`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/619165b3d0cbf5de221ba2f519dc976740693ee8), [`9bd9707`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/9bd97077381eab4af1869f94335412f1fcbe6e61))
- The live update interval dropdown now matches the app theme and has a screen-reader label. ([#499](https://github.com/TheDancingDeveloper-org/rustnzb/issues/499), [#500](https://github.com/TheDancingDeveloper-org/rustnzb/pull/500), [`aa7f343`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/aa7f34353e8acba702d4b684632a8cfc9e3f37d2))

## [1.8.3] - 2027-01-01

Stable release of [1.8.3-beta.1].

## [1.8.3-beta.1] - 2027-01-01

### Added

- A `:nightly` container image, built from `main` once a day when there are changes. ([#485](https://github.com/TheDancingDeveloper-org/rustnzb/pull/485), [`4c8f1bb`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4c8f1bb207f3658d783638c2efaceb42fb04c380))
- A rolling "Nightly" pre-release and README guidance on which image tag to use. ([#491](https://github.com/TheDancingDeveloper-org/rustnzb/pull/491), [`00cb4ef`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/00cb4efc49431db804a3d15cddc7c4642f571ac2), [`031c29a`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/031c29a3f198f562633c147505880af02a47a113))

### Changed

- The watch folder keeps a file in its own directory under `processing/` while importing it, and a restart logs a warning for each file an interrupted import left there. (reported by @xbmc4lyfe in [#450](https://github.com/TheDancingDeveloper-org/rustnzb/issues/450), [#459](https://github.com/TheDancingDeveloper-org/rustnzb/pull/459), [`3b0f796`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3b0f796c2201a166a7dcc26e24a33b408844a454), [`3ad4a49`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3ad4a495a04851630856c69fe70d046252d86b87))

### Security

- Unpacked files no longer become readable by other users on systems where the umask cannot be read from `/proc`, such as macOS; the real umask is now detected, and files stay private to their owner if it cannot be. (reported by @xbmc4lyfe in [#452](https://github.com/TheDancingDeveloper-org/rustnzb/issues/452), [#454](https://github.com/TheDancingDeveloper-org/rustnzb/pull/454), [`33e6cf7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/33e6cf7ae14d906c04ee3c48c07b4a41a7a2eacc))
- Updated dependencies to address reported vulnerabilities. ([#391](https://github.com/TheDancingDeveloper-org/rustnzb/pull/391), [`a319724`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/a319724a0fc2699bba3199836742e4726c6b7c56))
- Avoided preallocating upload buffers from a client-supplied content length. ([#396](https://github.com/TheDancingDeveloper-org/rustnzb/pull/396), [`13daa1b`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/13daa1bcc01c464d7781695b636fdae771d51a6b))

### Fixed

- A finished download whose history entry could not be written stays in the queue and is recorded once the database works again, instead of disappearing. ([#394](https://github.com/TheDancingDeveloper-org/rustnzb/pull/394), [`8c42933`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/8c42933025b5853e1db7403a479c10aaa808931c))
- A download that gives up its slot to a job moved above it is now shown as queued instead of paused, and starts again by itself when a slot is free, including after a restart. Jobs that an earlier version already saved as paused cannot be told apart from jobs you paused yourself, so resume those by hand once. (reported by @xbmc4lyfe in [#399](https://github.com/TheDancingDeveloper-org/rustnzb/issues/399), [#479](https://github.com/TheDancingDeveloper-org/rustnzb/pull/479), [`ad491a7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ad491a771bbf2ff56c2c6328b15a02be6fc86c37), [`ca6f2a4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ca6f2a48b3a906194e5aafb2fdfd6b84e23edeb0), [`dc441cc`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/dc441cc2fa99eb252a259606508ff17452429075))
- Resuming a job that is already downloading no longer marks it as queued, which let another job start and exceed the limit on concurrent downloads. (reported by @xbmc4lyfe in [#432](https://github.com/TheDancingDeveloper-org/rustnzb/issues/432), [#479](https://github.com/TheDancingDeveloper-org/rustnzb/pull/479), [`ad491a7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ad491a771bbf2ff56c2c6328b15a02be6fc86c37), [`ca6f2a4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ca6f2a48b3a906194e5aafb2fdfd6b84e23edeb0), [`dc441cc`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/dc441cc2fa99eb252a259606508ff17452429075))
- Resuming a job that is in post-processing or finished no longer starts its download again. ([#479](https://github.com/TheDancingDeveloper-org/rustnzb/pull/479), [`ad491a7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ad491a771bbf2ff56c2c6328b15a02be6fc86c37), [`ca6f2a4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ca6f2a48b3a906194e5aafb2fdfd6b84e23edeb0), [`dc441cc`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/dc441cc2fa99eb252a259606508ff17452429075))
- Moving a job in the queue, from the web UI, the API or a SABnzbd client, no longer puts it in the wrong place while a finished job is still being cleared. (reported by @xbmc4lyfe in [#398](https://github.com/TheDancingDeveloper-org/rustnzb/issues/398), [#479](https://github.com/TheDancingDeveloper-org/rustnzb/pull/479), [`ad491a7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ad491a771bbf2ff56c2c6328b15a02be6fc86c37), [`ca6f2a4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/ca6f2a48b3a906194e5aafb2fdfd6b84e23edeb0), [`dc441cc`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/dc441cc2fa99eb252a259606508ff17452429075))
- SABnzbd API resume requests that name an unknown job now report failure instead of success. (reported by @xbmc4lyfe in [#400](https://github.com/TheDancingDeveloper-org/rustnzb/issues/400), [#475](https://github.com/TheDancingDeveloper-org/rustnzb/pull/475), [`7311eb3`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/7311eb3486fdaf85f48d3fcbc4910920dfea5cbe))
- Changing a paused job's priority through the SABnzbd API now resumes it, as SABnzbd does. (reported by @xbmc4lyfe in [#401](https://github.com/TheDancingDeveloper-org/rustnzb/issues/401), [#475](https://github.com/TheDancingDeveloper-org/rustnzb/pull/475), [`7311eb3`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/7311eb3486fdaf85f48d3fcbc4910920dfea5cbe))
- SABnzbd-compatible API calls sent as a POST now read every parameter from the form or multipart body, so actions such as a timed pause, a speed limit, `set_config`, queue priority, rename and history delete no longer ignore their values. (reported by @xbmc4lyfe in [#404](https://github.com/TheDancingDeveloper-org/rustnzb/issues/404), [#466](https://github.com/TheDancingDeveloper-org/rustnzb/pull/466), [`2da10aa`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/2da10aac6a6424fe4e0851a7260ff0da664d7c8b))
- `mode=auth` in the SABnzbd-compatible API now checks the `key` parameter, so a wrong key is reported as `badkey`, and it no longer answers `None` when no API key is configured. (reported by @xbmc4lyfe in [#402](https://github.com/TheDancingDeveloper-org/rustnzb/issues/402), [#466](https://github.com/TheDancingDeveloper-org/rustnzb/pull/466), [`2da10aa`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/2da10aac6a6424fe4e0851a7260ff0da664d7c8b))
- The SABnzbd-compatible API now reports the time left in a timed pause as minutes and seconds (`10:00`) instead of raw seconds. (reported by @xbmc4lyfe in [#403](https://github.com/TheDancingDeveloper-org/rustnzb/issues/403), [#467](https://github.com/TheDancingDeveloper-org/rustnzb/pull/467), [`e2965e4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e2965e44429dce0171d05eeb5b20e8f5600a8168))
- Setting a SABnzbd-compatible speed limit above 100% now returns an error instead of removing the current limit. (reported by @xbmc4lyfe in [#405](https://github.com/TheDancingDeveloper-org/rustnzb/issues/405), [#467](https://github.com/TheDancingDeveloper-org/rustnzb/pull/467), [`e2965e4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e2965e44429dce0171d05eeb5b20e8f5600a8168))
- `mode=server_stats` now returns `articles_tried` and `articles_success` as objects, as SABnzbd does, so clients can read the response; both are empty because no per-day counts are kept. (reported by @xbmc4lyfe in [#412](https://github.com/TheDancingDeveloper-org/rustnzb/issues/412), [#467](https://github.com/TheDancingDeveloper-org/rustnzb/pull/467), [`e2965e4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e2965e44429dce0171d05eeb5b20e8f5600a8168))
- `mode=warnings` now answers an unknown action name with a "not implemented" error. (reported by @xbmc4lyfe in [#413](https://github.com/TheDancingDeveloper-org/rustnzb/issues/413), [#467](https://github.com/TheDancingDeveloper-org/rustnzb/pull/467), [`e2965e4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e2965e44429dce0171d05eeb5b20e8f5600a8168))
- Server entries in `mode=fullstatus` now include all of SABnzbd's fields, and report `serverssl` and `serveroptional` as 0 or 1. (reported by @xbmc4lyfe in [#406](https://github.com/TheDancingDeveloper-org/rustnzb/issues/406), [#467](https://github.com/TheDancingDeveloper-org/rustnzb/pull/467), [`e2965e4`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e2965e44429dce0171d05eeb5b20e8f5600a8168))
- SABnzbd `fullstatus` now reports a failing news server as inactive, with a short `servererror` that never includes server response text. (reported by @xbmc4lyfe in [#406](https://github.com/TheDancingDeveloper-org/rustnzb/issues/406), [#474](https://github.com/TheDancingDeveloper-org/rustnzb/pull/474), [`7068d7e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/7068d7e39ba0c355a4dbf1a74c7ccc9a6bd217d4), [`894e1e1`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/894e1e152cd13390389d30f02e259d6b72b5bba9))
- Free and total disk space are now reported correctly on Windows, so downloads no longer pause there as "low disk space" when the disk has room. (reported by @xbmc4lyfe in [#407](https://github.com/TheDancingDeveloper-org/rustnzb/issues/407), [#465](https://github.com/TheDancingDeveloper-org/rustnzb/pull/465), [`e6fdc47`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e6fdc472279ec125a29fee469d5b86098cf2ee51))
- A failure to read free disk space is now logged as such and no longer pauses or fails downloads as if the disk were full. (reported by @xbmc4lyfe in [#407](https://github.com/TheDancingDeveloper-org/rustnzb/issues/407), [#465](https://github.com/TheDancingDeveloper-org/rustnzb/pull/465), [`e6fdc47`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e6fdc472279ec125a29fee469d5b86098cf2ee51))
- Adding an NZB by URL now takes the file name from the URL's path only, so a slash in the query string, a fragment or a trailing slash no longer gives the wrong job name or file type. (reported by @xbmc4lyfe in [#411](https://github.com/TheDancingDeveloper-org/rustnzb/issues/411), [#481](https://github.com/TheDancingDeveloper-org/rustnzb/pull/481), [`376da8c`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/376da8cd37173d88efc0b7460b5f6879be82c524), [`96f0880`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/96f08806fd328082d5b34f7e1eb2c5fca2d3e4c5))
- `mode=addurl` now reads `Content-Disposition` file names with quoted semicolons, escaped quotes and ISO-8859-1 characters correctly, and falls back to the plain name or the URL when the encoded name is invalid. (reported by @xbmc4lyfe in [#408](https://github.com/TheDancingDeveloper-org/rustnzb/issues/408), [#481](https://github.com/TheDancingDeveloper-org/rustnzb/pull/481), [`376da8c`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/376da8cd37173d88efc0b7460b5f6879be82c524), [`96f0880`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/96f08806fd328082d5b34f7e1eb2c5fca2d3e4c5))
- `mode=addurl` now unpacks a compressed NZB when only the `Content-Disposition` file name shows that it is one, and no longer leaves `.nzb.gz`, `.nzb.bz2` or `.zip` in the job name. ([#481](https://github.com/TheDancingDeveloper-org/rustnzb/pull/481), [`376da8c`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/376da8cd37173d88efc0b7460b5f6879be82c524), [`96f0880`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/96f08806fd328082d5b34f7e1eb2c5fca2d3e4c5))
- Unpacking a large compressed NZB from an upload, a URL or the watch folder no longer holds up other requests and downloads. (reported by @xbmc4lyfe in [#409](https://github.com/TheDancingDeveloper-org/rustnzb/issues/409), [#481](https://github.com/TheDancingDeveloper-org/rustnzb/pull/481), [`376da8c`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/376da8cd37173d88efc0b7460b5f6879be82c524), [`96f0880`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/96f08806fd328082d5b34f7e1eb2c5fca2d3e4c5))
- `mode=addurl` no longer unpacks a zip with several NZBs twice. (reported by @xbmc4lyfe in [#410](https://github.com/TheDancingDeveloper-org/rustnzb/issues/410), [#481](https://github.com/TheDancingDeveloper-org/rustnzb/pull/481), [`376da8c`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/376da8cd37173d88efc0b7460b5f6879be82c524), [`96f0880`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/96f08806fd328082d5b34f7e1eb2c5fca2d3e4c5))
- A release with several RAR sets no longer loses one of them when rustnzb restarts or the archive password changes during direct unpack; archives are deleted only after every set has been unpacked. ([#473](https://github.com/TheDancingDeveloper-org/rustnzb/pull/473), [`c37dd4e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/c37dd4e43f096f5801625c38944b7b345a8fe375))
- Renaming a job or changing its category during direct unpack now delivers the files to the new folder instead of failing with "No usable output". ([#473](https://github.com/TheDancingDeveloper-org/rustnzb/pull/473), [`c37dd4e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/c37dd4e43f096f5801625c38944b7b345a8fe375))
- Removing a job now ends its direct unpack and removes its empty output folder, so the next job of the same name no longer gets a `.1` folder. (reported by @xbmc4lyfe in [#434](https://github.com/TheDancingDeveloper-org/rustnzb/issues/434), [#473](https://github.com/TheDancingDeveloper-org/rustnzb/pull/473), [`c37dd4e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/c37dd4e43f096f5801625c38944b7b345a8fe375))
- A crash just after direct unpack starts no longer splits a job over two output folders. (reported by @xbmc4lyfe in [#435](https://github.com/TheDancingDeveloper-org/rustnzb/issues/435), [#473](https://github.com/TheDancingDeveloper-org/rustnzb/pull/473), [`c37dd4e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/c37dd4e43f096f5801625c38944b7b345a8fe375))
- Changing a job's category, from the web UI or through SABnzbd's `change_cat`, now applies the new category's post-processing and archive deletion to a job added with its own `pp` value, and the change survives a restart. (reported by @xbmc4lyfe in [#414](https://github.com/TheDancingDeveloper-org/rustnzb/issues/414), [#473](https://github.com/TheDancingDeveloper-org/rustnzb/pull/473), [`c37dd4e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/c37dd4e43f096f5801625c38944b7b345a8fe375))
- The watch folder no longer overwrites an NZB left by an interrupted import, or one already in `processed/` or `failed/`, when a new NZB with the same name arrives. (reported by @xbmc4lyfe in [#450](https://github.com/TheDancingDeveloper-org/rustnzb/issues/450), [#459](https://github.com/TheDancingDeveloper-org/rustnzb/pull/459), [`3b0f796`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3b0f796c2201a166a7dcc26e24a33b408844a454), [`3ad4a49`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3ad4a495a04851630856c69fe70d046252d86b87))
- The watch folder imports NZBs with file names of 245 bytes or longer. (reported by @xbmc4lyfe in [#419](https://github.com/TheDancingDeveloper-org/rustnzb/issues/419), [#459](https://github.com/TheDancingDeveloper-org/rustnzb/pull/459), [`3b0f796`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3b0f796c2201a166a7dcc26e24a33b408844a454), [`3ad4a49`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3ad4a495a04851630856c69fe70d046252d86b87))
- The watch folder imports NZBs whose file names are not valid UTF-8 instead of silently ignoring them. (reported by @xbmc4lyfe in [#415](https://github.com/TheDancingDeveloper-org/rustnzb/issues/415), [#459](https://github.com/TheDancingDeveloper-org/rustnzb/pull/459), [`3b0f796`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3b0f796c2201a166a7dcc26e24a33b408844a454), [`3ad4a49`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3ad4a495a04851630856c69fe70d046252d86b87))
- Jobs from NZBs inside a zip in the watch folder no longer keep `.NZB` in their name when the extension is not lower case. (reported by @xbmc4lyfe in [#416](https://github.com/TheDancingDeveloper-org/rustnzb/issues/416), [#459](https://github.com/TheDancingDeveloper-org/rustnzb/pull/459), [`3b0f796`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3b0f796c2201a166a7dcc26e24a33b408844a454), [`3ad4a49`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3ad4a495a04851630856c69fe70d046252d86b87))
- The watch folder no longer moves an NZB to `failed/`, or queues only part of it, when the program writing it pauses; a file that is not a complete NZB is moved to `failed/` only after it has stayed unchanged for one minute. (reported by @xbmc4lyfe in [#417](https://github.com/TheDancingDeveloper-org/rustnzb/issues/417), [#472](https://github.com/TheDancingDeveloper-org/rustnzb/pull/472), [`022f063`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/022f063c3df888a394f70c42c1c8123f0d13efe2))
- A zip in the watch folder with one broken NZB no longer queues some of its NZBs while the zip is moved to `failed/`. ([#472](https://github.com/TheDancingDeveloper-org/rustnzb/pull/472), [`022f063`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/022f063c3df888a394f70c42c1c8123f0d13efe2))
- One file still being written to the watch folder no longer holds up the import of the finished files next to it. (reported by @xbmc4lyfe in [#418](https://github.com/TheDancingDeveloper-org/rustnzb/issues/418), [#472](https://github.com/TheDancingDeveloper-org/rustnzb/pull/472), [`022f063`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/022f063c3df888a394f70c42c1c8123f0d13efe2))
- The watch folder no longer misses files that arrive while rustnzb starts, or when many files arrive at once. (reported by @xbmc4lyfe in [#420](https://github.com/TheDancingDeveloper-org/rustnzb/issues/420), [#472](https://github.com/TheDancingDeveloper-org/rustnzb/pull/472), [`022f063`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/022f063c3df888a394f70c42c1c8123f0d13efe2))
- The watch folder keeps importing, by listing the folder every 30 seconds, when the system limit on watched folders is reached. ([#472](https://github.com/TheDancingDeveloper-org/rustnzb/pull/472), [`022f063`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/022f063c3df888a394f70c42c1c8123f0d13efe2))
- The `nzb-nntp` library downloader no longer penalises a healthy server when all of its connections are busy; it waits for a free one, for up to five minutes per article. (reported by @xbmc4lyfe in [#421](https://github.com/TheDancingDeveloper-org/rustnzb/issues/421), [#461](https://github.com/TheDancingDeveloper-org/rustnzb/pull/461), [`413cde7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/413cde74ba0b7dfe20ca53a08892bb5cdec3c924))
- The `nzb-nntp` library downloader now retries once on a new connection when the server has dropped an idle one, instead of penalising the server. (reported by @xbmc4lyfe in [#422](https://github.com/TheDancingDeveloper-org/rustnzb/issues/422), [#461](https://github.com/TheDancingDeveloper-org/rustnzb/pull/461), [`413cde7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/413cde74ba0b7dfe20ca53a08892bb5cdec3c924))
- A low speed limit no longer makes a healthy download fail as "no progress", or has its connections restarted as stalled, while it waits for the limit. (reported by @xbmc4lyfe in [#423](https://github.com/TheDancingDeveloper-org/rustnzb/issues/423), [#478](https://github.com/TheDancingDeveloper-org/rustnzb/pull/478), [`3a51031`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/3a5103135cb509da6c85a9bfb85989b0232b67c3))
- A job without PAR2 files is no longer reported as complete when some of its articles failed before a restart; failures and successes from before the restart now count when the job finishes. (reported by @xbmc4lyfe in [#424](https://github.com/TheDancingDeveloper-org/rustnzb/issues/424), [#482](https://github.com/TheDancingDeveloper-org/rustnzb/pull/482), [`eac7c24`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/eac7c2478b78bc32fea03ede5dbfb77d484cfaea), [`7608557`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/76085573fe46d222e04d783b4cc78977a6221ed8), [`4801222`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4801222fadfb382bea9acba7d91eeb41ed72da52), [`813dc54`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/813dc54dbd0d94c05c52ecabf4f09ce81b04a6d2), [`1e81499`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/1e8149929f2850418a13d64f5da211a0c6ef9860))
- An article that failed before a restart and is fetched again afterwards is no longer counted as failed twice, or as failed at all once it arrives. (reported by @xbmc4lyfe in [#424](https://github.com/TheDancingDeveloper-org/rustnzb/issues/424), [#482](https://github.com/TheDancingDeveloper-org/rustnzb/pull/482), [`eac7c24`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/eac7c2478b78bc32fea03ede5dbfb77d484cfaea), [`7608557`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/76085573fe46d222e04d783b4cc78977a6221ed8), [`4801222`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4801222fadfb382bea9acba7d91eeb41ed72da52), [`813dc54`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/813dc54dbd0d94c05c52ecabf4f09ce81b04a6d2), [`1e81499`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/1e8149929f2850418a13d64f5da211a0c6ef9860))
- Post-processing that resumes after a restart no longer fails an intact download because only PAR2 articles were missing. (reported by @xbmc4lyfe in [#424](https://github.com/TheDancingDeveloper-org/rustnzb/issues/424), [#482](https://github.com/TheDancingDeveloper-org/rustnzb/pull/482), [`eac7c24`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/eac7c2478b78bc32fea03ede5dbfb77d484cfaea), [`7608557`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/76085573fe46d222e04d783b4cc78977a6221ed8), [`4801222`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4801222fadfb382bea9acba7d91eeb41ed72da52), [`813dc54`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/813dc54dbd0d94c05c52ecabf4f09ce81b04a6d2), [`1e81499`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/1e8149929f2850418a13d64f5da211a0c6ef9860))
- An article whose yEnc header names the wrong position no longer overwrites another part of the file; it is fetched from another server instead, and a job where this happened is always checked against its PAR2 files. (reported by @xbmc4lyfe in [#425](https://github.com/TheDancingDeveloper-org/rustnzb/issues/425), [#468](https://github.com/TheDancingDeveloper-org/rustnzb/pull/468), [`6a2bde2`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/6a2bde2a543e307b3dd35c2ce4d654606d7542ac))
- A download resumed after a restart now remembers where each finished article was written, so later articles can't overwrite them; jobs resumed from an older version are verified with PAR2 when they finish. (reported by @xbmc4lyfe in [#425](https://github.com/TheDancingDeveloper-org/rustnzb/issues/425), [#468](https://github.com/TheDancingDeveloper-org/rustnzb/pull/468), [`6a2bde2`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/6a2bde2a543e307b3dd35c2ce4d654606d7542ac))
- A cancelled download no longer reports failed articles for downloads that were still in progress when it was cancelled. (reported by @xbmc4lyfe in [#426](https://github.com/TheDancingDeveloper-org/rustnzb/issues/426), [#469](https://github.com/TheDancingDeveloper-org/rustnzb/pull/469), [`eef0b36`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/eef0b36a0581a4a10f869b33d79a04cb8619776e))
- Aborting a download no longer hangs until a server recovers when every server is unavailable. ([#469](https://github.com/TheDancingDeveloper-org/rustnzb/pull/469), [`eef0b36`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/eef0b36a0581a4a10f869b33d79a04cb8619776e))
- A paused download no longer records article failures when an optional server goes down; those articles are checked again after you resume it. (reported by @xbmc4lyfe in [#427](https://github.com/TheDancingDeveloper-org/rustnzb/issues/427), [#458](https://github.com/TheDancingDeveloper-org/rustnzb/pull/458), [`f15a3c6`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/f15a3c6db9f3adef6e3ad56bd45fe5df91e626d1))
- Downloads no longer slow down when many queued articles are given up at once during an optional server outage. (reported by @xbmc4lyfe in [#428](https://github.com/TheDancingDeveloper-org/rustnzb/issues/428), [#458](https://github.com/TheDancingDeveloper-org/rustnzb/pull/458), [`f15a3c6`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/f15a3c6db9f3adef6e3ad56bd45fe5df91e626d1))
- A server that rejects the `STAT` command as unsupported no longer has its still-working connection treated as broken and closed. (reported by @xbmc4lyfe in [#430](https://github.com/TheDancingDeveloper-org/rustnzb/issues/430), [#470](https://github.com/TheDancingDeveloper-org/rustnzb/pull/470), [`4d2bef7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/4d2bef7a92c8dd9e5e84c3677cb70180c9eb6bda))
- Cleanup after extraction no longer rereads the folder for every old-style `.rNN` volume, which was slow for large sets, especially on network storage. (reported by @xbmc4lyfe in [#431](https://github.com/TheDancingDeveloper-org/rustnzb/issues/431), [#462](https://github.com/TheDancingDeveloper-org/rustnzb/pull/462), [`358c224`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/358c2246b88f2d3fb43644f4a224ddd7d702a188))
- A normal pause sent at the same moment as a timed pause, or as one expired, is no longer undone by the timed pause resuming the queue. (reported by @xbmc4lyfe in [#433](https://github.com/TheDancingDeveloper-org/rustnzb/issues/433), [#476](https://github.com/TheDancingDeveloper-org/rustnzb/pull/476), [`722e33b`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/722e33bc4af734bfc00b90da0ea3380884b91a16))
- A very long job name could be shortened to a reserved Windows device name such as `CON`. (reported by @xbmc4lyfe in [#436](https://github.com/TheDancingDeveloper-org/rustnzb/issues/436), [#463](https://github.com/TheDancingDeveloper-org/rustnzb/pull/463), [`1fb3c68`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/1fb3c689cdd856c40e0130910da602d482e6c84b))
- Spaces around a server password or proxy URL no longer make the connection test fail, or replace the stored password or proxy credentials when the server is saved. (reported by @xbmc4lyfe in [#437](https://github.com/TheDancingDeveloper-org/rustnzb/issues/437), [#453](https://github.com/TheDancingDeveloper-org/rustnzb/pull/453), [`aadb47d`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/aadb47de58ba7bea415df0e886f699ca167f9346))
- RAR, 7z and encrypted ZIP archives that unpacked correctly are no longer reported as failed when the output drive refuses permission changes, as some CIFS, FUSE and NAS mounts do; the files are kept and one warning is logged. (reported by @xbmc4lyfe in [#438](https://github.com/TheDancingDeveloper-org/rustnzb/issues/438), [#454](https://github.com/TheDancingDeveloper-org/rustnzb/pull/454), [`33e6cf7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/33e6cf7ae14d906c04ee3c48c07b4a41a7a2eacc))
- Unpacking an archive with many files onto slow storage no longer holds up other work while the output folder is listed and permissions are set. (reported by @xbmc4lyfe in [#439](https://github.com/TheDancingDeveloper-org/rustnzb/issues/439), [#454](https://github.com/TheDancingDeveloper-org/rustnzb/pull/454), [`33e6cf7`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/33e6cf7ae14d906c04ee3c48c07b4a41a7a2eacc))
- Saving settings on a slow or hung drive no longer stops the rest of the API from responding, and a save that is interrupted by the client disconnecting still takes effect completely. (reported by @xbmc4lyfe in [#440](https://github.com/TheDancingDeveloper-org/rustnzb/issues/440), [#483](https://github.com/TheDancingDeveloper-org/rustnzb/pull/483), [`809cd78`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/809cd788102d57b1ef920525f37fd93921408345), [`473c0e8`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/473c0e83733632c96979b1dfe3f4322cd6e658ea), [`933a9a3`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/933a9a33be03978fe1ed10501ff293ef66dbc05a), [`85fc764`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/85fc764b2d1dae08b196e1e7ad4d0c0968ce7f4c))
- Two server changes made at the same time, or a server change during a schedule switch, no longer leave downloads using the older server list. (reported by @xbmc4lyfe in [#441](https://github.com/TheDancingDeveloper-org/rustnzb/issues/441), [#483](https://github.com/TheDancingDeveloper-org/rustnzb/pull/483), [`809cd78`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/809cd788102d57b1ef920525f37fd93921408345), [`473c0e8`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/473c0e83733632c96979b1dfe3f4322cd6e658ea), [`933a9a3`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/933a9a33be03978fe1ed10501ff293ef66dbc05a), [`85fc764`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/85fc764b2d1dae08b196e1e7ad4d0c0968ce7f4c))
- A speed limit, category, disk guard or debug logging change that could not be saved is no longer applied until the next restart. ([#483](https://github.com/TheDancingDeveloper-org/rustnzb/pull/483), [`809cd78`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/809cd788102d57b1ef920525f37fd93921408345), [`473c0e8`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/473c0e83733632c96979b1dfe3f4322cd6e658ea), [`933a9a3`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/933a9a33be03978fe1ed10501ff293ef66dbc05a), [`85fc764`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/85fc764b2d1dae08b196e1e7ad4d0c0968ce7f4c))
- Reading an article now tries your other enabled servers when the first one does not have it or cannot be reached, and reports a server failure rather than "not found" when a server could not be asked. (reported by @xbmc4lyfe in [#442](https://github.com/TheDancingDeveloper-org/rustnzb/issues/442), [#464](https://github.com/TheDancingDeveloper-org/rustnzb/pull/464), [`5fc472e`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/5fc472e33f56521772deb608884a8779fb952104))
- Retrying a history entry whose stored NZB is damaged now returns a server error instead of blaming the request, and no longer aborts a bulk retry of the other entries. (reported by @xbmc4lyfe in [#443](https://github.com/TheDancingDeveloper-org/rustnzb/issues/443), [#477](https://github.com/TheDancingDeveloper-org/rustnzb/pull/477), [`9949b0a`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/9949b0ac93a5a89cf03c49f8cf5f56cdb49813a6))
- Updating an RSS rule that has just been deleted now returns 404 instead of reporting success. (reported by @xbmc4lyfe in [#444](https://github.com/TheDancingDeveloper-org/rustnzb/issues/444), [#477](https://github.com/TheDancingDeveloper-org/rustnzb/pull/477), [`9949b0a`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/9949b0ac93a5a89cf03c49f8cf5f56cdb49813a6))
- History CSV export no longer skips entries when another entry is deleted while the export is running. (reported by @xbmc4lyfe in [#445](https://github.com/TheDancingDeveloper-org/rustnzb/issues/445), [#471](https://github.com/TheDancingDeveloper-org/rustnzb/pull/471), [`6ad59bf`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/6ad59bfa33777bdb525c357b2070c5ff0216d3d5))
- Clearing history through the SABnzbd-compatible API with `del_files=1` no longer deletes finished downloads: as in SABnzbd 5.0.4, only failed jobs lose their files, whether entries are removed in bulk or by ID. (reported by @xbmc4lyfe in [#447](https://github.com/TheDancingDeveloper-org/rustnzb/issues/447), [#457](https://github.com/TheDancingDeveloper-org/rustnzb/pull/457), [`e6245cf`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e6245cf545bfe6dc029989cb2c69ad4a8dfa69a1))
- Clearing all, failed or completed history through the SABnzbd-compatible API with a `search` term now removes only the entries whose job name matches it, instead of every entry. (reported by @xbmc4lyfe in [#446](https://github.com/TheDancingDeveloper-org/rustnzb/issues/446), [#457](https://github.com/TheDancingDeveloper-org/rustnzb/pull/457), [`e6245cf`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e6245cf545bfe6dc029989cb2c69ad4a8dfa69a1))
- Deleting, clearing or expiring history no longer removes the files of a completed download that could not be moved to the complete folder; they stay in the incomplete folder, also after a restart, until you remove them. (reported by @xbmc4lyfe in [#448](https://github.com/TheDancingDeveloper-org/rustnzb/issues/448), [#456](https://github.com/TheDancingDeveloper-org/rustnzb/pull/456), [`9af9bde`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/9af9bdeea505d425baed17aefa309cd751006f6a), [`38c1715`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/38c171516d77597e7bd8ba1fe53ef94c3fd091dc))
- Deleting a history entry or a queued retry while another retry of that entry starts no longer removes the files the new retry uses. (reported by @xbmc4lyfe in [#449](https://github.com/TheDancingDeveloper-org/rustnzb/issues/449), [#456](https://github.com/TheDancingDeveloper-org/rustnzb/pull/456), [`9af9bde`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/9af9bdeea505d425baed17aefa309cd751006f6a), [`38c1715`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/38c171516d77597e7bd8ba1fe53ef94c3fd091dc))
- Logging out during a token refresh now reliably invalidates the session. (reported by @xbmc4lyfe in [#451](https://github.com/TheDancingDeveloper-org/rustnzb/issues/451), [#455](https://github.com/TheDancingDeveloper-org/rustnzb/pull/455), [`8cc5620`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/8cc5620f626d79590227ff089556302d58087403))
- Post-processing now verifies and repairs downloads when the in-flight PAR2 slice map reports damaged or unverified data, even if every article arrived. ([#493](https://github.com/TheDancingDeveloper-org/rustnzb/pull/493), [`2b2a285`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/2b2a28520cb16a0a489fc0d7c7068cfed7895bb4))
- Worker reconciliation now restores reaped connection indexes without duplicating live worker identities in logs and diagnostics. ([#486](https://github.com/TheDancingDeveloper-org/rustnzb/pull/486), [`f1fa440`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/f1fa440e011a07bce925e6d62ad5a07032beb3bb), [`0e1be49`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/0e1be49daec1164c6ce6ad99299fb4b08d407bd3))
- Gave NNTP connections up to 60 seconds to recover from repeated transport errors and counted only the oldest unanswered request in a stalled pipeline. (reported by @xbmc4lyfe in [#429](https://github.com/TheDancingDeveloper-org/rustnzb/issues/429), [#480](https://github.com/TheDancingDeveloper-org/rustnzb/pull/480), [#492](https://github.com/TheDancingDeveloper-org/rustnzb/pull/492), [`b18c976`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/b18c9761bbe3bba1ab4fd1a615fb69ba7cb8e9c3), [`e299ffe`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/e299ffe7bc7d2ef0c59738a1549ecf70b17ea42e), [`0ab13aa`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/0ab13aaad56d316b328f85c937515252de8dee0e))

### Documentation

- Replace dead Discord invite with new server invite. ([#393](https://github.com/TheDancingDeveloper-org/rustnzb/pull/393), [`382b49f`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/382b49f4c28b3acaaf56c3bea0a7f17085ea9fa2))
- The release dry run has no nightly schedule. ([#387](https://github.com/TheDancingDeveloper-org/rustnzb/pull/387), [`306d594`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/306d59476cf64b0d78b5c317a8934ae93136d0a4))
- Release notes link their pull requests and commits. ([#388](https://github.com/TheDancingDeveloper-org/rustnzb/pull/388), [`343c6c6`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/343c6c6dec93002e8d31dbc52bfd808fb0f66dc6))
- Point contributors at changelog fragments. ([#389](https://github.com/TheDancingDeveloper-org/rustnzb/pull/389), [`9fc3c74`](https://github.com/TheDancingDeveloper-org/rustnzb/commit/9fc3c74fd7a4fd04923b2091255ab8d982a027f6))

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

[Unreleased]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.4...HEAD
[1.8.4]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.3...v1.8.4
[1.8.4-beta.1]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.3...v1.8.4-beta.1
[1.8.3]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.2...v1.8.3
[1.8.3-beta.1]: https://github.com/TheDancingDeveloper-org/rustnzb/compare/v1.8.2...v1.8.3-beta.1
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
