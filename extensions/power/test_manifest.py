from pathlib import Path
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
