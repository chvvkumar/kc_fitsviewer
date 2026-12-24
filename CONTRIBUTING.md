# Contributing

## Pull requests

- Open pull requests against the `snd` branch. Pull requests into `dev` or `main` from any other source fail the checks.
- Workflow runs on pull requests from outside contributors start after the maintainer approves them. This applies to every pull request from a fork.
- Files under `.github/` are changed by the maintainer only. A pull request from anyone else that touches them fails the checks. Describe the needed change in an issue.
- Run `cargo test` and `cargo build --release` before opening the pull request. The checks run both, plus `cargo audit` and a dependency review.

## Versions and channels

- `snd` publishes alpha builds (`X.Y.Z-beta.N.alpha.M`), `dev` publishes pre-releases (`X.Y.Z-beta.N`), `main` publishes stable releases (`X.Y.Z`).
- Changes move one way: `snd` to `dev` to `main`, through pull requests merged with merge commits.
- `X.Y.Z` is the `version` in `Cargo.toml`. The counters `N` and `M` come from the existing tags. Every push to one of the three branches publishes a release tagged `v` plus the version.
- Pushes that change only `README.md`, `CONTRIBUTING.md`, `LICENSE*` or files under `docs/` do not publish a release.
- After a stable release, raise the version in `Cargo.toml` on `snd` before the next change. Builds for a version that is not above the latest stable release fail.
