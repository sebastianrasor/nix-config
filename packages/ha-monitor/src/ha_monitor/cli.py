"""Command-line entry point for ha-monitor."""

from __future__ import annotations

import argparse
import asyncio
import logging
import sys

from ha_monitor.config import MonitorConfig
from ha_monitor.daemon import run_audit, run_baseline_review, run_daemon
from ha_monitor.tier2 import sync_readonly_mcp_config


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="ha-monitor",
        description="Two-tier event-driven Home Assistant anomaly monitor",
    )
    parser.add_argument(
        "command",
        choices=["run", "audit", "review-notes", "sync-mcp"],
        help="run the live event daemon, execute a scheduled deep audit, review staged baseline notes, or sync read-only MCP config",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="force review-notes even if staged notes are unchanged since the last review",
    )
    parser.add_argument(
        "--log-level",
        default="INFO",
        choices=["DEBUG", "INFO", "WARNING", "ERROR"],
    )
    args = parser.parse_args(argv)

    logging.basicConfig(
        level=getattr(logging, args.log_level),
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )

    config = MonitorConfig.from_env()
    if args.command == "sync-mcp":
        ok = sync_readonly_mcp_config(
            config.global_mcp_config_file, config.workspace_mcp_config_file
        )
        return 0 if ok else 1
    if args.command == "audit":
        return run_audit(config)
    if args.command == "review-notes":
        return run_baseline_review(config, force=args.force)
    asyncio.run(run_daemon(config))
    return 0


if __name__ == "__main__":
    sys.exit(main())
