//! Firecracker: the API client ([`api`]), the cold-boot configuration ([`config`]), and on
//! Linux the `fc-spawner` thread ([`spawner`]), per-instance cgroups ([`cgroup`]) and the
//! [`crate::vm::Hypervisor`] over all of it ([`vm`]).

#[cfg(unix)]
pub mod api;
#[cfg(target_os = "linux")]
pub mod cgroup;
pub mod config;
#[cfg(target_os = "linux")]
pub mod spawner;
#[cfg(target_os = "linux")]
pub mod vm;
