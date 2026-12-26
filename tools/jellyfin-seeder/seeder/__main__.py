"""CLI entry point for the Jellyfin Test Environment Seeder."""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import logging
import os
import shutil
import socket
import subprocess
import sys
from dataclasses import asdict
from pathlib import Path
from typing import Any

import polars as pl

from seeder.benchmark import run_benchmarks
from seeder.compose import (
    compose_down,
    compose_ps,
    compose_stop,
    compose_up,
    resolve_image_digest,
    write_compose_file,
)
from seeder.config import PROFILES, SeederConfig, load_config
from seeder.datasets import configured_dataset_files, download_datasets, process_datasets
from seeder.manifest import Manifest
from seeder.media import generate_media_tree, verify_hardlink_support
from seeder.partition import OverlapStats, PartitionResult, partition_media, save_partition
from seeder.provision import provision_all
from seeder.snapshot import create_snapshot, restore_snapshot
from seeder.ui import (
    console,
    make_item_progress,
    make_spinner_progress,
    print_plan_panel,
    print_validation_table,
)
from seeder.validate import validate_all

log = logging.getLogger("seeder")


def _default_config_path() -> Path | None:
    cwd_cfg = Path.cwd() / "config.toml"
    if cwd_cfg.exists():
        return cwd_cfg
    pkg_cfg = Path(__file__).resolve().parent.parent / "config.toml"
    if pkg_cfg.exists():
        return pkg_cfg
    return None


