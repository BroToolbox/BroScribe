# Release checklist

Every release publishes macOS arm64, Windows x64, Linux x64 and Linux arm64
together. Published releases are listed in [CHANGELOG.md](../CHANGELOG.md). Each package must
identify the same reviewed source commit, version and build number.

## Continuous integration

[CI](../.github/workflows/ci.yml) runs for every PR into `main`, every push
to `main` and every manual dispatch. The required **BroScribe CI** check
always evaluates the plan from [ci_plan.py](../scripts/ci_plan.py). It requires
`plan` and `supply-chain` to pass and the exact expected outcome for each platform
job. Platform jobs start once `plan` has passed and run beside `supply-chain`.
An unknown plan, a missing result, a failure or a cancellation blocks the gate.

- **Full** runs macOS arm64, Windows x64 and both Linux jobs. Pushes and
  manual runs also build the Windows release profile. All manual runs, the
  first push across a UTC day boundary (Git committer timestamps), version
  bumps, build and dependency changes, and unknown paths use this plan.
- **Docs** runs only `plan`, `supply-chain` and the gate for a small list of editorial
  files and review configuration. **Linux** adds both Linux jobs when the
  change also touches `docs/design.md`, which a Rust MCP test reads.
- **Reuse** applies only to a single squash on `main` with eligible Rust,
  translation or editorial changes. The workflow finds the merged same-repo
  PR and requires a successful run of `ci.yml` at its head. Both native job
  names must carry the PR number and the exact Git tree ID of the squash,
  taken from the merge commit tested on the PR. Missing proof or an API
  error triggers a full run. Both Linux jobs still run their long tests.
  Reuse defers the longer native test budgets and shipping links until a
  full run. A reduced run can never authorize a release tag, including in
  manual recovery. Use **Actions → ci → Run workflow → main** for full proof.

[Runner recovery](../.github/workflows/retry-ci.yml) requests one retry on
a failed first attempt of a same-repo PR or a `main` push. It requires a
single unsuccessful platform job, no runner, zero steps and GitHub's hosted
runner allocation error for macOS or Windows. It verifies the PR is still
open at the same head. Only that job and its dependent gate rerun. The
recovery job reads GitHub metadata without a checkout, artifacts or caches.
For a second failure, open **Actions → ci → the failed run → Re-run jobs**
and select the affected job. Test failures require investigation.

The Linux x64 job uses an Ubuntu 24.04 userland and Linux arm64 uses Debian
Trixie. Rust 1.100.0, the native library checksums and the container bases are
pinned. Fork code uses a read-only token and hosted runners.

Hosted jobs verify builds and synthetic tests. Use the native checks below to
validate permissions, device capture and the signed packages.

| Job | Runner | Runs |
|---|---|---|
| `plan` | `ubuntu-24.04` | `scripts/ci_plan.py` (job selection and the tested tree); `scripts/check-workflow-actions.py` (only official `actions/*` referenced by version tag or 40-char SHA); `scripts/check-publish-age.py Cargo.lock` (three-day minimum age, yanked versions, index checksums, no git or unreviewed path sources). No locked crate compiles before this passes |
| `supply-chain` | `ubuntu-24.04` | `scripts/check-repo-hygiene.py` (no tracked secrets, keys or `*.private.*` files); `shellcheck -x -P SCRIPTDIR` across shipping and CI shell scripts; `scripts/ci-preflight.sh` runs shipping-script unit tests (`scripts/tests`, offline fixtures, four files at a time) in parallel with Rust setup and formatting (`cargo fmt --all --check`); on `main` pushes, populates and saves the single cross-OS shared Cargo registry cache (`cargo-registry-v2-*`, `registry/index` and `registry/cache` via `cargo fetch --locked` and `enableCrossOsArchive: true`) when `Cargo.lock` changed. Runs beside the platform jobs once `plan` passes |
| `macos` | `macos-15` (Apple silicon) | checks for an arm64 host, Xcode and CMake; `fetch.sh --target osx-arm64`; restores the shared cross-OS Cargo registry cache (`cargo-registry-v2-*`) and its per-job `target/` cache (`cargo-v2-*`) via `actions/cache/restore` (prunes workspace crates and C/C++ native build intermediates via `scripts/ci-cache.py prune` and saves `target/` via `actions/cache/save` on `main` pushes only); Clippy with `-D warnings`; `cargo test --workspace --no-fail-fast` through `scripts/build-target.sh aarch64-apple-darwin` (`CARGO_PROFILE_DEV_DEBUG=0` in CI, `[profile.dev.package."*"] debug = 0`, hot dev deps and `broscribe-dsp` at `opt-level = 2`); verifies shipping crates never enable dev-only test features (`test-no-fsync`/`test-support`); checks the macOS third-party licence inventory; runs the shipping-feature `cargo check` for six packages at lower priority alongside the test harnesses and requires both to pass; outside pull requests, links the shipping `broscribe-app` executable; native menu separator paint check; fails if `Cargo.lock` changed |
| `linux` (arm64) | `ubuntu-24.04-arm` | restores the shared cross-OS Cargo registry cache (`cargo-registry-v2-*`) and its per-job target cache (`cargo-v2-*`) into runner temp and bind-mounts them into `scripts/docker-linux-test.sh` (prunes workspace crates and C/C++ native build intermediates and saves `target/` on `main` pushes only): the digest-pinned `rust:1.100.0-trixie` image, linux-aarch64 sherpa-onnx by checksum, rejection of any `metal` feature, Clippy, the same dev-only feature check of the shipping crates as macOS and Windows (`scripts/check-shipping-features.sh`), `cargo test --locked --no-fail-fast` linked with `lld`, `cargo build` of the six shipping packages with the features they ship with, on pull requests too (`screenshots.yml` reuses its dependencies from the saved cache), and the licence inventory for the workspace, with four Cargo jobs and `CARGO_PROFILE_DEV_DEBUG=0` in CI; fails if `Cargo.lock` changed |
| `linux` (x64) | `ubuntu-24.04` | `scripts/docker-linux-test.sh --amd64`: the same cached steps with linux-x64 sherpa-onnx, using the pinned Rust distribution on a digest-pinned Ubuntu 24.04 userland; on pull requests it checks the shipping packages (`cargo check`) without linking them |
| `windows` | `windows-2025` | on full runs, checks for CMake and PowerShell, loads the x64 environment with `VsDevCmd.bat`, enables Visual Studio's bundled Ninja (`CMAKE_GENERATOR=Ninja`) for `whisper.cpp`, links with the pinned Rust 1.100.0 toolchain's bundled `rust-lld.exe` while keeping MSVC tools first in Git Bash, uses a short Cargo target path (`$RUNNER_TEMP/bs`), `CARGO_PROFILE_DEV_DEBUG=0` in CI, and the runner's default Cargo job count, and overlaps the shared cross-OS Cargo registry and target cache restores (`actions/cache/restore`), `cleanup-matcher.Tests.ps1` in Windows PowerShell 5.1 and PowerShell 7, Rust toolchain install, and `fetch.sh --target win-x64` before running Clippy with `-D warnings`, verifying shipping crates exclude dev-only features, running workspace fake/synthetic tests (which also compile the examples), checking the six shipping packages with the features they ship with (`cargo check`), verifying the Windows third-party licence inventory, pruning workspace crates and C/C++ native build intermediates and saving `$RUNNER_TEMP/bs` on `main` pushes only, and failing if `Cargo.lock` changed. No Windows hardware or desktop-runtime claim |
| `windows-release` | `windows-2025` | runs on full pushes to `main` and manual dispatches (skipped on PRs; run `workflow_dispatch` on a branch for a pre-merge release check, and releases also build Windows in `release.yml`). Uses the same MSVC/Ninja/`rust-lld.exe` setup, shared cross-OS Cargo registry cache, and separate release-keyed target cache (pruning workspace crates and C/C++ native build intermediates and saving on `main` pushes only), runs release `cargo build --workspace` (`CARGO_PROFILE_RELEASE_DEBUG=0` in CI) and the shipping feature check, and fails if `Cargo.lock` changed |
| `merge-gate` (**BroScribe CI**) | `ubuntu-24.04` | requires success for every selected job and accepts skips only where the event and plan explicitly allow them |


