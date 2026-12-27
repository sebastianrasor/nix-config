"""Configuration loaded from environment variables."""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path


@dataclass(frozen=True)
class MonitorConfig:
    ha_base_url: str
    llama_url: str
    monitor_dir: Path
    ha_token_file: Path
    notify_webhook_url_file: Path
    global_mcp_config_file: Path
    tier2_model: str = "gemini-4-neon-medium"
    audit_model: str = "gemini-4-neon-high"
    curator_model: str = "gemini-4-neon-low"
    agy_bin: str = "agy"
    episode_quiet_seconds: float = 15.0
    episode_max_seconds: float = 45.0
    urgent_flush_seconds: float = 3.0
    watchdog_interval_seconds: float = 300.0
    alert_cooldown_seconds: float = 21600.0
    tier2_benign_cooldown_seconds: float = 7200.0
    tier2_clearance_ttl_seconds: float = 21600.0
    tier1_timeout_seconds: float = 60.0
    tier2_timeout_seconds: float = 180.0
    audit_timeout_seconds: float = 600.0
    journal_max_bytes: int = 5 * 1024 * 1024
    max_saved_transcripts: int = 100

    @property
    def workspace_dir(self) -> Path:
        return self.monitor_dir / "workspace"

    @property
    def data_dir(self) -> Path:
        return self.monitor_dir / "data"

    @property
    def baseline_file(self) -> Path:
        return self.workspace_dir / "home-baseline.md"

    @property
    def monitor_settings_file(self) -> Path:
        return self.workspace_dir / "monitor-settings.json"

    @property
    def verdict_schema_file(self) -> Path:
        return self.workspace_dir / "verdict-schema.json"

    @property
    def workspace_mcp_config_file(self) -> Path:
        return self.workspace_dir / ".agents" / "mcp_config.json"

    @property
    def state_file(self) -> Path:
        return self.data_dir / "state.json"

    @property
    def journal_file(self) -> Path:
        return self.data_dir / "journal.jsonl"

    @property
    def suggested_notes_file(self) -> Path:
        return self.data_dir / "suggested-baseline-notes.md"

    @property
    def curator_conversation_id_file(self) -> Path:
        return self.data_dir / "curator-conversation-id"

    @property
    def transcripts_dir(self) -> Path:
        return self.data_dir / "transcripts"

    @property
    def ha_websocket_url(self) -> str:
        base = self.ha_base_url.rstrip("/")
        if base.startswith("https://"):
            return "wss://" + base.removeprefix("https://") + "/api/websocket"
        if base.startswith("http://"):
            return "ws://" + base.removeprefix("http://") + "/api/websocket"
        raise ValueError(f"Unsupported HA_BASE_URL scheme: {self.ha_base_url!r}")

    @classmethod
    def from_env(cls, env: dict[str, str] | None = None) -> MonitorConfig:
        source = os.environ if env is None else env
        monitor_dir = Path(
            source.get("HA_MONITOR_DIR", "/var/lib/antigravity/home/ha-monitor")
        )
        ha_base_url = source.get("HA_BASE_URL", "").strip()
        if not ha_base_url:
            raise ValueError("HA_BASE_URL environment variable is required")
        llama_url = source.get("LLAMA_URL", "http://172.30.0.1:11435").strip().rstrip("/")
        return cls(
            ha_base_url=ha_base_url.rstrip("/"),
            llama_url=llama_url,
            monitor_dir=monitor_dir,
            ha_token_file=Path(
                source.get("HA_TOKEN_FILE", str(monitor_dir / "secrets" / "ha-token"))
            ),
            notify_webhook_url_file=Path(
                source.get(
                    "NOTIFY_WEBHOOK_URL_FILE",
                    str(monitor_dir / "secrets" / "notify-webhook-url"),
                )
            ),
            global_mcp_config_file=Path(
                source.get(
                    "GLOBAL_MCP_CONFIG_FILE",
                    str(Path.home() / ".gemini" / "config" / "mcp_config.json"),
                )
            ),
            tier2_model=source.get("TIER2_MODEL", "gemini-4-neon-medium"),
            audit_model=source.get("AUDIT_MODEL", "gemini-4-neon-high"),
            curator_model=source.get("CURATOR_MODEL", "gemini-4-neon-low"),
            agy_bin=source.get("AGY_BIN", "agy"),
            episode_quiet_seconds=float(source.get("EPISODE_QUIET_SECONDS", "15")),
            episode_max_seconds=float(source.get("EPISODE_MAX_SECONDS", "45")),
            urgent_flush_seconds=float(source.get("URGENT_FLUSH_SECONDS", "3")),
            watchdog_interval_seconds=float(
                source.get("WATCHDOG_INTERVAL_SECONDS", "300")
            ),
            alert_cooldown_seconds=float(source.get("ALERT_COOLDOWN_SECONDS", "21600")),
            tier2_benign_cooldown_seconds=float(
                source.get("TIER2_BENIGN_COOLDOWN_SECONDS", "7200")
            ),
            tier2_clearance_ttl_seconds=float(
                source.get("TIER2_CLEARANCE_TTL_SECONDS", "21600")
            ),
            tier1_timeout_seconds=float(source.get("TIER1_TIMEOUT_SECONDS", "60")),
            tier2_timeout_seconds=float(source.get("TIER2_TIMEOUT_SECONDS", "180")),
            audit_timeout_seconds=float(source.get("AUDIT_TIMEOUT_SECONDS", "600")),
            journal_max_bytes=int(source.get("JOURNAL_MAX_BYTES", str(5 * 1024 * 1024))),
            max_saved_transcripts=int(source.get("MAX_SAVED_TRANSCRIPTS", "100")),
        )
