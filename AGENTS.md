# Agent Instructions

The OpenShell desktop compute drivers (Docker, Podman and VM) and the code they share. See
[CONTRIBUTING.md](CONTRIBUTING.md) for tasks and how the repository relates to
`ai-openshell/openshell`.

## Commands

- `mise run ci` runs format check, clippy (`-D warnings`) and the tests.
- `cargo test --workspace` needs `mke2fs` (e2fsprogs 1.43 or newer) for the VM driver's tests.
- `mise run workflows:check` lints the GitHub workflows and the `hack/` scripts; `mise run hack:test`
  tests the pin bump scripts.

## Code conventions

- The crates depend on OpenShell's platform crates through git dependencies pinned to one commit
  in the root `Cargo.toml` and the test workspaces under `tests/`. Move all of the pins together;
  `hack/openshell-rev.sh check` (part of `mise run ci`) fails if they differ. `mise run openshell:bump -- <sha>`
  moves them all.
- `openshell-container-runtime` holds code shared by the drivers; code the gateway or supervisor
  also uses belongs in `ai-openshell/openshell`.
- Every source file carries the SPDX license header; CI checks it.

## Commits

- Use Conventional Commits and sign off every commit (`--signoff`).
- Never mention Claude or any AI agent in commits, pull request descriptions, or issues (no author
  attribution, no Co-Authored-By, no "Generated with" footers).
