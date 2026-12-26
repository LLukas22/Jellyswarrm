"""Deterministic media partitioning and overlap assignment across Jellyfin instances."""

from __future__ import annotations

import hashlib
import heapq
from dataclasses import dataclass, field
from pathlib import Path

import polars as pl

from seeder.config import DistributionConfig


def _stable_u64(seed: int, salt: str, key: str) -> int:
    digest = hashlib.blake2b(
        f"{seed}:{salt}:{key}".encode(),
        digest_size=8,
    ).digest()
    return int.from_bytes(digest, "big")


def _pick_secondary_servers(
    seed: int,
    key: str,
    primary: int,
    instances: int,
    extra_copies: int,
) -> list[int]:
    """Deterministically pick `extra_copies` distinct servers excluding `primary`."""
    if extra_copies <= 0 or instances <= 1:
        return []
    candidates = [s for s in range(1, instances + 1) if s != primary]
    candidates.sort(key=lambda s: _stable_u64(seed, f"sec-{s}", key))
    return candidates[: min(extra_copies, len(candidates))]


@dataclass
class OverlapStats:
    unique_movies: int = 0
    unique_series: int = 0
    unique_episodes: int = 0
    total_movie_copies: int = 0
    total_series_copies: int = 0
    total_episode_copies: int = 0
    per_server_movies: dict[int, int] = field(default_factory=dict)
    per_server_series: dict[int, int] = field(default_factory=dict)
    per_server_episodes: dict[int, int] = field(default_factory=dict)

    @property
    def unique_playable(self) -> int:
        return self.unique_movies + self.unique_episodes

    @property
    def total_playable_copies(self) -> int:
        return self.total_movie_copies + self.total_episode_copies

    @property
    def actual_overlap(self) -> float:
        if self.unique_playable == 0:
            return 0.0
        return (self.total_playable_copies - self.unique_playable) / self.unique_playable

    def to_dict(self) -> dict:
        return {
            "unique_movies": self.unique_movies,
            "unique_series": self.unique_series,
            "unique_episodes": self.unique_episodes,
            "unique_playable": self.unique_playable,
            "total_movie_copies": self.total_movie_copies,
            "total_series_copies": self.total_series_copies,
            "total_episode_copies": self.total_episode_copies,
            "total_playable_copies": self.total_playable_copies,
            "actual_overlap": round(self.actual_overlap, 6),
            "per_server": {
                f"jellyfin-{sid:03d}": {
                    "movies": self.per_server_movies.get(sid, 0),
                    "series": self.per_server_series.get(sid, 0),
                    "episodes": self.per_server_episodes.get(sid, 0),
                    "playable": self.per_server_movies.get(sid, 0)
                    + self.per_server_episodes.get(sid, 0),
                }
                for sid in sorted(
                    set(self.per_server_movies)
                    | set(self.per_server_series)
                    | set(self.per_server_episodes)
                )
            },
        }


@dataclass(frozen=True)
class PartitionResult:
    movie_assignments: pl.DataFrame  # columns: [tconst, server_id]
    series_assignments: pl.DataFrame  # columns: [tconst, server_id]
    episode_assignments: pl.DataFrame  # columns: [tconst, parentTconst, server_id]
    stats: OverlapStats


