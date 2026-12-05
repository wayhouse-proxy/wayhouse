# Releasing

How a release is cut today, and how it would be cut from a release branch later.

## Versioning

The workspace version in the root `Cargo.toml` (`[workspace.package] version`) is the single
source of truth. Every binary reports it (`--version`, the `wayhouse_build_info` metric), and
`release.yml` refuses a tag that is not `v` + that version. The official sniffers have their own
repository (`wayhouse-proxy/sniffers`), versions and release flow.

Versions stay `0.x`. Under 0.x:

- **minor bump** (`0.N.0`): anything breaking: the config schema, CLI flags, the admin and
  fleet HTTP APIs, wire protocols, the sniffer ABI, metric names, on-disk formats;
- **patch bump** (`0.N.P`): fixes and compatible additions.

Moving to 1.0 is the maintainer's explicit call, never something tooling does.
`.github/scripts/check_version_policy.py` (CI job `checks`, and `release.yml`)
fails any `Cargo.toml` that says `1.x` or more, and any `Cargo.lock` that disagrees with
`Cargo.toml`. Going to 1.0 means a deliberate, reviewed edit of that script (there is no environment switch).
What changes at 1.0 (the stability promise) is not decided here.

## Cutting a release

release-please (`.github/workflows/release-please.yml`) keeps one release PR open on `main`,
titled `chore(main): release 0.N.P`. It bumps `Cargo.toml`, a follow-up step refreshes
`Cargo.lock`, and the PR adds the section to `CHANGELOG.md`. Because PRs made with
`GITHUB_TOKEN` do not start workflows, the workflow dispatches `ci.yml` on the release branch
so `ci-ok` is reported; if that does not satisfy the ruleset, create a fine-grained token
secret `RELEASE_PLEASE_TOKEN` (contents and pull requests write).
The repository setting Settings > Actions > General > "Allow GitHub Actions to create and approve
pull requests" must be on, otherwise the run fails with "GitHub Actions is not permitted to create
or approve pull requests"; a `RELEASE_PLEASE_TOKEN` secret works instead of the setting.

0. Write the release notes: `.github/release-notes/vX.Y.Z.md`, plain prose for people (highlights,
   breaking changes, upgrade notes; see `v0.5.0.md`). Its first line is the release title,
   exactly `## Wayhouse X.Y.Z: <main topics>` (the file's own version, topics in a few words, such
   as `## Wayhouse 0.5.0: post-quantum security`); the check refuses anything else. It is merged to `main` in a normal PR. Without it a
   stable release PR fails `ci-ok`, **Tag release** refuses, and `release.yml` stops in `verify`
   before it builds anything. `release.yml` takes the title from that first line and puts
   the rest above the generated changelog on the GitHub release (`gh release create --title ...
   --notes-file ... --generate-notes`). A pre-release may have
   one and needs none. The notes are drafted by Claude from the changelog (`CHANGELOG.md` and the
   migration page) before the release PR merges, written as "we", the team behind wayhouse: no
   personal names, no first person singular. Review and edit the draft like any PR. A release that already exists is never edited by the workflow; change
   its text by hand with `gh release edit vX.Y.Z --notes-file ...` (the generated changelog
   is then part of the file you give it).
1. Merge the release PR (check the proposed version and changelog first).
2. Wait for CI on the merge commit on `main`.
3. Tag that commit `v0.N.P` and push the tag. The tag stays manual (release-please runs with
   `skip-github-release`) so `release.yml` triggers and its `verify` job runs in order.
   Either push an annotated tag yourself (`git tag -a v0.N.P <sha> -m "wayhouse 0.N.P"`), or run
   **Actions > Tag release > Run workflow** on `main` with the version (and optionally the
   commit; the default is the tip of `main`). The workflow waits for your approval in the
   `tag-release` environment, checks that the version equals the workspace version, the commit is
   on `main` with a green `ci.yml` run, the tag is new and the release PR is merged, creates the
   annotated tag through the API and then dispatches `release.yml` on it (a tag created with
   `GITHUB_TOKEN` starts no push workflow, a dispatch does, so no personal token is needed).
   Tag only a commit whose `release.yml` already has the `workflow_dispatch` trigger. The first
   time, create the environment **before** running it (Settings > Environments > New environment
   `tag-release`: required reviewer yourself, deployment branches limited to `main`); GitHub
   creates a missing environment on the fly with no rules, which would drop the approval. A tool
   or a Claude thread may dispatch it only when the maintainer asks.
   Consider a tag ruleset for `v*` (Settings > Rules > New tag ruleset: restrict creations, updates
   and deletions) so only the maintainer, and the `github-actions` app for this workflow, can
   create release tags; today only `main` has a ruleset. `release.yml` itself refuses to publish
   from anything but a tag.
