//! Paired TAP control. Both endpoints must agree on link configuration.

use tunnel_lattice_core::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Device,
    Peer,
}

/// Observe both original values before any mutation. A second-endpoint
/// failure restores only the first endpoint if it was changed.
fn apply_pair<T: Copy + Eq>(
    target: T,
    mut read: impl FnMut(End) -> Result<T>,
    mut write: impl FnMut(End, T) -> Result<()>,
) -> Result<()> {
    let device = read(End::Device)?;
    let peer = read(End::Peer)?;
    let changed = device != target;
    if changed {
        write(End::Device, target)?;
    }
    if peer != target
        && let Err(error) = write(End::Peer, target)
    {
        if changed {
            let _ = write(End::Device, device);
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use std::{io, sync::Mutex};
    use tunnel_lattice_core::{Error, PlatformErrorCode};
    use tunnel_lattice_model::{AdminState, DeviceId, MacAddress};

    use crate::{bpf_io::Bpf, feth::FethPair, observe};

    fn map(error: io::Error) -> Error {
        match error.kind() {
            io::ErrorKind::PermissionDenied => Error::PermissionDenied,
            io::ErrorKind::NotFound => Error::NotFound,
            io::ErrorKind::InvalidInput => Error::InvalidState,
            io::ErrorKind::Unsupported => Error::Unsupported,
            _ => Error::Platform(
                error
                    .raw_os_error()
                    .map_or(PlatformErrorCode::Unknown, PlatformErrorCode::Darwin),
            ),
        }
    }

    /// The BPF descriptor is dropped before either interface is destroyed.
    pub(crate) struct Tap {
        pub(crate) bpf: Bpf,
        pair: FethPair,
        control: Mutex<()>,
    }

    impl Tap {
        pub(crate) fn open(mtu: Option<u16>) -> Result<Self> {
            let pair = FethPair::create().map_err(map)?;
            let bpf = Bpf::bind(pair.peer_name()).map_err(map)?;
            let tap = Self {
                bpf,
                pair,
                control: Mutex::new(()),
            };
            if let Some(mtu) = mtu {
                tap.set_mtu(mtu)?;
            }
            tap.set_up(true)?;
            Ok(tap)
        }

        fn name(&self, end: End) -> Result<&str> {
            let (name, index) = match end {
                End::Device => (self.pair.device_name(), self.pair.device_index()),
                End::Peer => (self.pair.peer_name(), self.pair.peer_index()),
            };
            let name = name.to_str().map_err(|_| Error::InvalidState)?;
            if observe::index(name).map_err(map)? != index {
                return Err(Error::NotFound);
            }
            Ok(name)
        }

        pub(crate) fn id(&self) -> DeviceId {
            DeviceId::new(u64::from(self.pair.device_index()))
        }

        pub(crate) fn snapshot(&self) -> Result<(String, u32, AdminState)> {
            let _guard = self
                .control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let name = self.name(End::Device)?;
            let (mtu, admin) = observe::state(name).map_err(map)?;
            self.name(End::Device)?;
            self.name(End::Peer)?;
            Ok((name.into(), mtu, admin))
        }

        pub(crate) fn mac(&self) -> Result<MacAddress> {
            let _guard = self
                .control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let name = self.name(End::Device)?;
            let mac = link_lattice_backend_darwin::mac_address(name).map_err(map)?;
            self.name(End::Device)?;
            Ok(mac)
        }

        pub(crate) fn set_mac(&self, mac: MacAddress) -> Result<()> {
            let _guard = self
                .control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let name = self.name(End::Device)?;
            self.name(End::Peer)?;
            link_lattice_backend_darwin::set_mac_address(name, mac).map_err(map)
        }

        pub(crate) fn set_mtu(&self, mtu: u16) -> Result<()> {
            if mtu == 0 {
                return Err(Error::InvalidState);
            }
            let _guard = self
                .control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            apply_pair(
                mtu,
                |end| {
                    let (mtu, _) = observe::state(self.name(end)?).map_err(map)?;
                    u16::try_from(mtu).map_err(|_| Error::InvalidState)
                },
                |end, mtu| observe::set_mtu(self.name(end)?, mtu).map_err(map),
            )
        }

        pub(crate) fn set_up(&self, up: bool) -> Result<()> {
            let _guard = self
                .control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            apply_pair(
                up,
                |end| {
                    let (_, admin) = observe::state(self.name(end)?).map_err(map)?;
                    match admin {
                        AdminState::Up => Ok(true),
                        AdminState::Down => Ok(false),
                        _ => Err(Error::InvalidState),
                    }
                },
                |end, up| observe::set_up(self.name(end)?, up).map_err(map),
            )
        }

        #[cfg(test)]
        pub(super) fn peer_mac(&self) -> Result<MacAddress> {
            link_lattice_backend_darwin::mac_address(self.name(End::Peer)?).map_err(map)
        }

        #[cfg(test)]
        pub(super) fn peer_state(&self) -> Result<(u32, AdminState)> {
            observe::state(self.name(End::Peer)?).map_err(map)
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use native::Tap;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use tunnel_lattice_core::Error;

    #[test]
    fn second_failure_restores_first_value_and_keeps_original_error() {
        let device = Cell::new(1500);
        let peer = Cell::new(1450);
        let calls = RefCell::new(Vec::new());
        let result = apply_pair(
            1400,
            |end| {
                calls.borrow_mut().push((end, None));
                Ok(match end {
                    End::Device => device.get(),
                    End::Peer => peer.get(),
                })
            },
            |end, mtu| {
                calls.borrow_mut().push((end, Some(mtu)));
                match end {
                    End::Device => device.set(mtu),
                    End::Peer => return Err(Error::PermissionDenied),
                }
                Ok(())
            },
        );
        assert!(matches!(result, Err(Error::PermissionDenied)));
        assert_eq!((device.get(), peer.get()), (1500, 1450));
        assert_eq!(
            calls.into_inner(),
            [
                (End::Device, None),
                (End::Peer, None),
                (End::Device, Some(1400)),
                (End::Peer, Some(1400)),
                (End::Device, Some(1500)),
            ]
        );
    }

    #[test]
    fn read_failure_and_no_change_do_not_write() {
        assert!(matches!(
            apply_pair(
                true,
                |end| match end {
                    End::Device => Ok(false),
                    End::Peer => Err(Error::NotFound),
                },
                |_, _| panic!("must observe both endpoints before writing"),
            ),
            Err(Error::NotFound)
        ));
        apply_pair(true, |_| Ok(true), |_, _| panic!("already configured")).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "creates and configures a real feth pair; requires macOS privileges"]
    fn real_tap_pair_preserves_identity_and_mutates_both_endpoints() {
        use tunnel_lattice_model::AdminState;

        let tap = Tap::open(Some(1400)).unwrap();
        let id = tap.id();
        let peer_mac = tap.peer_mac().unwrap();
        let mac = tunnel_lattice_model::MacAddress::new([2, 0x4c, 0x41, 0x54, 0, 1]);
        tap.set_mac(mac).unwrap();
        assert_eq!(tap.mac().unwrap(), mac);
        assert_eq!(tap.peer_mac().unwrap(), peer_mac);
        let (name, mtu, admin) = tap.snapshot().unwrap();
        assert_eq!((mtu, admin), (1400, AdminState::Up));
        assert_eq!(tap.peer_state().unwrap(), (1400, AdminState::Up));
        tap.set_mtu(1300).unwrap();
        tap.set_up(false).unwrap();
        assert_eq!(
            tap.snapshot().unwrap(),
            (name.clone(), 1300, AdminState::Down)
        );
        assert_eq!(tap.peer_state().unwrap(), (1300, AdminState::Down));
        tap.set_up(true).unwrap();
        assert_eq!(tap.snapshot().unwrap(), (name, 1300, AdminState::Up));
        assert_eq!(tap.peer_state().unwrap(), (1300, AdminState::Up));
        assert_eq!(tap.id(), id);
    }
}
