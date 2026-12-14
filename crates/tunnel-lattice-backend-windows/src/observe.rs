//! Native Windows device observation. No shell commands or cached state.

use std::io;

use tunnel_lattice_core::{Error, PlatformErrorCode, Result};
use tunnel_lattice_model::{Device, DeviceId, DeviceKind, backend::admin_from_oper_status};

pub(crate) fn io_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::PermissionDenied => Error::PermissionDenied,
        io::ErrorKind::NotFound => Error::NotFound,
        io::ErrorKind::AlreadyExists => Error::AlreadyExists,
        io::ErrorKind::InvalidInput => Error::InvalidState,
        io::ErrorKind::Unsupported => Error::Unsupported,
        _ => Error::Platform(
            error
                .raw_os_error()
                .map_or(PlatformErrorCode::Unknown, |code| {
                    PlatformErrorCode::Windows(code as u32)
                }),
        ),
    }
}

/// Convert the native fields without substituting a cached name or index.
fn observed(luid: u64, alias: &[u16], mtu: u32, oper_status: i32) -> Result<Device> {
    if luid == 0 || mtu == 0 {
        return Err(Error::InvalidState);
    }
    let end = alias
        .iter()
        .position(|&unit| unit == 0)
        .ok_or(Error::InvalidState)?;
    if end == 0 {
        return Err(Error::InvalidState);
    }
    let name = String::from_utf16(&alias[..end]).map_err(|_| Error::InvalidState)?;
    Ok(Device::new(
        DeviceId::new(luid),
        name,
        DeviceKind::Tun,
        mtu,
        admin_from_oper_status(oper_status),
    ))
}

#[cfg(windows)]
pub(crate) fn snapshot(
    luid: windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH,
) -> Result<Device> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetIfEntry2, MIB_IF_ROW2};

    // SAFETY: Value is the integer representation of NET_LUID_LH.
    let expected = unsafe { luid.Value };
    if expected == 0 {
        return Err(Error::InvalidState);
    }
    // SAFETY: the native structure consists of zero-initializable fields.
    let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
    row.InterfaceLuid = luid;
    // SAFETY: row is writable for the call and its LUID identifies the adapter.
    let result = unsafe { GetIfEntry2(&mut row) };
    if result != 0 {
        return Err(io_error(io::Error::from_raw_os_error(result as i32)));
    }
    // SAFETY: GetIfEntry2 initialized the row's LUID.
    let actual = unsafe { row.InterfaceLuid.Value };
    if actual != expected {
        return Err(Error::NotFound);
    }
    observed(actual, &row.Alias, row.Mtu, row.OperStatus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tunnel_lattice_model::{AdminState, backend::IF_OPER_STATUS_UP};

    #[test]
    fn snapshot_preserves_luid_and_decodes_utf16_alias() {
        let mut alias: Vec<_> = "Lattice-тун".encode_utf16().collect();
        alias.extend([0, 88]);
        let device = observed(0x1234_5678_9abc_def0, &alias, 1400, IF_OPER_STATUS_UP).unwrap();
        assert_eq!(device.id.value(), 0x1234_5678_9abc_def0);
        assert_eq!(device.name, "Lattice-тун");
        assert_eq!(device.mtu, 1400);
        assert_eq!(device.kind, DeviceKind::Tun);
        assert_eq!(device.admin_state, AdminState::Up);
    }

    #[test]
    fn invalid_native_identity_alias_and_mtu_are_not_fabricated() {
        for (luid, alias, mtu) in [
            (0, &[65, 0][..], 1500),
            (1, &[65][..], 1500),
            (1, &[0][..], 1500),
            (1, &[0xd800, 0][..], 1500),
            (1, &[65, 0][..], 0),
        ] {
            assert!(matches!(
                observed(luid, alias, mtu, 1),
                Err(Error::InvalidState)
            ));
        }
    }

    #[test]
    fn unknown_native_errors_retain_windows_codes() {
        assert!(matches!(
            io_error(io::Error::from_raw_os_error(12345)),
            Error::Platform(PlatformErrorCode::Windows(12345))
        ));
    }
}
