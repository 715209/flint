import queue
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "lib"))

from main import (
    METADATA_FORMAT, POLL_INTERVAL, POLL_WINDOW, SEPARATOR, STATUS_FORMAT,
    Media, Playback, parse_metadata, player_label,
)


def output(*fields):
    return SEPARATOR.join(fields) + "\n"


class MetadataTests(unittest.TestCase):
    def test_metadata_with_unicode_and_multiline_title(self):
        self.assertEqual(
            parse_metadata(output("Café\nMix", "Björk, Arca", "Album", "Playing", "true", "0.6")),
            Playback("Café Mix", "Björk, Arca", "Album", "Playing", True, 0.6),
        )

    def test_empty_fields_and_invalid_volume(self):
        self.assertEqual(
            parse_metadata(output("", "", "", "Paused", "false", "unknown")),
            Playback("", "", "", "Paused", False, None),
        )
        self.assertIsNone(parse_metadata(""))
        self.assertIsNone(parse_metadata("not formatted"))

    def test_player_label_omits_instance_suffix(self):
        self.assertEqual(player_label("spotify"), "Spotify")
        self.assertEqual(player_label("firefox.instance123"), "Firefox")

    def test_shuffle_values(self):
        for value, expected in (("On", True), ("Off", False), ("", None), ("unknown", None)):
            with self.subTest(value=value):
                self.assertIs(parse_metadata(output("", "", "", "Paused", value, "")).shuffle, expected)