def partition_media(
    movies_df: pl.DataFrame,
    series_df: pl.DataFrame,
    episodes_df: pl.DataFrame,
    dist: DistributionConfig,
    seed: int,
) -> PartitionResult:
    """Deterministically assign movies, series, and episodes to Jellyfin instances."""
    instances = dist.instances
    overlap = dist.overlap

    # Track per-server playable item counts for load-balanced series placement.
    server_loads: dict[int, int] = {sid: 0 for sid in range(1, instances + 1)}
    stats = OverlapStats(
        unique_movies=movies_df.height,
        unique_series=series_df.height,
        unique_episodes=episodes_df.height,
        per_server_movies={sid: 0 for sid in range(1, instances + 1)},
        per_server_series={sid: 0 for sid in range(1, instances + 1)},
        per_server_episodes={sid: 0 for sid in range(1, instances + 1)},
    )

    # --- 1. Movies: stable hash primary + deterministic overlap copies ---
    movie_tconsts: list[str] = []
    movie_servers: list[int] = []

    base_extra = int(overlap)
    frac_extra = overlap - base_extra
    # Exact threshold on 64-bit hash space for fractional overlap.
    frac_threshold = int(frac_extra * (1 << 64))

    for tconst in movies_df["tconst"].to_list():
        primary = (_stable_u64(seed, "movie-primary", tconst) % instances) + 1
        extra = base_extra
        if frac_extra > 0 and _stable_u64(seed, "movie-overlap", tconst) < frac_threshold:
            extra += 1
        servers = [primary] + _pick_secondary_servers(seed, tconst, primary, instances, extra)
        for sid in servers:
            movie_tconsts.append(tconst)
            movie_servers.append(sid)
            server_loads[sid] += 1
            stats.per_server_movies[sid] += 1

    movie_assign_df = pl.DataFrame(
        {"tconst": movie_tconsts, "server_id": movie_servers},
        schema={"tconst": pl.String, "server_id": pl.Int32},
    )
    stats.total_movie_copies = movie_assign_df.height

    # --- 2. Series & Episodes ---
    series_ids = series_df["tconst"].to_list()
    if not series_ids:
        empty_series = pl.DataFrame(schema={"tconst": pl.String, "server_id": pl.Int32})
        empty_eps = pl.DataFrame(
            schema={"tconst": pl.String, "parentTconst": pl.String, "server_id": pl.Int32}
        )
        return PartitionResult(
            movie_assignments=movie_assign_df,
            series_assignments=empty_series,
            episode_assignments=empty_eps,
            stats=stats,
        )

    # Count episodes per series.
    ep_counts_map: dict[str, int] = {}
    if not episodes_df.is_empty():
        counts = episodes_df.group_by("parentTconst").agg(pl.len().alias("cnt"))
        ep_counts_map = dict(
            zip(counts["parentTconst"].to_list(), counts["cnt"].to_list(), strict=True)
        )

    # Sort series by descending episode count (LPT) with deterministic hash tie-breaker.
    ordered_series = sorted(
        series_ids,
        key=lambda sid: (-ep_counts_map.get(sid, 0), _stable_u64(seed, "series-order", sid), sid),
    )

    # Min-heap of (current_playable_load, server_id) for balanced placement.
    heap: list[tuple[int, int]] = [(server_loads[s], s) for s in range(1, instances + 1)]
    heapq.heapify(heap)

    primary_series_server: dict[str, int] = {}
    for s_tconst in ordered_series:
        if dist.partition_by_series:
            load, sid = heapq.heappop(heap)
            primary_series_server[s_tconst] = sid
            weight = max(1, ep_counts_map.get(s_tconst, 0))
            load += weight
            server_loads[sid] = load
            heapq.heappush(heap, (load, sid))
        else:
            sid = (_stable_u64(seed, "series-primary", s_tconst) % instances) + 1
            primary_series_server[s_tconst] = sid

    # Build primary episode assignments and overlap assignments.
    series_assign_pairs: set[tuple[str, int]] = {
        (s_tconst, sid) for s_tconst, sid in primary_series_server.items()
    }

    ep_tconsts: list[str] = []
    ep_parents: list[str] = []
    ep_servers: list[int] = []

    # Group episodes by parent for fast iteration without loading full metadata.
    ep_by_parent: dict[str, list[tuple[str, int, int]]] = {}
    if not episodes_df.is_empty():
        for tconst, parent, season, ep_num in zip(
            episodes_df["tconst"].to_list(),
            episodes_df["parentTconst"].to_list(),
            episodes_df["seasonNumber"].to_list(),
            episodes_df["episodeNumber"].to_list(),
            strict=True,
        ):
            ep_by_parent.setdefault(parent, []).append((tconst, int(season), int(ep_num)))

    # Primary episodes
    for s_tconst, eps in ep_by_parent.items():
        primary = primary_series_server[s_tconst]
        for ep_tconst, _, _ in eps:
            ep_tconsts.append(ep_tconst)
            ep_parents.append(s_tconst)
            ep_servers.append(primary)

    # Secondary (overlap) assignments for series & episodes
    if overlap > 0.0 and instances > 1:
        # Deterministic ordering of series for overlap selection.
        overlap_candidates = sorted(
            series_ids,
            key=lambda s: (_stable_u64(seed, "series-overlap-order", s), s),
        )
        total_eps = episodes_df.height
        target_extra_eps = int(round(total_eps * overlap))
        added_extra_eps = 0

        if not dist.partial_series_overlap:
            # Mode 1: Complete series duplication.
            for extra_round in range(base_extra + 1):
                if added_extra_eps >= target_extra_eps and total_eps > 0:
                    break
                for s_tconst in overlap_candidates:
                    if total_eps > 0 and added_extra_eps >= target_extra_eps:
                        break
                    primary = primary_series_server[s_tconst]
                    secondaries = _pick_secondary_servers(
                        seed, s_tconst, primary, instances, extra_round + 1
                    )
                    if extra_round >= len(secondaries):
                        continue
                    sec_sid = secondaries[extra_round]
                    if (s_tconst, sec_sid) in series_assign_pairs:
                        continue
                    series_assign_pairs.add((s_tconst, sec_sid))
                    eps = ep_by_parent.get(s_tconst, [])
                    for ep_tconst, _, _ in eps:
                        ep_tconsts.append(ep_tconst)
                        ep_parents.append(s_tconst)
                        ep_servers.append(sec_sid)
                    added_extra_eps += len(eps)
        else:
            # Mode 2: Partial series duplication (different servers hold subsets of episodes).
            frac = dist.partial_overlap_fraction
            for extra_round in range(base_extra + 2):
                if added_extra_eps >= target_extra_eps and total_eps > 0:
                    break
                for s_tconst in overlap_candidates:
                    if total_eps > 0 and added_extra_eps >= target_extra_eps:
                        break
                    eps = ep_by_parent.get(s_tconst, [])
                    if not eps:
                        continue
                    primary = primary_series_server[s_tconst]
                    secondaries = _pick_secondary_servers(
                        seed, s_tconst, primary, instances, extra_round + 1
                    )
                    if extra_round >= len(secondaries):
                        continue
                    sec_sid = secondaries[extra_round]
                    if (s_tconst, sec_sid) in series_assign_pairs:
                        continue
                    # Pick a deterministic subset of episodes (preferring whole seasons when
                    # multiple seasons exist, else a contiguous prefix of episodes).
                    sorted_eps = sorted(eps, key=lambda item: (item[1], item[2], item[0]))
                    take_count = max(1, int(round(len(sorted_eps) * frac)))
                    # Rotate start offset deterministically per (series, round) so different
                    # servers get different subsets when multiple rounds occur.
                    start_idx = _stable_u64(seed, f"partial-{extra_round}", s_tconst) % len(
                        sorted_eps
                    )
                    selected = [
                        sorted_eps[(start_idx + i) % len(sorted_eps)] for i in range(take_count)
                    ]
                    series_assign_pairs.add((s_tconst, sec_sid))
                    for ep_tconst, _, _ in selected:
                        ep_tconsts.append(ep_tconst)
                        ep_parents.append(s_tconst)
                        ep_servers.append(sec_sid)
                    added_extra_eps += len(selected)

    sorted_series_pairs = sorted(series_assign_pairs, key=lambda p: (p[1], p[0]))
    series_assign_df = pl.DataFrame(
        {
            "tconst": [p[0] for p in sorted_series_pairs],
            "server_id": [p[1] for p in sorted_series_pairs],
        },
        schema={"tconst": pl.String, "server_id": pl.Int32},
    )
    ep_assign_df = pl.DataFrame(
        {
            "tconst": ep_tconsts,
            "parentTconst": ep_parents,
            "server_id": ep_servers,
        },
        schema={"tconst": pl.String, "parentTconst": pl.String, "server_id": pl.Int32},
    ).unique(subset=["tconst", "server_id"], keep="first", maintain_order=True)

    stats.total_series_copies = series_assign_df.height
    stats.total_episode_copies = ep_assign_df.height

    for sid, cnt in series_assign_df.group_by("server_id").agg(pl.len().alias("c")).iter_rows():
        stats.per_server_series[int(sid)] = int(cnt)
    for sid, cnt in ep_assign_df.group_by("server_id").agg(pl.len().alias("c")).iter_rows():
        stats.per_server_episodes[int(sid)] = int(cnt)

    return PartitionResult(
        movie_assignments=movie_assign_df,
        series_assignments=series_assign_df,
        episode_assignments=ep_assign_df,
        stats=stats,
    )


def save_partition(result: PartitionResult, output_dir: Path) -> None:
    output_dir.mkdir(parents=True, exist_ok=True)
    result.movie_assignments.write_parquet(output_dir / "movie_assignments.parquet")
    result.series_assignments.write_parquet(output_dir / "series_assignments.parquet")
    result.episode_assignments.write_parquet(output_dir / "episode_assignments.parquet")
