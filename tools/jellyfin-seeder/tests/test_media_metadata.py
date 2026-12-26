"""Tests for XML NFO metadata generation, filename sanitization, and hardlink pooling."""

import xml.etree.ElementTree as ET
from pathlib import Path

from seeder.media import HardlinkPool
from seeder.metadata import (
    episode_relative_paths,
    movie_relative_paths,
    render_episode_nfo,
    render_movie_nfo,
    render_tvshow_nfo,
    sanitize_name,
)


def test_sanitize_name_strips_illegal_chars_and_bounds_length() -> None:
    assert sanitize_name('Alien: "Directors/Cut"?*') == "Alien Directors Cut"
    assert sanitize_name("CON") == "CON_"
    assert len(sanitize_name("A" * 200, max_len=50)) == 50


def test_relative_paths_with_and_without_buckets() -> None:
    media, nfo = movie_relative_paths("The Matrix", 1999, "tt0133093", extension="mp4")
    assert media == Path("movies/The Matrix (1999) [imdbid-tt0133093]/The Matrix (1999).mp4")
    assert nfo == Path("movies/The Matrix (1999) [imdbid-tt0133093]/movie.nfo")

    b_media, _ = movie_relative_paths(
        "The Matrix", 1999, "tt0133093", extension="disc", bucket_directories=True
    )
    assert b_media.parts[0:2] == ("movies", "93")
    assert b_media.suffix == ".disc"

    ep_media, ep_nfo = episode_relative_paths(
        "Breaking Bad", 2008, "tt0903747", 1, 2, extension="mp4"
    )
    assert ep_media == Path("shows/Breaking Bad (2008) [imdbid-tt0903747]/Season 01/S01E02.mp4")
    assert ep_nfo == Path("shows/Breaking Bad (2008) [imdbid-tt0903747]/Season 01/S01E02.nfo")


def test_xml_nfo_serialization_is_valid_and_escapes_special_chars() -> None:
    movie_xml = render_movie_nfo(
        tconst="tt0133093",
        title="The Matrix & Friends <Reloaded>",
        original_title="The Matrix",
        year=1999,
        runtime_minutes=136,
        genres="Action,Sci-Fi",
        rating=8.7,
        votes=2000000,
    )
    root = ET.fromstring(movie_xml)
    assert root.tag == "movie"
    assert root.findtext("title") == "The Matrix & Friends <Reloaded>"
    assert root.findtext("imdbid") == "tt0133093"
    uid = root.find("uniqueid")
    assert uid is not None and uid.attrib["type"] == "imdb" and uid.text == "tt0133093"
    assert [g.text for g in root.findall("genre")] == ["Action", "Sci-Fi"]
    assert root.findtext("lockdata") == "true"

    show_root = ET.fromstring(
        render_tvshow_nfo(tconst="tt0903747", title="Breaking Bad", year=2008)
    )
    assert show_root.tag == "tvshow"
    assert show_root.findtext("imdbid") == "tt0903747"

    ep_root = ET.fromstring(
        render_episode_nfo(tconst="tt1000001", title="Pilot", season=1, episode=1, year=2008)
    )
    assert ep_root.tag == "episodedetails"
    assert ep_root.findtext("season") == "1"
    assert ep_root.findtext("episode") == "1"

    unlocked = ET.fromstring(
        render_movie_nfo(tconst="tt0133093", title="The Matrix", lock_data=False)
    )
    assert unlocked.findtext("lockdata") == "false"


def test_hardlink_pool_rolls_over_when_approaching_inode_limit(tmp_path: Path) -> None:
    dummy_dir = tmp_path / "dummy"
    dummy_dir.mkdir()
    src = dummy_dir / "dummy-0001.mp4"
    src.write_bytes(b"fake-mp4-data")

    # Limit to 3 links per inode (source itself is 1 link, so 2 hardlinks before rollover).
    pool = HardlinkPool(dummy_dir, src, max_links_per_inode=3)
    out = tmp_path / "media"
    out.mkdir()

    targets = [out / f"file-{i}.mp4" for i in range(5)]
    for t in targets:
        pool.link_to(t)

    # Should have rolled over to at least 2 source files.
    sources = sorted(dummy_dir.glob("dummy-*.mp4"))
    assert len(sources) >= 2
    # Each target shares an inode with one of the source files.
    src_inodes = {s.stat().st_ino for s in sources}
    assert all(t.stat().st_ino in src_inodes for t in targets)
