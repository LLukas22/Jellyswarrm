"""Configuration loading and validation for the IMDb top-titles seeder."""

from __future__ import annotations

import tomllib
from dataclasses import dataclass, field, replace
from pathlib import Path


@dataclass(frozen=True)
class EnvironmentConfig:
    name: str = "jellyswarrm-imdb"
    data_dir: Path = Path("./data")
    seed: int = 42


@dataclass(frozen=True)
class DatasetConfig:
    max_movies: int = 1000
    max_series: int = 1000
    max_episodes: int = 0
    include_adult: bool = False


@dataclass(frozen=True)
class DistributionConfig:
    instances: int = 3
    overlap: float = 0.20
    partial_series_overlap: bool = False
    partial_overlap_fraction: float = 0.50


@dataclass(frozen=True)
class JellyfinConfig:
    image: str = "jellyfin/jellyfin:12.4"
    base_port: int = 18096
    username: str = "benchmark"
    password: str = "benchmark-local-only"
    bind_address: str = "127.0.0.1"
    network_name: str = "jellyswarrm-imdb-net"
    fetch_remote_metadata: bool = False
    dotnet_gc_heap_hard_limit_percent: str = "75"
    sqlite_cache_size: str = "-65536"


@dataclass(frozen=True)
class ResourcesConfig:
    memory_limit_gb: float = 2.0
    cpu_limit: float = 2.0
    scan_concurrency: int = 3
    stop_after_scan: bool = False


@dataclass(frozen=True)
class SeederConfig:
    environment: EnvironmentConfig = field(default_factory=EnvironmentConfig)
    dataset: DatasetConfig = field(default_factory=DatasetConfig)
    distribution: DistributionConfig = field(default_factory=DistributionConfig)
    jellyfin: JellyfinConfig = field(default_factory=JellyfinConfig)
    resources: ResourcesConfig = field(default_factory=ResourcesConfig)

    @property
    def data_dir(self) -> Path:
        return self.environment.data_dir

    @property
    def datasets_dir(self) -> Path:
        return self.data_dir / "datasets"

    @property
    def state_path(self) -> Path:
        return self.data_dir / "state.json"

    @property
    def compose_path(self) -> Path:
        return self.data_dir / "compose.yaml"

    @property
    def export_dir(self) -> Path:
        return self.data_dir / "export"

    def server_name(self, index: int) -> str:
        return f"jellyfin-{index:03d}"

    def server_dir(self, index: int) -> Path:
        return self.data_dir / f"server-{index:03d}"

    def server_port(self, index: int) -> int:
        return self.jellyfin.base_port + (index - 1)

    def server_host_url(self, index: int) -> str:
        host = (
            "127.0.0.1"
            if self.jellyfin.bind_address in ("0.0.0.0", "::", "")
            else self.jellyfin.bind_address
        )
        return f"http://{host}:{self.server_port(index)}"

    def server_internal_url(self, index: int) -> str:
        return f"http://{self.server_name(index)}:8096"

    def validate(self) -> None:
        if self.distribution.instances < 1 or self.distribution.instances > 50:
            raise ValueError("distribution.instances must be in 1..50")
        if self.distribution.overlap < 0.0:
            raise ValueError("distribution.overlap must be >= 0.0")
        if self.distribution.instances == 1 and self.distribution.overlap > 0.0:
            raise ValueError("distribution.overlap must be 0.0 when instances == 1")
        if self.distribution.overlap > float(self.distribution.instances - 1):
            raise ValueError("distribution.overlap cannot exceed instances - 1")
        if not (0.0 < self.distribution.partial_overlap_fraction <= 1.0):
            raise ValueError("distribution.partial_overlap_fraction must be in (0.0, 1.0]")
        if self.resources.memory_limit_gb <= 0:
            raise ValueError("resources.memory_limit_gb must be > 0")
        if self.resources.scan_concurrency < 1:
            raise ValueError("resources.scan_concurrency must be >= 1")
        if self.jellyfin.base_port < 1024 or (
            self.jellyfin.base_port + self.distribution.instances - 1 > 65535
        ):
            raise ValueError("Port range must lie within 1024..65535")


