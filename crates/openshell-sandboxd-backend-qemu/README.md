# QEMU node backend

This crate implements the `NodeBackend` adapter for QEMU system emulators. It
uses the shared `WorkloadMedia::VmDisks` format and leaves OCI image handling,
TAP setup, nftables fencing, reservations, and durable instance state in
`openshell-sandboxd`.

The adapter currently targets x86 QEMU with `q35` and KVM acceleration. It
starts QEMU in direct process mode. It does not invoke Kata or include a QEMU
binary. Configure the worker-installed QEMU executable, and when needed its
ELF loader and library directories, firmware directory, and ROM data directory
in the node configuration. The Helm chart mounts those host inputs read-only.

The node uses a host-initiated vsock connection for graceful shutdown. The
node daemon assigns a host-unique guest CID and reports it in QEMU-specific
evidence. This evidence does not claim that the virtio-vsock device blocks
guest-initiated connections or creates a per-VM VSOCK namespace. The daemon
uses the worker's host network namespace, which is the global VSOCK namespace.
Treat access to host VSOCK listeners as a security review blocker before using
QEMU on a shared host. The scheduler validates the network fence evidence
through the shared `EvidenceRegistry` before it accepts the sandbox boundary.

Run the adapter tests with:

```shell
cargo test -p openshell-sandboxd-backend-qemu
```
