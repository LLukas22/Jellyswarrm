"""Async HTTPX client for Jellyfin setup, configuration, scanning, and library queries."""

from __future__ import annotations

import asyncio
import logging
import time
import uuid
from collections.abc import Callable
from typing import Any

import httpx

log = logging.getLogger(__name__)


class JellyfinAPI:
    """Thin async client for a single Jellyfin instance."""

    def __init__(
        self,
        base_url: str,
        *,
        token: str | None = None,
        timeout: float = 60.0,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self._token = token
        # Unique DeviceId per client instance so `seeder status` never invalidates
        # an active `seeder provision` session token.
        self._client_header = (
            'MediaBrowser Client="Jellyfin Seeder", Device="Linux", '
            f'DeviceId="jellyswarrm-seeder-{uuid.uuid4().hex[:12]}", Version="0.1.0"'
        )
        self._client = httpx.AsyncClient(
            base_url=self.base_url,
            headers=self._headers(),
            timeout=httpx.Timeout(timeout, connect=10.0),
        )

    def _headers(self) -> dict[str, str]:
        auth = self._client_header
        if self._token:
            auth = f'{auth}, Token="{self._token}"'
        return {"Authorization": auth}

    def set_token(self, token: str) -> None:
        self._token = token
        self._client.headers.update(self._headers())

    async def aclose(self) -> None:
        await self._client.aclose()

    async def __aenter__(self) -> JellyfinAPI:
        return self

    async def __aexit__(self, *args: Any) -> None:
        await self.aclose()

    async def wait_until_ready(self, *, timeout_secs: float = 180.0) -> dict[str, Any]:
        """Poll `/System/Info/Public` until Jellyfin responds with valid JSON."""
        deadline = time.monotonic() + timeout_secs
        last_error: Exception | None = None
        while time.monotonic() < deadline:
            try:
                resp = await self._client.get("/System/Info/Public")
                if resp.status_code == 200:
                    return resp.json()
            except (httpx.HTTPError, ValueError) as exc:
                last_error = exc
            await asyncio.sleep(1.5)
        raise TimeoutError(
            f"Jellyfin at {self.base_url} did not become ready within {timeout_secs}s: {last_error}"
        )

    async def complete_startup_wizard(
        self,
        *,
        server_name: str,
        username: str,
        password: str,
        timeout_secs: float = 180.0,
    ) -> bool:
        """Complete the initial setup wizard idempotently. Returns True if wizard was run."""
        deadline = time.monotonic() + timeout_secs
        last_error: Exception | None = None

        # Poll both /System/Info/Public and /Startup/User because Jellyfin can return
        # 503 Service Unavailable on /Startup/User while finishing initial DB migrations.
        while time.monotonic() < deadline:
            try:
                info_resp = await self._client.get("/System/Info/Public")
                info_resp.raise_for_status()
                info = info_resp.json()
                if info.get("StartupWizardCompleted"):
                    return False

                user_resp = await self._client.get("/Startup/User")
                if user_resp.status_code == 200:
                    break
                last_error = RuntimeError(f"/Startup/User returned HTTP {user_resp.status_code}")
            except (httpx.HTTPError, ValueError) as exc:
                last_error = exc
            await asyncio.sleep(1.5)
        else:
            raise TimeoutError(
                f"Jellyfin startup wizard at {self.base_url} not ready within {timeout_secs}s: "
                f"{last_error}"
            )

        (
            await self._client.post(
                "/Startup/User",
                json={"Name": username, "Password": password},
            )
        ).raise_for_status()

        (
            await self._client.post(
                "/Startup/Configuration",
                json={
                    "ServerName": server_name,
                    "UICulture": "en-US",
                    "MetadataCountryCode": "US",
                    "PreferredMetadataLanguage": "en",
                },
            )
        ).raise_for_status()

        (
            await self._client.post(
                "/Startup/RemoteAccess",
                json={"EnableRemoteAccess": True, "EnableAutomaticPortMapping": False},
            )
        ).raise_for_status()

        (await self._client.post("/Startup/Complete")).raise_for_status()
        return True

    async def authenticate(self, username: str, password: str) -> dict[str, Any]:
        resp = await self._client.post(
            "/Users/AuthenticateByName",
            json={"Username": username, "Pw": password},
        )
        resp.raise_for_status()
        data = resp.json()
        self.set_token(data["AccessToken"])
        return data

    async def get_system_info(self) -> dict[str, Any]:
        resp = await self._client.get("/System/Info")
        resp.raise_for_status()
        return resp.json()

    async def configure_performance_settings(self, server_name: str) -> None:
        """Disable unnecessary remote metadata, trickplay, and background overhead."""
        resp = await self._client.get("/System/Configuration")
        resp.raise_for_status()
        cfg = resp.json()
        cfg["ServerName"] = server_name
        cfg["EnableMetrics"] = False
        cfg["EnableCaseSensitiveItemIds"] = True
        cfg["DisableLiveTvChannelUserDataName"] = True
        cfg["LibraryScanFanoutConcurrency"] = 4
        cfg["LibraryMetadataRefreshConcurrency"] = 4
        if "TrickplayOptions" in cfg and isinstance(cfg["TrickplayOptions"], dict):
            cfg["TrickplayOptions"]["EnableHwAcceleration"] = False
            cfg["TrickplayOptions"]["ScanBehavior"] = "NonBlocking"
        (await self._client.post("/System/Configuration", json=cfg)).raise_for_status()

    async def ensure_library(
        self,
        *,
        name: str,
        collection_type: str,
        paths: list[str],
        fetch_remote_metadata: bool = False,
    ) -> bool:
        """Create a media library with local NFO reading and optional remote metadata fetchers."""
        resp = await self._client.get("/Library/VirtualFolders")
        resp.raise_for_status()
        existing = {folder["Name"] for folder in resp.json()}
        if name in existing:
            return False

        if collection_type == "movies":
            type_names = ["Movie"]
        elif collection_type == "tvshows":
            type_names = ["Series", "Season", "Episode"]
        else:
            type_names = []

        library_options: dict[str, Any] = {
            "Enabled": True,
            "EnablePhotos": False,
            "EnableRealtimeMonitor": False,
            "EnableChapterImageExtraction": False,
            "ExtractChapterImagesDuringLibraryScan": False,
            "EnableTrickplayImageExtraction": False,
            "ExtractTrickplayImagesDuringLibraryScan": False,
            "EnableEmbeddedTitles": False,
            "EnableEmbeddedExtrasTitles": False,
            "EnableEmbeddedEpisodeInfos": False,
            "AutomaticRefreshIntervalDays": 0,
            "SaveLocalMetadata": False,
            "MetadataSavers": [],
            "DisabledLocalMetadataReaders": [],
            "LocalMetadataReaderOrder": ["Nfo"],
            "DisabledSubtitleFetchers": [],
            "SubtitleFetcherOrder": [],
            "SkipSubtitlesIfEmbeddedSubtitlesPresent": True,
            "SkipSubtitlesIfAudioTrackMatches": True,
            "RequirePerfectSubtitleMatch": True,
            "SaveSubtitlesWithMedia": False,
            "AllowEmbeddedSubtitles": "AllowNone",
            "PathInfos": [{"Path": p} for p in paths],
            "EnableInternetProviders": fetch_remote_metadata,
        }
        if not fetch_remote_metadata:
            library_options["TypeOptions"] = [
                {
                    "Type": item_type,
                    "MetadataFetchers": [],
                    "MetadataFetcherOrder": [],
                    "ImageFetchers": [],
                    "ImageFetcherOrder": [],
                    "ImageOptions": [],
                }
                for item_type in type_names
            ]

        body = {"LibraryOptions": library_options}
        resp = await self._client.post(
            "/Library/VirtualFolders",
            params={
                "name": name,
                "collectionType": collection_type,
                "paths": paths,
                "refreshLibrary": "false",
            },
            json=body,
        )
        resp.raise_for_status()
        return True

    async def disable_scheduled_tasks(self) -> int:
        """Clear triggers on scheduled background tasks to prevent unscheduled load."""
        resp = await self._client.get("/ScheduledTasks")
        resp.raise_for_status()
        tasks = resp.json()
        disabled = 0
        for task in tasks:
            triggers = task.get("Triggers") or []
            if not triggers:
                continue
            task_id = task["Id"]
            r = await self._client.post(f"/ScheduledTasks/{task_id}/Triggers", json=[])
            if r.is_success:
                disabled += 1
        return disabled

    async def ensure_api_key(self, app_name: str = "jellyfin-seeder") -> str:
        """Return an existing API key for `app_name` or create a new one."""
        resp = await self._client.get("/Auth/Keys")
        resp.raise_for_status()
        for item in resp.json().get("Items", []):
            if item.get("AppName") == app_name and item.get("AccessToken"):
                return str(item["AccessToken"])

        (await self._client.post("/Auth/Keys", params={"app": app_name})).raise_for_status()

        resp = await self._client.get("/Auth/Keys")
        resp.raise_for_status()
        for item in resp.json().get("Items", []):
            if item.get("AppName") == app_name and item.get("AccessToken"):
                return str(item["AccessToken"])
        raise RuntimeError(f"Failed to retrieve created API key for {app_name}")

    async def trigger_library_scan(self) -> None:
        resp = await self._client.post("/Library/Refresh")
        resp.raise_for_status()

    async def wait_for_library_scan(
        self,
        *,
        poll_interval: float = 2.0,
        timeout_secs: float = 7200.0,
        on_progress: Callable[[float], None] | None = None,
    ) -> float:
        """Poll `/ScheduledTasks` until the library scan task finishes. Returns elapsed seconds."""
        started = time.monotonic()
        deadline = started + timeout_secs
        saw_running = False

        while time.monotonic() < deadline:
            try:
                resp = await self._client.get("/ScheduledTasks")
                resp.raise_for_status()
                tasks = resp.json()
            except (httpx.HTTPError, ValueError) as exc:
                log.debug("Transient error polling /ScheduledTasks on %s: %s", self.base_url, exc)
                await asyncio.sleep(poll_interval)
                continue

            scan_task = next(
                (
                    t
                    for t in tasks
                    if t.get("Key") == "RefreshLibrary"
                    or "Scan Media Library" in (t.get("Name") or "")
                ),
                None,
            )
            if scan_task is None:
                return time.monotonic() - started

            state = scan_task.get("State", "Idle")
            if state == "Running":
                saw_running = True
                pct = scan_task.get("CurrentProgressPercentage")
                if pct is not None and on_progress is not None:
                    on_progress(float(pct))
            elif state == "Idle":
                # Give Jellyfin a brief moment if we just triggered the scan and haven't seen
                # Running yet (for tiny libraries the scan can complete before first poll).
                if saw_running or (time.monotonic() - started) >= 3.0:
                    return time.monotonic() - started

            await asyncio.sleep(poll_interval)

        raise TimeoutError(
            f"Library scan on {self.base_url} did not complete within {timeout_secs}s"
        )

    async def query_items_page(
        self,
        *,
        user_id: str,
        include_item_types: str,
        start_index: int,
        limit: int,
        fields: str = "ProviderIds,Path",
    ) -> dict[str, Any]:
        resp = await self._client.get(
            f"/Users/{user_id}/Items",
            params={
                "Recursive": "true",
                "IncludeItemTypes": include_item_types,
                "Fields": fields,
                "StartIndex": start_index,
                "Limit": limit,
                "EnableTotalRecordCount": "true",
            },
        )
        resp.raise_for_status()
        return resp.json()

    async def check_playback_stream(self, item_id: str) -> bool:
        """Verify dummy media is streamable via a ranged GET request."""
        resp = await self._client.get(
            f"/Videos/{item_id}/stream",
            params={"static": "true"},
            headers={"Range": "bytes=0-1023"},
        )
        return resp.status_code in (200, 206) and len(resp.content) > 0
