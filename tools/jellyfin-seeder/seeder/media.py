"""High-throughput multiprocess media (.disc or hardlink) and NFO tree generation."""

from __future__ import annotations

import logging
import multiprocessing as mp
import os
import shutil
import subprocess
from collections.abc import Callable
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path
from queue import Empty
from threading import Lock
from typing import Any

import polars as pl

from seeder.config import SeederConfig
from seeder.metadata import (
    bucket_for_tconst,
    episode_file_stem,
    movie_dir_name,
    movie_file_stem,
    render_episode_nfo,
    render_movie_nfo,
    render_tvshow_nfo,
    season_dir_name,
    series_dir_name,
)
from seeder.ui import make_item_progress

log = logging.getLogger(__name__)

_OPEN_FLAGS_EXCL = os.O_CREAT | os.O_WRONLY | os.O_EXCL


def ensure_dummy_video(config: SeederConfig) -> Path:
    """Generate the base dummy MP4 using FFmpeg if it does not already exist."""
    config.dummy_dir.mkdir(parents=True, exist_ok=True)
    target = config.dummy_dir / "dummy-0001.mp4"
    if target.exists() and target.stat().st_size > 0:
        return target

    ffmpeg = shutil.which("ffmpeg")
    if ffmpeg is None:
        raise RuntimeError(
            "FFmpeg is required to generate dummy media in 'hardlink' mode. "
            "Install ffmpeg or set media.mode = 'disc'."
        )

    tmp = config.dummy_dir / "dummy-0001.tmp.mp4"
    cmd = [
        ffmpeg,
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        f"color=c=black:s={config.media.width}x{config.media.height}:r=1",
        "-t",
        str(config.media.duration_seconds),
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
        str(tmp),
    ]
    log.info("Generating dummy video with FFmpeg: %s", target)
    subprocess.run(cmd, check=True)
    tmp.replace(target)
    return target


def verify_hardlink_support(dummy_dir: Path, target_dir: Path) -> None:
    """Verify hardlinking works between dummy_dir and target_dir; never silently fall back."""
    dummy_dir.mkdir(parents=True, exist_ok=True)
    target_dir.mkdir(parents=True, exist_ok=True)
    probe_src = dummy_dir / f".hardlink-probe-src-{os.getpid()}"
    probe_dst = target_dir / f".hardlink-probe-dst-{os.getpid()}"
    try:
        probe_src.write_bytes(b"probe")
        if probe_dst.exists():
            probe_dst.unlink()
        os.link(probe_src, probe_dst)
        if probe_src.stat().st_ino != probe_dst.stat().st_ino:
            raise RuntimeError(
                f"Hardlink verification failed between {dummy_dir} and {target_dir}: inodes differ."
            )
    except OSError as exc:
        raise RuntimeError(
            f"Hardlinks are not supported between {dummy_dir} and {target_dir}: {exc}. "
            "Ensure all media directories reside on the same hardlink-capable filesystem "
            "or use media.mode = 'disc'."
        ) from exc
    finally:
        probe_dst.unlink(missing_ok=True)
        probe_src.unlink(missing_ok=True)


class HardlinkPool:
    """Manages dummy source MP4 inodes so we never exceed per-inode hardlink limits."""

    def __init__(self, dummy_dir: Path, base_source: Path, max_links_per_inode: int) -> None:
        self._dummy_dir = dummy_dir
        self._base_source = base_source
        self._max_links = max(1, max_links_per_inode)
        self._lock = Lock()
        self._sources: list[Path] = sorted(dummy_dir.glob("dummy-*.mp4"))
        if not self._sources:
            self._sources = [base_source]
        self._current_index = len(self._sources) - 1
        self._current_links = self._sources[self._current_index].stat().st_nlink

    def link_to(self, destination: Path | str) -> None:
        """Create a hardlink at `destination` if it does not already exist."""
        dst = str(destination)
        if os.path.exists(dst):
            return
        with self._lock:
            if self._current_links >= self._max_links:
                next_idx = len(self._sources) + 1
                next_src = self._dummy_dir / f"dummy-{next_idx:04d}.mp4"
                if not next_src.exists():
                    shutil.copyfile(self._base_source, next_src)
                self._sources.append(next_src)
                self._current_index = len(self._sources) - 1
                self._current_links = next_src.stat().st_nlink
            source = str(self._sources[self._current_index])
            self._current_links += 1

        try:
            os.link(source, dst)
        except FileExistsError:
            pass


