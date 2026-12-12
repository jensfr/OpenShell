// SPDX-License-Identifier: Apache-2.0

//! Linux QEMU backend implementation.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use futures::future::BoxFuture;
use openshell_sandboxd_backend_interface::process::{
    self, Discovery, InstanceProcess, LaunchCoordinates, now_ms, process_start_ticks,
};
use openshell_sandboxd_backend_interface::{
    BackendBinding, BackendDescription, BackendError, HostIdentity, InstanceLaunch, NodeBackend,
    StopOutcome, WorkloadKind, WorkloadMedia, capability,
};
use openshell_sandboxd_common::boot::{
    CONTROL_FLUSHED_REPLY, CONTROL_SHUTDOWN_REQUEST, GUEST_CONTROL_VSOCK_PORT,
};
use openshell_sandboxd_common::fence::NetworkFenceEvidence;
use serde_json::json;

use crate::BACKEND_NAME;
use crate::config::QemuConfig;
use crate::evidence::{FENCE_SCHEMA, QemuFenceEvidence, guest_vsock_cid};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct VmDisks<'a> {
    kernel: &'a Path,
    runtime_disk: &'a Path,
    image_disk: &'a Path,
    data_disk: &'a Path,
    config_drive: &'a Path,
    extra_boot_args: &'a str,
}

fn vm_disks(launch: &InstanceLaunch) -> Result<VmDisks<'_>, BackendError> {
    let WorkloadMedia::VmDisks {
        kernel,
        runtime_disk,
        image_disk,
        data_disk,
        config_drive,
        extra_boot_args,
    } = &launch.media
    else {
        return Err(BackendError::UnsupportedMedia(
            "qemu requires VM disk media",
        ));
    };
    Ok(VmDisks {
        kernel,
        runtime_disk,
        image_disk,
        data_disk,
        config_drive,
        extra_boot_args,
    })
}

pub struct QemuBackend {
    config: QemuConfig,
    description: BackendDescription,
}