4. Watch `release.yml`. If `publish` fails half-way, re-run it; the pushes are idempotent.
5. The `release-feed` job (after `publish`) creates the GitHub release if there is none, builds
   `release-feed.json` from the releases list, signs it with the release key and attaches it and
   its `.sig`. Running controllers and UIs read
   `releases/latest/download/release-feed.json` to show "a newer release exists"; nothing is
   installed by it. It needs the secret `RELEASE_SIGNING_KEY` (the one line
   `wayhouse-registry-gen keygen` writes to its secret file), kept in the `release` environment (Settings >
   Environments: deployment branches and tags limited to `v*`, you as required reviewer, so
   the job waits for your approval when a tag is pushed); the matching public key is
   `RELEASE_FEED_PUBKEY` in `crates/wayhouse-registry/src/release_key.rs`, with an optional
   backup key beside it (`RELEASE_FEED_BACKUP_PUBKEY`, see [rotate keys](../docs/manual/security/rotate-keys.md)). It is a separate key from the sniffer and plugin registry key. If this job
   fails, the images are already out; fix the cause and re-run the job (the upload is idempotent).
   A pre-release never becomes the feed's `latest`.
6. Nothing to do for the `autorelease: pending` label on the merged release PR: the next run
   of the Release PR workflow after the tag exists flips it to `autorelease: tagged` itself.
   Until the tag is pushed the label stays, and release-please opens no further release PR
   (it logs "untagged, merged release PRs outstanding"; the job stays green).

The first release PR carried `"release-as": "0.1.0"` in `.github/release-please/config.json`; it was
removed once `0.1.0` was out, so later versions follow the commit types. The config has
`bump-patch-for-minor-pre-major`, so under 0.x both `feat` and `fix` bump the patch and only a
breaking change (`!`) bumps the minor. To get a minor bump for compatible additions, set
`release-as` for that one release (as for 0.3.0) and remove it once the tag is pushed.

**Pre-release** (`0.N.P-rc.K`): release-please does not make these. Set the version in
`Cargo.toml` and `Cargo.lock` by hand in a normal PR (`cargo update --workspace`), merge it,
and tag `v0.N.P-rc.K`. A pre-release never moves `latest`.

## Changelog

`CHANGELOG.md` is generated from the conventional-commit titles on `main` (squash-merge title
= commit), so the PR title is the changelog entry (the repository setting "Default to pull request title" for squash merges makes that reliable): `feat:` and `fix:` appear, `docs:`, `ci:`,
`test:` and similar are hidden, `!` after the type marks a breaking change (a minor bump under
0.x). Do not edit released sections by hand. The file was empty before 0.1.0 on purpose: any pre-seeded heading ends up as a stray `## Changelog` at the bottom of the first release. The `PR title` workflow warns about titles that
are not conventional; it is advisory, not a required check.

## Branching models

Versions stay `0.x`. Moving to 1.0 is the maintainer's decision, never something tooling does.

### Model A: trunk (default)

Feature PRs merge straight to `main` (CI plus reviewer approval, gated by `ci-ok`). `main` is
always releasable: a red `main` is fixed before anything else merges.

**Ship a release or a hotfix:**

1. Land the fix on `main` through a normal PR and wait for CI to pass.
2. Set `[workspace.package] version` in `Cargo.toml` and `Cargo.lock` to the new version
   (a new patch number for a hotfix) in a PR; merge it.
3. Wait for CI on the merge commit. Pushes to `main` do not start CI; the merge queue
   already ran it on this exact commit, and `release.yml` looks for that run. If there is
   none (a commit that bypassed the queue), run CI by hand (Actions > CI > Run workflow on `main`).
4. Push the tag `v<version>` on that commit.

`release.yml` runs on the tag and refuses it unless the tag is `v` + the workspace version,
the tagged commit is on `main`, and `ci.yml` has a green run on that commit.

An old release cannot be patched in place: every fix ships as a new tag from `main`. That is
fine before 1.0.

### Model B: release branch

Used when a batch of work must land together while `main` stays releasable.

1. Cut `release/0.N` from the tag commit of `v0.N.0`.
2. Land every fix on `main` first, then copy it to the branch with `git cherry-pick -x <sha>`
   (the `-x` records where it came from). Nothing is backported automatically.
3. Tag `v0.N.P` on the branch once CI is green on that commit.

### When to switch from A to B

Switch to B when any of these holds:

- a release needs several interdependent features that must land together (e.g. a wire
  protocol or sniffer ABI change spanning agent/controller/aggregator, cf. #185, #183, #184);
- `main` must stay releasable while such a batch is in flight;
- the first 1.0 maintenance branch is needed.

### What changes in the repo when switching

Nothing changes until a trigger fires. Then:

- **`release.yml`**: the "Tagged commit is on main" step accepts a commit on the matching
  release branch. Derive the branch from the tag and replace the single ancestor check:

    ```sh
    MAJOR_MINOR=$(echo "${TAG#v}" | cut -d. -f1,2)   # v0.3.2 -> 0.3
    git merge-base --is-ancestor "$SHA" origin/main ||
      git merge-base --is-ancestor "$SHA" "origin/release/${MAJOR_MINOR}" ||
      { echo "::error::$SHA is on neither main nor release/${MAJOR_MINOR}"; exit 1; }
    ```

    The job already checks out with `fetch-depth: 0`; make sure the release branches are
    fetched too.

- **Branch protection**: `ruleset-main.json` is duplicated for `release/*`, with the same
  single `ci-ok` requirement, no force push and no deletion.
- **`ci.yml`**: the `push` branch filter becomes `[main, "release/**"]`. The `pull_request`
  trigger has no branch filter, so PRs into a release branch already run.
- **`ci-ok`**: unchanged.

### Not decided

- What happens at 1.0 (branching, support window): the maintainer's call.
- Whether to publish a `release/*` ruleset before the first release branch exists: no.
