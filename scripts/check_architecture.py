#!/usr/bin/env python3
"""Check declared dependency and feature boundaries without resolving packages."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
import unittest

ROOT = Path(__file__).resolve().parents[1]
FACADE = "tunnel-lattice"
CORE = FACADE + "-core"
MODEL = FACADE + "-model"
PLATFORM = FACADE + "-platform"
OFFLOAD = FACADE + "-offload"
COORD = FACADE + "-async"
LINUX = FACADE + "-backend-linux"
DARWIN = FACADE + "-backend-darwin"
WINDOWS = FACADE + "-backend-windows"
FOUNDATION = CORE
ASYNC = "async-lattice"
MATERIA = "mem-materia"
REGISTRY_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
FOUNDATIONS = {ASYNC: "0.5.0", MATERIA: "0.5.0", "cap-potentia": "0.1.0", "link-lattice": "0.1.0", "ip-lattice": "0.1.0"}
REQUIRED_FOUNDATIONS = {ASYNC, "async-lattice-core", MATERIA,
                        "mem-materia-core", "cap-potentia-core", "link-lattice-model",
                        "ip-lattice-model", "ip-lattice-ipv4", "ip-lattice-ipv6"}
GIT_FAMILIES = ("transport-lattice",)
BACKENDS = {"linux": LINUX, "macos": DARWIN, "windows": WINDOWS}


def foundation_version(name):
    for family, version in FOUNDATIONS.items():
        if name == family or name.startswith(family + "-"):
            return version
    return None


def resolved_violations(metadata):
    """Keep foundation and shared protocol identities coherent."""
    errors = []
    by_name = {}
    git_sources = {family: set() for family in GIT_FAMILIES}
    for package in metadata["packages"]:
        name = package["name"]
        expected = foundation_version(name)
        if expected is not None:
            by_name.setdefault(name, []).append(package)
            if package["version"] != expected or package["source"] != REGISTRY_SOURCE:
                errors.append(f"{name}: expected registry {expected}, got {package['id']}")
        for family in GIT_FAMILIES:
            if name == family or name.startswith(family + "-"):
                git_sources[family].add(package["source"])
                by_name.setdefault(name, []).append(package)
    for name in sorted(REQUIRED_FOUNDATIONS - by_name.keys()):
        errors.append(f"{name}: missing resolved foundation")
    for name, packages in sorted(by_name.items()):
        if len(packages) != 1:
            errors.append(f"{name}: multiple resolved identities")
    for family, sources in git_sources.items():
        if len(sources) != 1 or any(
            not source or not source.startswith(f"git+https://github.com/F000NKKK/{family}?rev=")
            for source in sources
        ):
            errors.append(f"{family}: expected one pinned canonical Git revision")
    return errors


def resolved_fixture():
    packages = [
        {"name": name, "version": foundation_version(name), "source": REGISTRY_SOURCE,
         "id": name + "@" + foundation_version(name)}
        for name in sorted(REQUIRED_FOUNDATIONS)
    ]
    for family, suffix in (("transport-lattice", "-tcp"),):
        packages.append({"name": family + suffix, "version": "0.1.0",
                         "source": f"git+https://github.com/F000NKKK/{family}?rev=abc#abc",
                         "id": family + suffix + "@0.1.0"})
    return {"packages": packages}


def target(os):
    return f'cfg(target_os = "{os}")'


def edge(name, cfg=None, optional=False, kind="normal"):
    return name, cfg, optional, kind


UNIX = 'cfg(any(target_os = "linux", target_os = "macos"))'
WIN = 'cfg(windows)'
BASE = {edge(CORE), edge(MODEL), edge(PLATFORM)}
POLICY = {
    CORE: {edge("async-lattice-core"), edge("mem-materia-core")},
    MODEL: {edge(CORE), edge("link-lattice-model")},
    PLATFORM: {edge(CORE), edge("cap-potentia-core"),
               edge("libc", target("linux"), kind="dev")},
    OFFLOAD: {edge(CORE), edge(PLATFORM), edge("ip-lattice-model"),
              edge("ip-lattice-ipv4"), edge("ip-lattice-ipv6"),
              edge("transport-lattice-model"), edge("transport-lattice-tcp"),
              edge("transport-lattice-udp")},
    COORD: {edge(ASYNC), edge(MATERIA), edge(CORE), edge(PLATFORM), edge("futures"), edge("criterion", kind="dev")},
    LINUX: BASE | {edge(OFFLOAD), edge("link-lattice-backend-linux", target("linux")),
                   edge(ASYNC, target("linux"), True), edge("libc", target("linux"))},
    DARWIN: BASE | {edge("link-lattice-backend-darwin", target("macos")),
                    edge(ASYNC, target("macos"), True), edge("libc", target("macos")),
                    edge(ASYNC, target("linux"), kind="dev"), edge("libc", target("linux"), kind="dev")},
    WINDOWS: BASE | {edge(ASYNC, optional=True), edge(ASYNC, WIN, True),
                      edge("libloading", WIN), edge("windows-sys", WIN)},
    FACADE: BASE | {edge(COORD, optional=True), edge("link-lattice-ethernet", optional=True), edge("futures", kind="dev"),
                     *(edge(backend, target(os), True) for os, backend in BACKENDS.items())},
}
FEATURES = {
    MODEL: {"backend": set()},
    PLATFORM: {"async": set(), "backend": set()},
    OFFLOAD: {"async": set()},
    COORD: {os: {f"{ASYNC}/{os}"} for os in BACKENDS},
    **{backend: {"async": {f"{PLATFORM}/async", f"dep:{ASYNC}"} | ({f"{OFFLOAD}/async"} if backend == LINUX else set())}
       for backend in BACKENDS.values()},
    FACADE: {
        "async": {f"dep:{COORD}", f"{PLATFORM}/async"},
        "ethernet": {"async", "dep:link-lattice-ethernet"},
        **{os: {f"dep:{backend}", f"{backend}/async", "async", f"{COORD}/{os}"}
           for os, backend in BACKENDS.items()},
    },
}
DEP_FEATURES = {
    (COORD, edge(PLATFORM)): {"async"},
    (COORD, edge(MATERIA)): {"native"},
    (COORD, edge("criterion", kind="dev")): {"cargo_bench_support"},
    **{(backend, edge(MODEL)): {"backend"} for backend in (LINUX, DARWIN, WINDOWS)},
    (LINUX, edge(PLATFORM)): {"backend"},
    (OFFLOAD, edge(PLATFORM)): {"backend"},
    (DARWIN, edge(PLATFORM)): {"backend"},
    (DARWIN, edge(ASYNC, target("linux"), kind="dev")): {"linux"},
    (LINUX, edge(ASYNC, target("linux"), True)): {"linux"},
    (DARWIN, edge(ASYNC, target("macos"), True)): {"macos"},
    (WINDOWS, edge(ASYNC, WIN, True)): {"windows"},
    (WINDOWS, edge("windows-sys", WIN)): {
        "Win32_Foundation", "Win32_NetworkManagement_IpHelper",
        "Win32_NetworkManagement_Ndis", "Win32_Networking_WinSock", "Win32_System_Threading"},
}
NO_DEFAULTS = {
    (PLATFORM, edge("cap-potentia-core")),
    (CORE, edge("mem-materia-core")),
    (COORD, edge(MATERIA)),
    (COORD, edge("criterion", kind="dev")),
}


def violations(metadata):
    members = set(metadata["workspace_members"])
    packages = [p for p in metadata["packages"] if p["id"] in members]
    by_name = {p["name"]: p for p in packages}
    errors = []
    if len(by_name) != len(packages) or len(packages) != len(members):
        errors.append("workspace package identities are missing or ambiguous")
    for name in sorted(POLICY.keys() - by_name.keys()):
        errors.append(f"{name}: expected workspace member missing")
    for name in sorted(by_name.keys() - POLICY.keys()):
        errors.append(f"{name}: new workspace member needs boundary review")
    for name, package in sorted(by_name.items()):
        if name not in POLICY:
            continue
        seen = set()
        for dep in package["dependencies"]:
            other = dep["name"]
            key = edge(other, dep["target"], dep["optional"], dep["kind"] or "normal")
            if key not in POLICY[name]:
                errors.append(f"{name}: forbidden dependency {key!r} ({dep['kind']})")
                continue
            if key in seen:
                errors.append(f"{name}: duplicate dependency {key!r}")
            seen.add(key)
            if other in POLICY:
                if other not in by_name:
                    errors.append(f"{name}: missing workspace target {other}")
                else:
                    expected = Path(by_name[other]["manifest_path"]).parent
                    actual = dep.get("path")
                    if actual is None or Path(actual).resolve() != expected.resolve():
                        errors.append(f"{name}: {other} must refer to its workspace member")
            version = foundation_version(other)
            if version is not None and (
                dep.get("source") != REGISTRY_SOURCE
                or dep.get("req") != f"={version}"
                or dep.get("path") is not None
            ):
                errors.append(f"{name}: {other} must be published crates.io {version}")
            expected = DEP_FEATURES.get((name, key), set())
            if set(dep["features"]) != expected:
                errors.append(f"{name}: unexpected feature requests on {other}")
            if dep["uses_default_features"] != ((name, key) not in NO_DEFAULTS):
                errors.append(f"{name}: unexpected default feature policy on {other}")
        for key in sorted(POLICY[name] - seen, key=repr):
            errors.append(f"{name}: required dependency declaration missing: {key!r}")
        actual = {key: set(value) for key, value in package["features"].items()}
        if not actual.get("default"):
            actual.pop("default", None)
        expected = FEATURES.get(name, {})
        for feature in sorted(actual.keys() | expected.keys()):
            if actual.get(feature) != expected.get(feature):
                errors.append(f"{name}: feature {feature!r} differs from policy")
    return errors


def fixture():
    packages = [
        {
            "id": name, "name": name,
            "manifest_path": str(ROOT / "crates" / name / "Cargo.toml"),
            "dependencies": [
                {"name": dep, "kind": None if kind == "normal" else kind, "optional": opt, "target": cfg,
                 "features": sorted(DEP_FEATURES.get((name, edge(dep, cfg, opt, kind)), set())),
                 "uses_default_features": (name, edge(dep, cfg, opt, kind)) not in NO_DEFAULTS,
                 "path": str(ROOT / "crates" / dep) if dep in POLICY else None,
                 "source": REGISTRY_SOURCE if foundation_version(dep) else None,
                 "req": f"={foundation_version(dep)}" if foundation_version(dep) else None}
                for dep, cfg, opt, kind in sorted(edges, key=repr)
            ],
            "features": {key: sorted(value)
                         for key, value in FEATURES.get(name, {}).items()},
        }
        for name, edges in POLICY.items()
    ]
    return {"workspace_members": list(POLICY), "packages": packages}


class BoundaryTests(unittest.TestCase):
    def setUp(self):
        self.data = fixture()

    def package(self, name):
        return next(p for p in self.data["packages"] if p["name"] == name)

    def dependency(self, name, other, kind=None, target=None):
        return next(d for d in self.package(name)["dependencies"]
                    if d["name"] == other and d["kind"] == kind and d["target"] == target)

    def test_allowed(self):
        self.assertEqual(violations(self.data), [])

    def test_unknown_member(self):
        self.data["packages"].append({"id": "extra", "name": "extra"})
        self.data["workspace_members"].append("extra")
        self.assertTrue(any("boundary review" in e for e in violations(self.data)))

    def test_unreviewed_runtime(self):
        self.package(FOUNDATION)["dependencies"].append({
            "name": "tokio", "kind": None, "optional": True, "target": None,
        })
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_new_build_dependency(self):
        self.package(FOUNDATION)["dependencies"].append({
            "name": "libc", "kind": "build", "optional": False, "target": None,
        })
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_new_feature(self):
        self.package(FACADE)["features"]["unreviewed"] = ["linux"]
        self.assertTrue(any("feature 'unreviewed'" in e for e in violations(self.data)))

    def test_model_platform_siblings(self):
        self.package(PLATFORM)["dependencies"].append({
            "name": MODEL, "kind": None, "optional": False, "target": None,
        })
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_platform_rejects_all_protocol_models(self):
        for name in ("ip-lattice-model", "ip-lattice-ipv4", "ip-lattice-ipv6",
                     "transport-lattice-model", "transport-lattice-tcp",
                     "transport-lattice-udp", OFFLOAD):
            with self.subTest(dependency=name):
                dep = {"name": name, "kind": None, "optional": True,
                       "target": None, "features": [],
                       "uses_default_features": True}
                self.package(PLATFORM)["dependencies"].append(dep)
                self.assertTrue(any("forbidden dependency" in e for e in violations(self.data)))
                self.package(PLATFORM)["dependencies"].pop()

    def test_model_identity(self):
        self.dependency(FACADE, MODEL)["path"] = None
        self.assertTrue(any("workspace member" in e for e in violations(self.data)))

    def test_default_preserved(self):
        self.package(FACADE)["features"]["default"] = ["linux"]
        self.assertTrue(any("feature 'default'" in e for e in violations(self.data)))

    def test_native_no_foreign_runtime(self):
        self.package(FACADE)["features"]["linux"].append("tokio")
        self.assertTrue(any("feature 'linux'" in e for e in violations(self.data)))

    def test_legacy_runtime_feature_cannot_reappear(self):
        self.package(FACADE)["features"]["async-io"] = ["async"]
        self.assertTrue(any("feature 'async-io'" in e for e in violations(self.data)))

    def test_native_target(self):
        self.dependency(FACADE, DARWIN, target=target("macos"))["target"] = None
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_materia_stays_in_adapter_layer(self):
        self.package(PLATFORM)["dependencies"].append({
            "name": MATERIA, "kind": None, "optional": False, "target": None,
        })
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_materia_native_feature_only(self):
        self.dependency(COORD, MATERIA)["features"].append("runtime-dispatch")
        self.assertTrue(any("feature requests" in e for e in violations(self.data)))

    def test_native_optional(self):
        self.dependency(FACADE, LINUX, target=target("linux"))["optional"] = False
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_wrong_native_feature(self):
        self.dependency(WINDOWS, ASYNC, target=WIN)["features"] = ["linux"]
        self.assertTrue(any("feature requests" in e for e in violations(self.data)))

    def test_comparison_backend_stays_out_of_the_workspace(self):
        self.package(FACADE)["dependencies"].append({
            "name": "tun-rs", "kind": None, "optional": True, "target": None,
        })
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_platform_test_dependency_stays_dev(self):
        self.dependency(PLATFORM, "libc", kind="dev", target=target("linux"))["kind"] = None
        self.assertTrue(any("forbidden" in e for e in violations(self.data)))

    def test_foundation_declaration_version_and_source(self):
        for name, package in ((COORD, ASYNC), (COORD, MATERIA),
                              (PLATFORM, "cap-potentia-core")):
            with self.subTest(package=package):
                dep = self.dependency(name, package)
                previous = dict(dep)
                dep["req"] = "=0.3.0"
                self.assertTrue(any("published crates.io" in e for e in violations(self.data)))
                dep.update(previous, source=None)
                self.assertTrue(any("published crates.io" in e for e in violations(self.data)))
                dep.update(previous)

    def test_resolved_foundations(self):
        self.assertEqual(resolved_violations(resolved_fixture()), [])
        for name in REQUIRED_FOUNDATIONS:
            with self.subTest(name=name):
                data = resolved_fixture()
                dep = next(p for p in data["packages"] if p["name"] == name)
                dep["source"] = None
                self.assertTrue(any("expected registry" in e for e in resolved_violations(data)))

    def test_resolved_link_wrong_version_and_duplicate(self):
        data = resolved_fixture()
        link = next(p for p in data["packages"] if p["name"] == "link-lattice-model")
        data["packages"].append(dict(link, version="0.2.0"))
        errors = resolved_violations(data)
        self.assertTrue(any("expected registry" in e for e in errors))
        self.assertTrue(any("multiple resolved identities" in e for e in errors))

    def test_resolved_duplicate_and_missing_foundation(self):
        data = resolved_fixture()
        data["packages"].append(dict(data["packages"][0], version="0.3.0"))
        self.assertTrue(any("multiple resolved identities" in e for e in resolved_violations(data)))
        data["packages"] = [p for p in data["packages"] if p["name"] != MATERIA]
        self.assertTrue(any("missing resolved foundation" in e for e in resolved_violations(data)))

    def test_resolved_protocol_revision_split(self):
        for family in GIT_FAMILIES:
            data = resolved_fixture()
            data["packages"].append({"name": family + "-extra", "version": "0.1.0",
                                     "source": f"git+https://github.com/F000NKKK/{family}?rev=def#def",
                                     "id": family + "-extra@0.1.0"})
            self.assertTrue(any("one pinned canonical Git revision" in e for e in resolved_violations(data)))



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--resolved", action="store_true",
                        help="verify resolved all-features foundation identities")
    args = parser.parse_args()
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(BoundaryTests)
        return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1
    flags = ["--all-features"] if args.resolved else ["--no-deps"]
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", *flags, "--format-version", "1"],
        cwd=ROOT, text=True,
    ))
    errors = resolved_violations(metadata) if args.resolved else violations(metadata)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    if args.resolved:
        print("Resolved foundation and protocol identities verified.")
    else:
        print(f"Architecture boundaries verified for {len(POLICY)} workspace crates.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