class MediaTests(unittest.TestCase):
    def setUp(self):
        self.media = Media()
        self.media.changed = Mock()
        patcher = patch("main.subprocess.run")
        self.run = patcher.start()
        self.addCleanup(patcher.stop)

    def refresh(self, status="Playing", shuffle="false", players="spotify\n"):
        self.run.side_effect = [
            Mock(stdout=players),
            Mock(stdout=output("Song", "Artist", "Album", status, shuffle, "0.55")),
        ]
        self.media._refresh()

    def test_worker_stops_polling_when_idle_and_resumes_on_requests(self):
        clock = Mock(return_value=0)
        media = Media(clock=clock)
        worker = Mock()
        requests = media._requests
        media._requests = worker.requests
        media._refresh = worker.refresh
        media._perform = worker.perform
        steps = iter([
            (100, media.on_shown),
            (100 + POLL_INTERVAL, None),
            (100 + POLL_WINDOW - 0.5, None),
            (100 + POLL_WINDOW, None),
            (200, lambda: media.on_activate("mode:next:spotify")),
        ])

        def get(*, timeout):
            now, event = next(steps)
            clock.return_value = now
            if event is None:
                raise queue.Empty
            event()
            return requests.get_nowait()

        worker.requests.put.side_effect = requests.put
        worker.requests.get.side_effect = get
        with self.assertRaises(StopIteration):
            media._work()

        self.assertEqual(worker.mock_calls, [
            call.refresh(),
            call.requests.get(timeout=None),
            call.requests.put(None),
            call.refresh(),
            call.requests.get(timeout=POLL_INTERVAL),
            call.refresh(),
            call.requests.get(timeout=POLL_INTERVAL),
            call.refresh(),
            call.requests.get(timeout=0.5),
            call.requests.get(timeout=None),
            call.requests.put(("next", "spotify")),
            call.perform("next", "spotify"),
            call.refresh(),
            call.requests.get(timeout=POLL_INTERVAL),
        ])

    def test_playing_main_search_rows_use_titles_not_scores(self):
        self.refresh()
        self.run.reset_mock()
        self.assertEqual(self.media.on_query("  ", False), [])
        rows = self.media.on_query("pause spotify", False)
        self.assertEqual(
            [item["title"] for item in rows],
            ["Pause Spotify — Music", "Next track (Skip) · Spotify", "Previous track · Spotify"],
        )
        self.assertTrue(all(item["detail"] == "Song — Artist · Spotify" for item in rows))
        self.assertTrue(all("score" not in item for item in rows))
        self.run.assert_not_called()

    def test_mode_rows_and_filter(self):
        self.refresh(shuffle="true", players="spotify\nfirefox.instance123\n")
        rows = self.media.on_query("", True)
        self.assertEqual(
            [item["title"] for item in rows],
            ["Song", "Pause", "Next track", "Previous track", "Shuffle: On", "Switch to Firefox"],
        )
        self.assertEqual(rows[0]["detail"], "Artist · Album · Playing")
        self.assertEqual(rows[0]["action"], "Pause")
        self.assertEqual(len({item["key"] for item in rows}), len(rows))
        self.assertEqual(self.media.on_query("ALBUM", True), rows[:1])
        self.assertEqual(self.media.on_query("firefox", True), rows[-1:])
        self.assertEqual(self.media.on_query("nothing matches", True), [])

    def test_paused_rows_and_change_notification(self):
        self.refresh()
        self.refresh()
        self.media.changed.assert_called_once()
        self.refresh(status="Paused")
        self.assertEqual(self.media.changed.call_count, 2)
        self.assertEqual(self.media.on_query("play", False)[0]["title"], "Play Spotify — Music")
        self.assertEqual(self.media.on_query("", True)[1]["title"], "Play")
        self.assertEqual(self.media.on_query("", True)[4]["title"], "Shuffle: Off")

    def test_no_player_clears_stale_rows(self):
        self.refresh()
        self.run.side_effect = None
        self.run.return_value = Mock(stdout="")
        self.media._refresh()
        self.assertEqual(self.media.changed.call_count, 2)
        self.assertEqual(self.media.on_query("spotify", False), [])
        self.assertEqual([item["title"] for item in self.media.on_query("", True)], ["No media playing"])
        self.assertEqual(self.media.on_activate("mode:noop"), "stay")
        self.assertTrue(self.media._requests.empty())

    def test_mode_omits_shuffle_when_player_does_not_report_it(self):
        self.refresh(shuffle="", players="firefox.instance123\nspotify\n")
        self.assertEqual(
            [item["title"] for item in self.media.on_query("", True)],
            ["Song", "Pause", "Next track", "Previous track", "Switch to Spotify"],
        )

    def test_refresh_falls_back_to_status_for_player_without_metadata(self):
        self.run.side_effect = [
            Mock(stdout="firefox.instance123\n"),
            subprocess.CalledProcessError(1, "playerctl"),
            Mock(stdout=output("Stopped", "false", "0.5")),
        ]
        self.media._refresh()
        rows = self.media.on_query("", True)
        self.assertEqual(rows[0]["title"], "Firefox")
        self.assertEqual(rows[0]["detail"], "Stopped")
        self.assertEqual(rows[1]["title"], "Play")
        self.assertEqual(
            [call.args[0] for call in self.run.call_args_list],
            [
                ["playerctl", "-l"],
                ["playerctl", "-p", "firefox.instance123", "metadata", "-f", METADATA_FORMAT],
                ["playerctl", "-p", "firefox.instance123", "status", "-f", STATUS_FORMAT],
            ],
        )

    def test_missing_playerctl_or_timeout_does_not_break_refresh(self):
        for error in (FileNotFoundError(), subprocess.TimeoutExpired("playerctl", 1)):
            with self.subTest(error=error):
                self.run.side_effect = error
                self.media._refresh()
                self.assertEqual(self.media.on_query("music", False), [])
        self.media.changed.assert_not_called()

    def test_activation_queues_actions_and_returns_immediately(self):
        self.refresh()
        mode = self.media.on_query("", True)
        search = self.media.on_query("pause", False)
        self.run.reset_mock(side_effect=True)
        self.assertEqual(self.media.on_activate(search[0]["key"]), "hide")
        self.assertEqual(self.media.on_activate(mode[0]["key"]), "stay")
        self.assertEqual(self.media.on_activate(mode[2]["key"]), "stay")
        self.assertEqual(self.media.on_activate(mode[4]["key"]), "stay")
        self.run.assert_not_called()
        while not self.media._requests.empty():
            self.media._perform(*self.media._requests.get_nowait())
        self.assertEqual(
            [call.args[0] for call in self.run.call_args_list],
            [
                ["playerctl", "-p", "spotify", "pause"],
                ["playerctl", "-p", "spotify", "play-pause"],
                ["playerctl", "-p", "spotify", "next"],
                ["playerctl", "-p", "spotify", "shuffle", "Toggle"],
            ],
        )

    def test_switch_targets_player_instance_and_falls_back_when_it_exits(self):
        players = "spotify\nfirefox.instance123\n"
        self.refresh(players=players)
        switch = self.media.on_query("", True)[-1]
        self.assertEqual(self.media.on_activate(switch["key"]), "stay")
        self.media._perform(*self.media._requests.get_nowait())
        self.refresh(players=players)
        self.assertEqual(self.run.call_args.args[0][1:3], ["-p", "firefox.instance123"])
        self.assertEqual(self.media.on_query("", True)[-1]["title"], "Switch to Spotify")
        self.refresh()
        self.assertEqual(self.run.call_args.args[0][1:3], ["-p", "spotify"])


if __name__ == "__main__":
    unittest.main()
