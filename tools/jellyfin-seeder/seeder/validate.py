"""Paginated Jellyfin library validation against the SQLite seed manifest."""

from __future__ import annotations

import asyncio
import logging
from dataclasses import dataclass, field
from typing import Any

from seeder.config import SeederConfig
from seeder.jellyfin import JellyfinAPI
from seeder.manifest import Manifest
from seeder.ui import make_item_progress

log = logging.getLogger(__name__)


@dataclass
class ServerValidationReport:
    server_id: int
    server_name: str
    passed: bool
    expected_movies: int
    actual_movies: int
    expected_series: int
    actual_series: int
    expected_episodes: int
    actual_episodes: int
    missing_count: int
    unexpected_count: int
    duplicate_count: int
    playback_ok: bool
    sample_missing: list[str] = field(default_factory=list)
    sample_unexpected: list[str] = field(default_factory=list)
    sample_duplicates: list[str] = field(default_factory=list)


async def _scan_type_pages(
    api: JellyfinAPI,
    *,
    user_id: str,
    jellyfin_type: str,
    page_size: int,
    server_id: int,
    expected_ids: set[str],
    manifest: Manifest,
    manifest_lock: asyncio.Lock,
) -> tuple[int, set[str], list[str], list[str], str | None]:
    """Stream all items of one Jellyfin type page-by-page without unbounded memory."""
    start = 0
    total_seen = 0
    seen_imdb: set[str] = set()
    duplicates: list[str] = []
    unexpected: list[str] = []
    sample_playable_id: str | None = None
    id_updates: list[tuple[str, str, int]] = []

    while True:
        page = await api.query_items_page(
            user_id=user_id,
            include_item_types=jellyfin_type,
            start_index=start,
            limit=page_size,
        )
        items = page.get("Items") or []
        if not items:
            break

        for item in items:
            total_seen += 1
            item_id = str(item.get("Id", ""))
            if sample_playable_id is None and jellyfin_type in ("Movie", "Episode") and item_id:
                sample_playable_id = item_id

            provider_ids = item.get("ProviderIds") or {}
            imdb_id = provider_ids.get("Imdb") or provider_ids.get("imdb")
            if not imdb_id:
                unexpected.append(f"missing-imdb:{item_id}")
                continue
            imdb_id = str(imdb_id)
            if imdb_id in seen_imdb:
                duplicates.append(imdb_id)
            else:
                seen_imdb.add(imdb_id)
                if imdb_id not in expected_ids:
                    unexpected.append(imdb_id)
                else:
                    id_updates.append((item_id, imdb_id, server_id))

        if len(id_updates) >= 2000:
            async with manifest_lock:
                manifest.update_assignment_jellyfin_ids(id_updates)
            id_updates = []

        start += len(items)
        total_records = int(page.get("TotalRecordCount", 0))
        if start >= total_records or len(items) < page_size:
            break

    if id_updates:
        async with manifest_lock:
            manifest.update_assignment_jellyfin_ids(id_updates)

    return total_seen, seen_imdb, duplicates, unexpected, sample_playable_id


