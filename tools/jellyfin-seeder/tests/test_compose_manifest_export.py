"""Tests for Compose generation, SQLite manifest, snapshot/restore, and Jellyswarrm export."""

import json
import tomllib
from pathlib import Path

import yaml

from seeder.__main__ import export_jellyswarrm_config
from seeder.compose import write_compose_file
from seeder.config import load_config
from seeder.manifest import Manifest
from seeder.snapshot import create_snapshot, restore_snapshot


def test_compose_manifest_export_and_snapshot_roundtrip(tmp_path: Path) -> None:
    cfg = load_config(data_dir=tmp_path / "env", instances=3, overlap=0.20, seed=42)
    compose_path = write_compose_file(cfg)
    compose = yaml.safe_load(compose_path.read_text(encoding="utf-8"))

    assert set(compose["services"].keys()) == {"jellyfin-001", "jellyfin-002", "jellyfin-003"}
    svc1 = compose["services"]["jellyfin-001"]
    assert svc1["ports"] == ["127.0.0.1:18096:8096"]
    assert "./server-001/media:/media:ro" in svc1["volumes"]
    assert svc1["logging"]["options"]["max-size"] == "10m"
    assert "extra_hosts" in svc1
    assert cfg.jellyfin.network_name in compose["networks"]

    # Opting into remote metadata removes the outbound provider blocklist.
    cfg_remote = load_config(
        data_dir=tmp_path / "env-remote", instances=1, overlap=0.0, fetch_remote_metadata=True
    )
    remote_compose = yaml.safe_load(write_compose_file(cfg_remote).read_text(encoding="utf-8"))
    assert "extra_hosts" not in remote_compose["services"]["jellyfin-001"]

    with Manifest(cfg.manifest_path) as manifest:
        manifest.upsert_environment(
            cfg,
            jellyfin_digest="jellyfin/jellyfin@sha256:abc123",
            stats={"unique_playable": 100, "total_playable_copies": 120, "actual_overlap": 0.2},
        )
        manifest.upsert_servers(
            cfg,
            per_server_movies={1: 10, 2: 10, 3: 10},
            per_server_series={1: 2, 2: 2, 3: 2},
            per_server_episodes={1: 30, 2: 30, 3: 30},
        )
        manifest.set_server_credentials(1, api_key="key-001", jellyfin_server_id="jf-id-1")
        manifest.set_provisioning_state(
            1, step="completed", status="completed", scan_duration_secs=12.5
        )

        exported = export_jellyswarrm_config(cfg, manifest)

    servers_json = json.loads(exported["servers_json"].read_text(encoding="utf-8"))
    assert len(servers_json["servers"]) == 3
    assert servers_json["servers"][0]["api_key"] == "key-001"
    assert servers_json["stats"]["actual_overlap"] == 0.2

    # Verify exported TOML is valid and matches Jellyswarrm's preconfigured_servers schema.
    release_toml = tomllib.loads(exported["jellyswarrm_toml"].read_text(encoding="utf-8"))
    dev_toml = tomllib.loads(exported["jellyswarrm_dev_toml"].read_text(encoding="utf-8"))
    assert release_toml == dev_toml
    assert dev_toml["debug_user"]["username"] == cfg.jellyfin.username
    assert len(dev_toml["preconfigured_servers"]) == 3
    assert dev_toml["preconfigured_servers"][0]["url"] == "http://127.0.0.1:18096"

    # Create dummy server config file and test snapshot + restore.
    cfg_file = cfg.server_dir(1) / "config" / "system.xml"
    cfg_file.parent.mkdir(parents=True, exist_ok=True)
    cfg_file.write_text("<ServerConfiguration/>", encoding="utf-8")

    snap_file = tmp_path / "snap.tar.gz"
    create_snapshot(cfg, snap_file, stop_containers=False)
    restored = restore_snapshot(snap_file, tmp_path / "restored")
    assert (restored / "manifest.sqlite").exists()
    assert (restored / "compose.yaml").exists()
    assert (restored / "server-001" / "config" / "system.xml").exists()


def test_manifest_step_cache_tracks_completed_servers(tmp_path: Path) -> None:
    cfg = load_config(data_dir=tmp_path / "cache-test", instances=3, overlap=0.0)
    with Manifest(cfg.manifest_path) as manifest:
        assert manifest.get_step_fingerprint("manifest_bulk") is None
        manifest.set_step_fingerprint("manifest_bulk", "fp-abc")
        assert manifest.get_step_fingerprint("manifest_bulk") == "fp-abc"

        manifest.set_step_fingerprint("media_server:1", "media-fp-1")
        manifest.set_step_fingerprint("media_server:3", "media-fp-1")
        manifest.set_step_fingerprint("media_server:2", "stale-fp")

        assert manifest.get_completed_media_servers("media-fp-1") == {1, 3}
        assert manifest.get_completed_media_servers("other-fp") == set()
