//! Local PTY and SSH session backends.

pub mod compress;
pub mod credentials;
pub mod docker;
pub mod docker_fs;
pub mod docker_ssh;
pub mod forward;
pub mod known_hosts;
pub mod host_info;
pub mod local;
pub mod local_fs;
pub mod local_proxy;
pub mod sftp;
pub mod ssh;
pub mod sudo_transfer;
pub mod transfer_archive;
pub mod transfer_filter;
pub mod wsl;
