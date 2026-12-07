# Release procedure

During v0.x, `detritus-protocol`, `detritus-client`, and `detritus-server`
share a version. In GitHub Actions,
[Build Workspace Crates](.github/workflows/publish-workspace.yaml) builds the
archives, [Trusted Crate Publisher](.github/workflows/trusted-publish-workspace.yaml)
publishes them to crates.io, and [release](.github/workflows/release.yml)
attaches prebuilt binaries.

## Prerequisites

- Check that the crates.io account behind `CRATES_IO_API_TOKEN` owns all three
  crates with `cargo owner --list <crate>`.
- Store `CRATES_IO_API_TOKEN` as a GitHub Actions **environment secret** in the
  `simit-crates-io` environment restricted to the protected `trunk` branch (the
  trusted publisher forbids repository- and organization-level publishing
  credentials). Supply the existing credential via stdin or the secret manager,
  never in a commit or command-line argument.
- Set the `SIMIT_PUBLISHER_REVISION` repository variable to the trusted
  publisher's immutable Simit commit. Without it, publish jobs stop
  at the "Require independently qualified publisher engine" step.
- Match the signing key to `keys/maintainers.gpg`. Run
  `simit release trust check` before creating a tag.
- For aggregate CI and coordinated publishing in `simit.toml`, use Simit
  0.19.0 or newer with the versioned-dev-dependency ordering fix.
  `simit release plan --workspace` must order protocol → server → client because
  the client's packaged dev-dependency requires the new server version.
  Check generated workflows with
  `simit init ci --platform github --check --diff`.
- Start on clean `trunk`. Push the tag only after CI and Coverage pass on the
  exact release commit.

## Prepare and validate

1. Bump all three `crates/*/Cargo.toml` package versions and every versioned
   sibling path dependency, including dev-dependencies. Refresh `Cargo.lock`.
   Nix package and docs versions come from the server manifest.
2. Move unreleased changelog entries into a dated release and add a fresh
   `Unreleased` section. Include migration notes for breaking public
   dependency or API changes.
3. Regenerate the workflows after changing versions or CI policy:

   ```sh
   simit init ci --platform github
   simit init ci --platform github --check --diff
   simit release trust check
   ```

4. Run the release gates in the pinned Nix environment:

   ```sh
   nix develop -c treefmt --ci
   nix flake check --no-update-lock-file --keep-going --print-build-logs
   nix develop -c cargo clippy --workspace --all-targets --all-features --locked -- --deny warnings
   nix develop -c cargo test --workspace --all-features --locked -j 4
   nix develop .#docs -c cargo doc --workspace --no-deps --all-features --locked
   nix develop .#msrv -c cargo check --workspace --all-targets --all-features --locked
   nix develop -c cargo audit
   nix develop -c cargo deny check
   nix develop -c bash scripts/coverage.sh
   ```

   Each crate needs at least 90% handwritten production-line coverage. Also run
   the isolated no-default-feature tests in [README.md](README.md).

5. Inspect each `cargo package -p <crate> --list` result for the README, license,
   source, examples, tests, and protocol build inputs. Verify unpublished sibling
   archives in the pinned Cargo's temporary workspace registry:

   ```sh
   nix develop -c cargo package --workspace --all-features --allow-dirty --locked
   nix develop -c cargo publish --workspace --all-features --dry-run --allow-dirty --locked
   ```

   Individual registry dry-runs for a dependent need the new sibling versions
   to be available. The publisher repeats these checks just before uploading
   each crate in dependency order.

6. Commit and push to `trunk`. Wait for GitHub CI and Coverage to pass on that
   commit:

   ```sh
   git push origin trunk
   gh run list --repo caniko/rs-detritus
   gh run watch <run-id> --repo caniko/rs-detritus --exit-status
   ```

## Tag and publish

Use a signed, annotated **bare semver** tag: `0.2.0`, not `v0.2.0`.

```sh
git tag -s X.Y.Z -m "Release X.Y.Z" -m "Validated workspace tests, coverage, MSRV, docs, dependency policy, and package contents."
git verify-tag X.Y.Z
git push origin X.Y.Z
```

The publisher verifies the tag against the pinned maintainer key and checks
that Cargo versions match. It runs required gates before any upload, packages
and dry-runs each crate before uploading it, and holds dependent jobs until
prerequisites appear on crates.io. Crate uploads run in dependency order within
a release, and newer runs do not automatically cancel an in-progress run in the
same concurrency group.

The same tag builds `release-bundle` on `x86_64-linux` and `aarch64-darwin` and
attaches static musl Linux archives, the Apple Silicon macOS archive,
`SHA256SUMS.txt`, and its minisign signature `SHA256SUMS.txt.minisig` to the
GitHub release. Verify the manifest with
`minisign -Vm SHA256SUMS.txt -p keys/minisign.pub`. Since
`cargo binstall detritus-server` downloads these assets,
`simit binstall sync --check` must pass before tagging; `simit release verify`
enforces the same metadata.

Watch [GitHub Actions](https://github.com/caniko/rs-detritus/actions) until every
publish job succeeds. Verify each exact version on crates.io and then docs.rs:

```sh
for crate in detritus-protocol detritus-server detritus-client; do
  curl -fsS "https://crates.io/api/v1/crates/$crate/X.Y.Z" \
    | jq -r '.version | [.crate, .num, .yanked] | @tsv'
done
```

Docs build asynchronously. Check `https://docs.rs/<crate>/X.Y.Z` and its build
status before calling the docs release complete.

## Recovery

- After a transient failure, rerun failed jobs on the original signed-tag
  `publish-workspace.yaml` run (`publish-workspace.yaml` triggers on tag pushes
  only and cannot be manually dispatched). If the trusted publisher fails after
  the tag build succeeds—leaving no failed jobs on the original tag run—use
  **Re-run all jobs** on that original `publish-workspace.yaml` run. Note that
  rerunning executes the original tagged revision, not a later workflow fix on
  `trunk`. The publisher accepts already-published versions only if archive
  checksums match the intended release. Rerun `release.yml` for its own
  failures.
- Never move a published tag. If a release ships broken code, prepare a new
  version. Consider consumers before yanking a broken version.
- If the token expires or is revoked, rotate `CRATES_IO_API_TOKEN` in the
  `simit-crates-io` environment (restricted to the protected `trunk` branch)
  from its authoritative credential source, then rerun the failed publication.
