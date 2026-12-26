"""Configuration loading, validation, and benchmark profile definitions."""

from __future__ import annotations

import tomllib
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Literal

MediaMode = Literal["hardlink", "disc"]


@dataclass(frozen=True)
class ProfileSpec:
    """Predefined scale profile."""

    name: str
    instances: int
    target_total_copies: int | None
    max_movies: int
    max_series: int
    max_episodes: int
    bucket_directories: bool = False
    stop_after_scan: bool = False


# Profiles balance movies (~25% of target items) and TV episodes (~75% of target items)
# while preserving complete series-episode relationships.
PROFILES: dict[str, ProfileSpec] = {
    "smoke": ProfileSpec(
        name="smoke",
        instances=3,
        target_total_copies=3_000,
        max_movies=600,
        max_series=120,
        max_episodes=1_900,
        bucket_directories=False,
    ),
    "small": ProfileSpec(
        name="small",
        instances=3,
        target_total_copies=30_000,
        max_movies=6_000,
        max_series=1_200,
        max_episodes=19_000,
        bucket_directories=False,
    ),
    "medium": ProfileSpec(
        name="medium",
        instances=5,
        target_total_copies=250_000,
        max_movies=50_000,
        max_series=10_000,
        max_episodes=160_000,
        bucket_directories=True,
    ),
    "large": ProfileSpec(
        name="large",
        instances=10,
        target_total_copies=1_000_000,
        max_movies=200_000,
        max_series=40_000,
        max_episodes=640_000,
        bucket_directories=True,
    ),
    "extreme": ProfileSpec(
        name="extreme",
        instances=20,
        target_total_copies=5_000_000,
        max_movies=1_000_000,
        max_series=200_000,
        max_episodes=3_200_000,
        bucket_directories=True,
        stop_after_scan=True,
    ),
    "full": ProfileSpec(
        name="full",
        instances=50,
        target_total_copies=None,
        max_movies=0,
        max_series=0,
        max_episodes=0,
        bucket_directories=True,
        stop_after_scan=True,
    ),
}


@dataclass(frozen=True)
class EnvironmentConfig:
    name: str = "jellyswarrm-stress"
    data_dir: Path = Path("./data")
    seed: int = 42


@dataclass(frozen=True)
class DatasetConfig:
    include_movies: bool = True
    include_tv_movies: bool = True
    include_tv_series: bool = True
    include_tv_miniseries: bool = True
    include_episodes: bool = True
    include_shorts: bool = False
    include_adult: bool = True
    include_ratings: bool = True
    include_akas: bool = False
    max_movies: int = 0
    max_series: int = 0
    max_episodes: int = 0

    def selected_movie_types(self) -> list[str]:
        types: list[str] = []
        if self.include_movies:
            types.append("movie")
        if self.include_tv_movies:
            types.append("tvMovie")
        if self.include_shorts:
            types.append("short")
        return types

    def selected_series_types(self) -> list[str]:
        types: list[str] = []
        if self.include_tv_series:
            types.append("tvSeries")
        if self.include_tv_miniseries:
            types.append("tvMiniSeries")
        return types


@dataclass(frozen=True)
class DistributionConfig:
    instances: int = 50
    overlap: float = 0.20
    partition_by_series: bool = True
    partial_series_overlap: bool = False
    partial_overlap_fraction: float = 0.50


@dataclass(frozen=True)
class JellyfinConfig:
    image: str = "jellyfin/jellyfin:latest"
    base_port: int = 18096
    username: str = "benchmark"
    password: str = "benchmark-local-only"
    bind_address: str = "127.0.0.1"
    network_name: str = "jellyswarrm-seeder-net"
    fetch_remote_metadata: bool = False
    dotnet_gc_heap_hard_limit_percent: str = ""
    sqlite_cache_size: str = ""


@dataclass(frozen=True)
class ResourcesConfig:
    memory_limit_gb: float = 4.0
    cpu_limit: float = 0.0
    scan_concurrency: int = 3
    provision_concurrency: int = 5
    api_concurrency: int = 10
    api_page_size: int = 1000
    media_batch_size: int = 5000
    stop_after_scan: bool = False


@dataclass(frozen=True)
class MediaConfig:
    mode: MediaMode = "disc"
    duration_seconds: int = 10
    width: int = 320
    height: int = 240
    max_links_per_inode: int = 30_000
    bucket_directories: bool = False


