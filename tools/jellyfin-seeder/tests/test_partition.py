"""Tests for deterministic partitioning, load balancing, and overlap modes."""

import polars as pl
import pytest

from seeder.config import DistributionConfig
from seeder.partition import partition_media


def _sample_frames() -> tuple[pl.DataFrame, pl.DataFrame, pl.DataFrame]:
    movies = pl.DataFrame({"tconst": [f"tt{1000 + i:07d}" for i in range(100)]})
    series = pl.DataFrame({"tconst": [f"tt{2000 + i:07d}" for i in range(20)]})
    ep_rows = []
    ep_id = 3000000
    for s_idx in range(20):
        parent = f"tt{2000 + s_idx:07d}"
        # Vary episode counts (2 to 21) to test item-count balancing.
        for ep in range(1, s_idx + 3):
            ep_id += 1
            ep_rows.append(
                {
                    "tconst": f"tt{ep_id:07d}",
                    "parentTconst": parent,
                    "seasonNumber": 1 if ep <= 10 else 2,
                    "episodeNumber": ep if ep <= 10 else ep - 10,
                }
            )
    episodes = pl.DataFrame(ep_rows)
    return movies, series, episodes


def test_partition_is_deterministic_and_balanced() -> None:
    movies, series, episodes = _sample_frames()
    dist = DistributionConfig(instances=4, overlap=0.25, partial_series_overlap=False)

    first = partition_media(movies, series, episodes, dist, seed=42)
    second = partition_media(movies, series, episodes, dist, seed=42)

    assert first.movie_assignments.equals(second.movie_assignments)
    assert first.series_assignments.equals(second.series_assignments)
    assert first.episode_assignments.equals(second.episode_assignments)

    # Every movie, series, and episode exists on at least one server.
    assert first.movie_assignments["tconst"].n_unique() == movies.height
    assert first.series_assignments["tconst"].n_unique() == series.height
    assert first.episode_assignments["tconst"].n_unique() == episodes.height

    # No duplicate copies on the same server.
    assert (
        first.movie_assignments.unique(subset=["tconst", "server_id"]).height
        == first.movie_assignments.height
    )
    assert (
        first.episode_assignments.unique(subset=["tconst", "server_id"]).height
        == first.episode_assignments.height
    )

    # Overlap is close to configured 0.25.
    assert 0.15 <= first.stats.actual_overlap <= 0.35


def test_partial_series_overlap_creates_incomplete_secondary_copies() -> None:
    movies, series, episodes = _sample_frames()
    dist = DistributionConfig(
        instances=4,
        overlap=0.30,
        partial_series_overlap=True,
        partial_overlap_fraction=0.50,
    )
    result = partition_media(movies, series, episodes, dist, seed=7)

    # Find a series present on >1 server and verify at least one secondary server has fewer
    # episodes than the total for that series.
    counts_per_series_server = result.episode_assignments.group_by(
        ["parentTconst", "server_id"]
    ).agg(pl.len().alias("cnt"))
    total_per_series = dict(
        episodes.group_by("parentTconst").agg(pl.len().alias("total")).iter_rows()
    )

    found_partial = False
    for parent, _sid, cnt in counts_per_series_server.iter_rows():
        if cnt < total_per_series[parent]:
            found_partial = True
            break

    assert found_partial, "Expected at least one partial series copy in partial_series_overlap mode"
    assert result.stats.actual_overlap == pytest.approx(0.30, abs=0.10)
