"""Docker Compose generation, Btrfs NOCOW setup, and Jellyfin SQLite tuning."""

from __future__ import annotations

import array
import fcntl
import os
import subprocess
from pathlib import Path
from typing import Any

import yaml

from seeder.config import SeederConfig

_FS_IOC_GETFLAGS = 0x80086601
_FS_IOC_SETFLAGS = 0x40086602
_FS_NOCOW_FL = 0x00800000


def _try_set_nocow(directory: Path) -> None:
    """Disable Btrfs Copy-on-Write on a directory via ioctl before SQLite creates databases."""
    try:
        fd = os.open(str(directory), os.O_RDONLY)
        try:
            buf = array.array("L", [0])
            fcntl.ioctl(fd, _FS_IOC_GETFLAGS, buf, True)
            if not (buf[0] & _FS_NOCOW_FL):
                buf[0] |= _FS_NOCOW_FL
                fcntl.ioctl(fd, _FS_IOC_SETFLAGS, buf, True)
        finally:
            os.close(fd)
    except OSError:
        pass


def prepare_server_config_dir(config_dir: Path, *, sqlite_cache_size: str = "-65536") -> None:
    """Prepare a server's config dir with Btrfs NOCOW and fast Jellyfin 12.4 SQLite pragmas."""
    cfg_sub = config_dir / "config"
    data_sub = config_dir / "data"
    config_dir.mkdir(parents=True, exist_ok=True)
    _try_set_nocow(config_dir)
    cfg_sub.mkdir(parents=True, exist_ok=True)
    data_sub.mkdir(parents=True, exist_ok=True)
    _try_set_nocow(data_sub)

    db_xml = cfg_sub / "database.xml"
    if not db_xml.exists():
        cache_val = sqlite_cache_size or "-65536"
        db_xml.write_text(
            '<?xml version="1.0" encoding="utf-8"?>\n'
            '<DatabaseConfigurationOptions xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" '
            'xmlns:xsd="http://www.w3.org/2001/XMLSchema">\n'
            "  <DatabaseType>Jellyfin-SQLite</DatabaseType>\n"
            "  <LockingBehavior>NoLock</LockingBehavior>\n"
            "  <CustomProviderOptions>\n"
            "    <PluginName>Jellyfin-SQLite</PluginName>\n"
            "    <Options>\n"
            "      <CustomDatabaseOption>\n"
            "        <Key>cacheSize</Key>\n"
            f"        <Value>{cache_val}</Value>\n"
            "      </CustomDatabaseOption>\n"
            "      <CustomDatabaseOption>\n"
            "        <Key>syncmode</Key>\n"
            "        <Value>0</Value>\n"
            "      </CustomDatabaseOption>\n"
            "      <CustomDatabaseOption>\n"
            "        <Key>tempstoremode</Key>\n"
            "        <Value>2</Value>\n"
            "      </CustomDatabaseOption>\n"
            "      <CustomDatabaseOption>\n"
            "        <Key>journalsizelimit</Key>\n"
            "        <Value>134217728</Value>\n"
            "      </CustomDatabaseOption>\n"
            "    </Options>\n"
            "  </CustomProviderOptions>\n"
            "</DatabaseConfigurationOptions>\n",
            encoding="utf-8",
        )


def build_compose_dict(config: SeederConfig) -> dict[str, Any]:
    uid = os.getuid() if hasattr(os, "getuid") else 1000
    gid = os.getgid() if hasattr(os, "getgid") else 1000
    mem_limit = f"{int(config.resources.memory_limit_gb * 1024)}m"

    services: dict[str, Any] = {}
    for sid in range(1, config.distribution.instances + 1):
        name = config.server_name(sid)
        port = config.server_port(sid)
        bind = config.jellyfin.bind_address
        port_mapping = f"{bind}:{port}:8096" if bind else f"{port}:8096"

        env: dict[str, str] = {
            "PUID": str(uid),
            "PGID": str(gid),
            "TZ": "UTC",
            "JELLYFIN_PublishedServerUrl": config.server_host_url(sid),
        }
        if config.jellyfin.dotnet_gc_heap_hard_limit_percent:
            env["DOTNET_GCHeapHardLimitPercent"] = config.jellyfin.dotnet_gc_heap_hard_limit_percent
        if config.jellyfin.sqlite_cache_size:
            env["JELLYFIN_SQLITE_CACHE_SIZE"] = config.jellyfin.sqlite_cache_size

        service: dict[str, Any] = {
            "image": config.jellyfin.image,
            "container_name": f"{config.environment.name}-{name}",
            "user": f"{uid}:{gid}",
            "environment": env,
            "ports": [port_mapping],
            "volumes": [
                f"./server-{sid:03d}/config:/config",
                f"./server-{sid:03d}/media:/media:ro",
            ],
            "tmpfs": ["/cache:size=3g"],
            "mem_limit": mem_limit,
            "restart": "unless-stopped",
            "healthcheck": {
                "test": ["CMD", "curl", "-fsS", "http://127.0.0.1:8096/health"],
                "interval": "10s",
                "timeout": "5s",
                "retries": 12,
                "start_period": "15s",
            },
            "logging": {
                "driver": "json-file",
                "options": {"max-size": "10m", "max-file": "2"},
            },
            "networks": [config.jellyfin.network_name],
        }
        if not config.jellyfin.fetch_remote_metadata:
            service["extra_hosts"] = [
                "api.themoviedb.org:127.0.0.1",
                "image.tmdb.org:127.0.0.1",
                "www.omdbapi.com:127.0.0.1",
                "api.thetvdb.com:127.0.0.1",
                "api4.thetvdb.com:127.0.0.1",
                "webservice.fanart.tv:127.0.0.1",
            ]
        if config.resources.cpu_limit > 0:
            service["cpus"] = config.resources.cpu_limit

        services[name] = service

    return {
        "services": services,
        "networks": {config.jellyfin.network_name: {"driver": "bridge"}},
    }


def write_compose_file(config: SeederConfig) -> Path:
    config.compose_path.parent.mkdir(parents=True, exist_ok=True)
    config.compose_path.write_text(
        yaml.safe_dump(build_compose_dict(config), sort_keys=False),
        encoding="utf-8",
    )
    return config.compose_path


def _compose_cmd(config: SeederConfig) -> list[str]:
    if not config.compose_path.exists():
        raise FileNotFoundError(f"Compose file not found: {config.compose_path}")
    return [
        "docker",
        "compose",
        "--project-name",
        config.environment.name,
        "--file",
        str(config.compose_path),
    ]


def compose_up(
    config: SeederConfig, services: list[str] | None = None, *, quiet: bool = False
) -> None:
    cmd = [*_compose_cmd(config), "up", "--detach", "--remove-orphans", *(services or [])]
    if quiet:
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"docker compose up failed: {proc.stderr.strip()}")
    else:
        subprocess.run(cmd, check=True)


def compose_stop(
    config: SeederConfig, services: list[str] | None = None, *, quiet: bool = False
) -> None:
    cmd = [*_compose_cmd(config), "stop", *(services or [])]
    if quiet:
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"docker compose stop failed: {proc.stderr.strip()}")
    else:
        subprocess.run(cmd, check=True)


def compose_down(config: SeederConfig) -> None:
    if config.compose_path.exists():
        subprocess.run([*_compose_cmd(config), "down", "--remove-orphans"], check=True)


def compose_ps(config: SeederConfig) -> str:
    proc = subprocess.run([*_compose_cmd(config), "ps", "--all"], capture_output=True, text=True)
    return proc.stdout
