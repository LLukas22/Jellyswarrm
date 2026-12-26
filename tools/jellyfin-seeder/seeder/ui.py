"""Rich-based progress bars, live TUI dashboards, and formatted tables."""

from __future__ import annotations

import time
from dataclasses import dataclass
from typing import Any

from rich.console import Console, Group
from rich.live import Live
from rich.panel import Panel
from rich.progress import (
    BarColumn,
    DownloadColumn,
    MofNCompleteColumn,
    Progress,
    SpinnerColumn,
    TaskProgressColumn,
    TextColumn,
    TimeElapsedColumn,
    TimeRemainingColumn,
    TransferSpeedColumn,
)
from rich.table import Table

console = Console()


def make_download_progress() -> Progress:
    return Progress(
        SpinnerColumn(),
        TextColumn("[bold cyan]{task.description}"),
        BarColumn(bar_width=32),
        DownloadColumn(),
        TransferSpeedColumn(),
        TimeRemainingColumn(),
        console=console,
    )


def make_item_progress() -> Progress:
    return Progress(
        SpinnerColumn(),
        TextColumn("[bold cyan]{task.description}"),
        BarColumn(bar_width=32),
        TaskProgressColumn(),
        MofNCompleteColumn(),
        TimeElapsedColumn(),
        TimeRemainingColumn(),
        console=console,
    )


def make_spinner_progress() -> Progress:
    return Progress(
        SpinnerColumn(),
        TextColumn("[bold cyan]{task.description}"),
        TimeElapsedColumn(),
        console=console,
    )


@dataclass
class ServerTuiRow:
    server_id: int
    name: str
    port: int
    expected_items: int
    step: str = "queued"
    status: str = "pending"
    started_at: float | None = None
    scan_duration_secs: float | None = None
    error: str | None = None


class ProvisioningTui:
    """Live Rich TUI displaying overall progress and per-server provisioning states."""

    def __init__(self, rows: list[ServerTuiRow]) -> None:
        self.rows: dict[int, ServerTuiRow] = {r.server_id: r for r in rows}
        self._progress = make_item_progress()
        self._overall_task = self._progress.add_task(
            "Provisioning Jellyfin servers", total=len(rows)
        )
        self._live: Live | None = None

    def _render(self) -> Group:
        total = len(self.rows)
        done = sum(1 for r in self.rows.values() if r.status == "completed")
        failed = sum(1 for r in self.rows.values() if r.status == "failed")
        active = [r for r in self.rows.values() if r.status == "in_progress"]
        pending = total - done - failed - len(active)

        summary = (
            f"[bold green]Completed: {done}/{total}[/bold green]  "
            f"[bold yellow]Active: {len(active)}[/bold yellow]  "
            f"[dim]Pending: {pending}[/dim]"
        )
        if failed:
            summary += f"  [bold red]Failed: {failed}[/bold red]"

        table = Table(show_header=True, header_style="bold magenta", expand=True)
        table.add_column("Server", style="cyan", no_wrap=True)
        table.add_column("Port", justify="right", no_wrap=True)
        table.add_column("Items", justify="right", no_wrap=True)
        table.add_column("Stage", no_wrap=True)
        table.add_column("Elapsed / Scan", justify="right", no_wrap=True)

        # Show all servers when <= 15, otherwise show all active/failed plus recent completed.
        all_rows = sorted(self.rows.values(), key=lambda r: r.server_id)
        if len(all_rows) <= 15:
            visible = all_rows
        else:
            visible_ids: list[int] = []
            for r in all_rows:
                if r.status in ("in_progress", "failed"):
                    visible_ids.append(r.server_id)
            recent_done = [r for r in all_rows if r.status == "completed"][-5:]
            for r in recent_done:
                if r.server_id not in visible_ids:
                    visible_ids.append(r.server_id)
            upcoming = [r for r in all_rows if r.status == "pending"][:3]
            for r in upcoming:
                if r.server_id not in visible_ids:
                    visible_ids.append(r.server_id)
            visible = [self.rows[sid] for sid in sorted(visible_ids)]

        now = time.monotonic()
        for r in visible:
            if r.status == "completed":
                stage = "[green]completed[/green]"
            elif r.status == "failed":
                stage = f"[red]failed: {(r.error or '')[:32]}[/red]"
            elif r.status == "in_progress":
                stage = f"[yellow]{r.step}[/yellow]"
            else:
                stage = "[dim]queued[/dim]"

            if r.scan_duration_secs is not None:
                elapsed_str = f"{r.scan_duration_secs:.1f}s scan"
            elif r.started_at is not None and r.status == "in_progress":
                elapsed_str = f"{now - r.started_at:.0f}s"
            else:
                elapsed_str = "-"

            table.add_row(
                r.name,
                str(r.port),
                f"{r.expected_items:,}",
                stage,
                elapsed_str,
            )

        return Group(
            Panel(
                Group(summary, self._progress),
                title="[bold]Jellyfin Provisioning & Library Scan[/bold]",
                border_style="blue",
            ),
            table,
        )

    def __enter__(self) -> ProvisioningTui:
        self._live = Live(self._render(), console=console, refresh_per_second=4)
        self._live.__enter__()
        return self

    def __exit__(self, *args: Any) -> None:
        if self._live is not None:
            self._live.update(self._render())
            self._live.__exit__(*args)

    def update(
        self,
        server_id: int,
        *,
        step: str,
        status: str,
        scan_duration_secs: float | None = None,
        error: str | None = None,
    ) -> None:
        row = self.rows[server_id]
        was_finished = row.status in ("completed", "failed")
        if row.started_at is None and status == "in_progress":
            row.started_at = time.monotonic()
        row.step = step
        row.status = status
        if scan_duration_secs is not None:
            row.scan_duration_secs = scan_duration_secs
        row.error = error
        now_finished = status in ("completed", "failed")
        if now_finished and not was_finished:
            self._progress.advance(self._overall_task, 1)
        if self._live is not None:
            self._live.update(self._render())