def _create_empty_file_fast(path: str) -> None:
    """Create a zero-byte .disc file in a single syscall; skip if already present."""
    try:
        fd = os.open(path, _OPEN_FLAGS_EXCL, 0o644)
        os.close(fd)
    except FileExistsError:
        pass


def _write_bytes_fast(path: str, content: bytes) -> None:
    """Write an NFO file using low-level os.open/os.write; skip if already present."""
    try:
        fd = os.open(path, _OPEN_FLAGS_EXCL, 0o644)
        try:
            os.write(fd, content)
        finally:
            os.close(fd)
    except FileExistsError:
        pass


def _worker_generate_server(args: tuple[Any, ...]) -> tuple[int, dict[str, int]]:
    """Worker process: generate all media stubs + NFOs for one server without GIL contention."""
    (
        sid,
        media_root_str,
        shard_dir_str,
        mode,
        bucket_dirs,
        lock_data,
        dummy_dir_str,
        base_video_str,
        max_links_per_inode,
        progress_queue,
    ) = args

    ext = "disc" if mode == "disc" else "mp4"
    movies_root = f"{media_root_str}/movies"
    shows_root = f"{media_root_str}/shows"
    os.makedirs(movies_root, exist_ok=True)
    os.makedirs(shows_root, exist_ok=True)

    seen_dirs: set[str] = {movies_root, shows_root}

    def ensure_dir(path: str) -> None:
        if path not in seen_dirs:
            os.makedirs(path, exist_ok=True)
            seen_dirs.add(path)

    # Pre-create 00..99 bucket directories for movies only (Jellyfin treats every top-level
    # directory under /media/shows as a TV series, so shows must stay flat).
    if bucket_dirs:
        for i in range(100):
            ensure_dir(f"{movies_root}/{i:02d}")

    pool: HardlinkPool | None = None
    if mode == "hardlink":
        assert dummy_dir_str and base_video_str
        # Give each worker its own dedicated base dummy file to avoid cross-process lock races.
        worker_dummy_dir = Path(dummy_dir_str) / f"s{sid:03d}"
        worker_dummy_dir.mkdir(parents=True, exist_ok=True)
        worker_src = worker_dummy_dir / "dummy-0001.mp4"
        if not worker_src.exists():
            shutil.copyfile(base_video_str, worker_src)
        pool = HardlinkPool(worker_dummy_dir, worker_src, max_links_per_inode)

    counts = {"movies": 0, "series": 0, "episodes": 0}
    progress_buf = 0

    def report_progress(n: int = 1, *, force: bool = False) -> None:
        nonlocal progress_buf
        progress_buf += n
        if progress_queue is not None and (force or progress_buf >= 5000):
            if progress_buf:
                progress_queue.put(progress_buf)
                progress_buf = 0

    shard_dir = Path(shard_dir_str)

    # 1. Movies
    movies_shard = shard_dir / f"s{sid:03d}_movies.parquet"
    if movies_shard.exists():
        df = pl.read_parquet(movies_shard)
        for (
            tconst,
            title,
            orig_title,
            year,
            runtime,
            genres,
            rating,
            votes,
        ) in df.select(
            "tconst",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        ).iter_rows():
            m_dir_name = movie_dir_name(title, year, tconst)
            if bucket_dirs:
                item_dir = f"{movies_root}/{bucket_for_tconst(tconst)}/{m_dir_name}"
            else:
                item_dir = f"{movies_root}/{m_dir_name}"
            ensure_dir(item_dir)

            stem = movie_file_stem(title, year, tconst)
            media_path = f"{item_dir}/{stem}.{ext}"
            if mode == "disc":
                _create_empty_file_fast(media_path)
            else:
                assert pool is not None
                pool.link_to(media_path)

            nfo_bytes = render_movie_nfo(
                tconst=tconst,
                title=title,
                original_title=orig_title,
                year=year,
                runtime_minutes=runtime,
                genres=genres,
                rating=rating,
                votes=votes,
                lock_data=lock_data,
            )
            _write_bytes_fast(f"{item_dir}/movie.nfo", nfo_bytes)
            counts["movies"] += 1
            report_progress()

    # 2. Series tvshow.nfo (also cache series_dir_str per tconst for episodes!)
    series_dir_cache: dict[str, str] = {}
    series_shard = shard_dir / f"s{sid:03d}_series.parquet"
    if series_shard.exists():
        df = pl.read_parquet(series_shard)
        for (
            tconst,
            title,
            orig_title,
            year,
            runtime,
            genres,
            rating,
            votes,
        ) in df.select(
            "tconst",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        ).iter_rows():
            s_dir_name = series_dir_name(title, year, tconst)
            s_dir = f"{shows_root}/{s_dir_name}"
            ensure_dir(s_dir)
            series_dir_cache[tconst] = s_dir

            nfo_bytes = render_tvshow_nfo(
                tconst=tconst,
                title=title,
                original_title=orig_title,
                year=year,
                runtime_minutes=runtime,
                genres=genres,
                rating=rating,
                votes=votes,
                lock_data=lock_data,
            )
            _write_bytes_fast(f"{s_dir}/tvshow.nfo", nfo_bytes)
            counts["series"] += 1
            report_progress()

    # 3. Episodes
    episodes_shard = shard_dir / f"s{sid:03d}_episodes.parquet"
    if episodes_shard.exists():
        df = pl.read_parquet(episodes_shard)
        for (
            tconst,
            parent,
            season,
            ep_num,
            title,
            year,
            runtime,
            rating,
            votes,
        ) in df.select(
            "tconst",
            "parentTconst",
            "seasonNumber",
            "episodeNumber",
            "primaryTitle",
            "startYear",
            "runtimeMinutes",
            "averageRating",
            "numVotes",
        ).iter_rows():
            s_dir = series_dir_cache.get(parent)
            if s_dir is None:
                s_dir_name = series_dir_name(parent, None, parent)
                s_dir = f"{shows_root}/{s_dir_name}"
                ensure_dir(s_dir)
                series_dir_cache[parent] = s_dir

            season_int = int(season)
            ep_int = int(ep_num)
            season_dir = f"{s_dir}/{season_dir_name(season_int)}"
            ensure_dir(season_dir)

            stem = episode_file_stem(season_int, ep_int)
            media_path = f"{season_dir}/{stem}.{ext}"
            if mode == "disc":
                _create_empty_file_fast(media_path)
            else:
                assert pool is not None
                pool.link_to(media_path)

            nfo_bytes = render_episode_nfo(
                tconst=tconst,
                title=title,
                season=season_int,
                episode=ep_int,
                year=year,
                runtime_minutes=runtime,
                rating=rating,
                votes=votes,
                lock_data=lock_data,
            )
            _write_bytes_fast(f"{season_dir}/{stem}.nfo", nfo_bytes)
            counts["episodes"] += 1
            report_progress()

    report_progress(0, force=True)
    return sid, counts


