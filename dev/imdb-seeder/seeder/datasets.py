"""IMDb dataset downloading and Polars top-N movie/series selection."""

from __future__ import annotations

import hashlib
from dataclasses import dataclass
from pathlib import Path

import httpx
import polars as pl

from seeder.config import SeederConfig
from seeder.ui import make_download_progress

IMDB_BASE_URL = "https://datasets.imdbws.com"
DATASET_FILES = ("title.basics.tsv.gz", "title.episode.tsv.gz", "title.ratings.tsv.gz")

BASICS_SCHEMA = {
    "tconst": pl.String,
    "titleType": pl.String,
    "primaryTitle": pl.String,
    "originalTitle": pl.String,
    "isAdult": pl.Int8,
    "startYear": pl.Int32,
    "endYear": pl.Int32,
    "runtimeMinutes": pl.Int32,
    "genres": pl.String,
}

EPISODE_SCHEMA = {
    "tconst": pl.String,
    "parentTconst": pl.String,
    "seasonNumber": pl.Int32,
    "episodeNumber": pl.Int32,
}

RATINGS_SCHEMA = {
    "tconst": pl.String,
    "averageRating": pl.Float32,
    "numVotes": pl.Int32,
}


@dataclass(frozen=True)
class ProcessedDatasets:
    movies_path: Path
    series_path: Path
    episodes_path: Path
    movie_count: int
    series_count: int
    episode_count: int


def download_datasets(
    config: SeederConfig,
    *,
    force: bool = False,
    base_url: str = IMDB_BASE_URL,
) -> dict[str, Path]:
    """Download and cache the required IMDb TSV.GZ datasets."""
    datasets_dir = config.datasets_dir
    datasets_dir.mkdir(parents=True, exist_ok=True)
    paths: dict[str, Path] = {}

    timeout = httpx.Timeout(connect=30.0, read=120.0, write=30.0, pool=30.0)
    with (
        httpx.Client(timeout=timeout, follow_redirects=True) as client,
        make_download_progress() as progress,
    ):
        for filename in DATASET_FILES:
            dest = datasets_dir / filename
            url = f"{base_url.rstrip('/')}/{filename}"

            if dest.exists() and not force:
                size = dest.stat().st_size
                tid = progress.add_task(f"[green]Cached[/green] {filename}", total=size)
                progress.update(tid, completed=size)
                paths[filename] = dest
                continue

            tmp = dest.with_suffix(dest.suffix + ".part")
            try:
                with client.stream("GET", url) as response:
                    response.raise_for_status()
                    content_length = response.headers.get("Content-Length")
                    total = int(content_length) if content_length else None
                    tid = progress.add_task(f"Downloading {filename}", total=total)
                    with tmp.open("wb") as handle:
                        for chunk in response.iter_bytes(chunk_size=1024 * 1024):
                            handle.write(chunk)
                            progress.advance(tid, len(chunk))
                tmp.replace(dest)
            except BaseException:
                tmp.unlink(missing_ok=True)
                raise

            paths[filename] = dest

    return paths


def _scan_tsv(path: Path, schema: dict[str, pl.DataType]) -> pl.LazyFrame:
    return pl.scan_csv(
        path,
        separator="\t",
        null_values="\\N",
        quote_char=None,
        schema_overrides=schema,
        ignore_errors=True,
    )


def _select_top(lf: pl.LazyFrame, limit: int) -> pl.LazyFrame:
    """Rank titles by IMDb vote count descending, then rating descending."""
    ordered = lf.sort(
        [
            pl.col("numVotes").fill_null(-1),
            pl.col("averageRating").fill_null(-1.0),
            pl.col("tconst"),
        ],
        descending=[True, True, False],
    )
    return ordered.limit(limit) if limit > 0 else ordered


def _normalize_episodes(df: pl.DataFrame) -> pl.DataFrame:
    """Apply deterministic fallback numbering for missing or duplicate season/episode numbers."""
    if df.is_empty():
        return df

    df = df.with_columns(
        pl.when(pl.col("seasonNumber").is_null() | (pl.col("seasonNumber") < 0))
        .then(pl.lit(1, dtype=pl.Int32))
        .otherwise(pl.col("seasonNumber"))
        .alias("seasonNumber")
    )

    df = df.sort(["parentTconst", "seasonNumber", "tconst"])
    df = df.with_columns(
        pl.col("episodeNumber")
        .filter(pl.col("episodeNumber").is_not_null() & (pl.col("episodeNumber") > 0))
        .max()
        .over(["parentTconst", "seasonNumber"])
        .fill_null(0)
        .alias("_max_ep"),
        (pl.col("episodeNumber").is_null() | (pl.col("episodeNumber") <= 0)).alias("_ep_missing"),
    )
    df = df.with_columns(
        pl.when(pl.col("_ep_missing"))
        .then(
            pl.col("_max_ep")
            + pl.col("_ep_missing").cast(pl.Int32).cum_sum().over(["parentTconst", "seasonNumber"])
        )
        .otherwise(pl.col("episodeNumber"))
        .cast(pl.Int32)
        .alias("episodeNumber")
    ).drop(["_max_ep", "_ep_missing"])

    df = df.sort(["parentTconst", "seasonNumber", "episodeNumber", "tconst"])
    df = df.with_columns(
        pl.col("tconst")
        .cum_count()
        .over(["parentTconst", "seasonNumber", "episodeNumber"])
        .alias("_dup_rank")
    )
    if int(df.select((pl.col("_dup_rank") > 1).sum()).item()) > 0:
        df = df.with_columns(
            pl.col("episodeNumber")
            .max()
            .over(["parentTconst", "seasonNumber"])
            .alias("_season_max"),
            (pl.col("_dup_rank") > 1).alias("_is_dup"),
        )
        df = df.with_columns(
            pl.when(pl.col("_is_dup"))
            .then(
                pl.col("_season_max")
                + pl.col("_is_dup").cast(pl.Int32).cum_sum().over(["parentTconst", "seasonNumber"])
            )
            .otherwise(pl.col("episodeNumber"))
            .cast(pl.Int32)
            .alias("episodeNumber")
        ).drop(["_season_max", "_is_dup"])

    return df.drop("_dup_rank")