def print_plan_panel(report: dict[str, Any]) -> None:
    """Render preflight & resource estimates as a Rich panel + table."""
    table = Table(show_header=False, box=None, padding=(0, 2))
    table.add_column("Metric", style="bold cyan")
    table.add_column("Value")

    table.add_row("Environment", f"{report['environment']} (profile: {report['profile']})")
    table.add_row(
        "Topology",
        f"{report['instances']} servers | overlap={report['overlap']:.0%} | "
        f"partial_series={report['partial_series_overlap']}",
    )
    table.add_row("Media mode", str(report["media_mode"]))
    table.add_row("Data directory", str(report["data_dir"]))
    table.add_row("Est. media copies", f"{report['estimated_media_copies']:,}")
    table.add_row("Est. disk usage", f"~{report['estimated_disk_gb']} GiB")
    table.add_row("Host free disk", f"{report['host_free_disk_gb']} GiB")
    if report.get("host_ram_gb") is not None:
        table.add_row(
            "Host RAM / sum limits",
            f"{report['host_ram_gb']} GiB / {report['estimated_max_ram_gb']} GiB",
        )
    table.add_row(
        "Checks",
        f"Docker={'[green]ok[/green]' if report['docker_available'] else '[red]missing[/red]'}  "
        f"Ports={'[green]free[/green]' if not report['busy_ports'] else '[red]busy[/red]'}",
    )

    console.print(Panel(table, title="[bold]Seeder Plan & Preflight[/bold]", border_style="cyan"))
    for warn in report.get("warnings") or []:
        console.print(f"[bold yellow]Warning:[/bold yellow] {warn}")


def print_validation_table(reports: list[Any]) -> None:
    """Render per-server validation results as a Rich table."""
    table = Table(title="Jellyfin Library Validation", header_style="bold magenta")
    table.add_column("Server", style="cyan")
    table.add_column("Status")
    table.add_column("Movies", justify="right")
    table.add_column("Series", justify="right")
    table.add_column("Episodes", justify="right")
    table.add_column("Missing", justify="right")
    table.add_column("Unexpected", justify="right")
    table.add_column("Duplicates", justify="right")

    for r in reports:
        status = "[green]PASS[/green]" if r.passed else "[red]FAIL[/red]"
        table.add_row(
            r.server_name,
            status,
            f"{r.actual_movies:,}/{r.expected_movies:,}",
            f"{r.actual_series:,}/{r.expected_series:,}",
            f"{r.actual_episodes:,}/{r.expected_episodes:,}",
            str(r.missing_count),
            str(r.unexpected_count),
            str(r.duplicate_count),
        )
    console.print(table)