/// Probe host QEMU and return its reported version line.
pub fn probe(config: &QemuConfig) -> anyhow::Result<String> {
    config.validate()?;
    anyhow::ensure!(
        config.firmware_dir.is_dir(),
        "QEMU firmware directory {} is not available",
        config.firmware_dir.display()
    );
    anyhow::ensure!(
        config.data_dir.is_dir(),
        "QEMU ROM data directory {} is not available",
        config.data_dir.display()
    );
    for path in &config.library_path {
        anyhow::ensure!(
            path.is_dir(),
            "QEMU library directory {} is not available",
            path.display()
        );
    }
    let version_output = run(config, &["--version"])?;
    let version = String::from_utf8_lossy(&version_output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    anyhow::ensure!(
        version_output.status.success() && version.starts_with("QEMU emulator version "),
        "{} is not a QEMU system emulator (reported {version:?})",
        config.binary.display()
    );

    let machines = output_text(&run(config, &["-machine", "help"])?);
    anyhow::ensure!(
        machines
            .lines()
            .any(|line| line.split_whitespace().next() == Some(config.machine.qemu_name())),
        "{} does not list the {} machine type",
        config.binary.display(),
        config.machine.qemu_name()
    );

    let devices = output_text(&run(config, &["-device", "help"])?);
    for device in config.machine.required_devices() {
        anyhow::ensure!(
            devices.lines().any(|line| {
                line.split(|character: char| {
                    !character.is_ascii_alphanumeric() && character != '-' && character != '_'
                })
                .any(|word| word == *device)
            }),
            "{} does not list the required device {device}",
            config.binary.display()
        );
    }
    Ok(version)
}

impl QemuBackend {
    /// Probe the configured host binary before constructing the adapter.
    pub fn probe(config: QemuConfig) -> anyhow::Result<Self> {
        let version = probe(&config)?;
        Ok(Self::new(config, version))
    }

    /// Construct the adapter after a successful host probe.
    #[must_use]
    pub fn new(config: QemuConfig, version: String) -> Self {
        let mut capabilities = vec![
            capability::GRACEFUL_FLUSH_STOP,
            capability::HOST_VSOCK_CONTROL,
            capability::UNIQUE_GUEST_VSOCK_CID,
            capability::PROCESS_ADOPTION,
            capability::SINGLE_TAP_NIC,
            capability::FLUSHING_WRITABLE_DISK,
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        capabilities.sort();
        Self {
            config,
            description: BackendDescription {
                binding: BackendBinding {
                    name: BACKEND_NAME.to_string(),
                    profile: "direct".to_string(),
                },
                version,
                capabilities,
                fence_evidence_schema: FENCE_SCHEMA.to_string(),
                workload_kind: WorkloadKind::VmDisks,
            },
        }
    }

    /// Exact arguments passed to QEMU. Kept private for focused tests.
    fn command_args(&self, launch: &InstanceLaunch) -> Result<Vec<OsString>, BackendError> {
        let disks = vm_disks(launch)?;
        let mut args = Vec::new();
        push_pair(
            &mut args,
            "-L",
            launch.instance_dir.join("qemu-firmware").into_os_string(),
        );
        push_pair(&mut args, "-machine", self.config.machine_argument());
        push_pair(&mut args, "-cpu", self.config.cpu_model.clone());
        push_pair(&mut args, "-smp", launch.vcpus.to_string());
        push_pair(&mut args, "-m", format!("{}M", launch.memory_mib));
        push_pair(&mut args, "-kernel", disks.kernel.as_os_str());
        push_pair(
            &mut args,
            "-append",
            boot_args(launch, disks.extra_boot_args),
        );
        push_pair(
            &mut args,
            "-name",
            format!("openshell-{}", launch.instance_id),
        );
        push_pair(&mut args, "-display", "none");
        push_pair(&mut args, "-monitor", "none");
        args.extend([
            OsString::from("-no-reboot"),
            OsString::from("-nodefaults"),
            OsString::from("-no-user-config"),
        ]);
        let serial_log = launch.instance_dir.join("serial.log");
        push_pair(
            &mut args,
            "-serial",
            format!("file:{}", serial_log.display()),
        );

        for (node, path, read_only, serial) in [
            ("runtime", disks.runtime_disk, true, "openshell-runtime"),
            ("image", disks.image_disk, true, "openshell-image"),
            ("data", disks.data_disk, false, "openshell-data"),
            ("config", disks.config_drive, true, "openshell-config"),
        ] {
            let block = json!({
                "driver": "raw",
                "node-name": node,
                "read-only": read_only,
                "cache": {
                    "direct": self.config.disk_cache.direct,
                    "no-flush": false,
                },
                "file": {
                    "driver": "file",
                    "filename": path.display().to_string(),
                    "drop-cache": self.config.disk_cache.drop_cache,
                },
            });
            push_pair(&mut args, "-blockdev", block.to_string());
            push_pair(
                &mut args,
                "-device",
                self.config.machine.virtio_blk_device(node, serial),
            );
        }

        let guest_cid = guest_vsock_cid(&launch.instance_id)
            .ok_or_else(|| BackendError::Start("instance ID has no valid QEMU vsock CID".into()))?;
        // The shutdown protocol is host-initiated. This device does not filter
        // guest-initiated VSOCK connections to host listeners.
        push_pair(
            &mut args,
            "-device",
            self.config.machine.vsock_device(guest_cid),
        );
        if let Some(link) = &launch.link {
            push_pair(
                &mut args,
                "-netdev",
                format!(
                    "tap,id=net0,ifname={},script=no,downscript=no",
                    link.tap_device
                ),
            );
            // Direct kernel boot does not use PXE. PCI NICs need no option ROM.
            push_pair(
                &mut args,
                "-device",
                self.config
                    .machine
                    .virtio_net_device(link.guest_mac.as_str()),
            );
        }
        Ok(args)
    }

    /// Coordinates every launch of `instance_id` uses for process recovery.
    fn launch_coordinates(&self, instance_id: &str, host: HostIdentity) -> LaunchCoordinates {
        let executable = self
            .config
            .dynamic_linker
            .clone()
            .unwrap_or_else(|| self.config.binary.clone());
        let mut arguments = vec![("-name".into(), format!("openshell-{instance_id}"))];
        if let Some(libraries) = library_path(&self.config) {
            arguments.push(("--library-path".into(), libraries));
        }
        LaunchCoordinates {
            executable,
            uid: host.uid,
            arguments,
        }
    }

    fn grace(&self) -> Duration {
        Duration::from_secs(self.config.stop_grace_seconds)
    }

    /// Merge the host firmware and ROM trees into QEMU's per-instance search path.
    fn prepare_firmware_dir(&self, instance_dir: &Path) -> Result<(), BackendError> {
        use std::os::unix::fs::symlink;

        let firmware_dir = instance_dir.join("qemu-firmware");
        if firmware_dir.exists() {
            std::fs::remove_dir_all(&firmware_dir)?;
        }
        std::fs::create_dir(&firmware_dir)?;
        for source in [&self.config.firmware_dir, &self.config.data_dir] {
            for entry in std::fs::read_dir(source)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() && !entry.file_type()?.is_symlink() {
                    continue;
                }
                let destination = firmware_dir.join(entry.file_name());
                if destination.symlink_metadata().is_ok() {
                    continue;
                }
                symlink(entry.path(), destination)?;
            }
        }
        Ok(())
    }

    fn start_direct(&self, launch: &InstanceLaunch) -> Result<InstanceProcess, BackendError> {
        std::fs::create_dir_all(&launch.instance_dir)?;
        self.prepare_firmware_dir(&launch.instance_dir)?;
        guest_vsock_cid(&launch.instance_id)
            .ok_or_else(|| BackendError::Start("instance ID has no valid QEMU vsock CID".into()))?;
        let console_path = launch.instance_dir.join("console.log");
        let console = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&console_path)?;
        let mut command = qemu_command(&self.config, &self.command_args(launch)?);
        command
            .stdin(Stdio::null())
            .stdout(console.try_clone()?)
            .stderr(console)
            .process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| BackendError::Start(error.to_string()))?;
        let pid = i32::try_from(child.id())
            .map_err(|_| BackendError::Start("PID out of range".into()))?;
        let Some(start_ticks) = process_start_ticks(pid) else {
            return Err(BackendError::Start("QEMU exited immediately".into()));
        };
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(InstanceProcess {
            pid,
            start_ticks,
            started_at_ms: now_ms(),
        })
    }
}

