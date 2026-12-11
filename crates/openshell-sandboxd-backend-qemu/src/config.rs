// SPDX-License-Identifier: Apache-2.0

//! Host-installed QEMU configuration.

use std::path::PathBuf;

use serde::Deserialize;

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
    /// Seconds allowed for guest flush before QEMU is terminated.
    #[serde(default = "default_stop_grace")]
    pub stop_grace_seconds: u64,
}

const fn default_stop_grace() -> u64 {
    15
}

impl QemuConfig {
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
}
