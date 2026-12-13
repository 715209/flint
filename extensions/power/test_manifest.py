from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest


class PowerManifestTest(unittest.TestCase):
    def setUp(self):
        with Path(__file__).with_name("manifest.toml").open("rb") as manifest:
            self.manifest = tomllib.load(manifest)

    def test_commands_have_titles_and_run_programs(self):
        self.assertNotIn("exec", self.manifest)
        commands = self.manifest["command"]
        self.assertEqual(len(commands), 6)
        for command in commands:
            with self.subTest(command=command):
                self.assertTrue(command["title"].strip())
                run = command["run"]
                self.assertIsInstance(run, list)
                self.assertTrue(run)
                self.assertTrue(run[0].strip())

    def test_destructive_commands_require_confirmation(self):
        confirmed = {
            command["title"]
            for command in self.manifest["command"]
            if command.get("confirm") is True
        }
        self.assertEqual(
            confirmed,
            {"Log out", "Reboot (Restart)", "Shut down (Power off)", "Reboot to firmware"},
        )

    def test_logout_selects_compositor_or_session(self):
        run = next(
            command["run"]
            for command in self.manifest["command"]
            if command["title"] == "Log out"
        )
        cases = [
            (
                {"NIRI_SOCKET": "niri", "HYPRLAND_INSTANCE_SIGNATURE": "hyprland"},
                ["niri|msg|action|quit|--skip-confirmation"],
            ),
            (
                {"HYPRLAND_INSTANCE_SIGNATURE": "hyprland"},
                ["hyprctl|dispatch|exit"],
            ),
            (
                {"XDG_SESSION_ID": "c1"},
                ["loginctl|terminate-session|c1"],
            ),
            (
                {},
                [
                    "loginctl|show-user|test-user|-p|Display|--value",
                    "loginctl|terminate-session|c2",
                ],
            ),
        ]
        with tempfile.TemporaryDirectory() as path:
            shell = Path(path) / "sh"
            shell.symlink_to("/bin/sh")
            for name in ("niri", "hyprctl", "loginctl"):
                stub = Path(path) / name
                stub.write_text(
                    "#!/bin/sh\n"
                    "printf '%s' \"${0##*/}\" >&2\n"
                    "printf '|%s' \"$@\" >&2\n"
                    "printf '\\n' >&2\n"
                    "if [ \"$1\" = show-user ]; then printf 'c2\\n'; fi\n",
                    encoding="utf-8",
                )
                stub.chmod(0o700)
            for env, expected in cases:
                with self.subTest(env=env):
                    result = subprocess.run(
                        run,
                        env={"PATH": path, "USER": "test-user", **env},
                        capture_output=True,
                        text=True,
                        check=True,
                    )
                    self.assertEqual(result.stderr.splitlines(), expected)