def generate_media_tree(
    config: SeederConfig,
    *,
    movies_df: pl.DataFrame,
    series_df: pl.DataFrame,
    episodes_df: pl.DataFrame,
    movie_assignments: pl.DataFrame,
    series_assignments: pl.DataFrame,
    episode_assignments: pl.DataFrame,
    skip_servers: set[int] | None = None,
    on_server_complete: Callable[[int], None] | None = None,
) -> dict[int, dict[str, int]]:
    """Generate media files (.disc or hardlinks) and NFOs across all servers in parallel.

    Servers listed in `skip_servers` are skipped immediately (for resumability).
    `on_server_complete(server_id)` is invoked in the main process as each server finishes.
    """
    mode = config.media.mode
    ext = "disc" if mode == "disc" else "mp4"
    bucket_dirs = config.media.bucket_directories
    total_servers = config.distribution.instances
    done_servers = set(skip_servers or ())
    remaining_servers = [sid for sid in range(1, total_servers + 1) if sid not in done_servers]

    per_server_counts: dict[int, dict[str, int]] = {
        sid: {"movies": 0, "series": 0, "episodes": 0} for sid in range(1, total_servers + 1)
    }
    if not remaining_servers:
        return per_server_counts

    base_video_str: str | None = None
    dummy_dir_str: str | None = None
    if mode == "hardlink":
        base_video = ensure_dummy_video(config)
        first_media = config.server_dir(1) / "media"
        verify_hardlink_support(config.dummy_dir, first_media)
        base_video_str = str(base_video)
        dummy_dir_str = str(config.dummy_dir)

    # Pre-create server directory skeletons.
    for sid in range(1, total_servers + 1):
        sdir = config.server_dir(sid)
        (sdir / "config").mkdir(parents=True, exist_ok=True)
        (sdir / "cache").mkdir(parents=True, exist_ok=True)
        (sdir / "media" / "movies").mkdir(parents=True, exist_ok=True)
        (sdir / "media" / "shows").mkdir(parents=True, exist_ok=True)

    # Write per-server Parquet shards ONLY for remaining servers so resuming is instant.
    remaining_set = set(remaining_servers)
    shard_dir = config.datasets_dir / "processed" / "shards"
    if shard_dir.exists():
        shutil.rmtree(shard_dir)
    shard_dir.mkdir(parents=True, exist_ok=True)

    rem_movies = movie_assignments.filter(pl.col("server_id").is_in(remaining_servers))
    rem_series = series_assignments.filter(pl.col("server_id").is_in(remaining_servers))
    rem_episodes = episode_assignments.filter(pl.col("server_id").is_in(remaining_servers))

    if not rem_movies.is_empty():
        joined_movies = rem_movies.join(movies_df, on="tconst", how="inner")
        for key, group in joined_movies.partition_by("server_id", as_dict=True).items():
            sid = int(key[0])
            if sid in remaining_set:
                group.write_parquet(shard_dir / f"s{sid:03d}_movies.parquet")

    if not rem_series.is_empty():
        joined_series = rem_series.join(series_df, on="tconst", how="inner")
        for key, group in joined_series.partition_by("server_id", as_dict=True).items():
            sid = int(key[0])
            if sid in remaining_set:
                group.write_parquet(shard_dir / f"s{sid:03d}_series.parquet")

    if not rem_episodes.is_empty():
        joined_episodes = rem_episodes.select("tconst", "server_id").join(
            episodes_df, on="tconst", how="inner"
        )
        for key, group in joined_episodes.partition_by("server_id", as_dict=True).items():
            sid = int(key[0])
            if sid in remaining_set:
                group.write_parquet(shard_dir / f"s{sid:03d}_episodes.parquet")

    total_entries = (
        movie_assignments.height + series_assignments.height + episode_assignments.height
    )
    remaining_entries = rem_movies.height + rem_series.height + rem_episodes.height
    already_done_entries = total_entries - remaining_entries

    max_workers = min(len(remaining_servers), max(1, os.cpu_count() or 4), 24)

    progress = make_item_progress()
    servers_task = progress.add_task(
        "Generating server trees",
        total=total_servers,
        completed=len(done_servers),
    )
    entries_task = progress.add_task(
        f"Writing .{ext} + NFO entries",
        total=total_entries,
        completed=already_done_entries,
    )

    try:
        with mp.Manager() as manager:
            progress_queue = manager.Queue()
            work_items = [
                (
                    sid,
                    str(config.server_dir(sid) / "media"),
                    str(shard_dir),
                    mode,
                    bucket_dirs,
                    not config.jellyfin.fetch_remote_metadata,
                    dummy_dir_str,
                    base_video_str,
                    config.media.max_links_per_inode,
                    progress_queue,
                )
                for sid in remaining_servers
            ]

            with progress, ProcessPoolExecutor(max_workers=max_workers) as executor:
                futures = {
                    executor.submit(_worker_generate_server, item): item[0] for item in work_items
                }
                pending = set(futures)

                while pending:
                    drained = 0
                    while True:
                        try:
                            drained += progress_queue.get_nowait()
                        except Empty:
                            break
                    if drained:
                        progress.advance(entries_task, drained)

                    done_now = [f for f in pending if f.done()]
                    if not done_now:
                        try:
                            n = progress_queue.get(timeout=0.1)
                            progress.advance(entries_task, n)
                        except Empty:
                            pass
                        continue

                    for fut in done_now:
                        pending.remove(fut)
                        sid, counts = fut.result()
                        per_server_counts[sid] = counts
                        if on_server_complete is not None:
                            on_server_complete(sid)
                        progress.advance(servers_task, 1)

                while True:
                    try:
                        progress.advance(entries_task, progress_queue.get_nowait())
                    except Empty:
                        break
    finally:
        shutil.rmtree(shard_dir, ignore_errors=True)

    return per_server_counts
