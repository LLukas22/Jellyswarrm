"""Fast multiprocess .disc placeholder and XML NFO tree generation."""

from __future__ import annotations

import multiprocessing as mp
import os
import re
import shutil
from collections.abc import Callable
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path
from queue import Empty
from typing import Any
from xml.sax.saxutils import escape as xml_escape

import polars as pl

from seeder.config import SeederConfig
from seeder.ui import make_item_progress

_OPEN_FLAGS_EXCL = os.O_CREAT | os.O_WRONLY | os.O_EXCL
_ILLEGAL_CHARS_RE = re.compile(r'[<>:"/\\|?*\x00-\x1f]')
_WHITESPACE_RE = re.compile(r"\s+")
_RESERVED_NAMES = {
    "CON",
    "PRN",
    "AUX",
    "NUL",
    *(f"COM{i}" for i in range(1, 10)),
    *(f"LPT{i}" for i in range(1, 10)),
}


def sanitize_name(name: str | None, *, fallback: str = "Untitled", max_len: int = 70) -> str:
    if not name:
        return fallback
    cleaned = _WHITESPACE_RE.sub(" ", _ILLEGAL_CHARS_RE.sub(" ", name)).strip(" .")
    if not cleaned:
        return fallback
    if len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip(" .")
    if cleaned.upper() in _RESERVED_NAMES:
        cleaned = f"{cleaned}_"
    return cleaned or fallback


def _dir_name(title: str | None, year: int | None, tconst: str) -> str:
    safe = sanitize_name(title, fallback=tconst)
    return f"{safe} ({year}) [imdbid-{tconst}]" if year is not None else f"{safe} [imdbid-{tconst}]"


def _file_stem(title: str | None, year: int | None, tconst: str) -> str:
    safe = sanitize_name(title, fallback=tconst)
    return f"{safe} ({year})" if year is not None else safe


def _xml_tag(tag: str, value: str | int | float | None) -> str:
    if value is None:
        return ""
    text = str(value).strip()
    return f"<{tag}>{xml_escape(text)}</{tag}>" if text else ""


def _xml_genres(genres: str | None) -> str:
    if not genres:
        return ""
    return "".join(
        f"<genre>{xml_escape(g.strip())}</genre>" for g in genres.split(",") if g.strip()
    )


def _xml_rating(rating: float | None, votes: int | None) -> str:
    if rating is None:
        return ""
    out = f"<rating>{rating:.1f}</rating>"
    return f"{out}<votes>{votes}</votes>" if votes is not None else out


def render_nfo(
    kind: str,
    *,
    tconst: str,
    title: str | None,
    original_title: str | None = None,
    year: int | None = None,
    runtime_minutes: int | None = None,
    genres: str | None = None,
    rating: float | None = None,
    votes: int | None = None,
    season: int | None = None,
    episode: int | None = None,
    lock_data: bool = True,
) -> bytes:
    """Serialize a Jellyfin-compatible movie, tvshow, or episodedetails NFO document."""
    safe_id = xml_escape(tconst)
    lock = "true" if lock_data else "false"
    parts = [f"<?xml version='1.0' encoding='utf-8'?>\n<{kind}>"]
    parts.append(_xml_tag("title", title or tconst))
    if kind != "episodedetails":
        parts.append(_xml_tag("originaltitle", original_title or title or tconst))
    if season is not None:
        parts.append(f"<season>{season}</season>")
    if episode is not None:
        parts.append(f"<episode>{episode}</episode>")
    parts.append(_xml_tag("year", year))
    parts.append(
        f'<imdbid>{safe_id}</imdbid><uniqueid type="imdb" default="true">{safe_id}</uniqueid>'
    )
    if kind != "episodedetails":
        parts.append(_xml_genres(genres))
    parts.append(_xml_tag("runtime", runtime_minutes))
    parts.append(_xml_rating(rating, votes))
    parts.append(f"<lockdata>{lock}</lockdata></{kind}>\n")
    return "".join(parts).encode("utf-8")