impl NodeBackend for QemuBackend {
    fn describe(&self) -> &BackendDescription {
        &self.description
    }

    fn host_id_range(&self) -> Option<std::ops::Range<u32>> {
        None
    }

    fn host_identity(&self, _host_id: Option<u32>) -> HostIdentity {
        HostIdentity {
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
        }
    }

    fn guest_vsock_cid(&self, instance_id: &str) -> Option<u32> {
        guest_vsock_cid(instance_id)
    }

    fn build_fence_evidence(
        &self,
        network: &NetworkFenceEvidence,
    ) -> Result<Vec<u8>, BackendError> {
        QemuFenceEvidence::from_network(network.clone())
            .map(|evidence| evidence.canonical_json())
            .ok_or_else(|| BackendError::Evidence("invalid instance ID for QEMU vsock CID".into()))
    }

    fn start(&self, launch: &InstanceLaunch) -> Result<InstanceProcess, BackendError> {
        self.start_direct(launch)
    }

    fn discover(&self, instance_id: &str, _instance_dir: &Path, host: HostIdentity) -> Discovery {
        process::discover(&self.launch_coordinates(instance_id, host))
    }

    fn shutdown<'a>(
        &'a self,
        instance_id: &'a str,
        _instance_dir: &'a Path,
        process: &'a InstanceProcess,
    ) -> BoxFuture<'a, StopOutcome> {
        Box::pin(async move {
            if !process::is_alive(process) {
                return StopOutcome::NotRunning;
            }
            let Some(cid) = guest_vsock_cid(instance_id) else {
                return StopOutcome::Forced("QEMU vsock CID is unavailable".into());
            };
            let grace = self.grace();
            let request = tokio::task::spawn_blocking(move || request_guest_shutdown(cid, grace));
            let outcome = match tokio::time::timeout(grace, request).await {
                Ok(Ok(Ok(()))) => {
                    let deadline = tokio::time::Instant::now() + CONTROL_TIMEOUT;
                    while process::is_alive(process) && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    StopOutcome::Flushed
                }
                Ok(Ok(Err(error))) => StopOutcome::Forced(error.to_string()),
                Ok(Err(error)) => StopOutcome::Forced(error.to_string()),
                Err(_) => StopOutcome::Forced("the guest did not confirm a flush in time".into()),
            };
            process::terminate(process, grace).await;
            outcome
        })
    }

    fn terminate<'a>(&'a self, process: &'a InstanceProcess) -> BoxFuture<'a, ()> {
        Box::pin(process::terminate(process, self.grace()))
    }

    fn cleanup(&self, _instance_id: &str) {}
}

