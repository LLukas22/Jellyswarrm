"""Tests for configuration loading, profiles, and validation."""

from pathlib import Path

import pytest

from seeder.config import PROFILES, load_config


def test_load_default_config_file() -> None:
    cfg_path = Path(__file__).resolve().parent.parent / "config.toml"
    cfg = load_config(cfg_path)
    assert cfg.environment.name == "jellyswarrm-stress"
    assert cfg.distribution.instances == 50
    assert cfg.distribution.overlap == pytest.approx(0.20)
    assert cfg.media.mode == "disc"


@pytest.mark.parametrize("profile_name", list(PROFILES))
def test_profiles_are_valid(profile_name: str) -> None:
    cfg = load_config(profile=profile_name)
    assert cfg.profile == profile_name
    assert cfg.distribution.instances == PROFILES[profile_name].instances


def test_invalid_overlap_rejected() -> None:
    with pytest.raises(ValueError, match="overlap"):
        load_config(instances=1, overlap=0.2)

    with pytest.raises(ValueError, match="overlap"):
        load_config(instances=3, overlap=2.5)


def test_cli_overrides_take_precedence_over_profile(tmp_path: Path) -> None:
    cfg = load_config(
        profile="smoke",
        data_dir=tmp_path / "custom",
        instances=4,
        overlap=0.5,
        seed=99,
        partial_series_overlap=True,
    )
    assert cfg.data_dir == (tmp_path / "custom").resolve()
    assert cfg.distribution.instances == 4
    assert cfg.distribution.overlap == pytest.approx(0.5)
    assert cfg.environment.seed == 99
    assert cfg.distribution.partial_series_overlap is True
