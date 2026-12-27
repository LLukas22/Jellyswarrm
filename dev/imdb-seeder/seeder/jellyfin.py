"""Async HTTPX client for Jellyfin setup, library creation, and scan polling."""

from __future__ import annotations

import asyncio
import time
import uuid
from collections.abc import Callable
from typing import Any

import httpx


class JellyfinAPI:
    """Thin async client for a single Jellyfin instance."""

    def __init__(self, base_url: str, *, token: str | None = None, timeout: float = 60.0) -> None:
        self.base_url = base_url.rstrip("/")
        self._token = token
        self._client_header = (
            'MediaBrowser Client="Jellyfin IMDb Seeder", Device="Linux", '
            f'DeviceId="jellyswarrm-imdb-{uuid.uuid4().hex[:12]}", Version="0.1.0"'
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

    async def __aenter__(self) -> JellyfinAPI:
        return self

    async def __aexit__(self, *args: Any) -> None:
        await self._client.aclose()

    async def complete_startup_wizard(
        self,
        *,
        server_name: str,
        username: str,
        password: str,
        timeout_secs: float = 180.0,
    ) -> bool:
        """Complete the initial setup wizard idempotently, retrying 503 during DB init."""
        deadline = time.monotonic() + timeout_secs
        last_error: Exception | None = None
        while time.monotonic() < deadline:
            try:
                info_resp = await self._client.get("/System/Info/Public")
                info_resp.raise_for_status()
                if info_resp.json().get("StartupWizardCompleted"):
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
                f"Jellyfin startup wizard at {self.base_url} not ready: {last_error}"
            )

        (
            await self._client.post("/Startup/User", json={"Name": username, "Password": password})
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
            "/Users/AuthenticateByName", json={"Username": username, "Pw": password}
        )
        resp.raise_for_status()
        data = resp.json()
        self.set_token(data["AccessToken"])
        return data

    async def configure_server(self, server_name: str) -> None:
        resp = await self._client.get("/System/Configuration")
        resp.raise_for_status()
        cfg = resp.json()
        cfg["ServerName"] = server_name
        cfg["EnableMetrics"] = False
        cfg["LibraryScanFanoutConcurrency"] = 4
        cfg["LibraryMetadataRefreshConcurrency"] = 4
        (await self._client.post("/System/Configuration", json=cfg)).raise_for_status()

    async def ensure_library(
        self,
        *,
        name: str,
        collection_type: str,
        paths: list[str],
        fetch_remote_metadata: bool = False,
    ) -> bool:
        resp = await self._client.get("/Library/VirtualFolders")
        resp.raise_for_status()
        if name in {folder["Name"] for folder in resp.json()}:
            return False

        type_names = ["Movie"] if collection_type == "movies" else ["Series", "Season", "Episode"]
        options: dict[str, Any] = {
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
            "AllowEmbeddedSubtitles": "AllowNone",
            "PathInfos": [{"Path": p} for p in paths],
            "EnableInternetProviders": fetch_remote_metadata,
        }
        if not fetch_remote_metadata:
            options["TypeOptions"] = [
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

        (
            await self._client.post(
                "/Library/VirtualFolders",
                params={
                    "name": name,
                    "collectionType": collection_type,
                    "paths": paths,
                    "refreshLibrary": "false",
                },
                json={"LibraryOptions": options},
            )
        ).raise_for_status()
        return True

    async def disable_scheduled_tasks(self) -> None:
        resp = await self._client.get("/ScheduledTasks")
        resp.raise_for_status()
        for task in resp.json():
            if task.get("Triggers"):
                await self._client.post(f"/ScheduledTasks/{task['Id']}/Triggers", json=[])

    async def ensure_api_key(self, app_name: str = "imdb-seeder") -> str:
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
        (await self._client.post("/Library/Refresh")).raise_for_status()

    async def get_scan_progress(self) -> tuple[str, float | None]:
        resp = await self._client.get("/ScheduledTasks")
        resp.raise_for_status()
        for task in resp.json():
            if task.get("Key") == "RefreshLibrary":
                pct = task.get("CurrentProgressPercentage")
                return str(task.get("State", "Idle")), (float(pct) if pct is not None else None)
        return "Idle", None

    async def wait_for_library_scan(
        self,
        *,
        poll_interval: float = 2.0,
        timeout_secs: float = 7200.0,
        on_progress: Callable[[float], None] | None = None,
    ) -> float:
        started = time.monotonic()
        deadline = started + timeout_secs
        saw_running = False
        while time.monotonic() < deadline:
            try:
                state, pct = await self.get_scan_progress()
            except (httpx.HTTPError, ValueError):
                await asyncio.sleep(poll_interval)
                continue

            if state == "Running":
                saw_running = True
                if pct is not None and on_progress is not None:
                    on_progress(pct)
            elif state == "Idle" and (saw_running or (time.monotonic() - started) >= 3.0):
                return time.monotonic() - started
            await asyncio.sleep(poll_interval)

        raise TimeoutError(f"Library scan on {self.base_url} timed out after {timeout_secs}s")
