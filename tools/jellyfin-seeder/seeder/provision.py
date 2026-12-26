"""Idempotent, resumable, bounded-concurrency Jellyfin provisioning workflow with live TUI."""

from __future__ import annotations

import asyncio
import logging

from seeder.compose import (
    compose_stop,
    compose_up,
    prepare_server_config_dir,
    resolve_image_digest,
)
from seeder.config import SeederConfig
from seeder.jellyfin import JellyfinAPI
from seeder.manifest import Manifest
from seeder.ui import ProvisioningTui, ServerTuiRow

log = logging.getLogger(__name__)


async def _provision_single_server(
    config: SeederConfig,
    manifest: Manifest,
    server_id: int,
    *,
    provision_sem: asyncio.Semaphore,
    scan_sem: asyncio.Semaphore,
    docker_lock: asyncio.Lock,
    manifest_lock: asyncio.Lock,
    tui: ProvisioningTui,
    force: bool = False,
) -> None:
    name = config.server_name(server_id)
    host_url = config.server_host_url(server_id)

    async with manifest_lock:
        states = manifest.get_provisioning_states()
        existing = states.get(server_id)
        if not force and existing and existing.get("status") == "completed":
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
        error: str | None = None,
    ) -> None:
        async with manifest_lock:
            manifest.set_provisioning_state(
                server_id,
                step=step,
                status=status,
                scan_duration_secs=scan_duration,
                error=error,
            )
            tui.update(
                server_id,
                step=step,
                status=status,
                scan_duration_secs=scan_duration,
                error=error,
            )

    try:
        # When stop_after_scan is enabled, hold scan_sem across the entire container lifecycle
        # so at most `scan_concurrency` containers run at once (prevents RAM/IO storms).
        if config.resources.stop_after_scan:
            await set_state("waiting for slot", "in_progress")
            async with scan_sem:
                await _start_configure_and_scan(
                    config,
                    manifest,
                    server_id,
                    name=name,
                    host_url=host_url,
                    docker_lock=docker_lock,
                    manifest_lock=manifest_lock,
                    set_state=set_state,
                    tui=tui,
                )
            return

        async with provision_sem:
            await _start_and_configure(
                config,
                manifest,
                server_id,
                name=name,
                host_url=host_url,
                docker_lock=docker_lock,
                manifest_lock=manifest_lock,
                set_state=set_state,
            )

        await set_state("waiting for scan slot", "in_progress")
        async with scan_sem:
            elapsed = await _scan_server(
                config,
                manifest,
                server_id,
                host_url=host_url,
                manifest_lock=manifest_lock,
                set_state=set_state,
                tui=tui,
            )

        await set_state("completed", "completed", scan_duration=elapsed)
    except Exception as exc:
        log.debug("[%s] Provisioning failed: %s", name, exc, exc_info=True)
        await set_state("failed", "failed", error=str(exc))
        raise


async def _start_and_configure(
    config: SeederConfig,
    manifest: Manifest,
    server_id: int,
    *,
    name: str,
    host_url: str,
    docker_lock: asyncio.Lock,
    manifest_lock: asyncio.Lock,
    set_state,
) -> None:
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

        await set_state("authenticating", "in_progress")
        await api.authenticate(config.jellyfin.username, config.jellyfin.password)
        sys_info = await api.get_system_info()
        jf_server_id = sys_info.get("Id")

        await set_state("configuring libraries", "in_progress")
        await api.configure_performance_settings(name)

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

        api_key = await api.ensure_api_key("jellyfin-seeder")
        async with manifest_lock:
            manifest.set_server_credentials(
                server_id,
                api_key=api_key,
                jellyfin_server_id=jf_server_id,
            )


async def _scan_server(
    config: SeederConfig,
    manifest: Manifest,
    server_id: int,
    *,
    host_url: str,
    manifest_lock: asyncio.Lock,
    set_state,
    tui: ProvisioningTui,
) -> float:
    await set_state("scanning library (0.0%)", "in_progress")
    last_persisted = -1.0

    def _on_scan_pct(pct: float) -> None:
        nonlocal last_persisted
        label = f"scanning library ({pct:.1f}%)"
        tui.update(server_id, step=label, status="in_progress")
        if pct - last_persisted >= 1.0:
            last_persisted = pct
            manifest.set_provisioning_state(server_id, step=label, status="in_progress")

    async with JellyfinAPI(host_url) as api:
        await api.authenticate(config.jellyfin.username, config.jellyfin.password)
        await api.trigger_library_scan()
        return await api.wait_for_library_scan(on_progress=_on_scan_pct)


async def _start_configure_and_scan(
    config: SeederConfig,
    manifest: Manifest,
    server_id: int,
    *,
    name: str,
    host_url: str,
    docker_lock: asyncio.Lock,
    manifest_lock: asyncio.Lock,
    set_state,
    tui: ProvisioningTui,
) -> None:
    await _start_and_configure(
        config,
        manifest,
        server_id,
        name=name,
        host_url=host_url,
        docker_lock=docker_lock,
        manifest_lock=manifest_lock,
        set_state=set_state,
    )
    elapsed = await _scan_server(
        config,
        manifest,
        server_id,
        host_url=host_url,
        manifest_lock=manifest_lock,
        set_state=set_state,
        tui=tui,
    )
    await set_state("stopping container", "in_progress", scan_duration=elapsed)
    async with docker_lock:
        await asyncio.to_thread(compose_stop, config, [name], quiet=True)
    await set_state("completed", "completed", scan_duration=elapsed)


async def provision_all(
    config: SeederConfig,
    manifest: Manifest,
    *,
    force: bool = False,
) -> None:
    """Provision and scan all configured Jellyfin instances with a live Rich TUI."""
    digest = resolve_image_digest(config.jellyfin.image)
    if digest:
        manifest.upsert_environment(config, jellyfin_digest=digest)

    servers_by_id = {int(s["server_id"]): s for s in manifest.get_servers()}
    tui_rows = [
        ServerTuiRow(
            server_id=sid,
            name=config.server_name(sid),
            port=config.server_port(sid),
            expected_items=(
                int(servers_by_id[sid]["expected_movies"])
                + int(servers_by_id[sid]["expected_episodes"])
                if sid in servers_by_id
                else 0
            ),
        )
        for sid in range(1, config.distribution.instances + 1)
    ]

    provision_sem = asyncio.Semaphore(config.resources.provision_concurrency)
    scan_sem = asyncio.Semaphore(config.resources.scan_concurrency)
    docker_lock = asyncio.Lock()
    manifest_lock = asyncio.Lock()

    with ProvisioningTui(tui_rows) as tui:
        tasks = [
            asyncio.create_task(
                _provision_single_server(
                    config,
                    manifest,
                    sid,
                    provision_sem=provision_sem,
                    scan_sem=scan_sem,
                    docker_lock=docker_lock,
                    manifest_lock=manifest_lock,
                    tui=tui,
                    force=force,
                )
            )
            for sid in range(1, config.distribution.instances + 1)
        ]
        await asyncio.gather(*tasks)
