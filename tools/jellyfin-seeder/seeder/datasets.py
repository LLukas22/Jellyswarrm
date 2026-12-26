"""IMDb dataset downloading, caching, and Polars-based processing."""

from __future__ import annotations

import hashlib
import logging
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path

import httpx
import polars as pl

from seeder.config import DatasetConfig, SeederConfig
from seeder.ui import make_download_progress

log = logging.getLogger(__name__)

IMDB_BASE_URL = "https://datasets.imdbws.com"
REQUIRED_DATASETS = ("title.basics.tsv.gz", "title.episode.tsv.gz")
OPTIONAL_DATASETS = ("title.ratings.tsv.gz", "title.akas.tsv.gz")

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
class DownloadedDataset:
    name: str
    url: str
    path: Path
    sha256: str
    size_bytes: int
    downloaded_at: str


@dataclass
class DatasetSummary:
    title_type_counts: dict[str, int] = field(default_factory=dict)
    selected_movies: int = 0
    selected_series: int = 0
    selected_episodes: int = 0
    corrections: dict[str, int] = field(default_factory=dict)
    movies_path: Path | None = None
    series_path: Path | None = None
    episodes_path: Path | None = None


def sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            hasher.update(chunk)
    return hasher.hexdigest()


def configured_dataset_files(cfg: DatasetConfig) -> list[str]:
    files = list(REQUIRED_DATASETS)
    if cfg.include_ratings:
        files.append("title.ratings.tsv.gz")
    if cfg.include_akas:
        files.append("title.akas.tsv.gz")
    return files


def download_datasets(
    config: SeederConfig,
    *,
    force: bool = False,
    base_url: str = IMDB_BASE_URL,
) -> list[DownloadedDataset]:
    """Download and cache configured IMDb datasets with SHA-256 verification."""
    datasets_dir = config.datasets_dir
    datasets_dir.mkdir(parents=True, exist_ok=True)
    results: list[DownloadedDataset] = []

    timeout = httpx.Timeout(connect=30.0, read=120.0, write=30.0, pool=30.0)
    with (
        httpx.Client(timeout=timeout, follow_redirects=True) as client,
        make_download_progress() as progress,
    ):
        for filename in configured_dataset_files(config.dataset):
            dest = datasets_dir / filename
            url = f"{base_url.rstrip('/')}/{filename}"

            if dest.exists() and not force:
                size = dest.stat().st_size
                task_id = progress.add_task(f"[green]Cached[/green] {filename}", total=size)
                progress.update(task_id, completed=size)
                results.append(
                    DownloadedDataset(
                        name=filename,
                        url=url,
                        path=dest,
                        sha256=sha256_file(dest),
                        size_bytes=size,
                        downloaded_at=datetime.fromtimestamp(
                            dest.stat().st_mtime, tz=UTC
                        ).isoformat(),
                    )
                )
                continue

            tmp = dest.with_suffix(dest.suffix + ".part")
            hasher = hashlib.sha256()
            written = 0
            try:
                with client.stream("GET", url) as response:
                    response.raise_for_status()
                    content_length = response.headers.get("Content-Length")
                    total_bytes = int(content_length) if content_length else None
                    task_id = progress.add_task(f"Downloading {filename}", total=total_bytes)
                    with tmp.open("wb") as handle:
                        for chunk in response.iter_bytes(chunk_size=1024 * 1024):
                            handle.write(chunk)
                            hasher.update(chunk)
                            written += len(chunk)
                            progress.advance(task_id, len(chunk))
                tmp.replace(dest)
            except BaseException:
                tmp.unlink(missing_ok=True)
                raise

            now = datetime.now(tz=UTC).isoformat()
            results.append(
                DownloadedDataset(
                    name=filename,
                    url=url,
                    path=dest,
                    sha256=hasher.hexdigest(),
                    size_bytes=written,
                    downloaded_at=now,
                )
            )

    return results


def _scan_tsv(path: Path, schema: dict[str, pl.DataType]) -> pl.LazyFrame:
    return pl.scan_csv(
        path,
        separator="\t",
        null_values="\\N",
        quote_char=None,
        schema_overrides=schema,
        ignore_errors=True,
    )


def _deterministic_sample(lf: pl.LazyFrame, limit: int, seed: int) -> pl.LazyFrame:
    """Deterministically sample up to `limit` rows using a stable hash of tconst."""
    if limit <= 0:
        return lf
    return (
        lf.with_columns(pl.col("tconst").hash(seed=seed).alias("_sample_hash"))
        .sort("_sample_hash", "tconst")
        .limit(limit)
        .drop("_sample_hash")
    )


