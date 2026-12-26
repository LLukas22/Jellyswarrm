"""SQLite seed manifest storing datasets, assignments, provisioning, validation & benchmarks."""

from __future__ import annotations

import json
import sqlite3
from collections.abc import Iterable, Iterator
from contextlib import contextmanager
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from seeder.config import SeederConfig
from seeder.datasets import DownloadedDataset

SCHEMA_SQL = """
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA cache_size = -65536;
PRAGMA temp_store = MEMORY;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS datasets (
    name TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    downloaded_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS environments (
    name TEXT PRIMARY KEY,
    profile TEXT,
    seed INTEGER NOT NULL,
    instances INTEGER NOT NULL,
    overlap REAL NOT NULL,
    partial_series_overlap INTEGER NOT NULL,
    jellyfin_image TEXT NOT NULL,
    jellyfin_digest TEXT,
    media_mode TEXT NOT NULL,
    stats_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS dataset_corrections (
    key TEXT PRIMARY KEY,
    count INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS servers (
    server_id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    host_url TEXT NOT NULL,
    internal_url TEXT NOT NULL,
    port INTEGER NOT NULL,
    api_key TEXT,
    jellyfin_server_id TEXT,
    expected_movies INTEGER NOT NULL DEFAULT 0,
    expected_series INTEGER NOT NULL DEFAULT 0,
    expected_episodes INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS media (
    imdb_id TEXT PRIMARY KEY,
    media_type TEXT NOT NULL,
    title TEXT,
    year INTEGER,
    parent_imdb_id TEXT,
    season_number INTEGER,
    episode_number INTEGER
);

CREATE TABLE IF NOT EXISTS media_assignments (
    imdb_id TEXT NOT NULL,
    server_id INTEGER NOT NULL,
    media_path TEXT,
    jellyfin_item_id TEXT,
    PRIMARY KEY (imdb_id, server_id),
    FOREIGN KEY (server_id) REFERENCES servers(server_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_assignments_server ON media_assignments(server_id);
CREATE INDEX IF NOT EXISTS idx_media_type ON media(media_type);

CREATE TABLE IF NOT EXISTS provisioning_state (
    server_id INTEGER PRIMARY KEY,
    step TEXT NOT NULL,
    status TEXT NOT NULL,
    scan_duration_secs REAL,
    error TEXT,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (server_id) REFERENCES servers(server_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS validation_results (
    server_id INTEGER PRIMARY KEY,
    status TEXT NOT NULL,
    actual_movies INTEGER NOT NULL,
    actual_series INTEGER NOT NULL,
    actual_episodes INTEGER NOT NULL,
    missing_count INTEGER NOT NULL,
    unexpected_count INTEGER NOT NULL,
    duplicate_count INTEGER NOT NULL,
    playback_ok INTEGER NOT NULL,
    details_json TEXT,
    validated_at TEXT NOT NULL,
    FOREIGN KEY (server_id) REFERENCES servers(server_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS benchmark_results (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    target TEXT NOT NULL,
    metric TEXT NOT NULL,
    value REAL NOT NULL,
    unit TEXT NOT NULL,
    details_json TEXT,
    recorded_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS step_cache (
    step_key TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
"""


def _now() -> str:
    return datetime.now(tz=UTC).isoformat()


