# Contributing to Flight Academy

Thanks for your interest. This document describes how contributions land in the codebase.

## Code of Conduct

This project has a [Code of Conduct](CODE_OF_CONDUCT.md). By participating you agree to uphold it. Report unacceptable behaviour to `conduct@flight-academy.app`, or via [GitHub Private Security Advisories](https://github.com/flight-academy-uk/flight-academy/security/advisories/new) if you prefer a private channel.

## Developer Certificate of Origin (DCO)

Every commit must be signed off. This asserts you have the right to contribute it under the project's [AGPL-3.0](LICENSE) licence. Sign-off is done with the `-s` flag:

```bash
git commit -s -m "feat(auth): add passkey registration"
```

This appends a trailer to the commit message:

```text
Signed-off-by: Your Name <your.email@example.com>
```

The full DCO text is at <https://developercertificate.org>. By signing off you affirm that statement for the contribution. Pull requests with any unsigned commit will be rejected by the DCO check.

**Bot exemption:** automated dependency-update bots (Dependabot) are not required to sign off — they cannot add the trailer, and a dependency bump is a mechanical metadata change rather than a copyrightable contribution. Their commits are still GPG-signed by GitHub, so the cryptographic signing requirement below still applies to them.

**One-time git setup:**

```bash
git config --global user.name  "Your Name"
git config --global user.email "your.email@example.com"
```

## Signed commits (cryptographic, separate from DCO)

Commits to `main` must also be **GPG- or SSH-signed**. Sign-off (`-s`) is the DCO; signing (`-S`) is cryptographic proof of authorship. They are different things and both are required.

SSH signing is usually lowest-friction. Once configured:

```bash
git config --global commit.gpgsign true
git config --global gpg.format ssh
git config --global user.signingkey ~/.ssh/your_signing_key.pub
```

Verify with `git log --show-signature`. GitHub's full setup guide: <https://docs.github.com/en/authentication/managing-commit-signature-verification>

## Conventional commits

PR titles must follow [Conventional Commits 1.0](https://www.conventionalcommits.org/en/v1.0.0/). The squash merge takes its commit message from the PR title, so the PR title is what lands in `main`'s history.

Format:

```text
<type>(<scope>): <short summary>
```

**Types:** `feat`, `fix`, `chore`, `docs`, `refactor`, `test`, `ci`, `build`, `perf`, `security`, `style`, `revert`.

**Scopes** (suggested, not exhaustive): `auth`, `api`, `db`, `aviation`, `safety`, `bookings`, `web`, `mobile`, `deploy`, `docs`.

Examples:

- `feat(auth): add passkey registration endpoint`
- `fix(bookings): resolve conflict detection across DST boundary`
- `security(deps): bump tokio to 1.42 (CVE-2024-XXXXX)`

Breaking changes: append `!` after type/scope and include `BREAKING CHANGE:` in the body.

## Pull request process

1. **Fork** (external contributors) or **branch** from `main` (maintainers).
2. **Branch naming** is a soft convention: `feat/<short>`, `fix/<short>`, `chore/<short>`. Squash-merge means branch names don't appear in `main`'s history, so this is for your benefit, not enforced.
3. **Commit early, often.** Branch commits are squashed at merge — they don't need to be polished. The PR title is what becomes the squash commit message.
4. **Open a draft PR** as soon as you have something to discuss; mark "Ready for review" when complete.
5. **PR checklist** (in template):
   - [ ] DCO sign-off on every commit
   - [ ] Commits are signed
   - [ ] Tests added or updated
   - [ ] Rust: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny check` pass, or run `scripts/check-all.sh` to invoke them in one pass alongside `cargo audit`, `gitleaks`, `typos`, `shellcheck`, `actionlint`, `cargo doc` with warnings denied, the ADR status check, and the internal-labels check (comments and docs describe the code and decisions, not internal plan names, work-item codes or private notes)
   - [ ] Web: `cargo build` triggers Tailwind compile via `apps/api/build.rs`; CI enforces the < 20KB gzipped CSS budget per [ADR-020](docs/architecture/ADR-020-mash-frontend-architecture.md) §N step 4. Self-host single-binary variant builds with `cargo build --release -p flight-academy-api --features embedded-static`
   - [ ] Mobile: `flutter analyze`, `flutter test` pass (when touched, once `apps/mobile` lands)
   - [ ] User-facing changes documented (CHANGELOG `[Unreleased]`)
   - [ ] No telemetry / phone-home introduced
6. **Review**: minimum 1 maintainer approval. CODEOWNERS paths may require specific reviewers.
7. **Merge**: squash-only. A maintainer merges once approved, CI green, conversations resolved.

## What we're looking for

- **Bug fixes** — always welcome
- **Tests** — always welcome, especially around auth, multi-tenancy, and safety reporting
- **Documentation** — always welcome
- **Features** — discuss first in a GitHub Discussion or Issue before opening a PR. Saves both sides time if the design doesn't fit.
- **Architectural changes** — propose as an ADR ([docs/architecture/](docs/architecture/)). Architectural changes without an ADR will not be merged.

## What we're not looking for

- **Whitespace-only churn** or formatter reflows without functional change
- **Comments restating what code obviously does**
- **Features that add phone-home telemetry of any kind** — see the no-telemetry principle in [ADR-001](docs/architecture/ADR-001-platform.md)
- **Dependencies under licences incompatible with AGPLv3** — `cargo-deny` enforces this in CI

## Development setup

Current prerequisites (toolchain pinning via `rust-toolchain.toml` will follow once the toolchain decision settles; a `Justfile` will land alongside an end-to-end dev orchestration command):

- Rust 1.85+ (`cargo`, `rustc`, `rustfmt`, `clippy`); the workspace uses edition 2024
- Bun 1.3+ — `apps/api/build.rs` invokes Bun + `@tailwindcss/cli` to compile the MASH web surface's stylesheet per [ADR-020](docs/architecture/ADR-020-mash-frontend-architecture.md) §O. Required at build time; not in production runtime.
- Docker (testcontainers for integration tests; Postgres 18 image). PostgreSQL 18 is the minimum supported server: the application uses 18-only SQL and refuses to start on an older one
- `gitleaks`, `typos`, `shellcheck`, `actionlint`, `cargo-audit`, `cargo-deny` — `scripts/check-all.sh` will tell you which are missing
- `sqlx-cli` 0.9 (`cargo install sqlx-cli --version 0.9.0 --locked --no-default-features --features postgres,rustls`), only when you change a database query
- Flutter latest stable (only when `apps/mobile` lands)

What currently runs locally:

```bash
cd apps/api && bun install --frozen-lockfile && cd ../..   # one-time Tailwind CLI setup
cargo build --workspace                              # build.rs compiles Tailwind on first run
cargo test --workspace                               # spins up testcontainers
scripts/check-all.sh                                 # mirrors the CI quality gate
```

Each integration-test binary starts one PostgreSQL container, with its data in memory (tmpfs) rather than a volume. The container outlives its binary; the next test binary to start removes any test container whose process has exited, so at most the last run's containers remain. This automatic removal needs Linux `/proc`; on macOS (Docker Desktop, a Podman machine, Colima) only the in-memory data directory applies, so containers accumulate there. To remove the remaining test containers on any platform:

```bash
ids=$(docker ps -aq --filter label=flight-academy.test-support.owner-pid)
[ -n "$ids" ] && docker rm -f $ids
```

The same commands work with Podman: set `DOCKER_HOST` to the Podman socket for the tests, and use `podman` in place of `docker`. Test runs that share one container engine from different PID namespaces (toolbox, distrobox, a containerised CI runner) cannot see each other's processes and would remove each other's containers; give each its own engine.

### Running the server locally

`serve` needs a database and a key file for the keyed hashes written to audit rows: at least 32 random bytes, readable only by you, kept outside the repository and stable across restarts. `serve` warns if group or others can read or write it.

`migrate` connects as an administrative role (`postgres` locally). `serve` connects as `app_api`, an ordinary role that row-level security applies to, and refuses to start as a superuser, as a role that bypasses row-level security, or as one that could write audit rows directly. The dev stack gives `app_api` a login when it first creates its data volume; on a volume created before that, run `psql postgres://postgres@127.0.0.1:5432/flight_academy_dev -c 'ALTER ROLE app_api LOGIN'` once.

```bash
docker compose -f docker-compose.dev.yml up -d
head -c 32 /dev/urandom > "${XDG_CONFIG_HOME:-$HOME/.config}/flight-academy-audit.key"
chmod 600 "${XDG_CONFIG_HOME:-$HOME/.config}/flight-academy-audit.key"
export FA_AUDIT_KEY_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/flight-academy-audit.key"
DATABASE_URL=postgres://postgres@127.0.0.1:5432/flight_academy_dev \
  cargo run --bin flight-academy -- migrate
DATABASE_URL=postgres://app_api@127.0.0.1:5432/flight_academy_dev \
  cargo run --bin flight-academy -- serve
```

### Changing a database query

Every query is a compile-time-checked sqlx macro (`query!`, `query_as!`, `query_scalar!`); the runtime functions are rejected by clippy outside test code. Builds check queries against the committed `.sqlx/` cache (`SQLX_OFFLINE` is set in `.cargo/config.toml`), so no database is needed to build. After adding or changing a query, or a migration that affects one, regenerate the cache against a migrated database and commit it with the change:

```bash
export DATABASE_URL=postgres://postgres@127.0.0.1:5432/flight_academy_dev
cargo run --bin flight-academy -- migrate
cargo sqlx prepare --workspace
```

CI runs `cargo sqlx prepare --workspace --check` and fails if the cache is missing a query or no longer matches the schema.

Full setup guide will be at [docs/development/setup.md](docs/development/setup.md) when there is enough to write down beyond the above.

## Reporting bugs

Use the **Bug report** issue template. Include:

- Version (release tag or commit SHA)
- Environment (hosted instance / self-host, OS, container runtime if relevant)
- Steps to reproduce
- Expected vs actual behaviour
- Logs with secrets redacted

## Reporting security issues

**Do not** open public issues for security vulnerabilities. Use [GitHub Private Security Advisories](https://github.com/flight-academy-uk/flight-academy/security/advisories/new). Full policy at [SECURITY.md](SECURITY.md).

## Becoming a maintainer

See [GOVERNANCE.md](GOVERNANCE.md) for the formal path. Indicatively: sustained contribution over 3+ months, 5+ merged PRs spanning multiple areas, active review participation.

## Questions

GitHub Discussions is for open-ended questions. Issues are for actionable bugs/features. Sensitive matters via the [SECURITY.md](SECURITY.md) channels.

Thanks for contributing.