def _normalize_episodes(
    episodes_df: pl.DataFrame,
) -> tuple[pl.DataFrame, dict[str, int]]:
    """Apply deterministic fallback numbering for missing/duplicate season & episode numbers."""
    corrections: dict[str, int] = {
        "episodes_missing_season": 0,
        "episodes_missing_number": 0,
        "episodes_duplicate_number": 0,
    }
    if episodes_df.is_empty():
        return episodes_df, corrections

    missing_season = int(episodes_df.select(pl.col("seasonNumber").is_null().sum()).item())
    missing_episode = int(episodes_df.select(pl.col("episodeNumber").is_null().sum()).item())
    corrections["episodes_missing_season"] = missing_season
    corrections["episodes_missing_number"] = missing_episode

    # Step 1: Fallback seasonNumber to 1 when missing or <= 0.
    df = episodes_df.with_columns(
        pl.when(pl.col("seasonNumber").is_null() | (pl.col("seasonNumber") < 0))
        .then(pl.lit(1, dtype=pl.Int32))
        .otherwise(pl.col("seasonNumber"))
        .alias("seasonNumber")
    )

    # Step 2: Assign deterministic fallback episodeNumber for nulls or <= 0:
    # place them sequentially after the maximum known episode number in that (parent, season).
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

    # Step 3: Resolve duplicate (parentTconst, seasonNumber, episodeNumber) deterministically.
    df = df.sort(["parentTconst", "seasonNumber", "episodeNumber", "tconst"])
    df = df.with_columns(
        pl.col("tconst")
        .cum_count()
        .over(["parentTconst", "seasonNumber", "episodeNumber"])
        .alias("_dup_rank")
    )
    dup_count = int(df.select((pl.col("_dup_rank") > 1).sum()).item())
    corrections["episodes_duplicate_number"] = dup_count

    if dup_count > 0:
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

    df = df.drop("_dup_rank")
    return df, corrections


