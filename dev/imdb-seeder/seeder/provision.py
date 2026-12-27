"""Bounded-concurrency Jellyfin provisioning with live Rich TUI and JSON state."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from typing import Any

from seeder.compose import compose_stop, compose_up, prepare_server_config_dir
from seeder.config import SeederConfig
from seeder.jellyfin import JellyfinAPI
from seeder.ui import ProvisioningTui, ServerTuiRow


def load_state(path: Path) -> dict[str, Any]:
    if path.exists():
        return json.loads(path.read_text(encoding="utf-8"))
    return {}


def save_state(path: Path, state: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    tmp.replace(path)


async def _provision_one(
    config: SeederConfig,
    state: dict[str, Any],
    server_id: int,
    *,
    sem: asyncio.Semaphore,
    docker_lock: asyncio.Lock,
    state_lock: asyncio.Lock,
    tui: ProvisioningTui,
    force: bool,
) -> None:
    name = config.server_name(server_id)
    host_url = config.server_host_url(server_id)
    key = str(server_id)

    async with state_lock:
        existing = state.setdefault("provisioning", {}).get(key, {})
        if not force and existing.get("status") == "completed":
            tui.update(
                server_id,
                step="completed",
                status="completed",
                scan_duration_secs=existing.get("scan_duration_secs"),
            )
            return

    async def set_state(
        step: str,
        status: str,
        *,
        scan_duration: float | None = None,
        api_key: str | None = None,
        error: str | None = None,
    ) -> None:
        async with state_lock:
            entry = state.setdefault("provisioning", {}).setdefault(key, {})
            entry["step"] = step
            entry["status"] = status
            if scan_duration is not None:
                entry["scan_duration_secs"] = round(scan_duration, 2)
            if api_key is not None:
                entry["api_key"] = api_key
            entry["error"] = error
            save_state(config.state_path, state)
            tui.update(
                server_id,
                step=step,
                status=status,
                scan_duration_secs=scan_duration,
                error=error,
            )

    try:
        await set_state("waiting for slot", "in_progress")
        async with sem:
            await set_state("starting container", "in_progress")
            prepare_server_config_dir(
                config.server_dir(server_id) / "config",
                sqlite_cache_size=config.jellyfin.sqlite_cache_size,
            )
            async with docker_lock:
                await asyncio.to_thread(compose_up, config, [name], quiet=True)

            async with JellyfinAPI(host_url) as api:
                await set_state("startup wizard", "in_progress")
                await api.complete_startup_wizard(
                    server_name=name,
                    username=config.jellyfin.username,
                    password=config.jellyfin.password,
                )
                await set_state("configuring libraries", "in_progress")
                await api.authenticate(config.jellyfin.username, config.jellyfin.password)
                await api.configure_server(name)
                await api.ensure_library(
                    name="Movies",
                    collection_type="movies",
                    paths=["/media/movies"],
                    fetch_remote_metadata=config.jellyfin.fetch_remote_metadata,
                )
                await api.ensure_library(
                    name="Shows",
                    collection_type="tvshows",
                    paths=["/media/shows"],
                    fetch_remote_metadata=config.jellyfin.fetch_remote_metadata,
                )
                await api.disable_scheduled_tasks()
                api_key = await api.ensure_api_key("imdb-seeder")

                await set_state("scanning library (0.0%)", "in_progress", api_key=api_key)
                last_pct = -1.0

                def _on_pct(pct: float) -> None:
                    nonlocal last_pct
                    label = f"scanning library ({pct:.1f}%)"
                    tui.update(server_id, step=label, status="in_progress")
                    if pct - last_pct >= 1.0:
                        last_pct = pct
                        state.setdefault("provisioning", {}).setdefault(key, {})["step"] = label
                        save_state(config.state_path, state)

                await api.trigger_library_scan()
                elapsed = await api.wait_for_library_scan(on_progress=_on_pct)

            if config.resources.stop_after_scan:
                await set_state("stopping container", "in_progress", scan_duration=elapsed)
                async with docker_lock:
                    await asyncio.to_thread(compose_stop, config, [name], quiet=True)

            await set_state("completed", "completed", scan_duration=elapsed)
    except Exception as exc:
        await set_state("failed", "failed", error=str(exc))
        raise


async def provision_all(config: SeederConfig, *, force: bool = False) -> None:
    """Provision and scan all configured Jellyfin instances with bounded concurrency."""
    state = load_state(config.state_path)
    stats = state.get("stats", {})
    per_m = stats.get("per_server_movies", {})
    per_e = stats.get("per_server_episodes", {})

    rows = [
        ServerTuiRow(
            server_id=sid,
            name=config.server_name(sid),
            port=config.server_port(sid),
            expected_items=int(per_m.get(str(sid), 0)) + int(per_e.get(str(sid), 0)),
        )
        for sid in range(1, config.distribution.instances + 1)
    ]

    sem = asyncio.Semaphore(config.resources.scan_concurrency)
    docker_lock = asyncio.Lock()
    state_lock = asyncio.Lock()

    with ProvisioningTui(rows) as tui:
        tasks = [
            asyncio.create_task(
                _provision_one(
                    config,
                    state,
                    sid,
                    sem=sem,
                    docker_lock=docker_lock,
                    state_lock=state_lock,
                    tui=tui,
                    force=force,
                )
            )
            for sid in range(1, config.distribution.instances + 1)
        ]
        await asyncio.gather(*tasks)
