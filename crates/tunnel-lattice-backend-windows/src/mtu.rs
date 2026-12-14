//! IP-layer MTU mutation with dual-stack compensation.

use tunnel_lattice_core::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    V4,
    V6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pair {
    pub(crate) v4: u32,
    pub(crate) v6: u32,
}

impl Pair {
    pub(crate) fn effective(self) -> u32 {
        self.v4.min(self.v6)
    }
}

trait Access {
    fn get(&mut self, family: Family) -> Result<u32>;
    fn set(&mut self, family: Family, mtu: u32) -> Result<()>;
}

fn read_pair(access: &mut impl Access) -> Result<Pair> {
    let v4 = access.get(Family::V4)?;
    let v6 = access.get(Family::V6)?;
    if v4 == 0 || v6 == 0 {
        return Err(Error::InvalidState);
    }
    Ok(Pair { v4, v6 })
}

fn set_pair(access: &mut impl Access, mtu: u16) -> Result<()> {
    // IPv6 requires a minimum link MTU of 1280. Reject before native I/O.
    if mtu < 1280 {
        return Err(Error::InvalidState);
    }
    let mtu = u32::from(mtu);
    let before = read_pair(access)?;
    let changed_v4 = before.v4 != mtu;
    if changed_v4 {
        access.set(Family::V4, mtu)?;
    }
    if before.v6 != mtu
        && let Err(error) = access.set(Family::V6, mtu)
    {
        if changed_v4 {
            let _ = access.set(Family::V4, before.v4);
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(windows)]
mod native {
    use super::*;
    use windows_sys::Win32::{
        NetworkManagement::{
            IpHelper::{
                GetIpInterfaceEntry, InitializeIpInterfaceEntry, MIB_IPINTERFACE_ROW,
                SetIpInterfaceEntry,
            },
            Ndis::NET_LUID_LH,
        },
        Networking::WinSock::{AF_INET, AF_INET6},
    };

    pub(super) struct Interface(pub(super) NET_LUID_LH);

    impl Interface {
        fn row(&self, family: Family) -> Result<MIB_IPINTERFACE_ROW> {
            // SAFETY: this native struct consists of zero-initializable fields.
            let mut row: MIB_IPINTERFACE_ROW = unsafe { std::mem::zeroed() };
            // SAFETY: row is writable and live for each call.
            unsafe { InitializeIpInterfaceEntry(&mut row) };
            row.Family = match family {
                Family::V4 => AF_INET,
                Family::V6 => AF_INET6,
            };
            row.InterfaceLuid = self.0;
            let status = unsafe { GetIpInterfaceEntry(&mut row) };
            if status != 0 {
                return Err(crate::observe::io_error(std::io::Error::from_raw_os_error(
                    status as i32,
                )));
            }
            // SAFETY: both LUIDs have initialized integer representations.
            if unsafe { row.InterfaceLuid.Value != self.0.Value } {
                return Err(Error::NotFound);
            }
            Ok(row)
        }
    }

    impl Access for Interface {
        fn get(&mut self, family: Family) -> Result<u32> {
            Ok(self.row(family)?.NlMtu)
        }

        fn set(&mut self, family: Family, mtu: u32) -> Result<()> {
            // Re-read the current row on every write, including compensation,
            // so other settings are not restored from an old snapshot.
            let mut row = self.row(family)?;
            row.NlMtu = mtu;
            // Windows documents that IPv4 SitePrefixLength must be zero,
            // even when the row returned by GetIpInterfaceEntry differs.
            if family == Family::V4 {
                row.SitePrefixLength = 0;
            }
            // SAFETY: row contains a live IP interface key and valid fields.
            let status = unsafe { SetIpInterfaceEntry(&mut row) };
            if status != 0 {
                return Err(match status {
                    5 => Error::PermissionDenied,
                    2 | 1168 => Error::NotFound,
                    code => Error::Platform(tunnel_lattice_core::PlatformErrorCode::Windows(code)),
                });
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
pub(crate) fn read(luid: windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH) -> Result<Pair> {
    read_pair(&mut native::Interface(luid))
}

#[cfg(windows)]
pub(crate) fn set(
    luid: windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH,
    mtu: u16,
) -> Result<()> {
    set_pair(&mut native::Interface(luid), mtu)
}

/// Best-effort exact dual-family restoration after a later control failure.
#[cfg(windows)]
pub(crate) fn restore(
    luid: windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH,
    previous: Pair,
) {
    let mut access = native::Interface(luid);
    let _ = access.set(Family::V6, previous.v6);
    let _ = access.set(Family::V4, previous.v4);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        values: Pair,
        calls: Vec<(Family, Option<u32>)>,
        fail_v6_read: bool,
        fail_v6_write: bool,
        fail_revert: bool,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                values: Pair { v4: 1500, v6: 1450 },
                calls: Vec::new(),
                fail_v6_read: false,
                fail_v6_write: false,
                fail_revert: false,
            }
        }
    }

    impl Access for Fake {
        fn get(&mut self, family: Family) -> Result<u32> {
            self.calls.push((family, None));
            match family {
                Family::V4 => Ok(self.values.v4),
                Family::V6 if self.fail_v6_read => Err(Error::NotFound),
                Family::V6 => Ok(self.values.v6),
            }
        }

        fn set(&mut self, family: Family, mtu: u32) -> Result<()> {
            self.calls.push((family, Some(mtu)));
            match family {
                Family::V4 if self.fail_revert && mtu == 1500 => {
                    return Err(Error::InvalidState);
                }
                Family::V4 => self.values.v4 = mtu,
                Family::V6 if self.fail_v6_write => return Err(Error::PermissionDenied),
                Family::V6 => self.values.v6 = mtu,
            }
            Ok(())
        }
    }

    #[test]
    fn dual_stack_update_reads_both_values_before_mutating() {
        let mut fake = Fake::new();
        assert_eq!(read_pair(&mut fake).unwrap().effective(), 1450);
        fake.calls.clear();
        set_pair(&mut fake, 1400).unwrap();
        assert_eq!(fake.values, Pair { v4: 1400, v6: 1400 });
        assert_eq!(
            fake.calls,
            [
                (Family::V4, None),
                (Family::V6, None),
                (Family::V4, Some(1400)),
                (Family::V6, Some(1400)),
            ]
        );
    }

    #[test]
    fn failed_second_write_reverts_first_and_preserves_original_error() {
        let mut fake = Fake::new();
        fake.fail_v6_write = true;
        assert!(matches!(
            set_pair(&mut fake, 1400),
            Err(Error::PermissionDenied)
        ));
        assert_eq!(fake.values, Pair { v4: 1500, v6: 1450 });
        assert_eq!(fake.calls.last(), Some(&(Family::V4, Some(1500))));
        fake.fail_revert = true;
        assert!(matches!(
            set_pair(&mut fake, 1400),
            Err(Error::PermissionDenied)
        ));
        assert_eq!(fake.values.v4, 1400);
    }

    #[test]
    fn invalid_or_unobservable_configuration_does_not_mutate() {
        let mut fake = Fake::new();
        assert!(matches!(
            set_pair(&mut fake, 1279),
            Err(Error::InvalidState)
        ));
        assert!(fake.calls.is_empty());
        fake.fail_v6_read = true;
        assert!(matches!(set_pair(&mut fake, 1400), Err(Error::NotFound)));
        assert_eq!(fake.calls, [(Family::V4, None), (Family::V6, None)]);
    }

    #[test]
    fn unchanged_family_is_not_written_or_compensated() {
        let mut fake = Fake::new();
        fake.fail_v6_write = true;
        assert!(matches!(
            set_pair(&mut fake, 1500),
            Err(Error::PermissionDenied)
        ));
        assert_eq!(
            fake.calls,
            [
                (Family::V4, None),
                (Family::V6, None),
                (Family::V6, Some(1500))
            ]
        );
    }
}
