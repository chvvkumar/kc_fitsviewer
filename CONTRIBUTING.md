# Contributing

## Pull requests

- Open pull requests against the `snd` branch. A pull request into `dev` or `main` from any other source is closed automatically.
- Workflow runs on pull requests from outside contributors start after the maintainer approves them. This applies to every pull request from a fork.
- Files under `.github/` are changed by the maintainer only. A pull request from anyone else that touches them fails the `Guard: workflow files` check. Describe the needed change in an issue.
- Dependabot updates of action versions change workflow files, so they fail that check on purpose. The maintainer reviews and merges them by hand.
- Run `cargo test` and `cargo build --release` before opening the pull request. The checks run both, plus `cargo audit` and a dependency review.

## Versions and channels

- `snd` publishes alpha builds (`X.Y.Z-beta.N.alpha.M`), `dev` publishes pre-releases (`X.Y.Z-beta.N`), `main` publishes stable releases (`X.Y.Z`).
- Changes move one way: `snd` to `dev` to `main`, through pull requests merged with merge commits.
- `X.Y.Z` is the `version` in `Cargo.toml`. The counters `N` and `M` come from the existing tags. Every push to one of the three branches publishes a release tagged `v` plus the version.
- A push does not publish a release when everything changed since the last release of that branch is `README.md`, `CONTRIBUTING.md`, `LICENSE*` or files under `docs/`.
- After a stable release, raise the version in `Cargo.toml` on `snd` before the next change. Builds for a version that is not above the latest stable release fail.
- A `v*` tag cannot be moved or deleted. A tag pushed by hand without a release blocks that version: create the release by hand or raise the version.
- A commit that already has a release of its channel is not released again when its run is repeated.
