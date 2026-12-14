#!/usr/bin/env bash
# Run only on a disposable Windows CI runner with the required drivers staged.
# Isolate the intermittent named TAP case, preserving failures and the rest of
# the privileged suite. All arguments are Cargo feature flags for this profile.

set -Eeuo pipefail

named='privileged_tests::requested_name_is_honored_exactly'
log="${RUNNER_TEMP:?RUNNER_TEMP must name the runner temp directory}/named-tuntap-tests.log"
named_status=0
suite_status=0

if cargo test -p tunnel-lattice-backend-tunrs "$@" -- --ignored --exact "$named" \
        --nocapture --test-threads=1 2>&1 | tee "$log"; then
    # libtest succeeds when the filter silently matches zero tests.
    if ! grep -Eq '^test result: ok\. 1 passed;' "$log"; then
        echo "::error::named TUN/TAP test did not run exactly once"
        named_status=1
    fi
else
    named_status=1
fi

if ((named_status != 0)); then
    # Capture the installation state before later tests can unload a device
    # or overwrite the most relevant SetupAPI log lines.
    if command -v pnputil.exe >/dev/null 2>&1; then
        pnputil.exe /enum-devices /class Net /problem || true
    fi
    windows_dir=${WINDIR:-${windir:-}}
    if [[ -n $windows_dir ]] && command -v cygpath >/dev/null 2>&1 \
            && log_dir=$(cygpath -u "$windows_dir"); then
        tail -n 100 "$log_dir/INF/setupapi.dev.log" || true
    fi
fi

cargo test -p tunnel-lattice-backend-tunrs "$@" -- --ignored \
    --skip windows_missing_driver_ --skip "$named" --nocapture || suite_status=1

((named_status == 0 && suite_status == 0))
