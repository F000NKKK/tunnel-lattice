//! Native macOS utun and feth/BPF providers.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(any(test, target_os = "macos"))]
#[allow(dead_code)] // TAP packet I/O is not wired up yet.
mod bpf_frame;

#[cfg(target_os = "macos")]
#[allow(dead_code)] // Private TAP packet I/O before provider integration.
mod bpf_io;

#[cfg(target_os = "macos")]
#[allow(dead_code)] // TAP lifecycle is not wired up to the provider yet.
mod feth;

#[cfg(any(test, target_os = "macos"))]
#[allow(dead_code)] // Private TAP control until provider integration.
mod tap;

#[cfg(any(test, target_os = "macos"))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod provider;

#[cfg(any(test, target_os = "macos"))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod observe;

#[cfg(any(test, target_os = "macos"))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod utun_frame;

#[cfg(target_os = "macos")]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod utun;

#[cfg(any(target_os = "macos", all(test, target_os = "linux", feature = "async")))]
mod utun_io;

#[cfg(all(target_os = "macos", feature = "async"))]
mod packet_sink;

#[cfg(target_os = "macos")]
pub use provider::{DarwinBackend, DarwinDevice};

#[cfg(all(target_os = "macos", feature = "async"))]
pub use async_lattice::native::Reactor;
