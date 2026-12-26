"""Episode coalescer turning bursts of events into compact chronological batches."""

from __future__ import annotations

from ha_monitor.filter import SemanticEvent


class EpisodeCoalescer:
    """Pure state machine for sliding quiet-window + max-cap + urgent coalescing."""

    def __init__(
        self,
        quiet_seconds: float = 15.0,
        max_seconds: float = 45.0,
        urgent_flush_seconds: float = 3.0,
    ) -> None:
        self.quiet_seconds = quiet_seconds
        self.max_seconds = max_seconds
        self.urgent_flush_seconds = urgent_flush_seconds
        self._buffer: list[SemanticEvent] = []
        self._first_ts: float | None = None
        self._last_ts: float | None = None
        self._urgent_deadline: float | None = None

    def __len__(self) -> int:
        return len(self._buffer)

    def add(self, event: SemanticEvent, now: float) -> None:
        if not self._buffer:
            self._first_ts = now
        self._last_ts = now
        self._buffer.append(event)
        if event.urgent:
            candidate = now + self.urgent_flush_seconds
            if self._urgent_deadline is None or candidate < self._urgent_deadline:
                self._urgent_deadline = candidate

    def next_deadline(self) -> float | None:
        if not self._buffer or self._first_ts is None or self._last_ts is None:
            return None
        deadlines = [
            self._last_ts + self.quiet_seconds,
            self._first_ts + self.max_seconds,
        ]
        if self._urgent_deadline is not None:
            deadlines.append(self._urgent_deadline)
        return min(deadlines)

    def should_flush(self, now: float) -> bool:
        deadline = self.next_deadline()
        return deadline is not None and now >= deadline

    def flush(self, now: float) -> list[SemanticEvent]:
        del now
        events = sorted(self._buffer, key=lambda e: e.timestamp)
        self._buffer.clear()
        self._first_ts = None
        self._last_ts = None
        self._urgent_deadline = None
        return events
