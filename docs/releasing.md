# Releases

[Project](../README.md) · [Development](development.md)

## Branches and versions

`main` is the default branch and contains the maintained source. Use short-lived branches for changes and merge reviewed work into `main`.

Use semantic versions in `Cargo.toml` and `Cargo.lock`. A release tag is `v` followed by that exact version, such as `v0.1.0`. Published tags and assets are immutable: correct a faulty release with a new version, not a replaced ZIP.

Keep current release notes in [CHANGELOG.md](../CHANGELOG.md). Describe observable changes and known limits, without copying development logs.

## Prepare

1. Update the version and release notes. Keep dependency and runtime notices current.
2. Run the [development checks](development.md#checks) and inspect affected interfaces with real hardware.
3. Confirm the README's CPU, Windows, macOS and sensor requirements match the build. Do not claim untested hardware as verified.
4. Commit and push to `main`. Tag that exact commit and push only the new tag.

```powershell
git tag -a v0.1.0 -m "Rigometry 0.1.0"
git push origin v0.1.0
```

Replace the example with the next actual version. Never reuse an existing tag.

## Automated package

The CI workflow runs on pull requests, on pushes to `main` and on version tags; other branches can be run by hand from the Actions page. A version tag must match the manifest before the build proceeds. Formatting, Clippy, tests, native verification, package checks and dependency advisories must all pass.

For tags, the workflow uploads the verified Windows and macOS ZIPs and their checksums to a **draft GitHub Release**. The package includes the executable, user guide, license inventory, original third-party notices and per-file checksums. Hardware reports and local audit logs are excluded.

The build job has read-only repository access. A separate job receives release-write permission only after the checks pass. Third-party workflow actions are pinned to commit IDs.

## Publish

Open the draft in [Releases](https://github.com/marlonka/Rigometry/releases). Confirm its commit, asset names, checksum, compatibility notes and distribution permissions. The assets must keep [what installed copies expect](#what-installed-copies-expect).

Publish the draft when it is ready for users; mark preview builds as pre-releases. Creating or publishing a release does not change repository visibility. The workflow does not automatically make a draft public.

## What installed copies expect

From 0.5.0 on, installed copies update themselves from the latest published release. A release that breaks one of these rules is not offered, or not installed, by the copies people already have, and they cannot be told otherwise:

- The repository stays at `marlonka/Rigometry`. Downloads from any other address are refused.
- The tag is `v` and three plain numbers, such as `v0.6.0`, and it is the release GitHub reports as latest. Drafts and pre-releases are ignored.
- The Windows ZIP is named `Rigometry-<version>-windows-x64-<build time>Z.zip`, as `scripts/package.ps1` names it, or `Rigometry-<version>-windows-x64.zip`. The Mac ZIP is named `Rigometry-<version>-macos-universal.zip`.
- Both ZIPs are uploaded to the release itself, so that GitHub publishes a SHA-256 digest for each. A download without a digest, or larger than 256 MiB, is not installed.
- The Windows ZIP holds a folder `Rigometry` with `Rigometry.exe`, and `SHA256SUMS.txt` lists `Rigometry.exe`: that file marks a folder as a Rigometry package whose other files are updated too. The Mac ZIP holds one folder with `Rigometry.app`, whose program is `Contents/MacOS/rigometry` and whose signature passes `codesign --verify --strict`.
- The program answers `--version` with `Rigometry <version>` and exit code 0 within 30 seconds, without a graphics session.
- The release notes begin with the list of changes. The app shows what comes before the `**Windows:**` paragraph.

The rules are in `src/update.rs`; its tests in `src/update/tests.rs` name the accepted and refused forms. To change one, first ship a version that accepts both the old and the new form.

## Local package

```powershell
cargo build --release --locked
$package = & .\scripts\package.ps1 -PackageName Rigometry-local
& .\scripts\verify-package.ps1 -PackagePath $package.Package -ArchivePath $package.Archive
```

Packaging uses an explicit file list, refuses an existing output directory and checks the executable version. The verifier checks every manifest entry and ZIP byte stream. Use a new package name for another build.

The executable is unsigned. Checksums establish file integrity, not publisher identity. Do not disable Windows security controls as an installation step.