def dataset_fingerprint(config: SeederConfig) -> str:
    """Stable fingerprint of the cached raw IMDb files and dataset settings."""
    sig = []
    for name in DATASET_FILES:
        p = config.datasets_dir / name
        if p.exists():
            st = p.stat()
            sig.append((name, st.st_size, int(st.st_mtime)))
    raw = (
        f"{sig}:{config.dataset.max_movies}:{config.dataset.max_series}:"
        f"{config.dataset.max_episodes}:{config.dataset.include_adult}"
    )
    return hashlib.sha256(raw.encode()).hexdigest()[:24]


def process_datasets(config: SeederConfig) -> ProcessedDatasets:
    """Select the top IMDb movies, top series, and their episodes into Parquet files."""
    ds_dir = config.datasets_dir
    out_dir = ds_dir / "processed"
    out_dir.mkdir(parents=True, exist_ok=True)

    basics_path = ds_dir / "title.basics.tsv.gz"
    episodes_path = ds_dir / "title.episode.tsv.gz"
    ratings_path = ds_dir / "title.ratings.tsv.gz"
    for req in (basics_path, episodes_path, ratings_path):
        if not req.exists():
            raise FileNotFoundError(f"Missing IMDb dataset: {req}")

    basics_lf = _scan_tsv(basics_path, BASICS_SCHEMA)
    if not config.dataset.include_adult:
        basics_lf = basics_lf.filter(pl.col("isAdult").fill_null(0) == 0)

    ratings_lf = _scan_tsv(ratings_path, RATINGS_SCHEMA)
    joined_lf = basics_lf.join(ratings_lf, on="tconst", how="left")

    cols = [
        "tconst",
        "titleType",
        "primaryTitle",
        "originalTitle",
        "startYear",
        "runtimeMinutes",
        "genres",
        "averageRating",
        "numVotes",
    ]

    movies_df = (
        _select_top(
            joined_lf.filter(pl.col("titleType").is_in(["movie", "tvMovie"])),
            config.dataset.max_movies,
        )
        .select(cols)
        .collect(engine="streaming")
    )

    series_df = (
        _select_top(
            joined_lf.filter(pl.col("titleType").is_in(["tvSeries", "tvMiniSeries"])),
            config.dataset.max_series,
        )
        .select(cols)
        .collect(engine="streaming")
    )

    if series_df.is_empty():
        episodes_df = pl.DataFrame(
            schema={
                "tconst": pl.String,
                "parentTconst": pl.String,
                "seasonNumber": pl.Int32,
                "episodeNumber": pl.Int32,
                "primaryTitle": pl.String,
                "originalTitle": pl.String,
                "startYear": pl.Int32,
                "runtimeMinutes": pl.Int32,
                "genres": pl.String,
                "averageRating": pl.Float32,
                "numVotes": pl.Int32,
            }
        )
    else:
        ep_map_lf = _scan_tsv(episodes_path, EPISODE_SCHEMA)
        ep_basics_lf = joined_lf.filter(pl.col("titleType") == "tvEpisode").select(
            "tconst",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        )
        selected_series_ids = series_df.select(pl.col("tconst").alias("parentTconst")).lazy()
        matched_df = (
            ep_map_lf.join(selected_series_ids, on="parentTconst", how="semi")
            .join(ep_basics_lf, on="tconst", how="inner")
            .collect(engine="streaming")
        )
        episodes_df = _normalize_episodes(matched_df)

        if config.dataset.max_episodes > 0 and episodes_df.height > config.dataset.max_episodes:
            # Keep episodes from the highest-ranked series first.
            rank_df = series_df.with_row_index("_rank").select(
                pl.col("tconst").alias("parentTconst"), "_rank"
            )
            episodes_df = (
                episodes_df.join(rank_df, on="parentTconst", how="inner")
                .sort(["_rank", "seasonNumber", "episodeNumber", "tconst"])
                .limit(config.dataset.max_episodes)
                .drop("_rank")
            )
            kept_parents = episodes_df.select(pl.col("parentTconst").alias("tconst")).unique()
            series_df = series_df.join(kept_parents, on="tconst", how="semi")

    movies_out = out_dir / "movies.parquet"
    series_out = out_dir / "series.parquet"
    episodes_out = out_dir / "episodes.parquet"
    movies_df.write_parquet(movies_out)
    series_df.write_parquet(series_out)
    episodes_df.write_parquet(episodes_out)

    return ProcessedDatasets(
        movies_path=movies_out,
        series_path=series_out,
        episodes_path=episodes_out,
        movie_count=movies_df.height,
        series_count=series_df.height,
        episode_count=episodes_df.height,
    )
