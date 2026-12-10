# openshell-driver-sbx

An optional, experimental compute driver whose sandboxes are
[Docker Sandboxes](https://docs.docker.com/ai/sandboxes/) (`sbx`) microVMs. It implements the
[`ComputeDriver`](https://github.com/ai-openshell/openshell/blob/main/proto/compute_driver.proto)
contract and drives `sbx` through its command line.

A sandbox is a real OpenShell sandbox, not a wrapper around `sbx exec`: the stock
`openshell-sandbox` runtime runs inside the microVM, and the stock `openshell-supervisor` runs on the
host, one per sandbox. The supervisor owns the gateway session, the policy, the credentials and the
network proxy, and enforces policy exactly as it does for the other drivers. The workload inside the
microVM is confined by the runtime (Landlock, seccomp, socket virtualization), not by `sbx`.

```text
openshell CLI --> gateway --(unix socket, ComputeDriver)--> openshell-driver-sbx
                    ^                                           |  sbx create / run -d / cp / exec / port
                    | gRPC session (policy, relay)              v
              openshell-supervisor (host, one per sandbox) ==TLS, pinned CA==> 127.0.0.1:<published port>
                                                                   ==> sbx microVM: openshell-sandbox
                                                                       (root, drops to the capability-free
                                                                       uid 1000) --> workload
```

## Requirements

- Linux with KVM and `sbx` (tested with v0.54.1) on the `PATH` or named by `sbx_path`. Docker
  sign-in is not needed for local sandboxes.
- The sbx daemon running and its global network policy initialised (`sbx policy init`). The driver
  never changes sbx settings or policies.
- `openshell-supervisor` and `openshell-sandbox` binaries built from the same OpenShell commit as the
  gateway (`supervisor_path`, `sandbox_runtime_path`). The runtime must be a Linux binary for the
  guest's architecture.
- A guest with `python3`, `sha256sum`, `install` and `grep`. The sbx `shell` kit has them.

## How the gateway selects it

The gateway at the pinned OpenShell commit launches only the `docker`, `podman` and `vm` drivers
itself, from a fixed list. Any other driver name is an extension driver: the gateway connects to a
Unix socket and does not start anything. The sbx driver therefore runs as a separate process that the
operator starts (a systemd unit, a wrapper script), with the gateway's own configuration file:

```toml
[openshell.gateway]
compute_driver = "sbx"

[openshell.drivers.sbx]
socket_path = "/run/openshell/sbx.sock"       # read by the gateway and the driver
grpc_endpoint = "http://127.0.0.1:8080"       # where the host supervisors reach the gateway
state_dir = "/var/lib/openshell/sbx-driver"
supervisor_path = "/usr/local/libexec/openshell/openshell-supervisor"
sandbox_runtime_path = "/usr/local/libexec/openshell/openshell-sandbox"
cpus = 2
memory = "2Gi"
```

```shell
openshell-driver-sbx --config /etc/openshell/gateway.toml          # serve
openshell-driver-sbx --config /etc/openshell/gateway.toml preflight # check sbx, binaries, endpoint
```

Start the driver before the gateway. The driver runs as the user that owns the sbx sandboxes (sbx
keeps its state in that user's home), not as root. Making the gateway launch the driver itself needs
a registration for the name `sbx` in `openshell-gateway` (a `LocalDriver` value and a factory next to
the VM one) and a launch-protocol `serve` command here. That is a change in `ai-openshell/openshell`
and is not part of this crate.

## Configuration

The table is `[openshell.drivers.sbx]`. Unknown keys are rejected. `socket_path`,
`allow_driver_config` and `resource_admission` are read by the gateway too and mean what they mean
for every driver.

| Key | Default | Meaning |
|---|---|---|
| `socket_path` | none (required to serve) | Unix socket the gateway connects to. `--bind-socket` overrides it. |
| `sbx_path` | `sbx` | The `sbx` binary. |
| `name_prefix` | `osh-sbx-` | Every sbx sandbox the driver creates is named `<prefix><sandbox id>`, and it only ever touches sandboxes with this prefix. 3 to 24 characters. |
| `state_dir` | `$XDG_STATE_HOME/openshell/sbx-driver` | Private state: supervisor auth bundles, runtime descriptors, logs. Created `0700`. |
| `grpc_endpoint` | none (required) | Gateway endpoint the host supervisors dial. `host.openshell.internal`, `host.docker.internal` and `host.containers.internal` are mapped to `127.0.0.1`. |
| `tls_ca` | none | Gateway CA file for an `https://` endpoint. |
| `supervisor_path` | none (required) | Host `openshell-supervisor`. |
| `sandbox_runtime_path` | none (required) | `openshell-sandbox` copied into each microVM (skipped when the guest already has the same bytes). |
| `kit` | `shell` | Built-in agent or kit reference every sandbox is created from. |
| `template` | none | Image passed to `sbx create --template` when a request names none. |
| `allow_image_override` | `false` | Let a request name its own image (an sbx template). Otherwise any image other than the default is refused. |
| `cpus`, `memory` | sbx's own sizing | Default vCPUs and memory (`512m`, `4Gi`) for new sandboxes. A request's `cpu_limit` and `memory_limit` override them. sbx sizes a microVM in whole vCPUs and at least 512 MiB. Without limits sbx sizes a microVM from the host (about half its memory). |
| `command_timeout_secs` | `300` | Timeout of one `sbx` command. Commands that boot a microVM or move data (create, start, exec, cp) get three times as long. |
| `max_concurrent_starts` | `2` | How many microVMs are brought up at the same time. |
| `allow_driver_config`, `resource_admission` | gateway defaults | Operator admission policy, identical to the gateway's view of the same table. The driver has no `driver_config` keys of its own, so a request that carries any is refused even when allowed. |

Environment: `OPENSHELL_SBX_DRIVER_CONFIG`, `OPENSHELL_COMPUTE_DRIVER_SOCKET` and
`OPENSHELL_LOG_LEVEL` back `--config`, `--bind-socket` and `--log-level`.

## Lifecycle

Create runs these steps before the gateway sees the sandbox as Ready, and removes what it created if
any of them fails:

1. Refuse what sbx cannot provide (see Limitations).
2. `sbx create --name <prefix><id> [--cpus N] [--memory Nm] [--template T] <kit>`, then `sbx run -d`
   to keep it running without an attached session.
3. `sbx port publish` the runtime port (7443) and read the loopback host port back.
4. Install `openshell-sandbox` into the guest if it is missing or different (`sbx cp`, compared by
   SHA-256).
5. Generate this generation's TLS identity. The guest gets the server certificate, its key and the
   boundary configuration through a private staging directory that is removed right after the copy;
   the host supervisor gets the pinned CA in its runtime descriptor. The guest never receives gateway
   tokens.
6. Start the runtime detached in the guest (`launch-capability-free 1000 1000 ...`) and wait until it
   listens.
7. Start `openshell-supervisor` with the descriptor, the auth bundle (a `0600` file, never an
   argument), a parent-liveness pipe and an empty environment.

The gateway promotes the sandbox to Ready once the supervisor session connects. Stop kills the
supervisor and runs `sbx stop`; start repeats steps 2 to 7 with a new generation on the same disk
(`/sandbox` persists, and the published port gets a new host port). Delete kills the supervisor,
removes the sbx sandbox and the host state; deleting something that is already gone succeeds.

When the driver starts it adopts the sbx sandboxes with its prefix, stops any that are running (their
supervisors died with the previous driver, so they would be unsupervised) and reports them Stopped;
the gateway's start brings them back. On SIGTERM the driver stops serving and stops the sandboxes it
supervises. Sandboxes without the prefix are never touched.

## Security properties

Provided by the stock components, the same as for the VM driver:

- Policy enforcement, credential and provider isolation, and the network proxy live in the host
  supervisor, outside the microVM.
- The capability-free runtime confines the workload (Landlock, seccomp user notification, socket
  virtualization, loopback-only workload sockets) with `no_new_privs` and no capabilities. The
  workload runs as the sbx `agent` account (uid 1000) with no supplementary groups, so the `sudo`
  and `docker` groups of that account never reach it.
- Each generation has its own TLS identity: the supervisor pins a CA that exists only in the driver,
  so a reachable published port is not trusted by itself.
- The resource claims bind the sbx sandbox ID, image digest and generation on both sides.

Not provided, and said plainly:

- **No outer network fence.** The Docker, Podman and VM drivers put the workload on a network with no
  route out, as a second barrier if the runtime's mediation failed. An sbx microVM has a NIC and a
  route through the sbx proxy, governed by sbx's global network policy. The runtime keeps workload
  sockets off that NIC, but there is no independent fence behind it. The provisioning evidence the
  driver records says `outer_network_fence: none (sbx proxy)` instead of claiming one.
- **Host access to the guest is root.** Anyone who can run `sbx exec`, `sbx run` or `sbx cp` as the
  driver's user has root in every sandbox and bypasses OpenShell entirely. The sbx daemon is as
  privileged here as the Docker socket is for the Docker driver. Do not hand the `osh-sbx-*`
  sandboxes to other users.
- The guest kernel is shared by the runtime and the workload, and the guest runs its own Docker
  daemon as root. The workload cannot reach it, but it is attack surface the other drivers do not
  have.

### How this interacts with sbx's own network policy and credentials

OpenShell-mediated egress is made by the host supervisor, so it is subject to the OpenShell policy and
not to sbx's global network policy. The sbx policy only governs traffic that starts inside the guest
itself: the guest's own Docker daemon, root `sbx exec` commands, anything that bypassed the runtime.
sbx's proxy and credential injection do not replace OpenShell's: the driver creates sandboxes with no
secrets and no workspace mount. An operator who wants a deny-by-default sbx policy underneath sets it
with `sbx policy`; the driver never changes global sbx settings.

## Limitations

These are refused, not ignored (`FAILED_PRECONDITION` or `INVALID_ARGUMENT`):

- GPUs, `template.platform_config`, `template.agent_socket_path`, `user_namespaces = true`.
- An external isolation backend. Bind mounts, `rootfs_tar_path` and other `driver_config` keys.
- Workload identities other than the driver-owned `agent` (`1000:1000`).
- Fractional CPU limits (`500m`) and memory limits below 512 MiB. Requests (`cpu_request`,
  `memory_request`) are advisory in sbx and are not applied.
- Images the operator did not allow (`allow_image_override`), and OCI image references in general:
  sbx takes its own templates.
- Suspend and resume, and updating the image of an existing sandbox.

Also:

- The default workload image is the Debian-based sbx `shell` kit, not OpenShell's default image. A
  workload that expects another distribution needs an sbx template and `allow_image_override`.
- The corporate upstream proxy settings of the other drivers have no equivalent here; egress from the
  host supervisor follows the host's own routing.
- Creating many sandboxes at once is limited by `max_concurrent_starts` and by the memory sbx sizes
  for each microVM. Set `memory` and `cpus` on a busy host.
- A sandbox whose supervisor exits (including a finished main command) has its microVM stopped,
  because nothing supervises it any more. `openshell sandbox start` brings it back.

## Testing

```shell
cargo test -p openshell-driver-sbx
```

The unit tests cover configuration, name mapping, `sbx` output parsing and argument construction,
request validation and the refusals, boundary and bootstrap generation, and the whole driver
lifecycle against an in-memory fake `sbx`. They need neither `sbx` nor KVM, so CI runs them with the
workspace. The end-to-end behaviour needs a real `sbx` and is not exercised in CI.
