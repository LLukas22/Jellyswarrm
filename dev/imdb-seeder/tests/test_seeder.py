"""Focused tests for the optional dev/imdb-seeder tool."""

import gzip
import json
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

import polars as pl
import pytest
import yaml

from seeder.__main__ import export_jellyswarrm_config
from seeder.compose import write_compose_file
from seeder.config import DistributionConfig, load_config
from seeder.datasets import process_datasets
from seeder.media import render_nfo, sanitize_name
from seeder.partition import partition_media


def _write_tsv_gz(path: Path, lines: list[str]) -> None:
    with gzip.open(path, "wt", encoding="utf-8") as handle:
        handle.write("\n".join(lines) + "\n")


def _write_imdb_fixtures(ds_dir: Path) -> None:
    ds_dir.mkdir(parents=True, exist_ok=True)
    _write_tsv_gz(
        ds_dir / "title.basics.tsv.gz",
        [
            "tconst\ttitleType\tprimaryTitle\toriginalTitle\tisAdult\tstartYear\tendYear\truntimeMinutes\tgenres",
            "tt0133093\tmovie\tThe Matrix\tThe Matrix\t0\t1999\t\\N\t136\tAction,Sci-Fi",
            "tt0000002\tmovie\tObscure Film\tObscure Film\t0\t2005\t\\N\t90\tDrama",
            "tt0903747\ttvSeries\tBreaking Bad\tBreaking Bad\t0\t2008\t2013\t45\tCrime,Drama",
            "tt0903748\ttvMiniSeries\tSmall Show\tSmall Show\t0\t2020\t2020\t50\tDrama",
            "tt1000001\ttvEpisode\tPilot\tPilot\t0\t2008\t\\N\t58\tCrime",
            "tt1000002\ttvEpisode\tDup Ep\tDup Ep\t0\t2008\t\\N\t48\tCrime",
            "tt1000003\ttvEpisode\tMissing Num\tMissing Num\t0\t2008\t\\N\t48\tCrime",
            "tt1000004\ttvEpisode\tMissing Season\tMissing Season\t0\t2008\t\\N\t48\tCrime",
            "tt1000006\ttvEpisode\tSmall Ep\tSmall Ep\t0\t2020\t\\N\t50\tDrama",
        ],
    )
    _write_tsv_gz(
        ds_dir / "title.episode.tsv.gz",
        [
            "tconst\tparentTconst\tseasonNumber\tepisodeNumber",
            "tt1000001\ttt0903747\t1\t1",
            "tt1000002\ttt0903747\t1\t1",
            "tt1000003\ttt0903747\t1\t\\N",
            "tt1000004\ttt0903747\t\\N\t\\N",
            "tt1000006\ttt0903748\t1\t1",
        ],
    )
    _write_tsv_gz(
        ds_dir / "title.ratings.tsv.gz",
        [
            "tconst\taverageRating\tnumVotes",
            "tt0133093\t8.7\t2000000",
            "tt0000002\t6.0\t50",
            "tt0903747\t9.5\t2100000",
            "tt0903748\t7.0\t100",
        ],
    )


def test_default_config_and_validation() -> None:
    cfg = load_config(Path(__file__).resolve().parent.parent / "config.toml")
    assert cfg.dataset.max_movies == 1000
    assert cfg.dataset.max_series == 1000
    assert cfg.distribution.instances == 3
    assert cfg.jellyfin.fetch_remote_metadata is False

    with pytest.raises(ValueError, match="overlap"):
        load_config(instances=1, overlap=0.2)


def test_top_selection_and_episode_normalization(tmp_path: Path) -> None:
    cfg = load_config(data_dir=tmp_path, instances=2, overlap=0.0, max_movies=1, max_series=1)
    _write_imdb_fixtures(cfg.datasets_dir)

    result = process_datasets(cfg)
    assert result.movie_count == 1
    assert result.series_count == 1
    assert result.episode_count == 4

    movies = pl.read_parquet(result.movies_path)
    series = pl.read_parquet(result.series_path)
    eps = pl.read_parquet(result.episodes_path)
    assert movies["tconst"].to_list() == ["tt0133093"]
    assert series["tconst"].to_list() == ["tt0903747"]
    assert eps.unique(subset=["parentTconst", "seasonNumber", "episodeNumber"]).height == 4


def test_partition_determinism_and_partial_overlap() -> None:
    movies = pl.DataFrame({"tconst": [f"tt{1000 + i:07d}" for i in range(60)]})
    series = pl.DataFrame({"tconst": [f"tt{2000 + i:07d}" for i in range(12)]})
    episodes = pl.DataFrame(
        [
            {
                "tconst": f"tt{3000000 + s * 10 + e}",
                "parentTconst": f"tt{2000 + s:07d}",
                "seasonNumber": 1,
                "episodeNumber": e + 1,
            }
            for s in range(12)
            for e in range(8)
        ]
    )

    dist = DistributionConfig(instances=3, overlap=0.25, partial_series_overlap=False)
    first = partition_media(movies, series, episodes, dist, seed=42)
    second = partition_media(movies, series, episodes, dist, seed=42)
    assert first.movie_assignments.equals(second.movie_assignments)
    assert first.episode_assignments.equals(second.episode_assignments)
    assert first.movie_assignments["tconst"].n_unique() == 60
    assert first.episode_assignments["tconst"].n_unique() == 96

    partial = partition_media(
        movies,
        series,
        episodes,
        DistributionConfig(instances=3, overlap=0.30, partial_series_overlap=True),
        seed=42,
    )
    per_pair = partial.episode_assignments.group_by(["parentTconst", "server_id"]).agg(
        pl.len().alias("c")
    )
    assert any(cnt < 8 for _, _, cnt in per_pair.iter_rows())


def test_nfo_compose_and_jellyswarrm_export(tmp_path: Path) -> None:
    assert sanitize_name('Alien: "Cut"?*') == "Alien Cut"
    locked = ET.fromstring(
        render_nfo("movie", tconst="tt0133093", title="The Matrix & <Reloaded>", year=1999)
    )
    assert locked.findtext("imdbid") == "tt0133093"
    assert locked.findtext("lockdata") == "true"

    unlocked = ET.fromstring(
        render_nfo("movie", tconst="tt0133093", title="The Matrix", lock_data=False)
    )
    assert unlocked.findtext("lockdata") == "false"

    cfg = load_config(data_dir=tmp_path / "offline", instances=3, overlap=0.2)
    compose = yaml.safe_load(write_compose_file(cfg).read_text(encoding="utf-8"))
    assert "extra_hosts" in compose["services"]["jellyfin-001"]

    exported = export_jellyswarrm_config(cfg)
    servers_json = json.loads(exported["servers_json"].read_text(encoding="utf-8"))
    dev_toml = tomllib.loads(exported["jellyswarrm_dev_toml"].read_text(encoding="utf-8"))
    rel_toml = tomllib.loads(exported["jellyswarrm_toml"].read_text(encoding="utf-8"))
    assert len(servers_json["servers"]) == 3
    assert dev_toml == rel_toml
    assert len(dev_toml["preconfigured_servers"]) == 3

    cfg_remote = load_config(
        data_dir=tmp_path / "remote", instances=1, overlap=0.0, fetch_remote_metadata=True
    )
    remote_compose = yaml.safe_load(write_compose_file(cfg_remote).read_text(encoding="utf-8"))
    assert "extra_hosts" not in remote_compose["services"]["jellyfin-001"]
