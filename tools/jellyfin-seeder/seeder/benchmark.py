"""Jellyfin and Jellyswarrm performance benchmarking with JSON and CSV export."""

from __future__ import annotations

import asyncio
import csv
import json
import logging
import subprocess
import time
from datetime import UTC, datetime
from typing import Any

from seeder.config import SeederConfig
from seeder.jellyfin import JellyfinAPI
from seeder.manifest import Manifest

log = logging.getLogger(__name__)


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = (len(ordered) - 1) * (pct / 100.0)
    lo = int(idx)
    hi = min(lo + 1, len(ordered) - 1)
    frac = idx - lo
    return ordered[lo] * (1.0 - frac) + ordered[hi] * frac


def _parse_docker_mem_mb(mem_usage: str) -> float:
    """Parse docker stats MemUsage string like '245.3MiB / 4GiB' into MiB."""
    part = mem_usage.split("/")[0].strip()
    multipliers = {
        "GiB": 1024.0,
        "GB": 1000.0,
        "MiB": 1.0,
        "MB": 1.0,
        "KiB": 1.0 / 1024.0,
        "kB": 1.0 / 1000.0,
        "B": 1.0 / (1024.0 * 1024.0),
    }
    for suffix, mult in multipliers.items():
        if part.endswith(suffix):
            try:
                return float(part[: -len(suffix)].strip()) * mult
            except ValueError:
                return 0.0
    return 0.0


def collect_container_memory_mb(config: SeederConfig) -> dict[str, float]:
    """Read current container memory usage in MiB via `docker stats --no-stream`."""
    names = [
        f"{config.environment.name}-{config.server_name(sid)}"
        for sid in range(1, config.distribution.instances + 1)
    ]
    proc = subprocess.run(
        ["docker", "stats", "--no-stream", "--format", "{{.Name}}\t{{.MemUsage}}", *names],
        capture_output=True,
        text=True,
        check=False,
    )
    result: dict[str, float] = {}
    if proc.returncode != 0:
        return result
    for line in proc.stdout.splitlines():
        if "\t" not in line:
            continue
        cname, usage = line.split("\t", 1)
        result[cname.strip()] = round(_parse_docker_mem_mb(usage), 2)
    return result


def collect_db_sizes_mb(config: SeederConfig) -> dict[str, float]:
    """Measure Jellyfin SQLite database sizes on disk in MiB."""
    sizes: dict[str, float] = {}
    for sid in range(1, config.distribution.instances + 1):
        data_dir = config.server_dir(sid) / "config" / "data"
        total = 0
        if data_dir.exists():
            for db_file in data_dir.glob("*.db*"):
                if db_file.is_file():
                    total += db_file.stat().st_size
        sizes[config.server_name(sid)] = round(total / (1024 * 1024), 2)
    return sizes


async def _measure_api_endpoint(
    api: JellyfinAPI,
    *,
    user_id: str,
    item_type: str,
    samples: int,
    concurrency: int,
    limit: int = 50,
) -> list[float]:
    sem = asyncio.Semaphore(concurrency)
    latencies_ms: list[float] = []

    async def one_call(idx: int) -> None:
        async with sem:
            t0 = time.perf_counter()
            await api.query_items_page(
                user_id=user_id,
                include_item_types=item_type,
                start_index=(idx % 5) * limit,
                limit=limit,
            )
            latencies_ms.append((time.perf_counter() - t0) * 1000.0)

    await asyncio.gather(*(one_call(i) for i in range(samples)))
    return latencies_ms


async def _measure_paginated_throughput(
    api: JellyfinAPI,
    *,
    user_id: str,
    page_size: int,
    max_pages: int = 20,
) -> tuple[int, float]:
    start_time = time.perf_counter()
    fetched = 0
    start_index = 0
    for _ in range(max_pages):
        page = await api.query_items_page(
            user_id=user_id,
            include_item_types="Movie,Series,Episode",
            start_index=start_index,
            limit=page_size,
        )
        items = page.get("Items") or []
        fetched += len(items)
        start_index += len(items)
        if len(items) < page_size:
            break
    elapsed = max(0.001, time.perf_counter() - start_time)
    return fetched, fetched / elapsed


