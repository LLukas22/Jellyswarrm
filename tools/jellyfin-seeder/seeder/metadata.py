"""Filename sanitization and Jellyfin-compatible XML NFO generation."""

from __future__ import annotations

import re
from pathlib import Path
from xml.sax.saxutils import escape as xml_escape

_ILLEGAL_CHARS_RE = re.compile(r'[<>:"/\\|?*\x00-\x1f]')
_WHITESPACE_RE = re.compile(r"\s+")
# Reserved Windows/SMB names that also cause issues on some mounts.
_RESERVED_NAMES = {
    "CON",
    "PRN",
    "AUX",
    "NUL",
    *(f"COM{i}" for i in range(1, 10)),
    *(f"LPT{i}" for i in range(1, 10)),
}


def sanitize_name(name: str | None, *, fallback: str = "Untitled", max_len: int = 80) -> str:
    """Sanitize a title into a safe, bounded filename component."""
    if not name:
        return fallback
    cleaned = _ILLEGAL_CHARS_RE.sub(" ", name)
    cleaned = _WHITESPACE_RE.sub(" ", cleaned).strip(" .")
    if not cleaned:
        return fallback
    if len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip(" .")
    if cleaned.upper() in _RESERVED_NAMES:
        cleaned = f"{cleaned}_"
    return cleaned or fallback


def bucket_for_tconst(tconst: str) -> str:
    """Return a two-character bucket subdirectory derived from the IMDb ID."""
    digits = tconst[2:] if tconst.startswith("tt") else tconst
    if len(digits) >= 2:
        return digits[-2:]
    return digits.zfill(2)


def movie_dir_name(title: str | None, year: int | None, tconst: str) -> str:
    safe_title = sanitize_name(title, fallback=tconst, max_len=70)
    if year is not None:
        return f"{safe_title} ({year}) [imdbid-{tconst}]"
    return f"{safe_title} [imdbid-{tconst}]"


def movie_file_stem(title: str | None, year: int | None, tconst: str) -> str:
    safe_title = sanitize_name(title, fallback=tconst, max_len=70)
    if year is not None:
        return f"{safe_title} ({year})"
    return safe_title


def series_dir_name(title: str | None, year: int | None, tconst: str) -> str:
    safe_title = sanitize_name(title, fallback=tconst, max_len=70)
    if year is not None:
        return f"{safe_title} ({year}) [imdbid-{tconst}]"
    return f"{safe_title} [imdbid-{tconst}]"


def season_dir_name(season: int) -> str:
    return f"Season {season:02d}"


def episode_file_stem(season: int, episode: int) -> str:
    return f"S{season:02d}E{episode:02d}"


def movie_relative_paths(
    title: str | None,
    year: int | None,
    tconst: str,
    *,
    extension: str,
    bucket_directories: bool = False,
) -> tuple[Path, Path]:
    """Return (media_rel_path, nfo_rel_path) relative to server media root."""
    folder = Path("movies")
    if bucket_directories:
        folder = folder / bucket_for_tconst(tconst)
    item_dir = folder / movie_dir_name(title, year, tconst)
    stem = movie_file_stem(title, year, tconst)
    return item_dir / f"{stem}.{extension}", item_dir / "movie.nfo"


def series_relative_nfo_path(
    title: str | None,
    year: int | None,
    tconst: str,
    *,
    bucket_directories: bool = False,
) -> Path:
    folder = Path("shows")
    if bucket_directories:
        folder = folder / bucket_for_tconst(tconst)
    return folder / series_dir_name(title, year, tconst) / "tvshow.nfo"


def episode_relative_paths(
    series_title: str | None,
    series_year: int | None,
    series_tconst: str,
    season: int,
    episode: int,
    *,
    extension: str,
    bucket_directories: bool = False,
) -> tuple[Path, Path]:
    folder = Path("shows")
    if bucket_directories:
        folder = folder / bucket_for_tconst(series_tconst)
    season_dir = (
        folder / series_dir_name(series_title, series_year, series_tconst) / season_dir_name(season)
    )
    stem = episode_file_stem(season, episode)
    return season_dir / f"{stem}.{extension}", season_dir / f"{stem}.nfo"