async def _validate_server(
    config: SeederConfig,
    manifest: Manifest,
    server: dict[str, Any],
    *,
    sem: asyncio.Semaphore,
    manifest_lock: asyncio.Lock,
) -> ServerValidationReport:
    sid = int(server["server_id"])
    name = str(server["name"])
    host_url = str(server["host_url"])
    page_size = config.resources.api_page_size

    async with sem:
        async with JellyfinAPI(host_url) as api:
            auth = await api.authenticate(config.jellyfin.username, config.jellyfin.password)
            user_id = str(auth["User"]["Id"])

            async with manifest_lock:
                exp_movies = manifest.get_expected_imdb_ids(sid, "movie")
                exp_series = manifest.get_expected_imdb_ids(sid, "series")
                exp_episodes = manifest.get_expected_imdb_ids(sid, "episode")

            m_cnt, m_seen, m_dups, m_unexp, m_play = await _scan_type_pages(
                api,
                user_id=user_id,
                jellyfin_type="Movie",
                page_size=page_size,
                server_id=sid,
                expected_ids=exp_movies,
                manifest=manifest,
                manifest_lock=manifest_lock,
            )
            s_cnt, s_seen, s_dups, s_unexp, _ = await _scan_type_pages(
                api,
                user_id=user_id,
                jellyfin_type="Series",
                page_size=page_size,
                server_id=sid,
                expected_ids=exp_series,
                manifest=manifest,
                manifest_lock=manifest_lock,
            )
            e_cnt, e_seen, e_dups, e_unexp, e_play = await _scan_type_pages(
                api,
                user_id=user_id,
                jellyfin_type="Episode",
                page_size=page_size,
                server_id=sid,
                expected_ids=exp_episodes,
                manifest=manifest,
                manifest_lock=manifest_lock,
            )

            sample_playable = m_play or e_play
            if config.media.mode == "hardlink" and sample_playable:
                playback_ok = await api.check_playback_stream(sample_playable)
            else:
                playback_ok = True

    missing_movies = exp_movies - m_seen
    missing_series = exp_series - s_seen
    missing_episodes = exp_episodes - e_seen
    all_missing = sorted(missing_movies | missing_series | missing_episodes)
    all_unexpected = m_unexp + s_unexp + e_unexp
    all_dups = m_dups + s_dups + e_dups

    passed = (
        len(all_missing) == 0 and len(all_unexpected) == 0 and len(all_dups) == 0 and playback_ok
    )

    report = ServerValidationReport(
        server_id=sid,
        server_name=name,
        passed=passed,
        expected_movies=len(exp_movies),
        actual_movies=m_cnt,
        expected_series=len(exp_series),
        actual_series=s_cnt,
        expected_episodes=len(exp_episodes),
        actual_episodes=e_cnt,
        missing_count=len(all_missing),
        unexpected_count=len(all_unexpected),
        duplicate_count=len(all_dups),
        playback_ok=playback_ok,
        sample_missing=all_missing[:20],
        sample_unexpected=all_unexpected[:20],
        sample_duplicates=all_dups[:20],
    )

    async with manifest_lock:
        manifest.record_validation(
            sid,
            status="passed" if passed else "failed",
            actual_movies=m_cnt,
            actual_series=s_cnt,
            actual_episodes=e_cnt,
            missing_count=len(all_missing),
            unexpected_count=len(all_unexpected),
            duplicate_count=len(all_dups),
            playback_ok=playback_ok,
            details={
                "sample_missing": report.sample_missing,
                "sample_unexpected": report.sample_unexpected,
                "sample_duplicates": report.sample_duplicates,
            },
        )

    log.info(
        "[%s] Validation %s: movies=%d/%d series=%d/%d episodes=%d/%d "
        "missing=%d dups=%d playback=%s",
        name,
        "PASSED" if passed else "FAILED",
        m_cnt,
        len(exp_movies),
        s_cnt,
        len(exp_series),
        e_cnt,
        len(exp_episodes),
        len(all_missing),
        len(all_dups),
        playback_ok,
    )
    return report


async def validate_all(
    config: SeederConfig,
    manifest: Manifest,
) -> list[ServerValidationReport]:
    """Validate all provisioned Jellyfin instances against the seed manifest."""
    servers = manifest.get_servers()
    if not servers:
        raise RuntimeError("No servers recorded in manifest. Run `seeder generate` first.")

    sem = asyncio.Semaphore(config.resources.api_concurrency)
    manifest_lock = asyncio.Lock()

    with make_item_progress() as progress:
        val_task = progress.add_task("Validating Jellyfin servers", total=len(servers))

        async def run_one(server: dict[str, Any]) -> ServerValidationReport:
            report = await _validate_server(
                config, manifest, server, sem=sem, manifest_lock=manifest_lock
            )
            progress.advance(val_task, 1)
            return report

        tasks = [asyncio.create_task(run_one(server)) for server in servers]
        return list(await asyncio.gather(*tasks))
