#!/usr/bin/env python3
"""Example mlog plugin for the fictional inventory that `mlog-gen xml` writes.

mlog starts it (see [[plugins]] in mlog-pack.toml) and puts the `mlog_plugin` helper on
PYTHONPATH. Try it with `mlog plugins test testdata/packs/example-inventory FILE`.
"""
import statistics

import mlog_plugin

plugin = mlog_plugin.Plugin()

# Findings listed one by one; the rest are summed up in one more.
SHOWN = 20


def site_of(path):
    """The path down to the Site part: Region=R1,Site=SITE0001."""
    parts = path.split(",")
    for i, part in enumerate(parts):
        if part.startswith("Site="):
            return ",".join(parts[: i + 1])
    return path


@plugin.analyzer("power-outliers")
def power_outliers(host, file):
    """Cells whose maxPower is far from what the others use."""
    total = host.classes().get("Cell", 0)
    cells = []
    for i, row in enumerate(host.table("Cell", ["maxPower"])):
        if i % 100_000 == 0:
            host.progress(f"Read {i:,} of {total:,} cells", i / max(total, 1))
        try:
            cells.append((float(row["maxPower"]), row))
        except (TypeError, ValueError):
            pass
    if not cells:
        return "No cells with maxPower"
    values = [v for v, _ in cells]
    median = statistics.median(values)
    spread = statistics.median(abs(v - median) for v in values) or 1.0
    outliers = [(v, row) for v, row in cells if abs(v - median) > 10 * spread]
    for v, row in outliers[:SHOWN]:
        host.finding(
            f"maxPower {v:g} is far from the usual {median:g}",
            detail=f"Most cells are within {spread:g} of {median:g}.",
            severity="warning",
            line=row["line"],
            object=row["path"],
        )
    if len(outliers) > SHOWN:
        host.finding(
            f"{len(outliers) - SHOWN:,} more cells with unusual maxPower",
            detail="Listed: the first. Search for them with mlog's checks or a range rule.",
            severity="info",
        )
    return f"{len(outliers):,} of {len(cells):,} cells have unusual maxPower (median {median:g})"


@plugin.analyzer("disabled-sites")
def disabled_sites(host, file):
    """Sites whose cells are all disabled."""
    sites = {}
    for row in host.table("Cell", ["operState"]):
        site = site_of(row["path"])
        line, cells, disabled = sites.get(site, (row["line"], 0, 0))
        sites[site] = (line, cells + 1, disabled + (row["operState"] == "DISABLED"))
    dark = [(site, v) for site, v in sites.items() if v[1] == v[2]]
    for site, (line, cells, _) in dark[:SHOWN]:
        host.finding(
            f"All {cells} cells disabled",
            severity="error",
            line=line,
            object=site,
        )
    if len(dark) > SHOWN:
        host.finding(f"{len(dark) - SHOWN:,} more sites with every cell disabled", severity="info")
    return f"{len(dark):,} of {len(sites):,} sites have every cell disabled"


plugin.run()