async def run_benchmarks(
    config: SeederConfig,
    manifest: Manifest,
    *,
    jellyswarrm_url: str | None = None,
    jellyswarrm_username: str | None = None,
    jellyswarrm_password: str | None = None,
) -> dict[str, Any]:
    """Run Jellyfin (and optional Jellyswarrm) benchmarks and export JSON + CSV."""
    servers = manifest.get_servers()
    if not servers:
        raise RuntimeError("No servers recorded in manifest. Run `seeder generate` first.")

    prov_states = manifest.get_provisioning_states()
    mem_mb = collect_container_memory_mb(config)
    db_sizes_mb = collect_db_sizes_mb(config)

    rows: list[dict[str, Any]] = []

    def add_metric(target: str, metric: str, value: float, unit: str) -> None:
        rounded = round(value, 3)
        rows.append({"target": target, "metric": metric, "value": rounded, "unit": unit})
        manifest.record_benchmark(target=target, metric=metric, value=rounded, unit=unit)

    # Per-server static & API metrics
    all_latencies_ms: list[float] = []
    for server in servers:
        sid = int(server["server_id"])
        name = str(server["name"])
        cname = f"{config.environment.name}-{name}"

        if cname in mem_mb:
            add_metric(name, "idle_memory", mem_mb[cname], "MiB")
        if name in db_sizes_mb:
            add_metric(name, "database_size", db_sizes_mb[name], "MiB")
        scan_dur = (prov_states.get(sid) or {}).get("scan_duration_secs")
        if scan_dur is not None:
            add_metric(name, "initial_scan_duration", float(scan_dur), "s")

        try:
            async with JellyfinAPI(str(server["host_url"])) as api:
                auth = await api.authenticate(config.jellyfin.username, config.jellyfin.password)
                user_id = str(auth["User"]["Id"])
                lats = await _measure_api_endpoint(
                    api,
                    user_id=user_id,
                    item_type="Movie",
                    samples=config.benchmark.latency_samples,
                    concurrency=config.benchmark.concurrency,
                )
                all_latencies_ms.extend(lats)
                add_metric(name, "api_latency_p50", percentile(lats, 50), "ms")
                add_metric(name, "api_latency_p95", percentile(lats, 95), "ms")
                add_metric(name, "api_latency_p99", percentile(lats, 99), "ms")

                fetched, items_per_sec = await _measure_paginated_throughput(
                    api,
                    user_id=user_id,
                    page_size=config.resources.api_page_size,
                )
                add_metric(name, "paginated_throughput", items_per_sec, "items/s")
                add_metric(name, "paginated_sample_items", float(fetched), "items")
        except Exception as exc:
            log.warning("[%s] Skipping live API benchmark: %s", name, exc)

    if all_latencies_ms:
        add_metric("jellyfin-aggregate", "api_latency_p50", percentile(all_latencies_ms, 50), "ms")
        add_metric("jellyfin-aggregate", "api_latency_p95", percentile(all_latencies_ms, 95), "ms")
        add_metric("jellyfin-aggregate", "api_latency_p99", percentile(all_latencies_ms, 99), "ms")

    # Optional Jellyswarrm proxy benchmark
    if jellyswarrm_url:
        user = jellyswarrm_username or config.jellyfin.username
        pw = jellyswarrm_password or config.jellyfin.password
        async with JellyfinAPI(jellyswarrm_url) as api:
            auth = await api.authenticate(user, pw)
            user_id = str(auth["User"]["Id"])
            browse_lats = await _measure_api_endpoint(
                api,
                user_id=user_id,
                item_type="Movie",
                samples=config.benchmark.latency_samples,
                concurrency=config.benchmark.concurrency,
            )
            add_metric("jellyswarrm", "browse_latency_p50", percentile(browse_lats, 50), "ms")
            add_metric("jellyswarrm", "browse_latency_p95", percentile(browse_lats, 95), "ms")
            add_metric("jellyswarrm", "browse_latency_p99", percentile(browse_lats, 99), "ms")

            page = await api.query_items_page(
                user_id=user_id,
                include_item_types="Movie",
                start_index=0,
                limit=1,
            )
            add_metric(
                "jellyswarrm",
                "reported_movie_total",
                float(page.get("TotalRecordCount", 0)),
                "items",
            )

    stamp = datetime.now(tz=UTC).strftime("%Y%m%dT%H%M%SZ")
    out_dir = config.data_dir / "benchmarks"
    out_dir.mkdir(parents=True, exist_ok=True)
    json_path = out_dir / f"benchmark-{stamp}.json"
    csv_path = out_dir / f"benchmark-{stamp}.csv"

    payload = {
        "environment": config.environment.name,
        "profile": config.profile,
        "recorded_at": stamp,
        "metrics": rows,
    }
    json_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    with csv_path.open("w", newline="", encoding="utf-8") as handle:
        writer = csv.DictWriter(handle, fieldnames=["target", "metric", "value", "unit"])
        writer.writeheader()
        writer.writerows(rows)

    log.info("Exported benchmark results to %s and %s", json_path, csv_path)
    return {"json_path": str(json_path), "csv_path": str(csv_path), "metrics": rows}