`ci.yml`, `release.yml` and `refresh-update.yml` install the pinned toolchain
with `scripts/install-rust.sh`; every Windows job loads the MSVC environment
with `scripts/windows-msvc-env.ps1`.

On each selected system `cargo test` links `broscribe-app`, because the package has an
integration test, with the same native libraries as the shipping build but with
test features on. With the shipping features, a pull request links the six
packages on Linux arm64 and type-checks them on macOS, Windows and Linux x64.
Full pushes to `main` and manual runs link with them on every system: `broscribe-app`
on macOS, the six packages on both Linux jobs and the workspace in
`windows-release`. A link error that needs both the shipping features and macOS,
Windows or Linux x64 therefore shows only after the merge.

Rules the workflow follows:

- **Official GitHub-authored actions only.** Every `uses:` step in `.github/workflows/` must reference an official GitHub-authored action (`actions/*`) by version tag (`@vX` / `@vX.Y.Z`) or 40-character commit SHA (`ci.yml`, `release.yml` and `screenshots.yml` keep 40-character SHA pins), enforced by `scripts/check-workflow-actions.py` and kept current by `.github/dependabot.yml` (3-day cooldown). Third-party actions remain forbidden. Checkout stays a shallow `git fetch` of the exact commit: its `GIT_CONFIG_*` authorization header is confined to that one step (never argv, never written to git config) and is masked, and build/test steps do not receive the checkout token.
- **Least privilege.** Top-level `permissions: {}`; jobs that check out code declare `permissions: contents: read`, the planner also has read access to PRs and Actions runs, and `merge-gate` declares `permissions: {}`. Only the separate runner recovery workflow needs `actions: write` to request the retry. The workflow triggers on `push` and `pull_request` for `main` and on `workflow_dispatch`, never `pull_request_target`, so untrusted pull-request code never runs with a privileged token.
- **Pinned inputs.** Rust 1.100.0 is installed explicitly and must equal the `rust-toolchain.toml` channel; every Cargo command uses `--locked`; native libraries come only from `fetch.sh` against `SHA256SUMS`; the Linux images are pinned by digest. Nothing is installed from an unpinned package manager on the macOS and Windows runners: a missing prerequisite fails the job instead. (The Linux containers install build packages from the Debian or Ubuntu archive for their pinned base; their versions are not pinned.)
- **Main-only cache saves.** Cargo caches (`actions/cache/restore` / `actions/cache/save`) are split into one cross-OS shared registry cache (`cargo-registry-v2-*`, holding `registry/index` and `registry/cache`, populated once via `cargo fetch --locked` in `supply-chain` on `main` pushes with `enableCrossOsArchive: true`, omitting unpacked `registry/src`) and five per-job pruned `target` caches (`cargo-v2-*`). Before saving a target cache, `scripts/ci-cache.py prune` removes ephemeral CI files, workspace crate artifacts (under both Cargo 1.100's `build/<crate>/<hash>/` layout and legacy layouts), and native C/C++ build intermediates (`CMakeFiles/`, `.o`, `.obj`, `.pdb`, `.ilk`, `.tlog`, `.idb`) while keeping third-party crates, static libraries, build-script binaries, and fingerprints intact so warm runs keep third-party crates `Fresh`. Per-job caches are keyed on OS, architecture, job name, `rust-toolchain.toml`, `third_party/sherpa-onnx/SHA256SUMS`, `third_party/gpui*/**` (plus `scripts/docker-linux-test.sh` on Linux), `Cargo.lock`, `**/Cargo.toml`, and `.cargo/config.toml` (with `restore-keys` fallback within the same toolchain/native/vendored-GPUI prefix). Pull requests restore only and never save caches, protecting the 10 GiB repository cache quota; GitHub Actions also isolates PR-scoped caches from `main` and other PRs, and only pushes to `main` save shared caches. In `release.yml`, `build`, `draft` and `publish_nightly` use no build cache so shipping and signed artifacts stay clean-room; only the read-only, secret-free `verify` job restores Cargo caches (never saving, relying on `ci.yml`'s main-only saves so only `main` populates shared caches).

A green run covers the jobs selected above. Platform jobs use fakes and synthetic fixtures. It does not show that capture, permissions, readers, notifications, credential stores, sign-in or the GUI work on a real machine ([acceptance.md](acceptance.md)).

Local equivalents: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `scripts/check-publish-age.py`, `scripts/docker-linux-test.sh`, and on Windows `scripts/build-target.sh x86_64-pc-windows-msvc test --locked --workspace` and `scripts/build-target.sh x86_64-pc-windows-msvc build --locked --workspace --release`. Windows builds require the wrapper's CMake runtime policy and a fresh native cache when migrating ([install.md](install.md#linux-and-windows-development-builds)).

### README screenshots

