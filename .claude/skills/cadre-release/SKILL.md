---
name: cadre-release
description: Publish a release of @cadre-dev/cadre and/or @cadre-dev/framework to npm. Use when the user asks to release, publish, bump version, or tag a new version of cadre or the framework package.
---

# Cadre Release Publishing

| Package | Version location | Trigger | Tag format |
|---------|-----------------|---------|------------|
| `@cadre-dev/cadre` | root `package.json` | GitHub Release via `publish.yml` | `v{VERSION}` |
| `@cadre-dev/framework` | `packages/framework/package.json` | GitHub Release or `framework-v*` tag via `publish-framework.yml` | `framework-v{VERSION}` or `v{VERSION}` |
| `@cadre-dev/runtime-provider-docker` | `packages/runtime-provider-docker/package.json` | GitHub Release or `provider-v*` tag via `publish-providers.yml` | `provider-v{VERSION}` or `v{VERSION}` |

## Automated Release Preparation (`release.yml`)

Trigger the **Prepare Release** workflow via GitHub Actions or CLI:
```bash
gh workflow run release.yml -f target=all -f version=minor
```
This bumps the selected package versions, updates `package-lock.json`, runs typecheck/build/tests, and opens a release PR. After merging the PR, publish a GitHub Release against `main` — all three publish workflows (`publish.yml`, `publish-framework.yml`, `publish-providers.yml`) automatically verify versions, skip already-published versions, dry-run, and publish with GitHub OIDC. npm generates provenance automatically.

The repository must allow GitHub Actions to create pull requests. The preparation
workflow explicitly dispatches CI for its generated branch because pushes using
`GITHUB_TOKEN` do not trigger `push` or `pull_request` workflows. Release branches
are unique per workflow run and are never force-pushed.

## npm Trusted Publishing Setup

Before a new package's first automated release, publish its initial version with
npm's browser authentication; the package must exist to configure a trusted publisher.

In each package's npm settings, configure a [GitHub Actions trusted publisher](https://docs.npmjs.com/trusted-publishers/#for-github-actions):

- Organization or user: `jafreck`
- Repository: `CADRE`
- Workflow filename: the matching `.yml` filename in the table above
- Environment name: `npm`
- Allowed actions: enable direct `npm publish` (staging alone is not enough)

New publisher connections need a successful publish within two days. After verifying
a real publish through GitHub Actions (a dry run doesn't verify authentication), select
**Require two-factor authentication and disallow tokens** under **Publishing access**
for each package, then revoke any old automation tokens that are no longer used.
The workflows do not need an npm token secret.

## Release `@cadre-dev/cadre`

1. Bump version, create PR, merge:
   ```bash
   git checkout main && git pull && git checkout -b release/v{VERSION}
   # Update "version" in package.json and package-lock.json
   git add package.json package-lock.json
   git commit -m "chore: bump version to {VERSION}"
   git push -u origin release/v{VERSION}
   gh pr create --title "chore: release v{VERSION}" --body "Bump @cadre-dev/cadre to {VERSION}"
   # Wait for CI, then merge
   gh pr merge {PR_NUMBER} --squash
   ```

2. Verify version on main, then create GitHub Release:
   ```bash
   git checkout main && git pull
   git show HEAD:package.json | grep '"version"'  # Must show {VERSION}
   gh release create v{VERSION} --title "v{VERSION}" --generate-notes --target main
   ```

3. Monitor: `gh run list -L 3`

## Release `@cadre-dev/framework`

1. Bump version, create PR, merge:
   ```bash
   git checkout main && git pull && git checkout -b release/framework-v{VERSION}
   # Update "version" in packages/framework/package.json
   git add packages/framework/package.json
   git commit -m "chore: bump framework version to {VERSION}"
   git push -u origin release/framework-v{VERSION}
   gh pr create --title "chore: release framework v{VERSION}" --body "Bump @cadre-dev/framework to {VERSION}"
   gh pr merge {PR_NUMBER} --squash
   ```

2. Verify version on main, then tag:
   ```bash
   git checkout main && git pull
   git show HEAD:packages/framework/package.json | grep '"version"'  # Must show {VERSION}
   git tag framework-v{VERSION}
   git push origin framework-v{VERSION}
   ```

3. Monitor: `gh run list -L 3`

## Release both together

Combine version bumps into one PR. After merge:
```bash
git checkout main && git pull
git show HEAD:package.json | grep '"version"'
git show HEAD:packages/framework/package.json | grep '"version"'
# Both must match. Then:
git tag framework-v{VERSION} && git push origin framework-v{VERSION}
gh release create v{VERSION} --title "v{VERSION}" --generate-notes --target main
```

## Fixing a bad tag

```bash
git push origin :refs/tags/{TAG_NAME}
git tag -d {TAG_NAME}
# If there's a GitHub Release: gh release delete {TAG_NAME} --yes
# Fix version, commit, merge, pull, verify, re-tag
```
