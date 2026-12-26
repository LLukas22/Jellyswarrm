"""Consistent snapshot and restore for seeded Jellyfin environments."""

from __future__ import annotations

import logging
import tarfile
from pathlib import Path

from seeder.compose import compose_stop
from seeder.config import SeederConfig

log = logging.getLogger(__name__)


def create_snapshot(
    config: SeederConfig, output_path: Path, *, stop_containers: bool = True
) -> Path:
    """Stop Jellyfin containers and archive SQLite state, configs, and compose file.

    Media hardlinks can be regenerated deterministically from the manifest; this snapshot
    preserves all Jellyfin databases, server configs, manifest, and compose definitions.
    """
    if stop_containers and config.compose_path.exists():
        log.info("Stopping Jellyfin containers for consistent database snapshot...")
        compose_stop(config)

    output = output_path.expanduser().resolve()
    output.parent.mkdir(parents=True, exist_ok=True)

    with tarfile.open(output, "w:gz") as tar:
        for rel in ("manifest.sqlite", "compose.yaml"):
            src = config.data_dir / rel
            if src.exists():
                tar.add(src, arcname=rel)

        if config.export_dir.exists():
            tar.add(config.export_dir, arcname="export")

        for sid in range(1, config.distribution.instances + 1):
            cfg_dir = config.server_dir(sid) / "config"
            if cfg_dir.exists():
                tar.add(cfg_dir, arcname=f"server-{sid:03d}/config")

    log.info("Created snapshot archive at %s", output)
    return output


def restore_snapshot(snapshot_path: Path, target_data_dir: Path) -> Path:
    """Restore a snapshot archive into `target_data_dir`."""
    archive = snapshot_path.expanduser().resolve()
    if not archive.exists():
        raise FileNotFoundError(f"Snapshot archive not found: {archive}")

    dest = target_data_dir.expanduser().resolve()
    dest.mkdir(parents=True, exist_ok=True)

    with tarfile.open(archive, "r:gz") as tar:
        tar.extractall(path=dest, filter="data")

    log.info("Restored snapshot %s into %s", archive, dest)
    return dest
