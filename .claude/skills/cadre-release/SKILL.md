---
name: cadre-release
description: Publish a release of @cadre-dev/framework and/or @cadre-dev/runtime-provider-docker to npm. Use when the user asks to release, publish, bump version, or tag a new version of the framework or provider packages.
---

# CADRE Framework Release Publishing

| Package | Version location | Trigger | Tag format |
|---------|-----------------|---------|------------|
| `@cadre-dev/framework` | `packages/framework/package.json` | GitHub Release or `framework-v*` tag via `publish-framework.yml` | `framework-v{VERSION}` |
| `@cadre-dev/runtime-provider-docker` | `packages/runtime-provider-docker/package.json` | GitHub Release or `provider-v*` tag via `publish-providers.yml` | `provider-v{VERSION}` |

The `@cadre-dev/cadre` issue-to-PR software factory is released separately from [`jafreck/cadre-factory`](https://github.com/jafreck/cadre-factory).

## Automated Release Preparation (`release.yml`)

Trigger the **Prepare Release** workflow via GitHub Actions or CLI:
```bash
gh workflow run release.yml -f target=framework -f version=minor
```
This bumps the selected package versions, updates `package-lock.json`, runs typecheck/build/tests, and opens a release PR. After merging the PR, publish a GitHub Release against `main` — `publish-framework.yml` and `publish-providers.yml` automatically verify versions, skip already-published versions, dry-run, and publish with GitHub OIDC.

## npm Trusted Publishing Setup

In each package's npm settings, configure a [GitHub Actions trusted publisher](https://docs.npmjs.com/trusted-publishers/#for-github-actions):

- Organization or user: `jafreck`
- Repository: `CADRE`
- Workflow filename: the matching `.yml` filename in the table above
- Environment name: `npm`
- Allowed actions: enable direct `npm publish`

## Release `@cadre-dev/framework`

1. Bump version, create PR, merge:
   ```bash
   git checkout main && git pull && git checkout -b release/framework-v{VERSION}
   npm version {VERSION} --no-git-tag-version -w packages/framework
   npm install --package-lock-only
   git add package-lock.json packages/framework/package.json
   git commit -m "chore: bump framework version to {VERSION}"
   git push -u origin release/framework-v{VERSION}
   gh pr create --title "chore: release framework v{VERSION}" --body "Bump @cadre-dev/framework to {VERSION}"
   gh pr merge {PR_NUMBER} --squash
   ```

2. Verify version on main, then tag:
   ```bash
   git checkout main && git pull
   git show HEAD:packages/framework/package.json | grep '"version"'
   git tag framework-v{VERSION}
   git push origin framework-v{VERSION}
   ```

3. Monitor: `gh run list -L 3`