class Manifest:
    """Thin SQLite wrapper for the seed manifest."""

    def __init__(self, path: Path) -> None:
        self.path = path
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.conn = sqlite3.connect(str(path), timeout=60.0)
        self.conn.row_factory = sqlite3.Row
        self.conn.executescript(SCHEMA_SQL)

    def close(self) -> None:
        self.conn.close()

    def __enter__(self) -> Manifest:
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()

    @contextmanager
    def bulk_load(self) -> Iterator[None]:
        """Temporarily disable secondary indexes and sync fsyncs for fast bulk inserts."""
        self.conn.execute("PRAGMA synchronous = OFF")
        self.conn.execute("PRAGMA foreign_keys = OFF")
        self.conn.execute("DROP INDEX IF EXISTS idx_assignments_server")
        self.conn.execute("DROP INDEX IF EXISTS idx_media_type")
        try:
            yield
        finally:
            self.conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_assignments_server ON media_assignments(server_id)"
            )
            self.conn.execute("CREATE INDEX IF NOT EXISTS idx_media_type ON media(media_type)")
            self.conn.execute("PRAGMA foreign_keys = ON")
            self.conn.execute("PRAGMA synchronous = NORMAL")

    def insert_assignments_batch(self, rows: Iterable[tuple[str, int]]) -> None:
        with self.conn:
            self.conn.executemany(
                "INSERT OR IGNORE INTO media_assignments (imdb_id, server_id) VALUES (?, ?)",
                rows,
            )

    def record_datasets(self, datasets: Iterable[DownloadedDataset]) -> None:
        rows = [(d.name, d.url, d.sha256, d.size_bytes, d.downloaded_at) for d in datasets]
        with self.conn:
            self.conn.executemany(
                """
                INSERT INTO datasets (name, url, sha256, size_bytes, downloaded_at)
                VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(name) DO UPDATE SET
                    url=excluded.url,
                    sha256=excluded.sha256,
                    size_bytes=excluded.size_bytes,
                    downloaded_at=excluded.downloaded_at
                """,
                rows,
            )

    def upsert_environment(
        self,
        config: SeederConfig,
        *,
        jellyfin_digest: str | None = None,
        stats: dict[str, Any] | None = None,
    ) -> None:
        now = _now()
        with self.conn:
            self.conn.execute(
                """
                INSERT INTO environments (
                    name, profile, seed, instances, overlap, partial_series_overlap,
                    jellyfin_image, jellyfin_digest, media_mode, stats_json,
                    created_at, updated_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(name) DO UPDATE SET
                    profile=excluded.profile,
                    seed=excluded.seed,
                    instances=excluded.instances,
                    overlap=excluded.overlap,
                    partial_series_overlap=excluded.partial_series_overlap,
                    jellyfin_image=excluded.jellyfin_image,
                    jellyfin_digest=COALESCE(
                        excluded.jellyfin_digest, environments.jellyfin_digest
                    ),
                    media_mode=excluded.media_mode,
                    stats_json=COALESCE(excluded.stats_json, environments.stats_json),
                    updated_at=excluded.updated_at
                """,
                (
                    config.environment.name,
                    config.profile,
                    config.environment.seed,
                    config.distribution.instances,
                    config.distribution.overlap,
                    int(config.distribution.partial_series_overlap),
                    config.jellyfin.image,
                    jellyfin_digest,
                    config.media.mode,
                    json.dumps(stats) if stats is not None else None,
                    now,
                    now,
                ),
            )

    def record_corrections(self, corrections: dict[str, int]) -> None:
        with self.conn:
            self.conn.executemany(
                """
                INSERT INTO dataset_corrections (key, count)
                VALUES (?, ?)
                ON CONFLICT(key) DO UPDATE SET count=excluded.count
                """,
                list(corrections.items()),
            )

    def upsert_servers(
        self,
        config: SeederConfig,
        *,
        per_server_movies: dict[int, int] | None = None,
        per_server_series: dict[int, int] | None = None,
        per_server_episodes: dict[int, int] | None = None,
    ) -> None:
        rows = []
        for sid in range(1, config.distribution.instances + 1):
            rows.append(
                (
                    sid,
                    config.server_name(sid),
                    config.server_host_url(sid),
                    config.server_internal_url(sid),
                    config.server_port(sid),
                    (per_server_movies or {}).get(sid, 0),
                    (per_server_series or {}).get(sid, 0),
                    (per_server_episodes or {}).get(sid, 0),
                )
            )
        with self.conn:
            self.conn.executemany(
                """
                INSERT INTO servers (
                    server_id, name, host_url, internal_url, port,
                    expected_movies, expected_series, expected_episodes
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(server_id) DO UPDATE SET
                    name=excluded.name,
                    host_url=excluded.host_url,
                    internal_url=excluded.internal_url,
                    port=excluded.port,
                    expected_movies=excluded.expected_movies,
                    expected_series=excluded.expected_series,
                    expected_episodes=excluded.expected_episodes
                """,
                rows,
            )

    def insert_media_batch(
        self,
        rows: Iterable[tuple[str, str, str | None, int | None, str | None, int | None, int | None]],
    ) -> None:
        with self.conn:
            self.conn.executemany(
                """
                INSERT OR REPLACE INTO media (
                    imdb_id, media_type, title, year,
                    parent_imdb_id, season_number, episode_number
                )
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                rows,
            )

    def upsert_assignment_paths(self, rows: Iterable[tuple[str, int, str]]) -> None:
        with self.conn:
            self.conn.executemany(
                """
                INSERT INTO media_assignments (imdb_id, server_id, media_path)
                VALUES (?, ?, ?)
                ON CONFLICT(imdb_id, server_id) DO UPDATE SET
                    media_path=excluded.media_path
                """,
                rows,
            )

    def update_assignment_jellyfin_ids(self, rows: Iterable[tuple[str, str, int]]) -> None:
        """Update jellyfin_item_id for (jellyfin_item_id, imdb_id, server_id) tuples."""
        with self.conn:
            self.conn.executemany(
                """
                UPDATE media_assignments
                SET jellyfin_item_id = ?
                WHERE imdb_id = ? AND server_id = ?
                """,
                rows,
            )

    def set_server_credentials(
        self,
        server_id: int,
        *,
        api_key: str | None = None,
        jellyfin_server_id: str | None = None,
    ) -> None:
        with self.conn:
            self.conn.execute(
                """
                UPDATE servers
                SET api_key = COALESCE(?, api_key),
                    jellyfin_server_id = COALESCE(?, jellyfin_server_id)
                WHERE server_id = ?
                """,
                (api_key, jellyfin_server_id, server_id),
            )

    def set_provisioning_state(
        self,
        server_id: int,
        *,
        step: str,
        status: str,
        scan_duration_secs: float | None = None,
        error: str | None = None,
    ) -> None:
        with self.conn:
            self.conn.execute(
                """
                INSERT INTO provisioning_state (
                    server_id, step, status, scan_duration_secs, error, updated_at
                )
                VALUES (?, ?, ?, ?, ?, ?)
                ON CONFLICT(server_id) DO UPDATE SET
                    step=excluded.step,
                    status=excluded.status,
                    scan_duration_secs=COALESCE(
                        excluded.scan_duration_secs,
                        provisioning_state.scan_duration_secs
                    ),
                    error=excluded.error,
                    updated_at=excluded.updated_at
                """,
                (server_id, step, status, scan_duration_secs, error, _now()),
            )

    def record_validation(
        self,
        server_id: int,
        *,
        status: str,
        actual_movies: int,
        actual_series: int,
        actual_episodes: int,
        missing_count: int,
        unexpected_count: int,
        duplicate_count: int,
        playback_ok: bool,
        details: dict[str, Any],
    ) -> None:
        with self.conn:
            self.conn.execute(
                """
                INSERT INTO validation_results (
                    server_id, status, actual_movies, actual_series, actual_episodes,
                    missing_count, unexpected_count, duplicate_count, playback_ok,
                    details_json, validated_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(server_id) DO UPDATE SET
                    status=excluded.status,
                    actual_movies=excluded.actual_movies,
                    actual_series=excluded.actual_series,
                    actual_episodes=excluded.actual_episodes,
                    missing_count=excluded.missing_count,
                    unexpected_count=excluded.unexpected_count,
                    duplicate_count=excluded.duplicate_count,
                    playback_ok=excluded.playback_ok,
                    details_json=excluded.details_json,
                    validated_at=excluded.validated_at
                """,
                (
                    server_id,
                    status,
                    actual_movies,
                    actual_series,
                    actual_episodes,
                    missing_count,
                    unexpected_count,
                    duplicate_count,
                    int(playback_ok),
                    json.dumps(details),
                    _now(),
                ),
            )

    def record_benchmark(
        self,
        *,
        target: str,
        metric: str,
        value: float,
        unit: str,
        details: dict[str, Any] | None = None,
    ) -> None:
        with self.conn:
            self.conn.execute(
                """
                INSERT INTO benchmark_results (
                    target, metric, value, unit, details_json, recorded_at
                )
                VALUES (?, ?, ?, ?, ?, ?)
                """,
                (
                    target,
                    metric,
                    value,
                    unit,
                    json.dumps(details) if details else None,
                    _now(),
                ),
            )

    def get_servers(self) -> list[dict[str, Any]]:
        rows = self.conn.execute("SELECT * FROM servers ORDER BY server_id").fetchall()
        return [dict(r) for r in rows]

    def get_provisioning_states(self) -> dict[int, dict[str, Any]]:
        rows = self.conn.execute("SELECT * FROM provisioning_state").fetchall()
        return {int(r["server_id"]): dict(r) for r in rows}

    def get_validation_results(self) -> dict[int, dict[str, Any]]:
        rows = self.conn.execute("SELECT * FROM validation_results").fetchall()
        return {int(r["server_id"]): dict(r) for r in rows}

    def get_environment(self) -> dict[str, Any] | None:
        row = self.conn.execute("SELECT * FROM environments LIMIT 1").fetchone()
        return dict(row) if row else None

    def get_expected_imdb_ids(self, server_id: int, media_type: str) -> set[str]:
        rows = self.conn.execute(
            """
            SELECT a.imdb_id
            FROM media_assignments a
            JOIN media m ON m.imdb_id = a.imdb_id
            WHERE a.server_id = ? AND m.media_type = ?
            """,
            (server_id, media_type),
        ).fetchall()
        return {str(r[0]) for r in rows}

    def get_step_fingerprint(self, step_key: str) -> str | None:
        row = self.conn.execute(
            "SELECT fingerprint FROM step_cache WHERE step_key = ?",
            (step_key,),
        ).fetchone()
        return str(row[0]) if row else None

    def set_step_fingerprint(self, step_key: str, fingerprint: str) -> None:
        with self.conn:
            self.conn.execute(
                """
                INSERT INTO step_cache (step_key, fingerprint, updated_at)
                VALUES (?, ?, ?)
                ON CONFLICT(step_key) DO UPDATE SET
                    fingerprint=excluded.fingerprint,
                    updated_at=excluded.updated_at
                """,
                (step_key, fingerprint, _now()),
            )

    def get_completed_media_servers(self, fingerprint: str) -> set[int]:
        rows = self.conn.execute(
            """
            SELECT step_key FROM step_cache
            WHERE step_key LIKE 'media_server:%' AND fingerprint = ?
            """,
            (fingerprint,),
        ).fetchall()
        done: set[int] = set()
        for (key,) in rows:
            try:
                done.add(int(str(key).split(":", 1)[1]))
            except ValueError:
                pass
        return done
