# desktop

The OpenShell desktop compute drivers: Docker, Podman and VM, with the code they share
(`openshell-container-runtime`) and the VM runtime build scripts. They were moved from
[ai-openshell/openshell](https://github.com/ai-openshell/openshell) with their history, from the
v0.1.11 release; `hack/migration/FREEZE` records the commit. An optional, experimental driver for
Docker Sandboxes (`sbx`) microVMs was added after the move.

The crates depend on OpenShell's platform crates (`openshell-core`, `openshell-driver-sdk`,
`openshell-driver-launch` and others) through git dependencies pinned to one OpenShell commit in the
root `Cargo.toml`. The gateway launches the drivers as separate processes (see each driver's README).

```sh
cargo build --workspace
cargo test --workspace
```

The VM driver's tests build ext4 images and need `mke2fs` (e2fsprogs 1.43 or newer).

## Drivers

| Crate | Sandbox | Selected by |
|---|---|---|
| [`openshell-driver-docker`](crates/openshell-driver-docker/README.md) | Docker container | launched by the gateway (`compute_driver = "docker"`) |
| [`openshell-driver-podman`](crates/openshell-driver-podman/README.md) | Podman container | launched by the gateway (`compute_driver = "podman"`) |
| [`openshell-driver-vm`](crates/openshell-driver-vm/README.md) | libkrun microVM | launched by the gateway (`compute_driver = "vm"`) |
| [`openshell-driver-sbx`](crates/openshell-driver-sbx/README.md) | Docker Sandboxes (`sbx`) microVM, optional | started by the operator, selected as an extension driver (`compute_driver = "sbx"`, `socket_path`) |

The `sbx` driver needs `sbx` and KVM, so CI builds, lints and unit-tests it with the rest of the
workspace but does not run it; there is no conformance matrix row for it.

## CI

`ci.yml` checks the license headers, runs `cargo fmt`, `cargo clippy` and `cargo test`, and lints the
workflows. `driver-build-test.yml` builds the Docker and Podman drivers as OpenShell builds its release
binaries (in the flake's dev shell, with its cross toolchains) for x86_64 and aarch64 Linux and for
aarch64 macOS. It then runs OpenShell's conformance suite on OpenShell's tmachine, with the drivers
built here replacing the ones in OpenShell's packaged gateway: the Docker driver on
`ubuntu-docker-rootful` with the deb, and the Podman driver on `fedora-podman-rootful` and
`fedora-podman-rootless` with the rpm. The packaged gateway launches the replaced driver from
`/usr/libexec/openshell`.

Nothing from OpenShell is built here. The gateway packages, the runtime images and
`openshell-conformance` come from OpenShell's published test-inputs bundle
(`ghcr.io/ai-openshell/openshell/test-inputs:<sha>`, which does not expire), and tmachine is checked
out at the same commit. That commit is the one the drivers build against, read from `Cargo.toml` by
`hack/openshell-rev.sh`; see [OpenShell versions](CONTRIBUTING.md#openshell-versions).
