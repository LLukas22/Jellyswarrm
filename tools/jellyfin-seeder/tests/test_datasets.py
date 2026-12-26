"""Tests for IMDb dataset processing, normalization, and deterministic sampling."""

import gzip
from pathlib import Path

import polars as pl

from seeder.config import load_config
from seeder.datasets import process_datasets


def _write_tsv_gz(path: Path, lines: list[str]) -> None:
    with gzip.open(path, "wt", encoding="utf-8") as handle:
        handle.write("\n".join(lines) + "\n")


def _build_fixture_datasets(ds_dir: Path) -> None:
    ds_dir.mkdir(parents=True, exist_ok=True)
    _write_tsv_gz(
        ds_dir / "title.basics.tsv.gz",
        [
            "tconst\ttitleType\tprimaryTitle\toriginalTitle\tisAdult\tstartYear\tendYear\truntimeMinutes\tgenres",
            "tt0133093\tmovie\tThe Matrix\tThe Matrix\t0\t1999\t\\N\t136\tAction,Sci-Fi",
            "tt0000002\ttvMovie\tTV Film\tTV Film\t0\t2005\t\\N\t90\tDrama",
            "tt0000003\tshort\tA Short\tA Short\t0\t2010\t\\N\t10\tComedy",
            "tt0903747\ttvSeries\tBreaking Bad\tBreaking Bad\t0\t2008\t2013\t45\tCrime,Drama",
            "tt0903748\ttvMiniSeries\tMini Show\tMini Show\t0\t2020\t2020\t50\tDrama",
            "tt1000001\ttvEpisode\tPilot\tPilot\t0\t2008\t\\N\t58\tCrime",
            "tt1000002\ttvEpisode\tDup Ep\tDup Ep\t0\t2008\t\\N\t48\tCrime",
            "tt1000003\ttvEpisode\tMissing Num\tMissing Num\t0\t2008\t\\N\t48\tCrime",
            "tt1000004\ttvEpisode\tMissing Season\tMissing Season\t0\t2008\t\\N\t48\tCrime",
            "tt1000005\ttvEpisode\tOrphan Ep\tOrphan Ep\t0\t2008\t\\N\t48\tCrime",
            "tt1000006\ttvEpisode\tMini Ep 1\tMini Ep 1\t0\t2020\t\\N\t50\tDrama",
        ],
    )
    _write_tsv_gz(
        ds_dir / "title.episode.tsv.gz",
        [
            "tconst\tparentTconst\tseasonNumber\tepisodeNumber",
            "tt1000001\ttt0903747\t1\t1",
            "tt1000002\ttt0903747\t1\t1",  # duplicate S01E01
            "tt1000003\ttt0903747\t1\t\\N",  # missing episode number
            "tt1000004\ttt0903747\t\\N\t\\N",  # missing season & episode number
            "tt1000005\ttt9999999\t1\t1",  # missing parent series
            "tt1000006\ttt0903748\t1\t1",
        ],
    )
    _write_tsv_gz(
        ds_dir / "title.ratings.tsv.gz",
        [
            "tconst\taverageRating\tnumVotes",
            "tt0133093\t8.7\t2000000",
            "tt0903747\t9.5\t2100000",
        ],
    )


def test_process_datasets_handles_anomalies_and_counts(tmp_path: Path) -> None:
    cfg = load_config(data_dir=tmp_path, instances=2, overlap=0.0)
    _build_fixture_datasets(cfg.datasets_dir)

    summary = process_datasets(cfg)
    assert summary.title_type_counts["movie"] == 1
    assert summary.title_type_counts["short"] == 1
    assert summary.selected_movies == 2  # movie + tvMovie (shorts excluded by default)
    assert summary.selected_series == 2
    assert summary.selected_episodes == 5  # orphan excluded

    assert summary.corrections["episodes_missing_parent"] == 1
    assert summary.corrections["episodes_missing_season"] == 1
    assert summary.corrections["episodes_missing_number"] == 2
    assert summary.corrections["episodes_duplicate_number"] == 1

    assert summary.episodes_path is not None
    eps = pl.read_parquet(summary.episodes_path)
    # Every (parentTconst, seasonNumber, episodeNumber) must now be unique and non-null.
    assert eps["seasonNumber"].null_count() == 0
    assert eps["episodeNumber"].null_count() == 0
    assert eps.unique(subset=["parentTconst", "seasonNumber", "episodeNumber"]).height == eps.height

    assert summary.movies_path is not None
    movies = pl.read_parquet(summary.movies_path)
    matrix = movies.filter(pl.col("tconst") == "tt0133093")
    assert matrix["averageRating"][0] == pl.Series([8.7], dtype=pl.Float32)[0]