fn push_pair(args: &mut Vec<OsString>, key: &str, value: impl Into<OsString>) {
    args.push(OsString::from(key));
    args.push(value.into());
}

fn boot_args(launch: &InstanceLaunch, extra: &str) -> String {
    let mut args = vec!["console=ttyS0", "reboot=k", "panic=-1", "rootwait"];
    for argument in extra.split_whitespace() {
        if argument != "pci=off" && !args.contains(&argument) {
            args.push(argument);
        }
    }
    let mut result = args.join(" ");
    result.push_str(" root=/dev/vda ro rootfstype=ext4 init=/init");
    result.push_str(" openshell.image=/dev/vdb openshell.data=/dev/vdc openshell.config=/dev/vdd");
    if let Some(link) = &launch.link {
        result.push(' ');
        result.push_str(&link.kernel_ip_argument());
    }
    result
}

fn run(config: &QemuConfig, args: &[&str]) -> anyhow::Result<Output> {
    let output = qemu_command(config, args).output().map_err(|error| {
        anyhow::anyhow!(
            "run {} {}: {error}",
            config.binary.display(),
            args.join(" ")
        )
    })?;
    anyhow::ensure!(
        output.status.success(),
        "{} {} failed with {}: {}",
        config.binary.display(),
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

fn library_path(config: &QemuConfig) -> Option<String> {
    (!config.library_path.is_empty()).then(|| {
        config
            .library_path
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(":")
    })
}

fn qemu_command(config: &QemuConfig, args: &[impl AsRef<std::ffi::OsStr>]) -> Command {
    let mut command = if let Some(linker) = &config.dynamic_linker {
        let mut command = Command::new(linker);
        if let Some(libraries) = library_path(config) {
            command.arg("--library-path").arg(libraries);
        }
        command.arg(&config.binary);
        command
    } else {
        Command::new(&config.binary)
    };
    command.args(args);
    command
}

fn output_text(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        String::from_utf8_lossy(&output.stderr).into_owned()
    } else {
        stdout.into_owned()
    }
}

fn request_guest_shutdown(guest_cid: u32, timeout: Duration) -> io::Result<()> {
    let mut stream = connect_vsock(guest_cid, timeout)?;
    stream.write_all(CONTROL_SHUTDOWN_REQUEST)?;
    let mut reply = vec![0_u8; CONTROL_FLUSHED_REPLY.len()];
    stream.read_exact(&mut reply)?;
    if reply != CONTROL_FLUSHED_REPLY {
        return Err(io::Error::other("unexpected guest control reply"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn connect_vsock(guest_cid: u32, timeout: Duration) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd as _;

    use nix::sys::socket::sockopt::{ReceiveTimeout, SendTimeout};
    use nix::sys::socket::{
        AddressFamily, SockFlag, SockType, VsockAddr, connect, setsockopt, socket,
    };
    use nix::sys::time::{TimeVal, TimeValLike as _};

    let descriptor = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .map_err(io::Error::from)?;
    let timeout_seconds = i64::try_from(timeout.as_secs().max(1)).unwrap_or(i64::MAX);
    let socket_timeout = TimeVal::seconds(timeout_seconds);
    setsockopt(&descriptor, ReceiveTimeout, &socket_timeout).map_err(io::Error::from)?;
    setsockopt(&descriptor, SendTimeout, &socket_timeout).map_err(io::Error::from)?;
    let address = VsockAddr::new(guest_cid, GUEST_CONTROL_VSOCK_PORT);
    connect(descriptor.as_raw_fd(), &address).map_err(io::Error::from)?;
    Ok(std::fs::File::from(descriptor))
}

#[cfg(not(target_os = "linux"))]
fn connect_vsock(_guest_cid: u32, _timeout: Duration) -> io::Result<std::fs::File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "QEMU host vsock control requires Linux",
    ))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::config::QemuMachine;
    use openshell_sandboxd_backend_interface::HostIdentity;
    use openshell_sandboxd_common::network::GuestLink;

    const PCI_DEVICES: &str =
        "name \"virtio-blk-pci\"\nname \"virtio-net-pci\"\nname \"vhost-vsock-pci\"";
    const MMIO_DEVICES: &str =
        "name \"virtio-blk-device\"\nname \"virtio-net-device\"\nname \"vhost-vsock-device\"";

    fn mock_qemu(devices: &str) -> (tempfile::TempDir, QemuConfig) {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("qemu-system-x86_64");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'QEMU emulator version 10.1.0' ;;\n  -machine) printf '%s\\n' 'q35 Standard PC (Q35 + ICH9, 2009)' 'microvm minimalist machine' ;;\n  -device) printf '%s\\n' '{devices}' ;;\n  *) exit 2 ;;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let firmware_dir = directory.path().join("firmware");
        let data_dir = directory.path().join("qemu-data");
        std::fs::create_dir_all(&firmware_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(firmware_dir.join("bios-256k.bin"), b"bios").unwrap();
        std::fs::write(data_dir.join("kvmvapic.bin"), b"vapic").unwrap();
        std::fs::write(data_dir.join("pvh.bin"), b"pvh").unwrap();
        (
            directory,
            QemuConfig {
                binary,
                dynamic_linker: None,
                library_path: Vec::new(),
                firmware_dir,
                data_dir,
                machine: QemuMachine::Q35,
                machine_options: Some(vec!["acpi=off".into(), "usb=off".into()]),
                cpu_model: "host".into(),
                disk_cache: crate::config::QemuDiskCacheConfig::default(),
                stop_grace_seconds: 1,
            },
        )
    }

    fn guest_link() -> GuestLink {
        GuestLink {
            slot: 0,
            tap_device: "osnd0123456789".into(),
            host_ipv4: Ipv4Addr::new(10, 239, 0, 1),
            guest_ipv4: Ipv4Addr::new(10, 239, 0, 2),
            prefix_len: 30,
            guest_mac: "02:6f:0a:ef:00:02".into(),
        }
    }

    fn launch(instance_dir: &Path) -> InstanceLaunch {
        InstanceLaunch {
            instance_id: "0123456789".into(),
            host: HostIdentity { uid: 0, gid: 0 },
            instance_dir: instance_dir.to_path_buf(),
            media: WorkloadMedia::VmDisks {
                kernel: "/guest/vmlinux".into(),
                runtime_disk: "/state/runtime.ext4".into(),
                image_disk: "/state/image.ext4".into(),
                data_disk: "/state/data.ext4".into(),
                config_drive: "/state/config.img".into(),
                extra_boot_args: "quiet test=1".into(),
            },
            link: Some(guest_link()),
            vcpus: 2,
            memory_mib: 512,
            cpu_millis: 1_000,
        }
    }

    #[test]
    fn probe_accepts_qemu_with_required_devices() {
        let (_directory, config) = mock_qemu(PCI_DEVICES);
        assert_eq!(probe(&config).unwrap(), "QEMU emulator version 10.1.0");
    }

    #[test]
    fn probe_refuses_missing_devices() {
        let (_directory, config) = mock_qemu("name \"virtio-blk-pci\"");
        let error = probe(&config).unwrap_err().to_string();
        assert!(error.contains("virtio-net-pci"), "{error}");
    }

    #[test]
    fn qemu_arguments_keep_disk_order_and_unique_vsock_cid() {
        let (_directory, config) = mock_qemu(PCI_DEVICES);
        let backend = QemuBackend::new(config, "QEMU emulator version 10.1.0".into());
        let launch = launch(Path::new("/state/instances/0123456789"));
        let args = backend.command_args(&launch).unwrap();
        let args = args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let drive_ids = args
            .windows(2)
            .filter(|pair| pair[0] == "-blockdev")
            .map(|pair| {
                serde_json::from_str::<serde_json::Value>(&pair[1]).unwrap()["node-name"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(drive_ids, ["runtime", "image", "data", "config"]);
        let cid = guest_vsock_cid(&launch.instance_id).unwrap();
        assert!(
            args.iter()
                .any(|argument| argument == &format!("vhost-vsock-pci,guest-cid={cid}"))
        );
        assert!(
            args.iter()
                .any(|argument| argument == "q35,acpi=off,usb=off,accel=kvm")
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-cpu" && pair[1] == "host")
        );
        let append = args
            .windows(2)
            .find(|pair| pair[0] == "-append")
            .map(|pair| pair[1].as_str())
            .expect("QEMU kernel arguments");
        assert!(append.contains("ip=10.239.0.2::10.239.0.1:255.255.255.252::eth0:off"));
    }

    #[test]
    fn microvm_uses_mmio_devices_and_configured_machine_properties() {
        let (_directory, mut config) = mock_qemu(MMIO_DEVICES);
        config.machine = QemuMachine::Microvm;
        config.machine_options = Some(vec!["x-option-roms=off".into(), "pit=off".into()]);
        config.cpu_model = "host".into();
        config.disk_cache.direct = true;
        config.disk_cache.drop_cache = false;
        assert_eq!(probe(&config).unwrap(), "QEMU emulator version 10.1.0");

        let backend = QemuBackend::new(config, "QEMU emulator version 10.1.0".into());
        let launch = launch(Path::new("/state/instances/0123456789"));
        let args = backend.command_args(&launch).unwrap();
        let args = args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(args.windows(2).any(|pair| {
            pair[0] == "-machine" && pair[1] == "microvm,x-option-roms=off,pit=off,accel=kvm"
        }));
        assert!(args.iter().any(|argument| {
            argument == "virtio-blk-device,drive=runtime,serial=openshell-runtime"
        }));
        let cid = guest_vsock_cid(&launch.instance_id).unwrap();
        assert!(
            args.iter()
                .any(|argument| argument == &format!("vhost-vsock-device,guest-cid={cid}"))
        );
        assert!(
            args.iter().any(|argument| {
                argument == "virtio-net-device,netdev=net0,mac=02:6f:0a:ef:00:02"
            })
        );
        let block = args
            .windows(2)
            .find(|pair| pair[0] == "-blockdev")
            .map(|pair| serde_json::from_str::<serde_json::Value>(&pair[1]).unwrap())
            .expect("QEMU block device configuration");
        assert!(block["cache"]["direct"].as_bool().unwrap());
        assert!(!block["cache"]["no-flush"].as_bool().unwrap());
        assert!(!block["file"]["drop-cache"].as_bool().unwrap());
    }

    #[test]
    fn qemu_reports_vm_disk_workload_and_direct_profile() {
        let (_directory, config) = mock_qemu(PCI_DEVICES);
        let backend = QemuBackend::new(config, "QEMU emulator version 10.1.0".into());
        assert_eq!(backend.describe().binding.name, BACKEND_NAME);
        assert_eq!(backend.describe().binding.profile, "direct");
        assert_eq!(backend.describe().workload_kind, WorkloadKind::VmDisks);
        assert!(
            backend
                .describe()
                .capabilities
                .contains(&capability::UNIQUE_GUEST_VSOCK_CID.to_string())
        );
    }

    #[test]
    fn firmware_overlay_links_host_files_without_copying_them() {
        let (_directory, config) = mock_qemu(PCI_DEVICES);
        let backend = QemuBackend::new(config.clone(), "QEMU emulator version 10.1.0".into());
        let instance_dir = tempfile::tempdir().unwrap();
        backend.prepare_firmware_dir(instance_dir.path()).unwrap();
        let overlay = instance_dir.path().join("qemu-firmware");
        let bios = std::fs::symlink_metadata(overlay.join("bios-256k.bin")).unwrap();
        let rom = std::fs::symlink_metadata(overlay.join("kvmvapic.bin")).unwrap();
        assert!(bios.file_type().is_symlink());
        assert!(rom.file_type().is_symlink());
        assert_eq!(std::fs::read(overlay.join("pvh.bin")).unwrap(), b"pvh");
    }

    #[test]
    fn host_loader_and_library_path_wrap_the_host_binary() {
        let (_directory, mut config) = mock_qemu(PCI_DEVICES);
        config.dynamic_linker = Some("/host/ld-linux-x86-64.so.2".into());
        config.library_path = vec!["/host/lib64".into(), "/host/usr/lib64".into()];
        let command = qemu_command(&config, &["--version"]);
        assert_eq!(command.get_program(), "/host/ld-linux-x86-64.so.2");
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "--library-path",
                "/host/lib64:/host/usr/lib64",
                config.binary.to_str().unwrap(),
                "--version",
            ]
        );
    }
}