@dataclass(frozen=True)
class BenchmarkConfig:
    enabled: bool = True
    latency_samples: int = 50
    concurrency: int = 10


@dataclass(frozen=True)
class SeederConfig:
    environment: EnvironmentConfig = field(default_factory=EnvironmentConfig)
    dataset: DatasetConfig = field(default_factory=DatasetConfig)
    distribution: DistributionConfig = field(default_factory=DistributionConfig)
    jellyfin: JellyfinConfig = field(default_factory=JellyfinConfig)
    resources: ResourcesConfig = field(default_factory=ResourcesConfig)
    media: MediaConfig = field(default_factory=MediaConfig)
    benchmark: BenchmarkConfig = field(default_factory=BenchmarkConfig)
    profile: str | None = None

    @property
    def data_dir(self) -> Path:
        return self.environment.data_dir

    @property
    def datasets_dir(self) -> Path:
        return self.data_dir / "datasets"

    @property
    def dummy_dir(self) -> Path:
        return self.data_dir / "dummy"

    @property
    def manifest_path(self) -> Path:
        return self.data_dir / "manifest.sqlite"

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
        if self.distribution.instances < 1:
            raise ValueError("distribution.instances must be >= 1")
        if self.distribution.instances > 200:
            raise ValueError("distribution.instances must be <= 200")
        if self.distribution.overlap < 0.0:
            raise ValueError("distribution.overlap must be >= 0.0")
        if self.distribution.instances == 1 and self.distribution.overlap > 0.0:
            raise ValueError("distribution.overlap must be 0.0 when instances == 1")
        max_overlap = float(self.distribution.instances - 1)
        if self.distribution.overlap > max_overlap:
            raise ValueError(
                f"distribution.overlap ({self.distribution.overlap}) cannot exceed "
                f"instances - 1 ({max_overlap})"
            )
        if not (0.0 < self.distribution.partial_overlap_fraction <= 1.0):
            raise ValueError("distribution.partial_overlap_fraction must be in (0.0, 1.0]")
        if self.media.mode not in ("hardlink", "disc"):
            raise ValueError(f"Unsupported media.mode: {self.media.mode!r}")
        if self.media.max_links_per_inode < 1:
            raise ValueError("media.max_links_per_inode must be >= 1")
        if self.resources.memory_limit_gb <= 0:
            raise ValueError("resources.memory_limit_gb must be > 0")
        if self.resources.scan_concurrency < 1:
            raise ValueError("resources.scan_concurrency must be >= 1")
        if self.resources.provision_concurrency < 1:
            raise ValueError("resources.provision_concurrency must be >= 1")
        if self.resources.api_concurrency < 1:
            raise ValueError("resources.api_concurrency must be >= 1")
        if self.resources.api_page_size < 1:
            raise ValueError("resources.api_page_size must be >= 1")
        if self.jellyfin.base_port < 1024 or (
            self.jellyfin.base_port + self.distribution.instances - 1 > 65535
        ):
            raise ValueError("Port range must lie within 1024..65535")


def apply_profile(config: SeederConfig, profile_name: str) -> SeederConfig:
    """Return a copy of config with the named benchmark profile applied."""
    key = profile_name.lower()
    if key not in PROFILES:
        valid = ", ".join(PROFILES)
        raise ValueError(f"Unknown profile {profile_name!r}. Choose from: {valid}")
    spec = PROFILES[key]
    return replace(
        config,
        profile=spec.name,
        dataset=replace(
            config.dataset,
            max_movies=spec.max_movies,
            max_series=spec.max_series,
            max_episodes=spec.max_episodes,
        ),
        distribution=replace(
            config.distribution,
            instances=spec.instances,
        ),
        resources=replace(
            config.resources,
            stop_after_scan=spec.stop_after_scan,
        ),
        media=replace(
            config.media,
            bucket_directories=spec.bucket_directories,
        ),
    )


