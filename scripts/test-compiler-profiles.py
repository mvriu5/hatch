"""Offline contracts for the compiler comparison and training script."""
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "profiles", Path(__file__).with_name("compiler-profiles.py")
)
profiles = importlib.util.module_from_spec(spec)
spec.loader.exec_module(profiles)


class CompilerProfiles(unittest.TestCase):
    def setUp(self):
        profiles.OUT.parent.mkdir(exist_ok=True)
        temp = tempfile.TemporaryDirectory(prefix="hatch test ", dir=profiles.OUT.parent)
        self.addCleanup(temp.cleanup)
        self.out = Path(temp.name)
        self.enterContext(patch.object(profiles, "OUT", self.out))

    def test_release_without_tools_or_profiles(self):
        with patch.dict(os.environ, RUSTFLAGS="-Cprofile-use=old", LLVM_PROFILE_FILE="old",
                        CARGO_ENCODED_RUSTFLAGS="-Cprofile-generate", CARGO_PROFILE_RELEASE_LTO="off"):
            for name, target in profiles.TARGETS.items():
                exe = profiles.binary(self.out / f"{name}-release", target)
                exe.parent.mkdir(parents=True)
                exe.touch()
                with patch.object(profiles.subprocess, "run") as cargo:
                    self.assertEqual(profiles.compile_variant(name, "release", ""), exe)
                cmd = cargo.call_args.args[0]
                self.assertIn("--locked", cmd)
                self.assertIn(target, cmd)
                self.assertEqual("native/Cargo.toml" in cmd, target == profiles.WORKER)
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["CARGO_ENCODED_RUSTFLAGS"], "")
                self.assertNotIn("RUSTFLAGS", env)
                self.assertNotIn("CARGO_PROFILE_RELEASE_LTO", env)
                self.assertNotIn("LLVM_PROFILE_FILE", env)

    def test_pgo_never_uses_old_or_empty_data(self):
        with patch.object(profiles, "profdata", return_value="tool"), \
             patch.object(profiles, "workload") as workload, \
             patch.object(profiles, "build", return_value=("exe", 1)) as build:
            for _ in range(2):
                with self.assertRaisesRegex(RuntimeError, "empty"):
                    profiles.compile_variant("worker", "pgo", "Ubuntu")
                raw = workload.call_args.args[3]
                (raw / "old.profraw").write_bytes(b"old")
            self.assertNotEqual(workload.call_args_list[0].args[3], raw)
            self.assertEqual(build.call_count, 2)
            for call in build.call_args_list:
                self.assertEqual(call.args[3], "-Cprofile-generate")

    def test_pgo_requires_nonzero_counts(self):
        raw = self.out / "raw"
        raw.mkdir()
        (raw / "empty.profraw").touch()
        with self.assertRaisesRegex(RuntimeError, "empty"):
            profiles.merge("tool", raw)
        (raw / "empty.profraw").write_bytes(b"data")
        with patch.object(profiles.subprocess, "run"), \
             patch.object(profiles.subprocess, "check_output",
                          return_value="Maximum function count: 0"):
            with self.assertRaisesRegex(RuntimeError, "no execution"):
                profiles.merge("tool", raw)

    def test_pgo_passes_share_target_and_preserve_paths_with_spaces(self):
        merged = self.out / "fresh data.profdata"
        directory = self.out / "windows-pgo"
        for root in (directory / "instrumented", directory):
            exe = profiles.binary(root, profiles.WINDOWS)
            exe.parent.mkdir(parents=True)
            exe.touch()
        with patch.object(profiles, "profdata"), patch.object(profiles, "workload") as workload, \
             patch.object(profiles, "merge", return_value=merged), \
             patch.object(profiles.subprocess, "run") as cargo:
            profiles.compile_variant("windows", "pgo", "")
        generate, use = cargo.call_args_list
        for call in (generate, use):
            self.assertIn(profiles.WINDOWS, call.args[0])
            self.assertEqual(call.kwargs["env"]["CARGO_PROFILE_RELEASE_LTO"], "thin")
            self.assertEqual(call.kwargs["env"]["CARGO_PROFILE_RELEASE_OPT_LEVEL"], "3")
        self.assertEqual(generate.kwargs["env"]["CARGO_ENCODED_RUSTFLAGS"], "-Cprofile-generate")
        self.assertEqual(use.kwargs["env"]["CARGO_ENCODED_RUSTFLAGS"], f"-Cprofile-use={merged}")
        self.assertEqual(workload.call_count, 4)

    def test_reserved_distros_never_run_as_root(self):
        for distro in ("Docker-Desktop", "docker-desktop-data", "-d", "a/b", ""):
            with self.assertRaises(ValueError):
                profiles.workload(profiles.WORKER, None, distro)


if __name__ == "__main__":
    unittest.main()