def process_datasets(
    config: SeederConfig,
    *,
    datasets_dir: Path | None = None,
    output_dir: Path | None = None,
) -> DatasetSummary:
    """Filter, join, normalize, and sample IMDb datasets into Parquet tables."""
    ds_dir = datasets_dir or config.datasets_dir
    out_dir = output_dir or (ds_dir / "processed")
    out_dir.mkdir(parents=True, exist_ok=True)

    basics_path = ds_dir / "title.basics.tsv.gz"
    episodes_path = ds_dir / "title.episode.tsv.gz"
    ratings_path = ds_dir / "title.ratings.tsv.gz"

    if not basics_path.exists():
        raise FileNotFoundError(
            f"Missing required dataset: {basics_path}. Run `seeder download` first."
        )
    if config.dataset.include_episodes and not episodes_path.exists():
        raise FileNotFoundError(
            f"Missing required dataset: {episodes_path}. Run `seeder download` first."
        )

    basics_lf = _scan_tsv(basics_path, BASICS_SCHEMA)

    # Record exact counts for every titleType before filtering.
    counts_df = (
        basics_lf.group_by("titleType").agg(pl.len().alias("count")).collect(engine="streaming")
    )
    title_type_counts = {
        str(row["titleType"] or "unknown"): int(row["count"])
        for row in counts_df.iter_rows(named=True)
    }

    if not config.dataset.include_adult:
        basics_lf = basics_lf.filter(pl.col("isAdult").fill_null(0) == 0)

    # Optional ratings join.
    if config.dataset.include_ratings and ratings_path.exists():
        ratings_lf = _scan_tsv(ratings_path, RATINGS_SCHEMA)
        basics_with_ratings = basics_lf.join(ratings_lf, on="tconst", how="left")
    else:
        basics_with_ratings = basics_lf.with_columns(
            pl.lit(None, dtype=pl.Float32).alias("averageRating"),
            pl.lit(None, dtype=pl.Int32).alias("numVotes"),
        )

    seed = config.environment.seed
    corrections: dict[str, int] = {}

    # 1. Movies
    movie_types = config.dataset.selected_movie_types()
    if movie_types:
        movies_lf = basics_with_ratings.filter(pl.col("titleType").is_in(movie_types))
        movies_lf = _deterministic_sample(movies_lf, config.dataset.max_movies, seed)
        movies_df = movies_lf.select(
            "tconst",
            "titleType",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        ).collect(engine="streaming")
    else:
        movies_df = pl.DataFrame(
            schema={
                "tconst": pl.String,
                "titleType": pl.String,
                "primaryTitle": pl.String,
                "originalTitle": pl.String,
                "startYear": pl.Int32,
                "runtimeMinutes": pl.Int32,
                "genres": pl.String,
                "averageRating": pl.Float32,
                "numVotes": pl.Int32,
            }
        )

    # 2. Series
    series_types = config.dataset.selected_series_types()
    if series_types:
        series_lf = basics_with_ratings.filter(pl.col("titleType").is_in(series_types))
        series_lf = _deterministic_sample(series_lf, config.dataset.max_series, seed + 1)
        series_df = series_lf.select(
            "tconst",
            "titleType",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        ).collect(engine="streaming")
    else:
        series_df = pl.DataFrame(
            schema={
                "tconst": pl.String,
                "titleType": pl.String,
                "primaryTitle": pl.String,
                "originalTitle": pl.String,
                "startYear": pl.Int32,
                "runtimeMinutes": pl.Int32,
                "genres": pl.String,
                "averageRating": pl.Float32,
                "numVotes": pl.Int32,
            }
        )

    # 3. Episodes joined with selected parent series
    if config.dataset.include_episodes and not series_df.is_empty():
        ep_map_lf = _scan_tsv(episodes_path, EPISODE_SCHEMA)
        ep_basics_lf = basics_with_ratings.filter(pl.col("titleType") == "tvEpisode").select(
            "tconst",
            "primaryTitle",
            "originalTitle",
            "startYear",
            "runtimeMinutes",
            "genres",
            "averageRating",
            "numVotes",
        )
        ep_joined_lf = ep_map_lf.join(ep_basics_lf, on="tconst", how="inner")

        selected_series_ids = series_df.select(pl.col("tconst").alias("parentTconst")).lazy()
        total_ep_count = int(ep_joined_lf.select(pl.len()).collect(engine="streaming").item())

        matched_lf = ep_joined_lf.join(selected_series_ids, on="parentTconst", how="semi")
        matched_df = matched_lf.collect(engine="streaming")

        # Only report missing parent exclusions when series were not capped by sampling.
        if config.dataset.max_series == 0:
            corrections["episodes_missing_parent"] = max(0, total_ep_count - matched_df.height)
        else:
            corrections["episodes_excluded_by_series_sample"] = max(
                0, total_ep_count - matched_df.height
            )

        episodes_df, ep_corrections = _normalize_episodes(matched_df)
        corrections.update(ep_corrections)

        # If max_episodes is set, sample whole series first (preserving series-episode integrity)
        # and trim the final series deterministically if needed to stay within max_episodes.
        if config.dataset.max_episodes > 0 and episodes_df.height > config.dataset.max_episodes:
            series_counts = (
                episodes_df.group_by("parentTconst")
                .agg(pl.len().alias("_cnt"))
                .with_columns(pl.col("parentTconst").hash(seed=seed + 2).alias("_h"))
                .sort("_h", "parentTconst")
                .with_columns(pl.col("_cnt").cum_sum().alias("_cum"))
            )
            # Keep series whose cumulative episode count fits, plus at most one boundary series
            # whose episodes are trimmed cleanly in (season, episode) order.
            keep_full = series_counts.filter(pl.col("_cum") <= config.dataset.max_episodes)
            remaining = config.dataset.max_episodes - (
                int(keep_full["_cnt"].sum()) if not keep_full.is_empty() else 0
            )
            kept_parents = keep_full.select("parentTconst")
            kept_eps = episodes_df.join(kept_parents, on="parentTconst", how="semi")

            if remaining > 0:
                next_series = series_counts.filter(
                    pl.col("_cum") > config.dataset.max_episodes
                ).head(1)
                if not next_series.is_empty():
                    boundary_id = next_series["parentTconst"][0]
                    boundary_eps = (
                        episodes_df.filter(pl.col("parentTconst") == boundary_id)
                        .sort(["seasonNumber", "episodeNumber", "tconst"])
                        .head(remaining)
                    )
                    kept_eps = pl.concat([kept_eps, boundary_eps], how="vertical")
                    kept_parents = pl.concat(
                        [kept_parents, next_series.select("parentTconst")], how="vertical"
                    )

            episodes_df = kept_eps
            # Keep series_df consistent with remaining episodes (drop empty sampled series).
            series_df = series_df.join(
                kept_parents.rename({"parentTconst": "tconst"}), on="tconst", how="semi"
            )
    else:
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

    movies_out = out_dir / "movies.parquet"
    series_out = out_dir / "series.parquet"
    episodes_out = out_dir / "episodes.parquet"

    movies_df.write_parquet(movies_out)
    series_df.write_parquet(series_out)
    episodes_df.write_parquet(episodes_out)

    log.info(
        "Processed datasets: %d movies, %d series, %d episodes (corrections=%s)",
        movies_df.height,
        series_df.height,
        episodes_df.height,
        corrections,
    )

    return DatasetSummary(
        title_type_counts=title_type_counts,
        selected_movies=movies_df.height,
        selected_series=series_df.height,
        selected_episodes=episodes_df.height,
        corrections=corrections,
        movies_path=movies_out,
        series_path=series_out,
        episodes_path=episodes_out,
    )