def load_config(
    config_path: Path | None = None,
    *,
    profile: str | None = None,
    data_dir: Path | None = None,
    instances: int | None = None,
    overlap: float | None = None,
    seed: int | None = None,
    partial_series_overlap: bool | None = None,
    fetch_remote_metadata: bool | None = None,
) -> SeederConfig:
    """Load configuration from TOML and apply optional profile and CLI overrides."""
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

    env_cfg = EnvironmentConfig(
        name=str(env_raw.get("name", "jellyswarrm-stress")),
        data_dir=raw_data_dir,
        seed=int(env_raw.get("seed", 42)),
    )

    ds_raw = raw.get("dataset", {})
    ds_cfg = DatasetConfig(
        include_movies=bool(ds_raw.get("include_movies", True)),
        include_tv_movies=bool(ds_raw.get("include_tv_movies", True)),
        include_tv_series=bool(ds_raw.get("include_tv_series", True)),
        include_tv_miniseries=bool(ds_raw.get("include_tv_miniseries", True)),
        include_episodes=bool(ds_raw.get("include_episodes", True)),
        include_shorts=bool(ds_raw.get("include_shorts", False)),
        include_adult=bool(ds_raw.get("include_adult", True)),
        include_ratings=bool(ds_raw.get("include_ratings", True)),
        include_akas=bool(ds_raw.get("include_akas", False)),
        max_movies=int(ds_raw.get("max_movies", 0)),
        max_series=int(ds_raw.get("max_series", 0)),
        max_episodes=int(ds_raw.get("max_episodes", 0)),
    )

    dist_raw = raw.get("distribution", {})
    dist_cfg = DistributionConfig(
        instances=int(dist_raw.get("instances", 50)),
        overlap=float(dist_raw.get("overlap", 0.20)),
        partition_by_series=bool(dist_raw.get("partition_by_series", True)),
        partial_series_overlap=bool(dist_raw.get("partial_series_overlap", False)),
        partial_overlap_fraction=float(dist_raw.get("partial_overlap_fraction", 0.50)),
    )

    jf_raw = raw.get("jellyfin", {})
    jf_cfg = JellyfinConfig(
        image=str(jf_raw.get("image", "jellyfin/jellyfin:latest")),
        base_port=int(jf_raw.get("base_port", 18096)),
        username=str(jf_raw.get("username", "benchmark")),
        password=str(jf_raw.get("password", "benchmark-local-only")),
        bind_address=str(jf_raw.get("bind_address", "127.0.0.1")),
        network_name=str(jf_raw.get("network_name", "jellyswarrm-seeder-net")),
        fetch_remote_metadata=bool(jf_raw.get("fetch_remote_metadata", False)),
        dotnet_gc_heap_hard_limit_percent=str(jf_raw.get("dotnet_gc_heap_hard_limit_percent", "")),
        sqlite_cache_size=str(jf_raw.get("sqlite_cache_size", "")),
    )

    res_raw = raw.get("resources", {})
    res_cfg = ResourcesConfig(
        memory_limit_gb=float(res_raw.get("memory_limit_gb", 4.0)),
        cpu_limit=float(res_raw.get("cpu_limit", 0.0)),
        scan_concurrency=int(res_raw.get("scan_concurrency", 3)),
        provision_concurrency=int(res_raw.get("provision_concurrency", 5)),
        api_concurrency=int(res_raw.get("api_concurrency", 10)),
        api_page_size=int(res_raw.get("api_page_size", 1000)),
        media_batch_size=int(res_raw.get("media_batch_size", 5000)),
        stop_after_scan=bool(res_raw.get("stop_after_scan", False)),
    )

    media_raw = raw.get("media", {})
    media_cfg = MediaConfig(
        mode=media_raw.get("mode", "disc"),
        duration_seconds=int(media_raw.get("duration_seconds", 10)),
        width=int(media_raw.get("width", 320)),
        height=int(media_raw.get("height", 240)),
        max_links_per_inode=int(media_raw.get("max_links_per_inode", 30_000)),
        bucket_directories=bool(media_raw.get("bucket_directories", False)),
    )

    bench_raw = raw.get("benchmark", {})
    bench_cfg = BenchmarkConfig(
        enabled=bool(bench_raw.get("enabled", True)),
        latency_samples=int(bench_raw.get("latency_samples", 50)),
        concurrency=int(bench_raw.get("concurrency", 10)),
    )

    cfg = SeederConfig(
        environment=env_cfg,
        dataset=ds_cfg,
        distribution=dist_cfg,
        jellyfin=jf_cfg,
        resources=res_cfg,
        media=media_cfg,
        benchmark=bench_cfg,
    )

    if profile is not None:
        cfg = apply_profile(cfg, profile)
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
