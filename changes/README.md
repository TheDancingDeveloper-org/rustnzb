# Changelog fragments

Pull requests don't edit `CHANGELOG.md`. Each one adds a fragment here, and the
release pull request assembles the fragments into `CHANGELOG.md` and deletes
them (never this README).

- **File name:** `changes/<key>.md`, where `<key>` is the GitHub issue or pull
  request it closes, e.g. `gh-368.md`. One file per change; a follow-up adds
  `gh-368-2.md` rather than editing another change's fragment.
- **Format:** one or more bullets, each a single user-facing sentence in the
  past tense, led by a bold category: `Added`, `Changed`, `Fixed`, `Removed`,
  `Security` or `Deprecated`.

  ```md
  - **Fixed** obfuscated posts whose files share one name are no longer merged into a single file.
  ```

- No front matter, headings, version numbers or dates. Fragments are release
  notes, so describe the effect for users, not the implementation.
- Docs-only, formatting-only and CI-only changes need no fragment unless a user
  would notice.