The [screenshots workflow](../.github/workflows/screenshots.yml) is not a
required check. It runs on pushes to `main` and pull requests into `main`
that change `crates/`, `third_party/`, the Cargo files, `rust-toolchain.toml`,
`.cargo/`, `scripts/linux-desktop/`, `scripts/docker-linux-test.sh` or the
workflow itself, and on `workflow_dispatch`; never on
`pull_request_target`. Its top-level permissions are empty. The `capture` job
(`ubuntu-24.04-arm`, `contents: read`) checks out the exact commit as CI does,
restores the shared Cargo registry cache and the Linux arm64 `target` cache that
`ci.yml` saves on `main` pushes (no job in this workflow saves a cache; `comment`
and `publish` restore none) and runs `scripts/linux-desktop/screenshots.sh`:
the pinned desktop image, the app built from that commit, and ten screens of invented data captured without
network (Today, Meetings, Meeting light/dark, People, Review, Search, Actions,
Settings Privacy and Recording controls). It uploads only those ten PNGs and
`manifest.json`; on a pull request
that artifact shows reviewers the UI change. On same-repo pull requests, a
separate `comment` job (`ubuntu-24.04`, `environment: screenshots-preview`,
`contents: read` and `pull-requests: write` only, never `contents: write`)
downloads that artifact, validates it as data, compares its pixel hashes against
the published `screenshots` branch, and posts or updates a single sticky PR
comment listing which screens changed plus a direct link to the artifact
(skipping stale runs if a newer commit has already been pushed). When the
`screenshots-preview` GitHub Environment configures Cloudflare R2 (`R2_ACCOUNT_ID`,
`R2_BUCKET`, and `R2_PUBLIC_URL` variables, plus a bucket-scoped `R2_ACCESS_KEY_ID`
and `R2_SECRET_ACCESS_KEY` secret pair), `comment` uploads only changed or new
validated PNGs to `pr-<number>/<run_id>-<attempt>/<file>` via stdlib AWS SigV4
and embeds side-by-side Before/After previews (Before from the immutable
`screenshots` tip commit, After from R2) right in the PR comment; configure an
R2 lifecycle rule on prefix `pr-` to expire preview objects after 14 days. When
R2 is not configured (or if an upload fails), `comment` falls back cleanly to
the summary table and artifact link. Pull requests from forks stay read-only and
skip `comment`. When the capture fails, its logs
and AT-SPI dumps (invented data only) go to a separate
`screenshots-diagnostics` artifact kept for three days, which neither
`comment` nor `publish` ever downloads. Runs on `main` share one concurrency group: a newer run never
cancels the active one, though a newer pending run may replace an older
pending run. Any other ref gets its own concurrency group and cancels its
older runs. The `publish` job, the only one
with `contents: write`, runs only for pushes and manual runs on `main` in
`BroToolbox/BroScribe`. It validates the artifact as data (exact file names,
PNG structure, 1280×800, size limits, recomputed hashes, the manifest's commit),
does nothing when `main` has moved on with a later change to those paths (a
newer run publishes) or no longer contains the commit, when the published screenshots come
from the same or a newer commit, or when the pixels are unchanged (a failed
fetch or history comparison fails the job instead), and
otherwise force-pushes one orphan commit to the generated `screenshots`
branch with `--force-with-lease`. The README links to that branch's raw files.
If the published manifest names a commit GitHub no longer serves (for
example after `main` was rewritten), publication fails until a maintainer
deletes the `screenshots` branch and reruns the workflow on `main`.
Pull requests from forks get the read-only token and no publication. Changes
to this workflow and to `scripts/linux-desktop/` get the same line-by-line
review as `ci.yml`. A branch ruleset covering every branch must leave
`screenshots` writable by GitHub Actions.

## Merge policy

Every change to `main` goes through a pull request with passing, up-to-date
**BroScribe CI**, squash-merged through GitHub's native merge button or
auto-merge.

Only `@raphaelbarreiros` and `@Renan-Brasilio` have write access to the
repository, so no one else can merge a pull request or push to an in-repository
branch. Maintainers can squash-merge their own PRs after CI passes, and review
external pull requests before merging. Keep it that way: before anyone else gets
write access, including through organization roles, teams or outside
collaborators, raise the ruleset's required approving review count while keeping
zero bypass actors.

Configure a single `main` ruleset (`main: pull request and BroScribe CI`):

- Require a pull request before merging, squash-only, with
  `dismiss_stale_reviews_on_push` enabled and `required_approving_review_count`
  set to zero.
- Require up-to-date **BroScribe CI** from GitHub Actions
  (`strict_required_status_checks_policy`).
- Give this ruleset no bypass actor.
- Disallow force pushes and deletion.

Enable squash merging, auto-merge and automatic head-branch deletion in the
repository settings, and disable merge commits and rebase merges.

A pull request runs its own version of `ci.yml`, so a change to
`.github/workflows/` or to the scripts CI runs can alter the check it is judged
by. Maintainers review such changes line by line before merging them, and rerun
CI on `main` after merging.

## Publication checklist

Either maintainer can authorize preparation and publication under this workflow. Credentials (Developer ID certificate, notary keychain profile, tenant accounts) never enter the repository, scripts' arguments or logs. One narrow exception: on GitHub's single-use macOS runner, the workflow passes the temporary keychain password (masked) and the `.p12` password to Apple's `security` tool as arguments, after the build has finished, because `security import` and `unlock-keychain` take them no other way.

### Before the release commit

- [ ] Changes reach `main` only through reviewed pull requests; nothing is pushed from a private branch or its history.
- [ ] Optional: add hand-written highlights under `[Unreleased]` in `CHANGELOG.md` (otherwise **Release** with `channel: stable` generates the section automatically from commits since the latest `v*` tag).

### Gates on the release commit

- [ ] Run **Actions → Release → Run workflow** on `main` with `channel: stable` (or locally `python3 scripts/prepare-release.py apply --open-pr`) to open the release PR (`Cargo.toml`, `Cargo.lock` workspace versions, and dated `## [X.Y.Z] - YYYY-MM-DD` section + compare links in `CHANGELOG.md`). Review the changelog for the GitHub draft, confirm the date, and review README.md, SECURITY.md and docs/install.md if platform descriptions changed. Their latest-release links follow the current published release.
- [ ] Review the stable updater notes in `release-notes/X.Y.Z/{en,pt-BR,fr}.md`. Translate any English starter text in `pt-BR.md` and `fr.md` and remove the `<!-- TODO: translate -->` markers. CI and tag readiness checks reject untranslated markers.

- [ ] `cargo fmt --all --check`, Clippy with `-D warnings`, `cargo test --workspace` on macOS.
- [ ] `scripts/check-publish-age.py` passes for `Cargo.lock`.
- [ ] `scripts/docker-linux-test.sh` passes (Linux build, tests, no Metal).
- [ ] Windows MSVC and both Linux targets pass the hosted workspace gate.
- [ ] **BroScribe CI** is green for that commit.
- [ ] Update [acceptance.md](acceptance.md) with the observed results, review the design document’s *verify* marks, and reflect the qualified systems in the README and release notes.

### Joint release

- [ ] Reserve one explicit, increasing build number and use the same source SHA
  and version for all four archives. The release workflow derives it from its run
  number, so every later release gets a higher one. Create the protected `vX.Y.Z` tag after the
  exact `main` SHA passes CI.
- [ ] Windows x64, Linux x64 and Linux arm64 include the desktop app, CLI,
  daemon, worker and update runner, valid `build-info.json`, dependencies and
  notices.
  Verify the package layouts and builder-path scans. On Windows verify the
  MSVC dependency closure and timestamped Authenticode signatures. On Linux
  verify permissions, dependency resolution and the Ubuntu 24.04 glibc floor.
  Archive the macOS debug symbols privately.
- [ ] Rehearse install, recording, playback, manual ZIP upgrade, rollback and
  removal on each clean target, with the library preserved. Rehearse the
  Windows certificate transition and the macOS Development-to-Developer ID
  migration.
- [ ] Attach the four archives, their checksum and provenance files, the
  notarized macOS disk image and its checksum, and the signed
  `broscribe-update.json` to one draft. Add the version's user-facing changes
  from the changelog to the draft notes and verify its packages and update
  envelope before publication. Keep releases editable so the refresh workflow
  can replace `broscribe-update.json` every month. Protect the `v*` tags. Either
  maintainer may authorize the release they prepared.

### macOS artifact

- [ ] Version in the workspace `Cargo.toml` raised; build number (`BROSCRIBE_BUILD_NUMBER`, an integer from 1 to 999999999, default `git rev-list --count HEAD`) higher than any earlier release. Set it explicitly for every official build.
- [ ] The licence inventory is complete for the release target. Reviewed texts are pinned in `scripts/third-party-licenses.toml` and `third_party/sherpa-onnx/NATIVE_LICENSES.toml`; the latter covers eleven linked archive constituents for macOS arm64, Linux arm64/x64 and Windows x64, with strict inventories checked on 2026-11-18. Rerun whenever Cargo.lock/native pins change. Developer ID bundling/notarization refuses incomplete inventories. For Windows, separately verify final MSVC runtime linkage and the builder's CRT/STL redistribution rights; archive notices alone do not establish those terms.
- [ ] `BROSCRIBE_SIGN_IDENTITY='Developer ID Application: …' scripts/bundle-macos.sh` succeeds from a clean tree, without `RUSTFLAGS` and with `MACOSX_DEPLOYMENT_TARGET` unset or 14.2 (every binary's minimum macOS is checked). It writes `LICENSE`, `NOTICE`, `THIRD_PARTY_NOTICES.txt`, `third-party-inventory.json` and `build-info.json` into `Contents/Resources`, strips the executables, remaps builder paths, ships GPUI's Metal shaders as source compiled at run time (a prebuilt metallib would record the build folder), and keeps debug symbols in `target/dist/symbols/BroScribe-<version>-<build>-macos-arm64.zip` (dSYMs and `UUIDS.txt`), to archive privately for symbolication. The symbols stage removes build-only `Relocations` maps, matches every dSYM UUID to its executable, checks every file for builder paths and AppleDouble, archives with `ditto -c -k --norsrc --noextattr --noqtn --noacl --keepParent`, and checks the ZIP again. Earlier locally signed packages exposed app and symbol-path leaks, which were corrected before later packages passed. A Developer ID build of an earlier revision was signed, notarized, stapled and accepted by Gatekeeper in a dry run; this item stays open until the release commit's own Developer ID bundle passes.
  To compile before making signing credentials available, run `scripts/bundle-macos.sh --build-unsigned` and then `BROSCRIBE_SIGN_IDENTITY='Developer ID Application: …' scripts/sign-macos.sh target/BroScribe.app`. The second command signs the prebuilt bundle in place. Run notarization after signing completes.
  Build provenance counts tracked changes and nonignored untracked files, including new source folders. Ignored build output does not make the tree dirty; failure to read git status aborts bundling instead of claiming a clean tree.
- [ ] `BROSCRIBE_SIGN_IDENTITY='Developer ID Application: …' scripts/notarize-macos.sh <keychain-profile>` notarizes and staples the app, then writes `target/dist/BroScribe-<version>-<build>-macos-arm64.zip`. It then runs `scripts/package-macos-dmg.sh`, which copies the stapled app without metadata into a private stage beside an `Applications` link, makes an APFS ULFO disk image with `hdiutil`, signs it with the same identity (timestamped, without hardened runtime, entitlements or `--deep`), notarizes and staples it, and only then writes `BroScribe-<version>-<build>-macos-arm64.dmg` and its `.sha256` after `verify-macos-artifact.py --dmg … --compare-zip <zip> --codesign --require-stapled` passed. Only after that does `release-metadata.py provenance` write the one `.provenance.json` recording both artifacts (`disk_image` for the image) and, with it, the ZIP's `.sha256`; both artifacts are then verified against it. Any failure from the moment the ZIP enters `target/dist/` until that verification passed removes every release-named file of the build (ZIP, DMG, both checksums, provenance). On rejection it saves a sanitized `notarization-<submission-id>.log` (or `notarization-dmg-<submission-id>.log`) there and fails; fix the cause and resubmit. Each `notarytool --wait` stops after `BROSCRIBE_NOTARY_TIMEOUT` (default 45m), and each whole submission after that plus a 10-minute upload grace. Only `notarize-macos.sh` produces a consistent set: `package-macos-dmg.sh` run alone removes any existing provenance of that build. To try the disk image layout without credentials, `scripts/package-macos-dmg.sh --unsigned` builds and checks an unsigned image of a local app in `target/dmg-unsigned/`; never publish it.
- [ ] Before offering a release through the updater: on a test installation of the previous release, with synthetic data, `update check`, `download`, `install --yes` (refused while recording), the restart reporting the new build, `confirm`, and in a second run `rollback --yes` all behave as designed.
- [ ] `scripts/verify-macos-artifact.py target/dist/<zip> --provenance <provenance.json> --require-complete-licences --codesign --require-stapled` passes (structure, licences, signature, checksum, stapling, readable bundle modes, no group or other write access, and no builder or personal paths; add `--forbid <text>` for any other string that must not appear).
- [ ] `scripts/verify-macos-artifact.py --dmg target/dist/<dmg> --compare-zip target/dist/<zip> --provenance <provenance.json> --require-complete-licences --codesign --require-stapled` passes. Before anything is attached: the checksum; the provenance `disk_image`, checked with the same rules as when it was recorded (team `3CHB92P2NM`, equal to the app's; a Developer ID Application authority; an Accepted, stapled notarization with a submission id; ULFO with APFS); an unencrypted ULFO image without a licence agreement; a timestamped Developer ID signature of team `3CHB92P2NM` on the image whose authorities and team equal the recorded ones; its stapled ticket; and Gatekeeper accepting it (`spctl -a -t open --context context:primary-signature`). Any failure there ends the check without mounting. Then it is attached read-only at a private mount point and always detached: an APFS volume whose root is exactly `BroScribe.app` and the `Applications` link to `/Applications` (no `.DS_Store`, AppleDouble, `.fseventsd` or other hidden entries; APFS creates none); the mounted app identical to the ZIP's in paths, types, link targets, modes and contents (extended attributes, ACLs and BSD flags are not compared by anything), with the same bundle and builder-path checks; and a valid deep signature and stapled ticket on the mounted app.
- [ ] On a clean Mac (a fresh user account at minimum, signed in as a standard user): download the DMG in Safari, open it, drag BroScribe to Applications in Finder, eject the image, open BroScribe from Applications, and confirm Gatekeeper accepts it without translocation, the agent registers, permissions are requested under BroScribe and `broscribe doctor` is clean. Repeat with the ZIP: move the app to `/Applications` and open it.
- [ ] With the DMG mounted, also open BroScribe directly from the disk image and confirm the setup assistant refuses to register the agent (read-only volume or translocated copy), `broscribe agents install`, `broscribe mcp enable` and `broscribe update install` refuse, and nothing is registered from the image. Eject it afterwards.
- [ ] Native checks of the update and uninstall paths: on Linux, an in-app update under a user with umask 002 (the Ubuntu default) and a forced failure that rolls back; on Windows, **Settings → Privacy → Uninstall BroScribe…** with and without deleting data (the folders the app held are gone after it quits), `update recover` with no Run entry, and an update that keeps `FFPLAY.EXE` beside the executables.
- [ ] After each release is published, run **Actions → Refresh the stable update envelope** once by hand and confirm it replaced `broscribe-update.json` on that release with new dates and the same build; the monthly schedule then keeps the envelope inside its 90-day window.
- [ ] After publication, check **Actions → Refresh the stable update envelope** for a run triggered by the monthly schedule. Confirm its refresh job executed successfully and replaced the envelope with new dates and the same build.
- [ ] With that installed, signed bundle's agent running and idle, run `broscribe --json daemon stop` three times (starting the agent again between runs with `broscribe daemon start`). Each must exit 0 with `login_job_unloaded: true` and leave `launchctl print gui/$(id -u)/org.broscribe.broscribed` reporting the job not found. The SMAppService job prints only `program identifier = …/broscribed (mode: 2)`; fixtures cannot prove it.

### Linux artifacts (x86-64 and ARM64)

- [ ] On a native glibc Linux builder for each architecture, use the pinned Rust/Cargo 1.100.0 toolchain and a clean checkout of the release commit. Run formatting, native Clippy with `-D warnings`, workspace tests and the no-Metal gate. For Rust gates use `scripts/build-target.sh <triple> … --locked`.
- [ ] Fetch the native input using `third_party/sherpa-onnx/fetch.sh --target linux-x64` or `--target linux-aarch64`. Set the release's `BROSCRIBE_BUILD_NUMBER` and run `python3 scripts/package-desktop.py <triple>` with `x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`. Use a fresh Cargo target directory if native build flags have changed, so CMake rebuilds its native objects.
- [ ] Verify `target/dist/BroScribe-<version>-<build>-linux-<arch>.tar.gz` with `python3 scripts/verify-desktop-artifact.py <archive>`. Keep its `.sha256` and `.provenance.json` with it. Add `--forbid <path>` for any extra build or scratch roots. This checks the target ELF architecture, executable modes, `$ORIGIN` runpath, desktop launcher, hicolor icons, complete notices, archive SHA-256 and provenance.
- [ ] Before calling an architecture supported, install this archive per user on a real desktop for that architecture, launch from the applications menu, complete setup, check `doctor` and agent status, record and play a short synthetic meeting over PipeWire, check tray, notifications, Secret Service and autostart, and remove the installation. Record the evidence in [acceptance.md](acceptance.md).

### Windows artifact (x86-64 MSVC)

- [ ] Use Windows x86-64 with the MSVC developer environment and the pinned Rust/Cargo 1.100.0 toolchain. On the clean release commit run formatting and the Windows MSVC native Clippy and workspace-test gates with `--locked`. Fetch the pinned archive in Git Bash with `third_party/sherpa-onnx/fetch.sh --target win-x64`. Make the MSVC tools available first in Git Bash's `PATH`, including `dumpbin.exe`. Select a fresh, short Cargo target directory to avoid stale CMake settings and MSBuild path limits. Use build roots without spaces, quotes, percent signs or semicolons because the cmake crate flattens the native compiler arguments. The packager resolves Bash once and prefers the launcher beside the Git for Windows installation.
- [ ] Set the same `BROSCRIBE_BUILD_NUMBER`. Run `python scripts/package-desktop.py x86_64-pc-windows-msvc`. The packager builds the six production executables through `scripts/build-target.sh`, which selects the static MSVC runtime. To sign before archiving, run with `--build-only`, sign and verify all six executables in the triple's `release` directory, then run with `--package-only` using the same target directory and build number.
- [ ] Verify `target/dist/BroScribe-<version>-<build>-windows-x64.zip` with `python scripts/verify-desktop-artifact.py <archive>` and distribute both sidecars with it. Authenticode is optional. SmartScreen can warn on an unsigned build. The updater verifies the signed manifest and the artifact SHA-256 for every Windows package. When a certificate pin is configured, it additionally verifies the Authenticode signatures of the shipped executables. Check that self-update and rollback keep locally installed side-by-side FFmpeg tools.
- [ ] On the real extracted artifact, use `dumpbin /DEPENDENTS` to check final MSVC CRT/STL and sherpa-onnx linkage for each executable. Verify the builder's Microsoft CRT/STL redistribution rights for the exact runtime shipped or linked into those executables. A complete third-party inventory and successful MSVC link do not establish redistribution rights.
- [ ] Run a native Windows uninstall from the CLI and from Settings, confirm that successful helpers clear their own references, and interrupt each helper once to check that a retry retires the old helper folder. Verify obsolete-reference recovery and the guidance for an existing helper folder outside the current temporary folder. Include orphan and foreign journal chunks, a linked journal (refused), a leftover `.broscribe-update-runner.<pid>.tmp` and a similarly named file whose number exceeds `u32::MAX` (kept).
- [ ] On an account whose `%TEMP%` uses a short (8.3) name, run the Windows workspace tests and an uninstall; also hold `%APPDATA%\BroScribe.uninstall-helper.json` open without read sharing during a helper run and confirm the receipt reports it as kept.
- [ ] During the packaged uninstall with the helper reference held open, check the receipt for `Helper reference kept.` and the matching `.details` line.
- [ ] Run the cleanup matcher fixture under Windows PowerShell 5.1 and PowerShell 7. The Rust workspace test checks the fixture against BroScribe’s allowlist. The script tests matcher parity, library protection, interrupted model promotion and receipt bounds.
- [ ] Before calling Windows supported, extract the ZIP on a clean Windows desktop, run setup, confirm the app creates the user Start-menu shortcut and the recording agent registers at logon, and check `doctor`, IPC, two-track synthetic recording and playback, tray, notifications, Credential Manager and uninstall. Record the evidence in [acceptance.md](acceptance.md).

The Linux and Windows archives ship `LICENSE`, `NOTICE`, the complete third-party notices and inventory, and `build-info.json`. The currently pinned Linux and Windows sherpa-onnx inputs link statically. The packages carry their reviewed notices and archive checksums in provenance. The Linux verifier and Windows packager reject linkage to an unshipped sherpa-onnx runtime.

### Upgrade and uninstall

- [ ] From the previous release with synthetic data: queued jobs and journals survive `scripts/update-macos.py`; it refuses while a recording is active, a stopped recording is unsaved, a job runs, the agent runs another build or does not answer, or the app is open; it takes the agent's install admission before unregistering anything and no capture can start until it is released; a forced failure after admission, including when the new login item registers but its agent never starts, rolls back to the previous app and agent, which must prove their build before admission is released; the new agent proves its exact version, build and target; CLI link and MCP registrations work afterwards; the designated requirement is unchanged so permissions persist. Not done yet.
- [ ] The uninstall steps in [install.md](install.md#uninstall) leave no agent, login item, link or registration behind.

Before publishing, run an update and a rollback on an isolated previous-release installation for each supported platform with synthetic data. Record the actual package and runtime results in [acceptance.md](acceptance.md). The automated fixtures exercise the signed feed, redirects, archive staging, staged-file modification and recovery but do not establish a native update on each platform.

Archive installations without a saved inventory use the union of historical Linux or Windows file paths and types. Keep [release_layouts.json](../crates/broscribe-platform/src/release_layouts.json) append-only. When adding, moving, renaming or removing a file in a release, append the complete new layout for that platform and keep every earlier entry. The script suite checks that the packager's current layouts are present. The updater checks an incoming payload against the inventory of the authenticated extraction and saves that inventory after confirmation. Later removal checks its paths, types, modes, sizes and hashes. An interrupted removal can resume from a journaled tombstone. macOS also checks the bundle seal.

## Release workflow

`.github/workflows/release.yml` (`Release`) runs on `v*` tag pushes and manual dispatch (`channel`: `dry-run` default, `stable`, `stable-preview`, or `nightly`). A fast `preflight` job (`ubuntu-24.04`) runs once to check repository hygiene, ShellCheck, shipping-script tests, `Cargo.lock` publish age/checksums, formatting, release identity, a populated `## [X.Y.Z]` section in `CHANGELOG.md` and valid localized updater notes (on tag push), and a monotonic build number strictly above every published stable and nightly GitHub Release (`BROSCRIBE_BUILD_NUMBER_BASE + GITHUB_RUN_NUMBER`). Once `preflight` passes, `build` and `verify` run in parallel across all four native targets (`macos-arm64`, `linux-x86_64`, `linux-aarch64`, `windows-x64`) using the pinned Rust toolchain and SHA-256-verified sherpa-onnx inputs: `verify` runs Clippy, workspace tests, no-Metal/no-dev-feature checks, macOS native menu separator paint, and Windows PowerShell cleanup-matcher tests; `build` compiles, packages, signs, notarizes, and verifies the release archives (with `lld`, `objcopy` `.debug` symbol extraction, and `--max-glibc 2.39` on Linux; `Ninja`, `rust-lld.exe`, `/Brepro`, `.pdb` archiving, and PE import/Authenticode verification on Windows; and workflow-only artifacts `release-symbols-*`, `release-sbom-*`, and failure-only `release-notary-logs-*`—note that workflow artifacts on a public repository are downloadable by signed-in users and never contain secrets). Signing runs under the protected `release-signing` GitHub environment (allowed on `v*` tags and `main`). The build number is the workflow run number plus `BROSCRIBE_BUILD_NUMBER_BASE` (repository variable, default `300000000`), and `preflight` refuses any run whose build number does not strictly exceed every published stable and nightly release; because both channels share `release.yml`, run numbers increase monotonically across both (avoid publishing a nightly while an older stable draft is waiting to be published, or re-stage the draft so the published stable build stays above the nightly build). A matching tag push with `preflight`, `build`, and `verify` green runs the `draft` job on `ubuntu-24.04` (timeout 20 minutes, protected `update-signing` environment, whose deployment policy must allow both `main` and `v*` tags without required reviewers so unattended monthly refreshes can run). Only `draft` and `publish_nightly` have `contents: write` (plus `id-token: write` and `attestations: write` for SHA-pinned `actions/attest-build-provenance`). `draft` compiles the minimal `broscribe-update-sign` binary directly from the reviewed checkout inside the `update-signing` trust boundary, assembles one stable manifest (embedding the localized updater notes via `--release-notes-dir release-notes/X.Y.Z`), binds all four packages and any macOS `.dmg` to the exact `GITHUB_SHA`, `build_number`, and `Cargo.lock` SHA-256, signs and verifies `broscribe-update.json`, generates build-provenance attestations for the release packages, and idempotently stages (reconciling any stale assets on an existing draft) and verifies the draft GitHub Release by name, size, and SHA-256 digest. Staging fails closed if the tag is already published, if duplicate drafts exist for the tag, or if draft status is lost before an edit, stale-asset deletion, or upload (resolve duplicate drafts manually and never publish while `draft` is running). It includes only Developer ID–signed, notarized and stapled macOS packages for team `3CHB92P2NM`. It offers the original Linux tarballs and Windows ZIP. The macOS disk image is never in the manifest. Before signing and again before creating the draft, `release-metadata.py assets` checks the exact asset names (a numeric count would accept a wrong mix): three files per package (archive, `.sha256`, `.provenance.json`) of one build, plus the `.dmg` and `.dmg.sha256` for a notarized macOS build and none for an ad-hoc one, and `broscribe-update.json` exactly when signing succeeded. That is 14 assets for a notarized build (15 with the envelope) and 12 for an ad-hoc preview (13). A half disk image pair, a disk image beside an ad-hoc ZIP or any other file fails the job. The draft notes include the version's changelog section and list the DMG first for macOS and the ZIP as the update payload and alternative download. The owner publishes the draft. The envelope uses its generation time as `published_at` and expires 90 days later, so keep draft review within that window.

Before creating a release tag, use **Actions → Release → Run workflow** with `channel: dry-run` on `main` (required to attach the `release-signing` environment for a signed dry run; dispatching on a feature branch exercises the ad-hoc macOS / unsigned Windows preview paths when secrets are scoped to `release-signing`). Wait for all nine hosted jobs (`preflight`, four `build` jobs, and four `verify` jobs) and download the four package artifacts, checksums and provenance. Check each signing status and confirm both `draft` and `publish_nightly` were skipped (`dry-run` only uploads workflow artifacts; it never publishes or stages a release).

- For macOS, configure `MACOS_CERTIFICATE_P12` and `NOTARY_API_KEY_P8` as base64, and set `MACOS_CERTIFICATE_PASSWORD`, `MACOS_SIGN_IDENTITY` (Developer ID Application), `NOTARY_KEY_ID` and `NOTARY_ISSUER_ID`. The job builds the unsigned bundle and verifies its symbols before the signing step receives any secrets. On every macOS run, ad-hoc or notarized, it then builds and verifies an unsigned test disk image of that bundle (`package-macos-dmg.sh --unsigned` into `target/dmg-unsigned/`, never `dist` or an upload), so a runner difference in `hdiutil` (an unexpected hidden root entry such as `.fseventsd`, or a persistent “Resource busy”) fails a manual dispatch before any tag. The signing step sets `BROSCRIBE_NOTARY_TIMEOUT=30m` for each of the two notarizations, and the macOS build job's 210-minute limit leaves room for the build and both bounded submissions (the other build jobs keep 150, `verify` jobs use 120, and `preflight`, `draft`, and `publish_nightly` use 20). The signing step uses umask 077 for the temporary keychain and signing secrets, then umask 022 for signing, notarizing and packaging. `MACOS_SIGN_IDENTITY` reaches both `sign-macos.sh` and `notarize-macos.sh`, which signs the disk image with it. After notarization the step verifies the ZIP and then the disk image (`--dmg … --compare-zip … --codesign --require-stapled`) against the final provenance. It deletes the temporary keychain at exit. Without credentials, the job signs ad hoc and uploads a clearly labeled preview ZIP and fails if any disk image exists. Never publish that ZIP as the macOS release.
- For Windows, optional `WINDOWS_CERTIFICATE_PFX` (base64) and `WINDOWS_CERTIFICATE_PASSWORD` enable Authenticode and signature verification before archiving. When signing, set the optional repository variable `WINDOWS_TIMESTAMP_SERVER` to the URL of your Authenticode timestamp service. A configured timestamp must verify. Without this variable, signatures are untimestamped and the uploaded artifact label and draft notes say so. Without the certificate and password, the artifact and draft identify the build as unsigned. Partial or failing credentials fail the relevant job.

### Automated release preparation and tagging

Release version bumps, `Cargo.lock` workspace updates, `CHANGELOG.md` generation, PR creation and post-merge `vX.Y.Z` tagging are automated by `scripts/prepare-release.py`, `scripts/release-auth.py`, `.github/workflows/release.yml` (`Release`), and `.github/workflows/tag-release.yml` (`Auto-tag release`; the preparation jobs and `tag-release.yml` use zero actions and stdlib Python 3 only):

1. **Open the release PR (`.github/workflows/release.yml`):** Run **Actions → Release → Run workflow** on `main` with `channel: stable` (or `channel: stable-preview` to preview the version and changelog in the job summary without touching branches; choose `bump`: `auto`/`patch`/`minor`/`major`, optional explicit `version`, or `overwrite_existing_branch` to regenerate an already-open `release/vX.Y.Z` PR from `main` using `--force-with-lease`). The `prepare_plan` job stays read-only with no secrets; `prepare_pr` runs under the `release-automation` environment (never touching `release-signing` or `update-signing`, and skipping the build/publish jobs), updates only `Cargo.toml`, workspace entries in `Cargo.lock` (third-party dependencies untouched), `CHANGELOG.md` (preserving any hand-written `[Unreleased]` text, grouping user-facing commits since the latest `v*` tag, filtering internal `ci`/`docs`/`test`/`chore` changes unless breaking or security-related, and updating compare links), and starter notes in `release-notes/X.Y.Z/{en,pt-BR,fr}.md`, runs `scripts/check-repo-hygiene.py` and `scripts/check-publish-age.py Cargo.lock`, pushes `release/vX.Y.Z`, and opens/updates the PR. Because it pushes with the automation credential rather than `GITHUB_TOKEN`, **BroScribe CI** runs automatically on the PR.
2. **Review, approve and squash-merge:** Review the PR (in line with `AGENTS.md`, a maintainer approves the current head of bot-authored PRs), review `CHANGELOG.md` for the GitHub draft and finish all three localized files for the in-app updater, wait for green **BroScribe CI**, and click **Squash and merge**.
3. **Auto-tag on green `main` CI (`.github/workflows/tag-release.yml`, `Auto-tag release`):** Triggers automatically via `workflow_run` when a **push** `ci` workflow run (**BroScribe CI**) finishes cleanly on `main`. (If a manual `ci` dispatch passes instead and `main` still points at the release bump, dispatch **Auto-tag release** manually with `allow_non_bump` left off; use `allow_non_bump` only for authorized recovery, since the `v* release tags` ruleset blocks tag deletion with zero bypass actors—either prepare a new patch version or follow your repository's authorized ruleset recovery procedure before re-tagging.) Its read-only `check` job fetches the exact CI-verified `main` SHA and its parent, confirms the SHA is on `main` and, before tagging, requires a successful push or dispatch on that SHA with all eight CI jobs green, including the Windows release link, requires that the commit actually bumped `[workspace.package].version` on automated runs (failing loudly if a bumped commit has a missing dated changelog or mismatched `Cargo.lock`), verifies that `[workspace.package].version` matches every workspace crate in `Cargo.lock`, that `CHANGELOG.md` contains a dated `## [X.Y.Z] - YYYY-MM-DD` section with visible release notes, that the three localized updater files pass validation, and that neither tag `vX.Y.Z` nor a published release `vX.Y.Z` already exists. Only when ready does the serialized `tag` job (`concurrency: tag-release-write`) enter the `release-automation` environment (requesting `contents:write` only), re-check all remote `v*` tags to prevent out-of-order pushes, and push annotated tag `vX.Y.Z` on that exact SHA—automatically triggering `.github/workflows/release.yml` to build, verify, sign, notarize, and stage the draft release.
4. **Local CLI fallback.** Maintainers can also run `python3 scripts/prepare-release.py plan`, `python3 scripts/prepare-release.py apply --verify-cargo --open-pr`, and `python3 scripts/prepare-release.py tag` locally using their own `gh` login. Publishing a tag requires a GitHub origin and a single push URL for that same repository. Use `tag --no-push` for a local tag only.

Configure the protected `release-automation` GitHub Environment (deployment branch policy: `main` only, no required reviewers so post-merge tagging runs unattended) with **either**:

- **GitHub App (recommended, non-expiring):** Install an organization-owned GitHub App (`BroScribe Release Bot`) on `BroToolbox/BroScribe` only, with **Contents: Read and write** and **Pull requests: Read and write** (and mandatory read-only Metadata). Store its numeric ID in `RELEASE_APP_ID` and PEM private key (raw or base64) in `RELEASE_APP_PRIVATE_KEY`. `scripts/release-auth.py` signs the RS256 JWT with `openssl`, refuses HTTP redirects while carrying credentials, mints a repo-scoped installation token with the job's minimal permissions, masks it, and revokes it on exit/cancellation. Keep the `v* release tags` ruleset with zero bypass actors (it protects deletion, update and non-fast-forward while allowing creation of new `v*` tags). Because the App holds write access to `BroToolbox/BroScribe` (including creating `v*` tags and merging PRs once CI is green), treat `RELEASE_APP_PRIVATE_KEY` with the same operational care as a maintainer credential and keep `release-automation` restricted to `main`.
- **Fine-grained PAT (alternative):** Create a fine-grained token scoped solely to `BroToolbox/BroScribe` with **Contents: Read and write** and **Pull requests: Read and write**, and store it in `RELEASE_AUTOMATION_TOKEN` (renew before expiry).

### On-demand nightly pre-releases

To let early testers try features merged to `main` before the next stable release, run **Actions → Release → Run workflow** on `main` with `channel: nightly`:

- Runs the same `preflight`, four-platform `build` (`release-signing`), and four-platform `verify` jobs as a stable release.
- Runs `publish_nightly` (20-minute timeout, `update-signing` environment, `BroToolbox/BroScribe` default branch only): requires a notarized macOS build (`macos-arm64-notarized`, refusing ad-hoc previews) and `UPDATE_SIGNING_KEY`, builds `broscribe-update-sign`, generates automatic notes since the latest `v*` tag (`scripts/prepare-release.py nightly-notes`), passes them to the manifest via `--release-notes-file`, assembles and signs `broscribe-update.json` with `"channel": "nightly"` and URLs under `.../releases/download/nightly/...`, attests the archives, verifies `GITHUB_SHA` is on `origin/main` and never moves the `nightly` tag or build number backwards (protecting against stale workflow re-runs), refuses draft or non-prerelease releases tagged `nightly`, and updates the rolling GitHub **Pre-release** (`--prerelease`).
- On initial nightly publication, creates the annotated `nightly` tag and pre-release before uploading packages and `broscribe-update.json` (so an interrupted first run can leave an empty pre-release until retried). On subsequent rolling updates, uploads only missing or changed package archives before replacing `broscribe-update.json` (never clobbering digest-matching live packages on retry, attempting verified restoration of the backed-up envelope if replacement fails, and emitting an explicit error if restoration cannot be verified), moves annotated tag `nightly` with `--force-with-lease`, and only then deletes stale assets from the previous nightly build with REST-recheck recovery.
- Because GitHub's `/releases/latest` and `.github/workflows/refresh-update.yml` ignore pre-releases, stable installations are never affected. Nightly envelopes expire after 90 days and are not renewed by `refresh-update.yml`; dispatch a fresh nightly build to issue a renewed envelope. Testers can download from the `nightly` pre-release page or switch channels in **Settings → Updates → Release channel → Nightly** (or `broscribe update settings set --channel nightly`). When the next stable release is published with a higher build number, switching back to **Stable** upgrades cleanly in-app.

### Provision a release update key

The repository already has its key (below); these steps are only for a new repository. To replace the current key, follow the rotation below. On macOS or Linux, create the seed on a trusted workstation with the release CLI. The command prints the public key and key ID. Add the public key to `crates/broscribe-core/release-keys.txt`, keep the seed in your password manager, and delete the local temporary seed after provisioning. Keep the seed out of the repository.

```sh
seed_dir="$(mktemp -d)"
seed="$seed_dir/release.seed"
BROSCRIBE_DATA_DIR="$seed_dir/profile" broscribe --json update release-key new --out "$seed"
base64 < "$seed" | tr -d '\r\n' | gh secret set UPDATE_SIGNING_KEY --env update-signing --repo BroToolbox/BroScribe
```

The current release key (key_id `8f2ce0c9193a3cc6`, created 2026-11-25) is already in `crates/broscribe-core/release-keys.txt`, and its seed is kept in the owner's password manager. The workflow exposes `UPDATE_SIGNING_KEY` only to the final signing step after builds and verification, decodes it to a temporary mode-0600 file, deletes the file and verifies the result with the compiled key before staging the envelope. If the secret is absent, the workflow logs that signing was skipped and creates the draft without the envelope.

### Rotate an established release update key

1. Generate the new seed and store it securely. Add its public key to `crates/broscribe-core/release-keys.txt` alongside the old public key. Publish a stable transition release for all supported platforms with both public keys compiled in. Keep `UPDATE_SIGNING_KEY` on the **old** seed through the transition so old clients can authenticate that release, including during monthly envelope refreshes.
2. Allow at least 90 days after publishing the transition release, and confirm that supported installations have upgraded or have a documented manual route to the transition build. Offline clients can miss the transition regardless of the waiting period. Then switch `UPDATE_SIGNING_KEY` to the new seed. Clients still on the old key alone need the authenticated transition archive or a manually verified newer release.
3. Once there is a stable envelope signed by the new key and the refresh workflow has successfully verified and renewed it, a later release may remove the old public key. Keep both public keys on the refresh workflow's branch until the currently published envelope can be verified with the new key alone.

The envelope format accepts multiple signatures. Release and refresh CI each sign with the single `UPDATE_SIGNING_KEY` secret, which is sufficient for this sequence.

Keep the published release's assets editable and keep `UPDATE_SIGNING_KEY` scoped strictly to the protected `update-signing` environment (remove any legacy repository-level `UPDATE_SIGNING_KEY` secret after migrating it into `update-signing` so no unprotected workflow can read it). **Refresh the stable update envelope** (`.github/workflows/refresh-update.yml`) runs monthly on the default branch under the `update-signing` environment. It checks `Cargo.lock` publish age first, then builds only the minimal `broscribe-update-sign` tool from `broscribe-updates` (no ML runtimes or native archive download) on `macos-15`. It authenticates the latest published stable release's envelope against the compiled release keys, even if its validity window has ended, and preserves any `release_notes` carried in that authenticated manifest. It checks all four archives and their checksum and provenance files. It verifies the macOS checksum sidecar for both the notarized release and the ad-hoc preview. A notarized macOS release must have exactly its `.dmg` and `.dmg.sha256` (an ad-hoc preview none); after the ZIP has matched the authenticated envelope, the workflow runs the full disk image check against that ZIP (`--dmg … --compare-zip … --codesign --require-stapled`) before it emits any manifest. A substituted disk image is rejected if its signer, stapled ticket, layout or app differs from the envelope-authenticated ZIP, even when its checksum and provenance were rewritten to match. A different disk image that is validly signed by the team, notarized and holds the identical app would pass: the disk image's own digest is not in the signed envelope. Changing the ZIP and the disk image together fails, because the ZIP no longer matches the envelope. With `--allow-missing-baseline` (the manual bootstrap), there is no envelope to authenticate the ZIP, so the disk image is compared with an unauthenticated ZIP; the team pin, the tickets and Gatekeeper still apply. No release was published before disk images, so there is no notarized release without one to accept; keep this rule unless such a release is ever published. Each Linux and Windows archive must match one complete published file layout in `crates/broscribe-platform/src/release_layouts.json`. Keep historical layouts when adding a new one. Historical Windows releases published before signing provenance (such as `v0.4.0`) omit `signing` and are accepted only during refresh when no packaged executable carries a PE security directory; new release drafts always require explicit Windows signing metadata. The workflow requires the manifest to match the authenticated one except for the two dates. An ad-hoc macOS preview stays out of the update feed. After upload it downloads and verifies the replacement. On a failed upload or verification it attempts to restore the authenticated previous envelope and fails the run.

The workflow fails when `UPDATE_SIGNING_KEY` is missing. A release without an envelope also fails unless the owner runs **Run workflow** with **Bootstrap an unsigned release after manually verifying its assets** enabled. Use that option only after verifying the published assets yourself.

GitHub disables scheduled workflows on public repositories after 60 days without repository activity. Re-enable the schedule or run the workflow by hand before the envelope's 90-day expiry. [GitHub Actions schedule documentation](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#schedule)

Protect the `v*` tags with a repository ruleset. Withdrawing the latest release makes clients that have seen its build report `update_feed_rollback` when they encounter an older signed release. Ship a higher build to restore updates for those clients.


### Builder paths in release artifacts

The macOS bundler and desktop packager remap both the supplied and symlink-resolved forms of the checkout, Cargo target directory, Cargo home, user home and `RUNNER_TEMP` when set. The verifiers check both spellings. They skip the explicit home prefix when it contains a pinned third-party source tree. On GitHub's macOS runner, `/Users/runner` contains the sherpa-onnx and ONNX Runtime paths in the pinned archive. The generic scan still rejects other paths in that home, including the checkout and Cargo directories. Pass `--forbid <path>` for any additional build root. Explicitly forbidden paths are checked before masking upstream paths.

Generic prefixes require a path component ending at a separator or a string boundary, so both `/Users/runner/` and a standalone `/Users/runner` are caught. POSIX paths are case-sensitive, so lowercase `/users/` calendar API routes pass. Windows paths are case-insensitive. The same component rule applies to `/private/tmp/` and `/private/var/tmp/`, including nested paths such as `/private/tmp/private/var/tmp-build/obj`.

The exception list in `third_party/sherpa-onnx/UPSTREAM_PATHS.toml` applies only to native executable contents and macOS DWARF. It lists the project roots in the SHA-256-pinned static libraries. To rederive it after a pin change, fetch all four archives using `fetch.sh` and run the following from `third_party/sherpa-onnx`. Inspect the results for the most specific common source roots. Counted strings include duplicates and archive members the linker may discard.

```sh
shasum -a 256 -c SHA256SUMS
while read -r _ archive; do
    printf '\n%s\n' "$archive"
    tar -tf "$archive" | grep -E '\.(a|lib)$' |
        tar -xOf "$archive" -T /dev/stdin |
        LC_ALL=C strings -a |
        LC_ALL=C grep -Eio '(/(Users|home)/[^/]+/[^/]+/[^/]+/[^/]+/|/k2-fsa/[^/]+/|[a-z]:\\a\\[^\\]+\\[^\\]+\\)' |
        sort | uniq -c
done < SHA256SUMS
```

The owner reviews the exact artifacts and Windows redistribution terms, completes the real-desktop smoke checks on all supported targets, and decides when to publish the draft. Hosted tests exercise the build and archive checks.
