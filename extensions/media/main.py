import queue
import subprocess
import threading
from dataclasses import dataclass
from time import monotonic

from flint_extension import Extension


SEPARATOR = "\x1f"
STATUS_FORMAT = SEPARATOR.join(("{{status}}", "{{shuffle}}", "{{volume}}"))
METADATA_FORMAT = SEPARATOR.join(
    ("{{title}}", "{{artist}}", "{{album}}", STATUS_FORMAT)
)
POLL_INTERVAL = 1
POLL_WINDOW = 60
CONTROLS = {
    "play": ("Play", "media-playback-start"),
    "pause": ("Pause", "media-playback-pause"),
    "next": ("Next track", "media-skip-forward"),
    "previous": ("Previous track", "media-skip-backward"),
    "shuffle": ("Shuffle", "media-playlist-shuffle"),
}


@dataclass(frozen=True)
class Playback:
    title: str
    artist: str
    album: str
    status: str
    shuffle: bool | None
    volume: float | None


@dataclass(frozen=True)
class State:
    players: tuple[str, ...]
    active: str
    playback: Playback


def player_label(player):
    return player.partition(".")[0].title()


def parse_metadata(output):
    fields = output.split(SEPARATOR)
    if len(fields) != 6:
        return None
    title, artist, album, status, shuffle, volume = (
        " ".join(field.split()) for field in fields
    )
    try:
        volume = float(volume)
    except ValueError:
        volume = None
    shuffle = {"true": True, "on": True, "false": False, "off": False}.get(shuffle.casefold())
    return Playback(title, artist, album, status, shuffle, volume)


def playerctl(*args):
    try:
        result = subprocess.run(
            ["playerctl", *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            errors="replace",
            check=True,
            timeout=1,
        )
    except (OSError, subprocess.SubprocessError):
        return ""
    return result.stdout


def row(scope, command, player, title, detail="", **extra):
    return {
        "key": f"{scope}:{command}:{player}",
        "title": title,
        "detail": detail,
        **extra,
    }


def control(scope, command, player, title=None, detail=""):
    label, icon = CONTROLS[command]
    return row(scope, command, player, title or label, detail, action=label.split()[0], icon=icon)


class Media(Extension):
    def __init__(self, *, clock=monotonic):
        self._state = None
        self._selected = None
        self._requests = queue.Queue()
        self._clock = clock

    def on_init(self, settings):
        threading.Thread(target=self._work, daemon=True).start()

    def on_shown(self):
        self._requests.put(None)

    def _work(self):
        self._refresh()
        poll_until = self._clock()
        while True:
            remaining = poll_until - self._clock()
            timeout = min(POLL_INTERVAL, remaining) if remaining > 0 else None
            try:
                request = self._requests.get(timeout=timeout)
            except queue.Empty:
                if self._clock() >= poll_until:
                    continue
            else:
                poll_until = self._clock() + POLL_WINDOW
                if request is not None:
                    self._perform(*request)
            self._refresh()

    def _refresh(self):
        players = tuple(dict.fromkeys(playerctl("-l").splitlines()))
        state = None
        if players:
            if self._selected not in players:
                self._selected = None
            active = self._selected or players[0]
            playback = parse_metadata(playerctl("-p", active, "metadata", "-f", METADATA_FORMAT))
            if playback is None:
                status = playerctl("-p", active, "status", "-f", STATUS_FORMAT)
                playback = parse_metadata(SEPARATOR * 3 + status)
            if playback is not None:
                state = State(players, active, playback)
        if state != self._state:
            self._state = state
            self.changed()

    def _perform(self, command, player):
        if command == "switch":
            self._selected = player
        elif command == "shuffle":
            playerctl("-p", player, "shuffle", "Toggle")
        else:
            playerctl("-p", player, command)

    def on_query(self, query, mode):
        query = query.strip()
        state = self._state
        if state is None:
            if mode:
                return [{
                    "key": "mode:noop",
                    "title": "No media playing",
                    "detail": "Start a media player to control playback",
                    "kind": "Media",
                }]
            return []

        player = state.active
        label = player_label(player)
        playback = state.playback
        toggle = "pause" if playback.status == "Playing" else "play"
        verb = CONTROLS[toggle][0]
        if not mode:
            if not query:
                return []
            track = " — ".join(filter(None, (playback.title, playback.artist)))
            detail = " · ".join(filter(None, (track, label)))
            return [
                control("search", toggle, player, f"{verb} {label} — Music", detail),
                control("search", "next", player, f"Next track (Skip) · {label}", detail),
                control("search", "previous", player, f"Previous track · {label}", detail),
            ]

        detail = " · ".join(filter(None, (playback.artist, playback.album, playback.status)))
        rows = [
            row("mode", "play-pause", player, playback.title or label, detail, kind=label, action=verb),
            control("mode", toggle, player),
            control("mode", "next", player),
            control("mode", "previous", player),
        ]
        if playback.shuffle is not None:
            shuffle = "On" if playback.shuffle else "Off"
            rows.append(control("mode", "shuffle", player, f"Shuffle: {shuffle}"))
        rows.extend(
            row("mode", "switch", other, f"Switch to {player_label(other)}", action="Switch")
            for other in state.players
            if other != player
        )
        if query:
            query = query.casefold()
            rows = [
                item for item in rows
                if query in item["title"].casefold() or query in item["detail"].casefold()
            ]
        return rows

    def on_activate(self, key):
        scope, _, action = key.partition(":")
        command, _, player = action.partition(":")
        if player and scope in {"mode", "search"}:
            if command in CONTROLS or (scope == "mode" and command in {"switch", "play-pause"}):
                self._requests.put((command, player))
        return "stay" if scope == "mode" else "hide"


if __name__ == "__main__":
    Media().run()