def _system_ram_gb() -> float | None:
    try:
        with open("/proc/meminfo", encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("MemTotal:"):
                    kb = int(line.split()[1])
                    return kb / (1024 * 1024)
    except OSError:
        return None
    return None


def _btrfs_unallocated_gb(path: Path) -> float | None:
    """Return unallocated GiB on a Btrfs filesystem, or None if not Btrfs/unavailable."""
    if not shutil.which("btrfs"):
        return None
    proc = subprocess.run(
        ["btrfs", "filesystem", "usage", "-b", str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    for line in proc.stdout.splitlines():
        if "Device unallocated:" in line:
            parts = line.split()
            for token in parts:
                if token.isdigit():
                    return int(token) / (1024**3)
    return None


def _dataset_fingerprint(config: SeederConfig) -> str:
    """Compute a stable fingerprint for the raw IMDb files + dataset config + seed."""
    file_sig = []
    for name in configured_dataset_files(config.dataset):
        p = config.datasets_dir / name
        if p.exists():
            st = p.stat()
            file_sig.append((name, st.st_size, int(st.st_mtime)))
    payload = {
        "files": file_sig,
        "dataset": asdict(config.dataset),
        "seed": config.environment.seed,
    }
    return hashlib.sha256(json.dumps(payload, sort_keys=True).encode()).hexdigest()[:24]


def _partition_fingerprint(dataset_fp: str, config: SeederConfig) -> str:
    payload = {
        "dataset_fp": dataset_fp,
        "distribution": asdict(config.distribution),
        "seed": config.environment.seed,
    }
    return hashlib.sha256(json.dumps(payload, sort_keys=True).encode()).hexdigest()[:24]


def _media_fingerprint(partition_fp: str, config: SeederConfig) -> str:
    payload = {
        "partition_fp": partition_fp,
        "media_mode": config.media.mode,
        "bucket_directories": config.media.bucket_directories,
        "fetch_remote_metadata": config.jellyfin.fetch_remote_metadata,
    }
    return hashlib.sha256(json.dumps(payload, sort_keys=True).encode()).hexdigest()[:24]


def _check_port_free(host: str, port: int) -> bool:
    bind_host = "127.0.0.1" if host in ("", "0.0.0.0") else host
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            sock.bind((bind_host, port))
            return True
        except OSError:
            return False


def run_preflight(config: SeederConfig) -> dict[str, Any]:
    """Check host resources, tools, ports, and filesystem capabilities."""
    config.data_dir.mkdir(parents=True, exist_ok=True)
    disk = shutil.disk_usage(config.data_dir)
    statvfs = os.statvfs(config.data_dir)
    ram_gb = _system_ram_gb()

    docker_ok = shutil.which("docker") is not None
    ffmpeg_ok = shutil.which("ffmpeg") is not None

    hardlink_ok = True
    hardlink_err = None
    if config.media.mode == "hardlink":
        try:
            verify_hardlink_support(config.dummy_dir, config.data_dir)
        except RuntimeError as exc:
            hardlink_ok = False
            hardlink_err = str(exc)

    busy_ports = [
        config.server_port(sid)
        for sid in range(1, config.distribution.instances + 1)
        if not _check_port_free(config.jellyfin.bind_address, config.server_port(sid))
    ]

    # Estimate media items & inodes
    if config.profile and PROFILES[config.profile].target_total_copies:
        est_copies = PROFILES[config.profile].target_total_copies
    elif config.dataset.max_movies or config.dataset.max_episodes:
        est_copies = int(
            (config.dataset.max_movies + config.dataset.max_episodes)
            * (1.0 + config.distribution.overlap)
        )
    else:
        est_copies = int(11_500_000 * (1.0 + config.distribution.overlap))

    # Each media copy creates ~2 files (media + nfo) plus parent directories (~2.5 inodes).
    est_inodes = int(est_copies * 2.5)
    # Roughly 1.5 KB per NFO + Jellyfin SQLite overhead (~3 KB/item).
    est_disk_gb = round((est_copies * 4.5) / (1024 * 1024), 2)
    est_ram_gb = round(config.distribution.instances * config.resources.memory_limit_gb, 1)

    warnings: list[str] = []
    if not docker_ok:
        warnings.append("Docker CLI not found in PATH.")
    if config.media.mode == "hardlink" and not ffmpeg_ok:
        warnings.append("FFmpeg not found in PATH (required for media.mode='hardlink').")
    if not hardlink_ok:
        warnings.append(hardlink_err or "Hardlinks are not supported on target filesystem.")
    if busy_ports:
        warnings.append(f"{len(busy_ports)} port(s) already in use (first few: {busy_ports[:5]}).")
    if statvfs.f_ffree > 0 and est_inodes > statvfs.f_ffree:
        warnings.append(
            f"Estimated inodes ({est_inodes:,}) exceed free inodes ({statvfs.f_ffree:,})."
        )
    if est_disk_gb > (disk.free / (1024**3)):
        warnings.append(
            f"Estimated disk ({est_disk_gb} GiB) exceeds free space "
            f"({disk.free / (1024**3):.1f} GiB)."
        )
    if ram_gb is not None and est_ram_gb > ram_gb:
        warnings.append(
            f"Sum of container memory limits ({est_ram_gb} GiB) exceeds host RAM "
            f"({ram_gb:.1f} GiB). Consider stop_after_scan = true or lowering memory_limit_gb."
        )
    btrfs_unalloc_gb = _btrfs_unallocated_gb(config.data_dir)
    if btrfs_unalloc_gb is not None and est_copies >= 500_000 and btrfs_unalloc_gb < 25.0:
        warnings.append(
            f"Target Btrfs filesystem has only {btrfs_unalloc_gb:.1f} GiB unallocated for new "
            "metadata chunks. Creating millions of files may hit ENOSPC — point --data-dir / "
            "SEEDER_DATA_DIR at a disk with >=30 GiB unallocated space or run `btrfs balance`."
        )

    return {
        "environment": config.environment.name,
        "profile": config.profile or "custom",
        "instances": config.distribution.instances,
        "overlap": config.distribution.overlap,
        "partial_series_overlap": config.distribution.partial_series_overlap,
        "media_mode": config.media.mode,
        "data_dir": str(config.data_dir),
        "estimated_media_copies": est_copies,
        "estimated_inodes": est_inodes,
        "estimated_disk_gb": est_disk_gb,
        "estimated_max_ram_gb": est_ram_gb,
        "host_ram_gb": round(ram_gb, 1) if ram_gb is not None else None,
        "host_free_disk_gb": round(disk.free / (1024**3), 1),
        "host_free_inodes": statvfs.f_ffree,
        "docker_available": docker_ok,
        "ffmpeg_available": ffmpeg_ok,
        "hardlink_supported": hardlink_ok,
        "busy_ports": busy_ports,
        "warnings": warnings,
    }


def export_jellyswarrm_config(config: SeederConfig, manifest: Manifest) -> dict[str, Path]:
    """Export servers.json and jellyswarrm.dev.toml for Jellyswarrm integration."""
    servers = manifest.get_servers()
    if not servers:
        raise RuntimeError("No servers found in manifest. Run `seeder generate` first.")

    env_row = manifest.get_environment()
    stats = json.loads(env_row["stats_json"]) if (env_row and env_row.get("stats_json")) else {}

    out_dir = config.export_dir
    out_dir.mkdir(parents=True, exist_ok=True)

    # 1. Machine-readable JSON for integration tests and tooling
    servers_json = {
        "environment": config.environment.name,
        "profile": config.profile,
        "network": config.jellyfin.network_name,
        "credentials": {
            "username": config.jellyfin.username,
            "password": config.jellyfin.password,
        },
        "servers": [
            {
                "server_id": s["server_id"],
                "name": s["name"],
                "url": s["internal_url"],
                "host_url": s["host_url"],
                "api_key": s.get("api_key") or "",
                "jellyfin_server_id": s.get("jellyfin_server_id") or "",
                "expected_movies": s["expected_movies"],
                "expected_series": s["expected_series"],
                "expected_episodes": s["expected_episodes"],
            }
            for s in servers
        ],
        "stats": stats,
    }
    json_path = out_dir / "servers.json"
    json_path.write_text(json.dumps(servers_json, indent=2) + "\n", encoding="utf-8")

    # 2. Jellyswarrm-native TOML configs (works with both debug and --release builds via
    # JELLYSWARRM_DATA_DIR=<export_dir>).
    lines = [
        "# Generated by tools/jellyfin-seeder — local testing only.",
        "# Run Jellyswarrm against this cluster with:",
        f'#   JELLYSWARRM_DATA_DIR="{out_dir}" cargo run --release --package jellyswarrm-proxy',
        "",
        "auto_create_users_on_login = true",
        "merge_libraries = true",
        "deduplicate_media = true",
        "",
        "[debug_user]",
        f'username = "{config.jellyfin.username}"',
        f'password = "{config.jellyfin.password}"',
        "",
    ]
    total = len(servers)
    for idx, s in enumerate(servers):
        priority = 100 + (total - idx)
        lines.extend(
            [
                "[[preconfigured_servers]]",
                f'url = "{s["host_url"]}"',
                f'name = "{s["name"]}"',
                f"priority = {priority}",
                'media_streaming_mode = "Proxy"',
                "",
            ]
        )

    toml_content = "\n".join(lines)
    toml_path = out_dir / "jellyswarrm.toml"
    dev_toml_path = out_dir / "jellyswarrm.dev.toml"
    toml_path.write_text(toml_content, encoding="utf-8")
    dev_toml_path.write_text(toml_content, encoding="utf-8")

    log.info("Exported Jellyswarrm integration files to %s", out_dir)
    return {
        "servers_json": json_path,
        "jellyswarrm_toml": toml_path,
        "jellyswarrm_dev_toml": dev_toml_path,
    }


def _cmd_download(config: SeederConfig, args: argparse.Namespace) -> int:
    downloaded = download_datasets(config, force=args.force)
    with Manifest(config.manifest_path) as manifest:
        manifest.record_datasets(downloaded)
    for item in downloaded:
        print(
            f"  {item.name}: {item.size_bytes / (1024 * 1024):.1f} MiB "
            f"(sha256={item.sha256[:12]}...)"
        )
    return 0


def _cmd_plan(config: SeederConfig, args: argparse.Namespace) -> int:
    report = run_preflight(config)
    if getattr(args, "json", False):
        print(json.dumps(report, indent=2))
    else:
        print_plan_panel(report)
    return 1 if (not report["hardlink_supported"] and config.media.mode == "hardlink") else 0


def _populate_manifest_bulk(
    manifest: Manifest,
    movies_df: pl.DataFrame,
    series_df: pl.DataFrame,
    episodes_df: pl.DataFrame,
    movie_assignments: pl.DataFrame,
    series_assignments: pl.DataFrame,
    episode_assignments: pl.DataFrame,
    batch_size: int,
) -> None:
    total_media = movies_df.height + series_df.height + episodes_df.height
    total_assign = movie_assignments.height + series_assignments.height + episode_assignments.height
    chunk = max(batch_size, 50_000)

    with manifest.bulk_load(), make_item_progress() as progress:
        media_task = progress.add_task("Indexing media in SQLite manifest", total=total_media)
        assign_task = progress.add_task(
            "Indexing assignments in SQLite manifest", total=total_assign
        )

        # 1. Media table using fast tuple iteration (no per-row dicts).
        for df, media_type in (
            (movies_df, "movie"),
            (series_df, "series"),
        ):
            buf = []
            for tconst, title, year in df.select("tconst", "primaryTitle", "startYear").iter_rows():
                buf.append((tconst, media_type, title, year, None, None, None))
                if len(buf) >= chunk:
                    manifest.insert_media_batch(buf)
                    progress.advance(media_task, len(buf))
                    buf = []
            if buf:
                manifest.insert_media_batch(buf)
                progress.advance(media_task, len(buf))

        buf = []
        for tconst, title, year, parent, season, ep_num in episodes_df.select(
            "tconst",
            "primaryTitle",
            "startYear",
            "parentTconst",
            "seasonNumber",
            "episodeNumber",
        ).iter_rows():
            buf.append((tconst, "episode", title, year, parent, season, ep_num))
            if len(buf) >= chunk:
                manifest.insert_media_batch(buf)
                progress.advance(media_task, len(buf))
                buf = []
        if buf:
            manifest.insert_media_batch(buf)
            progress.advance(media_task, len(buf))

        # 2. Assignments table directly from partition DataFrames.
        for df in (movie_assignments, series_assignments, episode_assignments):
            abuf = []
            for tconst, sid in df.select("tconst", "server_id").iter_rows():
                abuf.append((tconst, sid))
                if len(abuf) >= chunk:
                    manifest.insert_assignments_batch(abuf)
                    progress.advance(assign_task, len(abuf))
                    abuf = []
            if abuf:
                manifest.insert_assignments_batch(abuf)
                progress.advance(assign_task, len(abuf))


def _cmd_generate(config: SeederConfig, _args: argparse.Namespace) -> int:
    preflight = run_preflight(config)
    for warn in preflight["warnings"]:
        console.print(f"[bold yellow]Warning:[/bold yellow] {warn}")
    if config.media.mode == "hardlink" and not preflight["hardlink_supported"]:
        raise RuntimeError("Aborting generate: hardlinks not supported on target filesystem.")

    processed_dir = config.datasets_dir / "processed"
    processed_dir.mkdir(parents=True, exist_ok=True)
    ds_fp = _dataset_fingerprint(config)
    ds_state_path = processed_dir / "dataset_state.json"
    movies_pq = processed_dir / "movies.parquet"
    series_pq = processed_dir / "series.parquet"
    episodes_pq = processed_dir / "episodes.parquet"

    part_fp = _partition_fingerprint(ds_fp, config)
    part_state_path = processed_dir / "partition_state.json"
    m_assign_pq = processed_dir / "movie_assignments.parquet"
    s_assign_pq = processed_dir / "series_assignments.parquet"
    e_assign_pq = processed_dir / "episode_assignments.parquet"

    media_fp = _media_fingerprint(part_fp, config)

    with make_spinner_progress() as spinner:
        # Step 1: Dataset processing (cached by fingerprint)
        ds_cached = False
        title_type_counts: dict[str, int] = {}
        corrections: dict[str, int] = {}
        if (
            ds_state_path.exists()
            and movies_pq.exists()
            and series_pq.exists()
            and episodes_pq.exists()
        ):
            saved_ds = json.loads(ds_state_path.read_text(encoding="utf-8"))
            if saved_ds.get("fingerprint") == ds_fp:
                ds_cached = True
                title_type_counts = saved_ds.get("title_type_counts", {})
                corrections = saved_ds.get("corrections", {})

        if ds_cached:
            t1 = spinner.add_task("[green]Using cached processed IMDb datasets[/green]", total=None)
            movies_df = pl.read_parquet(movies_pq)
            series_df = pl.read_parquet(series_pq)
            episodes_df = pl.read_parquet(episodes_pq)
            spinner.update(
                t1,
                description=(
                    f"[green]Cached IMDb:[/green] {movies_df.height:,} movies, "
                    f"{series_df.height:,} series, {episodes_df.height:,} episodes"
                ),
            )
        else:
            t1 = spinner.add_task("Processing IMDb TSV datasets with Polars...", total=None)
            summary = process_datasets(config)
            title_type_counts = summary.title_type_counts
            corrections = summary.corrections
            ds_state_path.write_text(
                json.dumps(
                    {
                        "fingerprint": ds_fp,
                        "title_type_counts": title_type_counts,
                        "corrections": corrections,
                    },
                    indent=2,
                ),
                encoding="utf-8",
            )
            movies_df = pl.read_parquet(movies_pq)
            series_df = pl.read_parquet(series_pq)
            episodes_df = pl.read_parquet(episodes_pq)
            spinner.update(
                t1,
                description=(
                    f"[green]Processed IMDb:[/green] {movies_df.height:,} movies, "
                    f"{series_df.height:,} series, {episodes_df.height:,} episodes"
                ),
            )

        # Step 2: Partitioning (cached by fingerprint)
        part_cached = False
        if (
            part_state_path.exists()
            and m_assign_pq.exists()
            and s_assign_pq.exists()
            and e_assign_pq.exists()
        ):
            saved_part = json.loads(part_state_path.read_text(encoding="utf-8"))
            if saved_part.get("fingerprint") == part_fp:
                part_cached = True

        if part_cached:
            t2 = spinner.add_task("[green]Using cached server partition[/green]", total=None)
            m_assign = pl.read_parquet(m_assign_pq)
            s_assign = pl.read_parquet(s_assign_pq)
            e_assign = pl.read_parquet(e_assign_pq)
            saved_stats = saved_part["stats"]
            stats_obj = OverlapStats(
                unique_movies=saved_stats["unique_movies"],
                unique_series=saved_stats["unique_series"],
                unique_episodes=saved_stats["unique_episodes"],
                total_movie_copies=saved_stats["total_movie_copies"],
                total_series_copies=saved_stats["total_series_copies"],
                total_episode_copies=saved_stats["total_episode_copies"],
                per_server_movies={
                    int(k): int(v) for k, v in saved_stats["per_server_movies"].items()
                },
                per_server_series={
                    int(k): int(v) for k, v in saved_stats["per_server_series"].items()
                },
                per_server_episodes={
                    int(k): int(v) for k, v in saved_stats["per_server_episodes"].items()
                },
            )
            partition = PartitionResult(
                movie_assignments=m_assign,
                series_assignments=s_assign,
                episode_assignments=e_assign,
                stats=stats_obj,
            )
            spinner.update(
                t2,
                description=(
                    f"[green]Cached partition:[/green] {partition.stats.total_playable_copies:,} "
                    f"copies ({partition.stats.actual_overlap:.2%} actual overlap)"
                ),
            )
        else:
            t2 = spinner.add_task(
                f"Partitioning across {config.distribution.instances} servers...", total=None
            )
            partition = partition_media(
                movies_df,
                series_df,
                episodes_df,
                config.distribution,
                config.environment.seed,
            )
            save_partition(partition, processed_dir)
            part_state_path.write_text(
                json.dumps(
                    {
                        "fingerprint": part_fp,
                        "stats": {
                            "unique_movies": partition.stats.unique_movies,
                            "unique_series": partition.stats.unique_series,
                            "unique_episodes": partition.stats.unique_episodes,
                            "total_movie_copies": partition.stats.total_movie_copies,
                            "total_series_copies": partition.stats.total_series_copies,
                            "total_episode_copies": partition.stats.total_episode_copies,
                            "per_server_movies": partition.stats.per_server_movies,
                            "per_server_series": partition.stats.per_server_series,
                            "per_server_episodes": partition.stats.per_server_episodes,
                        },
                    },
                    indent=2,
                ),
                encoding="utf-8",
            )
            spinner.update(
                t2,
                description=(
                    f"[green]Partitioned:[/green] {partition.stats.total_playable_copies:,} "
                    f"copies ({partition.stats.actual_overlap:.2%} actual overlap)"
                ),
            )

    digest = resolve_image_digest(config.jellyfin.image)
    stats_dict = partition.stats.to_dict()
    stats_dict["title_type_counts"] = title_type_counts
    stats_dict["corrections"] = corrections

    # Step 3: SQLite manifest indexing (cached by partition fingerprint)
    with Manifest(config.manifest_path) as manifest:
        manifest.upsert_environment(config, jellyfin_digest=digest, stats=stats_dict)
        manifest.record_corrections(corrections)
        manifest.upsert_servers(
            config,
            per_server_movies=partition.stats.per_server_movies,
            per_server_series=partition.stats.per_server_series,
            per_server_episodes=partition.stats.per_server_episodes,
        )
        if manifest.get_step_fingerprint("manifest_bulk") == part_fp:
            console.print("[green]Using cached SQLite manifest index.[/green]")
        else:
            _populate_manifest_bulk(
                manifest,
                movies_df,
                series_df,
                episodes_df,
                partition.movie_assignments,
                partition.series_assignments,
                partition.episode_assignments,
                config.resources.media_batch_size,
            )
            manifest.set_step_fingerprint("manifest_bulk", part_fp)

        done_servers = manifest.get_completed_media_servers(media_fp)
        if done_servers:
            console.print(
                f"[green]Resuming media generation:[/green] skipping {len(done_servers)}/"
                f"{config.distribution.instances} already-completed server(s)."
            )

        def mark_server_done(sid: int) -> None:
            manifest.set_step_fingerprint(f"media_server:{sid}", media_fp)

        # Step 4: Per-server media & NFO generation (resumable per server)
        generate_media_tree(
            config,
            movies_df=movies_df,
            series_df=series_df,
            episodes_df=episodes_df,
            movie_assignments=partition.movie_assignments,
            series_assignments=partition.series_assignments,
            episode_assignments=partition.episode_assignments,
            skip_servers=done_servers,
            on_server_complete=mark_server_done,
        )

    write_compose_file(config)
    console.print(
        f"[bold green]Generated[/bold green] {partition.stats.total_playable_copies:,} "
        f"playable media entries ({partition.stats.unique_playable:,} unique, "
        f"actual overlap={partition.stats.actual_overlap:.2%}, mode={config.media.mode}) "
        f"across {config.distribution.instances} instance(s)."
    )
    return 0


def _cmd_provision(config: SeederConfig, args: argparse.Namespace) -> int:
    with Manifest(config.manifest_path) as manifest:
        asyncio.run(provision_all(config, manifest, force=args.force))
    return 0


def _cmd_start(config: SeederConfig, _args: argparse.Namespace) -> int:
    compose_up(config)
    return 0


def _cmd_stop(config: SeederConfig, _args: argparse.Namespace) -> int:
    compose_stop(config)
    return 0


def _cmd_validate(config: SeederConfig, _args: argparse.Namespace) -> int:
    with Manifest(config.manifest_path) as manifest:
        reports = asyncio.run(validate_all(config, manifest))
    print_validation_table(reports)
    failed = [r for r in reports if not r.passed]
    return 1 if failed else 0


def _cmd_benchmark(config: SeederConfig, args: argparse.Namespace) -> int:
    with Manifest(config.manifest_path) as manifest:
        result = asyncio.run(
            run_benchmarks(
                config,
                manifest,
                jellyswarrm_url=args.jellyswarrm_url,
                jellyswarrm_username=args.jellyswarrm_username,
                jellyswarrm_password=args.jellyswarrm_password,
            )
        )
    print(f"Benchmark JSON: {result['json_path']}")
    print(f"Benchmark CSV:  {result['csv_path']}")
    return 0


def _cmd_export(config: SeederConfig, _args: argparse.Namespace) -> int:
    with Manifest(config.manifest_path) as manifest:
        paths = export_jellyswarrm_config(config, manifest)
    for label, path in paths.items():
        print(f"  {label}: {path}")
    print(
        "\nTo run Jellyswarrm against this cluster:\n"
        f"  # Debug (auto-creates debug_user + maps all servers on boot):\n"
        f'  env JELLYSWARRM_DATA_DIR="{config.export_dir}" cargo run --package jellyswarrm-proxy\n'
        f"  # Release (for benchmarking — log in once at http://localhost:3000 as "
        f"{config.jellyfin.username} / {config.jellyfin.password}):\n"
        f'  env JELLYSWARRM_DATA_DIR="{config.export_dir}" '
        "cargo run --release --package jellyswarrm-proxy"
    )
    return 0


def _cmd_create(config: SeederConfig, args: argparse.Namespace) -> int:
    _cmd_download(config, argparse.Namespace(force=args.force_download))
    _cmd_generate(config, args)
    _cmd_provision(config, argparse.Namespace(force=False))
    if not args.skip_validate:
        if config.resources.stop_after_scan:
            log.info("Starting all containers for validation...")
            compose_up(config)
        rc = _cmd_validate(config, args)
        if rc != 0:
            return rc
    _cmd_export(config, args)
    return 0


async def _fetch_live_scan_pct(config: SeederConfig, host_url: str) -> float | None:
    from seeder.jellyfin import JellyfinAPI

    try:
        async with JellyfinAPI(host_url, timeout=3.0) as api:
            await api.authenticate(config.jellyfin.username, config.jellyfin.password)
            resp = await api._client.get("/ScheduledTasks")
            resp.raise_for_status()
            for task in resp.json():
                if task.get("Key") == "RefreshLibrary" and task.get("State") == "Running":
                    pct = task.get("CurrentProgressPercentage")
                    if pct is not None:
                        return float(pct)
    except Exception:
        return None
    return None


def _cmd_status(config: SeederConfig, _args: argparse.Namespace) -> int:
    if not config.manifest_path.exists():
        print(f"No manifest found at {config.manifest_path}. Environment not generated yet.")
        return 0
    with Manifest(config.manifest_path) as manifest:
        env = manifest.get_environment()
        servers = manifest.get_servers()
        prov = manifest.get_provisioning_states()
        val = manifest.get_validation_results()
    if env:
        print(
            f"Environment: {env['name']} | profile={env['profile'] or 'custom'} | "
            f"instances={env['instances']} | overlap={env['overlap']} | mode={env['media_mode']}"
        )

    # Refresh live scan percentages for any servers currently scanning.
    scanning = [
        s
        for s in servers
        if prov.get(int(s["server_id"]), {}).get("status") == "in_progress"
        and "scanning" in str(prov.get(int(s["server_id"]), {}).get("step", ""))
    ]
    live_pcts: dict[int, float] = {}
    if scanning:

        async def _poll_all() -> None:
            results = await asyncio.gather(
                *(_fetch_live_scan_pct(config, str(s["host_url"])) for s in scanning)
            )
            for s, pct in zip(scanning, results, strict=True):
                if pct is not None:
                    live_pcts[int(s["server_id"])] = pct

        asyncio.run(_poll_all())

    for s in servers:
        sid = int(s["server_id"])
        p = prov.get(sid, {})
        v = val.get(sid, {})
        step = p.get("step", "-")
        if sid in live_pcts:
            step = f"scanning library ({live_pcts[sid]:.1f}%)"
        print(
            f"  {s['name']} ({s['host_url']}): "
            f"expected={s['expected_movies']}m/{s['expected_series']}s/{s['expected_episodes']}e | "
            f"provision={p.get('status', 'pending')}({step}) | "
            f"validate={v.get('status', 'pending')}"
        )
    if config.compose_path.exists() and shutil.which("docker"):
        ps_out = compose_ps(config).strip()
        if ps_out:
            print("\nContainers:\n" + ps_out)
    return 0


def _cmd_snapshot(config: SeederConfig, args: argparse.Namespace) -> int:
    out = create_snapshot(config, Path(args.output), stop_containers=not args.no_stop)
    print(f"Snapshot written to {out}")
    return 0


def _cmd_restore(config: SeederConfig, args: argparse.Namespace) -> int:
    target = Path(args.target) if args.target else config.data_dir
    dest = restore_snapshot(Path(args.input), target)
    print(f"Restored snapshot into {dest}")
    return 0


def _cmd_destroy(config: SeederConfig, args: argparse.Namespace) -> int:
    if not args.confirm:
        print("Refusing to destroy environment without --confirm.", file=sys.stderr)
        return 2
    if config.compose_path.exists() and shutil.which("docker"):
        compose_down(config)
    if not config.data_dir.exists():
        print(f"Nothing to remove at {config.data_dir}")
        return 0

    # Fast path: if data_dir is a Btrfs subvolume, delete it in O(1).
    if shutil.which("btrfs"):
        proc = subprocess.run(
            ["btrfs", "subvolume", "delete", str(config.data_dir)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0:
            console.print(f"[green]Deleted Btrfs subvolume {config.data_dir}[/green]")
            return 0

    # Otherwise remove per-server directories in parallel with a progress bar.
    from concurrent.futures import ThreadPoolExecutor, as_completed

    children = sorted(config.data_dir.iterdir())
    with make_item_progress() as progress:
        task_id = progress.add_task(f"Removing {config.data_dir}", total=len(children))

        def _rm(p: Path) -> None:
            if p.is_dir() and not p.is_symlink():
                shutil.rmtree(p, ignore_errors=True)
            else:
                p.unlink(missing_ok=True)

        with ThreadPoolExecutor(max_workers=min(16, max(1, len(children)))) as ex:
            futs = [ex.submit(_rm, c) for c in children]
            for f in as_completed(futs):
                f.result()
                progress.advance(task_id, 1)

    shutil.rmtree(config.data_dir, ignore_errors=True)
    console.print(f"[green]Removed {config.data_dir}[/green]")
    return 0


def build_parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--config", type=Path, default=None, help="Path to config.toml")
    common.add_argument(
        "--profile",
        choices=list(PROFILES),
        default=None,
        help="Predefined benchmark scale profile",
    )
    common.add_argument("--data-dir", type=Path, default=None, help="Override data directory")
    common.add_argument("--instances", type=int, default=None, help="Override instance count")
    common.add_argument("--overlap", type=float, default=None, help="Override overlap ratio")
    common.add_argument("--seed", type=int, default=None, help="Override deterministic seed")
    common.add_argument(
        "--partial-series-overlap",
        action="store_true",
        default=None,
        help="Enable partial series duplication mode for overlap",
    )
    common.add_argument(
        "--fetch-remote-metadata",
        action="store_true",
        default=None,
        help="Allow Jellyfin to fetch posters/plots from TMDb/remote providers (small sets only)",
    )
    common.add_argument("-v", "--verbose", action="store_true", help="Enable debug logging")

    parser = argparse.ArgumentParser(
        prog="seeder",
        description="Jellyfin IMDb Test Environment Seeder for Jellyswarrm",
        parents=[common],
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_dl = sub.add_parser("download", parents=[common], help="Download and cache IMDb datasets")
    p_dl.add_argument("--force", action="store_true", help="Re-download cached datasets")
    p_dl.set_defaults(func=_cmd_download)

    p_plan = sub.add_parser("plan", parents=[common], help="Run preflight checks and estimate load")
    p_plan.add_argument("--json", action="store_true", help="Output raw JSON instead of Rich panel")
    p_plan.set_defaults(func=_cmd_plan)

    p_gen = sub.add_parser(
        "generate", parents=[common], help="Generate media, NFOs, manifest, and Compose file"
    )
    p_gen.set_defaults(func=_cmd_generate)

    p_prov = sub.add_parser(
        "provision", parents=[common], help="Provision and scan Jellyfin instances"
    )
    p_prov.add_argument("--force", action="store_true", help="Re-provision completed instances")
    p_prov.set_defaults(func=_cmd_provision)

    p_start = sub.add_parser("start", parents=[common], help="Start Jellyfin containers")
    p_start.set_defaults(func=_cmd_start)

    p_stop = sub.add_parser("stop", parents=[common], help="Stop Jellyfin containers")
    p_stop.set_defaults(func=_cmd_stop)

    p_val = sub.add_parser(
        "validate", parents=[common], help="Validate Jellyfin libraries against manifest"
    )
    p_val.set_defaults(func=_cmd_validate)

    p_bench = sub.add_parser(
        "benchmark", parents=[common], help="Run Jellyfin/Jellyswarrm benchmarks"
    )
    p_bench.add_argument("--jellyswarrm-url", default=None, help="Optional Jellyswarrm base URL")
    p_bench.add_argument("--jellyswarrm-username", default=None)
    p_bench.add_argument("--jellyswarrm-password", default=None)
    p_bench.set_defaults(func=_cmd_benchmark)

    p_exp = sub.add_parser(
        "export", parents=[common], help="Export upstream server config for Jellyswarrm"
    )
    p_exp.set_defaults(func=_cmd_export)

    p_create = sub.add_parser(
        "create",
        parents=[common],
        help="Run full workflow: download, generate, provision, validate, export",
    )
    p_create.add_argument("--force-download", action="store_true")
    p_create.add_argument("--skip-validate", action="store_true")
    p_create.set_defaults(func=_cmd_create)

    p_status = sub.add_parser("status", parents=[common], help="Display environment status")
    p_status.set_defaults(func=_cmd_status)

    p_snap = sub.add_parser(
        "snapshot", parents=[common], help="Create a consistent environment snapshot"
    )
    p_snap.add_argument("--output", required=True, help="Output .tar.gz path")
    p_snap.add_argument("--no-stop", action="store_true", help="Do not stop containers first")
    p_snap.set_defaults(func=_cmd_snapshot)

    p_rest = sub.add_parser("restore", parents=[common], help="Restore an environment snapshot")
    p_rest.add_argument("--input", required=True, help="Snapshot .tar.gz path")
    p_rest.add_argument("--target", default=None, help="Target data directory")
    p_rest.set_defaults(func=_cmd_restore)

    p_destroy = sub.add_parser(
        "destroy", parents=[common], help="Destroy generated environment data"
    )
    p_destroy.add_argument("--confirm", action="store_true", help="Confirm destructive deletion")
    p_destroy.set_defaults(func=_cmd_destroy)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    logging.basicConfig(
        level=logging.DEBUG if args.verbose else logging.WARNING,
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )
    if not args.verbose:
        logging.getLogger("httpx").setLevel(logging.WARNING)
        logging.getLogger("httpcore").setLevel(logging.WARNING)

    cfg_path = args.config if args.config is not None else _default_config_path()
    config = load_config(
        cfg_path,
        profile=args.profile,
        data_dir=args.data_dir,
        instances=args.instances,
        overlap=args.overlap,
        seed=args.seed,
        partial_series_overlap=args.partial_series_overlap,
        fetch_remote_metadata=args.fetch_remote_metadata,
    )

    try:
        return int(args.func(config, args))
    except KeyboardInterrupt:
        log.warning("Interrupted by user; state has been preserved for resumption.")
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
