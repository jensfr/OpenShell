// SPDX-License-Identifier: Apache-2.0

//! Host-installed QEMU configuration.

use std::path::PathBuf;

use serde::Deserialize;

/// QEMU machine families supported by the node backend.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum QemuMachine {
    #[default]
    Q35,
    Microvm,
}

impl QemuMachine {
    #[must_use]
    pub const fn qemu_name(self) -> &'static str {
        match self {
            Self::Q35 => "q35",
            Self::Microvm => "microvm",
        }
    }

    #[must_use]
    pub const fn required_devices(self) -> &'static [&'static str] {
        match self {
            Self::Q35 => &["virtio-blk-pci", "virtio-net-pci", "vhost-vsock-pci"],
            Self::Microvm => &[
                "virtio-blk-device",
                "virtio-net-device",
                "vhost-vsock-device",
            ],
        }
    }

    #[must_use]
    pub fn virtio_blk_device(self, node: &str, serial: &str) -> String {
        let device = match self {
            Self::Q35 => "virtio-blk-pci",
            Self::Microvm => "virtio-blk-device",
        };
        format!("{device},drive={node},serial={serial}")
    }

    #[must_use]
    pub fn virtio_net_device(self, guest_mac: &str) -> String {
        match self {
            Self::Q35 => format!("virtio-net-pci,netdev=net0,mac={guest_mac},romfile="),
            Self::Microvm => format!("virtio-net-device,netdev=net0,mac={guest_mac}"),
        }
    }

    #[must_use]
    pub fn vsock_device(self, guest_cid: u32) -> String {
        let device = match self {
            Self::Q35 => "vhost-vsock-pci",
            Self::Microvm => "vhost-vsock-device",
        };
        format!("{device},guest-cid={guest_cid}")
    }

    const fn allowed_machine_options(self) -> &'static [&'static str] {
        match self {
            Self::Q35 => &["acpi", "usb", "sata", "smbus", "hpet", "i8042", "vmport"],
            Self::Microvm => &["x-option-roms", "pit", "pic", "rtc", "auto-kernel-cmdline"],
        }
    }

    const fn default_options(self) -> &'static [&'static str] {
        match self {
            Self::Q35 => &["acpi=off", "usb=off"],
            Self::Microvm => &[],
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QemuDiskCacheConfig {
    /// Use direct I/O instead of the host page cache.
    #[serde(default)]
    pub direct: bool,
    /// Drop host page-cache entries when QEMU activates a file-backed disk.
    #[serde(default = "default_drop_cache")]
    pub drop_cache: bool,
}

const fn default_drop_cache() -> bool {
    true
}

impl Default for QemuDiskCacheConfig {
    fn default() -> Self {
        Self {
            direct: false,
            drop_cache: default_drop_cache(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QemuConfig {
    /// Host-provided QEMU system emulator, mounted into the daemon container.
    pub binary: PathBuf,
    /// Host ELF loader used when the binary cannot use the daemon image loader.
    #[serde(default)]
    pub dynamic_linker: Option<PathBuf>,
    /// Host shared-library directories passed to the configured loader.
    #[serde(default)]
    pub library_path: Vec<PathBuf>,
    /// Host firmware directory.
    pub firmware_dir: PathBuf,
    /// Host QEMU ROM data directory. It may match `firmware_dir`.
    pub data_dir: PathBuf,
    /// Machine family. The backend chooses PCI or MMIO devices to match it.
    #[serde(default)]
    pub machine: QemuMachine,
    /// Allowlisted machine properties, for example `hpet=off` or `pit=off`.
    #[serde(default)]
    pub machine_options: Option<Vec<String>>,
    /// QEMU CPU model passed as one `-cpu` argument.
    #[serde(default = "default_cpu_model")]
    pub cpu_model: String,
    /// File-backed disk cache policy. Guest flushes remain enabled.
    #[serde(default)]
    pub disk_cache: QemuDiskCacheConfig,
    /// Seconds allowed for guest flush before QEMU is terminated.
    #[serde(default = "default_stop_grace")]
    pub stop_grace_seconds: u64,
}

fn default_cpu_model() -> String {
    "host".into()
}

const fn default_stop_grace() -> u64 {
    15
}

impl QemuConfig {
    #[must_use]
    pub fn machine_argument(&self) -> String {
        let mut options = vec![self.machine.qemu_name().to_string()];
        options.extend(self.effective_machine_options());
        options.push("accel=kvm".into());
        options.join(",")
    }

    /// Validate settings that do not require running the host binary.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.stop_grace_seconds > 0,
            "qemu.stop_grace_seconds must be positive"
        );
        anyhow::ensure!(
            self.dynamic_linker.is_some() != self.library_path.is_empty(),
            "qemu.dynamic_linker and qemu.library_path must be configured together"
        );
        anyhow::ensure!(
            !self.cpu_model.is_empty()
                && !self.cpu_model.chars().any(char::is_whitespace)
                && !self.cpu_model.chars().any(char::is_control),
            "qemu.cpu_model must be one non-empty QEMU CPU argument"
        );
        let allowed_options = self.machine.allowed_machine_options();
        let mut seen_options = std::collections::BTreeSet::new();
        for option in self.effective_machine_options() {
            anyhow::ensure!(
                !option.chars().any(char::is_whitespace)
                    && !option.chars().any(char::is_control)
                    && !option.contains(','),
                "qemu.machine_options entries must be single key=value properties"
            );
            let (name, value) = option
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("qemu.machine_options entries must be key=value"))?;
            anyhow::ensure!(
                allowed_options.contains(&name),
                "qemu.machine_options property {name:?} is not supported for {}",
                self.machine.qemu_name()
            );
            let supports_auto =
                self.machine == QemuMachine::Microvm && matches!(name, "pit" | "pic" | "rtc");
            anyhow::ensure!(
                matches!(value, "on" | "off") || (supports_auto && value == "auto"),
                "qemu.machine_options value for {name:?} is invalid"
            );
            anyhow::ensure!(
                seen_options.insert(name.to_string()),
                "qemu.machine_options contains duplicate property {name:?}"
            );
        }
        for (name, path) in [
            ("binary", &self.binary),
            ("firmware_dir", &self.firmware_dir),
            ("data_dir", &self.data_dir),
        ] {
            anyhow::ensure!(path.is_absolute(), "qemu.{name} must be an absolute path");
        }
        if let Some(linker) = &self.dynamic_linker {
            anyhow::ensure!(
                linker.is_absolute(),
                "qemu.dynamic_linker must be an absolute path"
            );
        }
        anyhow::ensure!(
            self.library_path.iter().all(|path| path.is_absolute()),
            "qemu.library_path entries must be absolute paths"
        );
        Ok(())
    }

    #[must_use]
    pub fn effective_machine_options(&self) -> Vec<String> {
        self.machine_options.clone().unwrap_or_else(|| {
            self.machine
                .default_options()
                .iter()
                .map(|option| (*option).to_string())
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> QemuConfig {
        QemuConfig {
            binary: PathBuf::from("/worker/qemu/bin/qemu-system-x86_64"),
            dynamic_linker: None,
            library_path: Vec::new(),
            firmware_dir: PathBuf::from("/worker/qemu/firmware"),
            data_dir: PathBuf::from("/worker/qemu/data"),
            machine: QemuMachine::default(),
            machine_options: None,
            cpu_model: default_cpu_model(),
            disk_cache: QemuDiskCacheConfig::default(),
            stop_grace_seconds: 15,
        }
    }

    #[test]
    fn host_paths_must_be_absolute() {
        let mut config = config();
        assert!(config.validate().is_ok());

        config.binary = PathBuf::from("qemu-system-x86_64");
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("binary")
        );
    }

    #[test]
    fn loader_and_library_paths_are_configured_together() {
        let mut config = config();
        config.dynamic_linker = Some(PathBuf::from("/worker/qemu/loader"));
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("library_path")
        );

        config.library_path = vec![PathBuf::from("relative/lib")];
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("absolute")
        );

        config.library_path = vec![PathBuf::from("/worker/qemu/lib")];
        assert!(config.validate().is_ok());
    }

    #[test]
    fn machine_properties_are_machine_specific_and_do_not_override_kvm() {
        let mut config = config();
        config.machine = QemuMachine::Microvm;
        config.machine_options = Some(vec!["x-option-roms=off".into(), "pit=off".into()]);
        assert!(config.validate().is_ok());

        config.machine_options = Some(vec!["hpet=off".into()]);
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("not supported")
        );

        config.machine = QemuMachine::Q35;
        config.machine_options = Some(vec!["accel=tcg".into()]);
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("not supported")
        );
    }

    #[test]
    fn machine_properties_are_single_and_unique() {
        let mut config = config();
        config.machine_options = Some(vec!["hpet=off,usb=off".into()]);
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("single key=value")
        );

        config.machine_options = Some(vec!["usb=off".into(), "usb=on".into()]);
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("duplicate property")
        );
    }

    #[test]
    fn machine_and_transport_arguments_follow_the_selected_family() {
        let mut config = config();
        assert_eq!(config.machine_argument(), "q35,acpi=off,usb=off,accel=kvm");
        assert_eq!(
            config
                .machine
                .virtio_blk_device("runtime", "openshell-runtime"),
            "virtio-blk-pci,drive=runtime,serial=openshell-runtime"
        );

        config.machine = QemuMachine::Microvm;
        config.machine_options = Some(vec!["x-option-roms=off".into()]);
        assert_eq!(
            config.machine_argument(),
            "microvm,x-option-roms=off,accel=kvm"
        );
        assert_eq!(
            config
                .machine
                .virtio_blk_device("runtime", "openshell-runtime"),
            "virtio-blk-device,drive=runtime,serial=openshell-runtime"
        );
        assert_eq!(
            config.machine.vsock_device(42),
            "vhost-vsock-device,guest-cid=42"
        );
        assert_eq!(
            config.machine.virtio_net_device("02:6f:0a:ef:00:02"),
            "virtio-net-device,netdev=net0,mac=02:6f:0a:ef:00:02"
        );
    }

    #[test]
    fn disk_cache_defaults_preserve_buffered_io_and_flushes() {
        let config = config();
        assert!(!config.disk_cache.direct);
        assert!(config.disk_cache.drop_cache);
    }
}