def _touch_excl(path: str) -> None:
    try:
        os.close(os.open(path, _OPEN_FLAGS_EXCL, 0o644))
    except FileExistsError:
        pass


def _write_excl(path: str, content: bytes) -> None:
    try:
        fd = os.open(path, _OPEN_FLAGS_EXCL, 0o644)
        try:
            os.write(fd, content)
        finally:
            os.close(fd)
    except FileExistsError:
        pass


def _worker_generate_server(args: tuple[Any, ...]) -> tuple[int, dict[str, int]]:
    sid, media_root, shard_dir_str, lock_data, progress_queue = args
    movies_root = f"{media_root}/movies"
    shows_root = f"{media_root}/shows"
    os.makedirs(movies_root, exist_ok=True)
    os.makedirs(shows_root, exist_ok=True)

    seen_dirs: set[str] = {movies_root, shows_root}

    def ensure_dir(path: str) -> None:
        if path not in seen_dirs:
            os.makedirs(path, exist_ok=True)
            seen_dirs.add(path)

    counts = {"movies": 0, "series": 0, "episodes": 0}
    progress_buf = 0

    def report(n: int = 1, *, force: bool = False) -> None:
        nonlocal progress_buf
        progress_buf += n
        if progress_queue is not None and (force or progress_buf >= 2000):
            if progress_buf:
                progress_queue.put(progress_buf)
                progress_buf = 0

    shard_dir = Path(shard_dir_str)

    movies_shard = shard_dir / f"s{sid:03d}_movies.parquet"
    if movies_shard.exists():
        df = pl.read_parquet(movies_shard)
        for tconst, title, orig, year, runtime, genres, rating, votes in df.select(
            "tconst",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        ).iter_rows():
            item_dir = f"{movies_root}/{_dir_name(title, year, tconst)}"
            ensure_dir(item_dir)
            _touch_excl(f"{item_dir}/{_file_stem(title, year, tconst)}.disc")
            _write_excl(
                f"{item_dir}/movie.nfo",
                render_nfo(
                    "movie",
                    tconst=tconst,
                    title=title,
                    original_title=orig,
                    year=year,
                    runtime_minutes=runtime,
                    genres=genres,
                    rating=rating,
                    votes=votes,
                    lock_data=lock_data,
                ),
            )
            counts["movies"] += 1
            report()

    series_dir_cache: dict[str, str] = {}
    series_shard = shard_dir / f"s{sid:03d}_series.parquet"
    if series_shard.exists():
        df = pl.read_parquet(series_shard)
        for tconst, title, orig, year, runtime, genres, rating, votes in df.select(
            "tconst",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        ).iter_rows():
            s_dir = f"{shows_root}/{_dir_name(title, year, tconst)}"
            ensure_dir(s_dir)
            series_dir_cache[tconst] = s_dir
            _write_excl(
                f"{s_dir}/tvshow.nfo",
                render_nfo(
                    "tvshow",
                    tconst=tconst,
                    title=title,
                    original_title=orig,
                    year=year,
                    runtime_minutes=runtime,
                    genres=genres,
                    rating=rating,
                    votes=votes,
                    lock_data=lock_data,
                ),
            )
            counts["series"] += 1
            report()

    episodes_shard = shard_dir / f"s{sid:03d}_episodes.parquet"
    if episodes_shard.exists():
        df = pl.read_parquet(episodes_shard)
        for tconst, parent, season, ep_num, title, year, runtime, rating, votes in df.select(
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
                s_dir = f"{shows_root}/{_dir_name(parent, None, parent)}"
                ensure_dir(s_dir)
                series_dir_cache[parent] = s_dir

            season_int = int(season)
            ep_int = int(ep_num)
            season_dir = f"{s_dir}/Season {season_int:02d}"
            ensure_dir(season_dir)
            stem = f"S{season_int:02d}E{ep_int:02d}"
            _touch_excl(f"{season_dir}/{stem}.disc")
            _write_excl(
                f"{season_dir}/{stem}.nfo",
                render_nfo(
                    "episodedetails",
                    tconst=tconst,
                    title=title,
                    season=season_int,
                    episode=ep_int,
                    year=year,
                    runtime_minutes=runtime,
                    rating=rating,
                    votes=votes,
                    lock_data=lock_data,
                ),
            )
            counts["episodes"] += 1
            report()

    report(0, force=True)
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
    """Generate .disc placeholders and NFOs across all servers in parallel."""
    total_servers = config.distribution.instances
    done_servers = set(skip_servers or ())
    remaining = [sid for sid in range(1, total_servers + 1) if sid not in done_servers]
    per_server_counts = {
        sid: {"movies": 0, "series": 0, "episodes": 0} for sid in range(1, total_servers + 1)
    }
    if not remaining:
        return per_server_counts

    for sid in range(1, total_servers + 1):
        sdir = config.server_dir(sid)
        (sdir / "config").mkdir(parents=True, exist_ok=True)
        (sdir / "media" / "movies").mkdir(parents=True, exist_ok=True)
        (sdir / "media" / "shows").mkdir(parents=True, exist_ok=True)

    shard_dir = config.datasets_dir / "processed" / "shards"
    shutil.rmtree(shard_dir, ignore_errors=True)
    shard_dir.mkdir(parents=True, exist_ok=True)

    rem_set = set(remaining)
    rem_movies = movie_assignments.filter(pl.col("server_id").is_in(remaining))
    rem_series = series_assignments.filter(pl.col("server_id").is_in(remaining))
    rem_episodes = episode_assignments.filter(pl.col("server_id").is_in(remaining))

    if not rem_movies.is_empty():
        for key, group in (
            rem_movies.join(movies_df, on="tconst", how="inner")
            .partition_by("server_id", as_dict=True)
            .items()
        ):
            sid = int(key[0])
            if sid in rem_set:
                group.write_parquet(shard_dir / f"s{sid:03d}_movies.parquet")

    if not rem_series.is_empty():
        for key, group in (
            rem_series.join(series_df, on="tconst", how="inner")
            .partition_by("server_id", as_dict=True)
            .items()
        ):
            sid = int(key[0])
            if sid in rem_set:
                group.write_parquet(shard_dir / f"s{sid:03d}_series.parquet")

    if not rem_episodes.is_empty():
        for key, group in (
            rem_episodes.select("tconst", "server_id")
            .join(episodes_df, on="tconst", how="inner")
            .partition_by("server_id", as_dict=True)
            .items()
        ):
            sid = int(key[0])
            if sid in rem_set:
                group.write_parquet(shard_dir / f"s{sid:03d}_episodes.parquet")

    total_entries = (
        movie_assignments.height + series_assignments.height + episode_assignments.height
    )
    already_done = total_entries - (rem_movies.height + rem_series.height + rem_episodes.height)
    lock_data = not config.jellyfin.fetch_remote_metadata
    max_workers = min(len(remaining), max(1, os.cpu_count() or 4), 16)

    progress = make_item_progress()
    servers_task = progress.add_task(
        "Generating server trees", total=total_servers, completed=len(done_servers)
    )
    entries_task = progress.add_task(
        "Writing .disc + NFO entries", total=total_entries, completed=already_done
    )

    try:
        with mp.Manager() as manager:
            queue = manager.Queue()
            work = [
                (sid, str(config.server_dir(sid) / "media"), str(shard_dir), lock_data, queue)
                for sid in remaining
            ]
            with progress, ProcessPoolExecutor(max_workers=max_workers) as executor:
                pending = {executor.submit(_worker_generate_server, item) for item in work}
                while pending:
                    drained = 0
                    while True:
                        try:
                            drained += queue.get_nowait()
                        except Empty:
                            break
                    if drained:
                        progress.advance(entries_task, drained)

                    done_now = [f for f in pending if f.done()]
                    if not done_now:
                        try:
                            progress.advance(entries_task, queue.get(timeout=0.1))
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
                        progress.advance(entries_task, queue.get_nowait())
                    except Empty:
                        break
    finally:
        shutil.rmtree(shard_dir, ignore_errors=True)

    return per_server_counts