def load_config(
    config_path: Path | None = None,
    *,
    data_dir: Path | None = None,
    instances: int | None = None,
    overlap: float | None = None,
    seed: int | None = None,
    max_movies: int | None = None,
    max_series: int | None = None,
    max_episodes: int | None = None,
    partial_series_overlap: bool | None = None,
    fetch_remote_metadata: bool | None = None,
) -> SeederConfig:
    """Load config.toml and apply optional CLI overrides."""
    raw: dict = {}
    base_dir = Path.cwd()
    if config_path is not None:
        resolved = config_path.expanduser().resolve()
        if not resolved.exists():
            raise FileNotFoundError(f"Configuration file not found: {resolved}")
        with resolved.open("rb") as handle:
            raw = tomllib.load(handle)
        base_dir = resolved.parent

    env_raw = raw.get("environment", {})
    raw_data_dir = Path(env_raw.get("data_dir", "./data"))
    if not raw_data_dir.is_absolute():
        raw_data_dir = (base_dir / raw_data_dir).resolve()

    ds_raw = raw.get("dataset", {})
    dist_raw = raw.get("distribution", {})
    jf_raw = raw.get("jellyfin", {})
    res_raw = raw.get("resources", {})

    cfg = SeederConfig(
        environment=EnvironmentConfig(
            name=str(env_raw.get("name", "jellyswarrm-imdb")),
            data_dir=raw_data_dir,
            seed=int(env_raw.get("seed", 42)),
        ),
        dataset=DatasetConfig(
            max_movies=int(ds_raw.get("max_movies", 1000)),
            max_series=int(ds_raw.get("max_series", 1000)),
            max_episodes=int(ds_raw.get("max_episodes", 0)),
            include_adult=bool(ds_raw.get("include_adult", False)),
        ),
        distribution=DistributionConfig(
            instances=int(dist_raw.get("instances", 3)),
            overlap=float(dist_raw.get("overlap", 0.20)),
            partial_series_overlap=bool(dist_raw.get("partial_series_overlap", False)),
            partial_overlap_fraction=float(dist_raw.get("partial_overlap_fraction", 0.50)),
        ),
        jellyfin=JellyfinConfig(
            image=str(jf_raw.get("image", "jellyfin/jellyfin:12.4")),
            base_port=int(jf_raw.get("base_port", 18096)),
            username=str(jf_raw.get("username", "benchmark")),
            password=str(jf_raw.get("password", "benchmark-local-only")),
            bind_address=str(jf_raw.get("bind_address", "127.0.0.1")),
            network_name=str(jf_raw.get("network_name", "jellyswarrm-imdb-net")),
            fetch_remote_metadata=bool(jf_raw.get("fetch_remote_metadata", False)),
            dotnet_gc_heap_hard_limit_percent=str(
                jf_raw.get("dotnet_gc_heap_hard_limit_percent", "75")
            ),
            sqlite_cache_size=str(jf_raw.get("sqlite_cache_size", "-65536")),
        ),
        resources=ResourcesConfig(
            memory_limit_gb=float(res_raw.get("memory_limit_gb", 2.0)),
            cpu_limit=float(res_raw.get("cpu_limit", 2.0)),
            scan_concurrency=int(res_raw.get("scan_concurrency", 3)),
            stop_after_scan=bool(res_raw.get("stop_after_scan", False)),
        ),
    )

    if data_dir is not None:
        cfg = replace(
            cfg,
            environment=replace(cfg.environment, data_dir=data_dir.expanduser().resolve()),
        )
    if instances is not None:
        cfg = replace(cfg, distribution=replace(cfg.distribution, instances=instances))
    if overlap is not None:
        cfg = replace(cfg, distribution=replace(cfg.distribution, overlap=overlap))
    if seed is not None:
        cfg = replace(cfg, environment=replace(cfg.environment, seed=seed))
    if max_movies is not None:
        cfg = replace(cfg, dataset=replace(cfg.dataset, max_movies=max_movies))
    if max_series is not None:
        cfg = replace(cfg, dataset=replace(cfg.dataset, max_series=max_series))
    if max_episodes is not None:
        cfg = replace(cfg, dataset=replace(cfg.dataset, max_episodes=max_episodes))
    if partial_series_overlap is not None:
        cfg = replace(
            cfg,
            distribution=replace(cfg.distribution, partial_series_overlap=partial_series_overlap),
        )
    if fetch_remote_metadata is not None:
        cfg = replace(
            cfg,
            jellyfin=replace(cfg.jellyfin, fetch_remote_metadata=fetch_remote_metadata),
        )

    cfg.validate()
    return cfg
