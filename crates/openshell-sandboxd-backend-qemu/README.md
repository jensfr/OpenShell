# QEMU node backend

This crate implements the `NodeBackend` adapter for QEMU system emulators. It
uses the shared `WorkloadMedia::VmDisks` format and leaves OCI image handling,
TAP setup, nftables fencing, reservations, and durable instance state in
`openshell-sandboxd`.

The adapter supports x86 QEMU `q35` and `microvm` machines with KVM
acceleration. It selects PCI devices for `q35` and MMIO devices for `microvm`.
The machine family, its allowlisted machine properties, and CPU model are
configurable. KVM acceleration and the generated kernel, disk, network, and
fence arguments remain controlled by the driver. It starts QEMU in direct
process mode. It does not invoke Kata or include a QEMU binary. Configure the
worker-installed QEMU executable, and when needed its ELF loader and library
directories, firmware directory, and ROM data directory in the node
configuration. The Helm chart mounts those host inputs read-only.

Set `machine = "microvm"` to use the microvm board. It uses MMIO VirtIO
devices and needs a guest kernel with VirtIO-MMIO support. Set
`machine_options` to a list of properties accepted for that machine. The
driver rejects unknown properties and keeps `accel=kvm` fixed. Verify the
selected properties against the worker's QEMU build and guest kernel before
deployment. For example:

```toml
[qemu]
machine = "microvm"
machine_options = ["x-option-roms=off"]
cpu_model = "host"

[qemu.disk_cache]
direct = false
drop_cache = true
```

The default remains `q35` with ACPI and USB disabled. The driver does not
accept arbitrary QEMU arguments. It owns kernel, disk, TAP, vsock, and resource
arguments so machine tuning cannot replace the sandbox's launch or network
configuration. Leave PIT/PIC options at their defaults unless the selected
host CPU exposes the timer support required by the guest.
`disk_cache.direct` and `disk_cache.drop_cache` control the host file cache.
Set `drop_cache=false` only with an immutable base disk, private writable
disks, and no external writers. Guest flushes remain enabled; the driver does
not expose QEMU's `no-flush` switch.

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
