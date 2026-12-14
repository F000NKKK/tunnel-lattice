//! Exercise the real native CLI's refusal before opening any interface.

#![cfg(all(target_os = "linux", feature = "native"))]

use std::process::Command;

#[test]
fn native_forwarder_rejects_unpaired_modes_before_reporting_ready() {
    for flags in [&["--offload"][..], &["--threads", "1"][..]] {
        let run = Command::new(env!("CARGO_BIN_EXE_tl-async-native"))
            .args([
                "--iface1", "tun11", "--ip1", "10.0.1.1", "--iface2", "tun22", "--ip2", "10.0.2.1",
            ])
            .args(flags)
            .output()
            .expect("native benchmark binary starts");
        assert_eq!(run.status.code(), Some(1), "{flags:?}");
        assert!(
            run.stdout.is_empty(),
            "{flags:?}: did not announce readiness"
        );
        assert!(
            String::from_utf8_lossy(&run.stderr).contains("requires two workers"),
            "{flags:?}: {:?}",
            run.stderr
        );
    }
}