def _xml_tag(tag: str, value: str | int | float | None) -> str:
    if value is None:
        return ""
    text = str(value).strip()
    if not text:
        return ""
    return f"<{tag}>{xml_escape(text)}</{tag}>"


def _xml_genres(genres: str | None) -> str:
    if not genres:
        return ""
    parts = []
    for genre in genres.split(","):
        cleaned = genre.strip()
        if cleaned:
            parts.append(f"<genre>{xml_escape(cleaned)}</genre>")
    return "".join(parts)


def _xml_rating(rating: float | None, votes: int | None) -> str:
    if rating is None:
        return ""
    out = f"<rating>{rating:.1f}</rating>"
    if votes is not None:
        out += f"<votes>{votes}</votes>"
    return out


def render_movie_nfo(
    *,
    tconst: str,
    title: str | None,
    original_title: str | None = None,
    year: int | None = None,
    runtime_minutes: int | None = None,
    genres: str | None = None,
    rating: float | None = None,
    votes: int | None = None,
    lock_data: bool = True,
) -> bytes:
    safe_id = xml_escape(tconst)
    lock_str = "true" if lock_data else "false"
    xml = (
        "<?xml version='1.0' encoding='utf-8'?>\n<movie>"
        f"{_xml_tag('title', title or tconst)}"
        f"{_xml_tag('originaltitle', original_title or title or tconst)}"
        f"{_xml_tag('year', year)}"
        f"<imdbid>{safe_id}</imdbid>"
        f'<uniqueid type="imdb" default="true">{safe_id}</uniqueid>'
        f"{_xml_genres(genres)}"
        f"{_xml_tag('runtime', runtime_minutes)}"
        f"{_xml_rating(rating, votes)}"
        f"<lockdata>{lock_str}</lockdata></movie>\n"
    )
    return xml.encode("utf-8")


def render_tvshow_nfo(
    *,
    tconst: str,
    title: str | None,
    original_title: str | None = None,
    year: int | None = None,
    runtime_minutes: int | None = None,
    genres: str | None = None,
    rating: float | None = None,
    votes: int | None = None,
    lock_data: bool = True,
) -> bytes:
    safe_id = xml_escape(tconst)
    lock_str = "true" if lock_data else "false"
    xml = (
        "<?xml version='1.0' encoding='utf-8'?>\n<tvshow>"
        f"{_xml_tag('title', title or tconst)}"
        f"{_xml_tag('originaltitle', original_title or title or tconst)}"
        f"{_xml_tag('year', year)}"
        f"<imdbid>{safe_id}</imdbid>"
        f'<uniqueid type="imdb" default="true">{safe_id}</uniqueid>'
        f"{_xml_genres(genres)}"
        f"{_xml_tag('runtime', runtime_minutes)}"
        f"{_xml_rating(rating, votes)}"
        f"<lockdata>{lock_str}</lockdata></tvshow>\n"
    )
    return xml.encode("utf-8")


def render_episode_nfo(
    *,
    tconst: str,
    title: str | None,
    season: int,
    episode: int,
    year: int | None = None,
    runtime_minutes: int | None = None,
    rating: float | None = None,
    votes: int | None = None,
    lock_data: bool = True,
) -> bytes:
    safe_id = xml_escape(tconst)
    lock_str = "true" if lock_data else "false"
    xml = (
        "<?xml version='1.0' encoding='utf-8'?>\n<episodedetails>"
        f"{_xml_tag('title', title or f'Episode {episode}')}"
        f"<season>{season}</season>"
        f"<episode>{episode}</episode>"
        f"{_xml_tag('year', year)}"
        f"<imdbid>{safe_id}</imdbid>"
        f'<uniqueid type="imdb" default="true">{safe_id}</uniqueid>'
        f"{_xml_tag('runtime', runtime_minutes)}"
        f"{_xml_rating(rating, votes)}"
        f"<lockdata>{lock_str}</lockdata></episodedetails>\n"
    )
    return xml.encode("utf-8")
