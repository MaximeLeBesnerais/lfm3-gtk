#!/usr/bin/env python3
"""Provision the LFM3-1.7B GGUF files needed by lfm3.service.

User-level, idempotent model downloader for lfm3-gtk:

* Looks for each model in --model-dir, extra --search-dir directories, the
  default user directory ($XDG_DATA_HOME/lfm3/models, i.e.
  ~/.local/share/lfm3/models) and the system directory /opt/lfm3/models.
* Any complete existing file is reused and NEVER re-downloaded.
* For missing files it probes ModelScope and HuggingFace with short HEAD
  requests (latency + reachability) and downloads from the fastest reachable
  source, falling back to the other source on any failure.
* Downloads are resumable (curl -C - into <file>.part) and verified (size +
  GGUF magic) before being moved to their final name.

No root/sudo is needed. Models already in /opt/lfm3/models are detected and
reported as already installed.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import os
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

USER_AGENT = "lfm3-gtk-model-provisioner/1.0"
GGUF_MAGIC = b"GGUF"


@dataclass(frozen=True)
class Model:
    role: str
    filename: str
    repo: str
    expected_size: int
    min_complete_bytes: int
    source_paths: dict[str, str]

    def url(self, source: str) -> str:
        return self.source_paths[source].format(repo=self.repo, filename=self.filename)


MODELS: list[Model] = [
    Model(
        role="main model",
        filename="LFM3-1.7B-QAD-Q4_0.gguf",
        repo="LiquidAI/LFM3-1.7B-GGUF",
        expected_size=1_049_615_680,
        min_complete_bytes=900_000_000,
        source_paths={
            "modelscope": "https://www.modelscope.cn/models/{repo}/resolve/master/{filename}",
            "huggingface": "https://huggingface.co/{repo}/resolve/main/{filename}",
        },
    ),
    Model(
        role="drafter model",
        filename="LFM3-1.7B-DFlash2-Q8_0.gguf",
        repo="LiquidAI/LFM3-1.7B-DFlash2-GGUF",
        expected_size=368_525_024,
        min_complete_bytes=300_000_000,
        source_paths={
            "modelscope": "https://www.modelscope.cn/models/{repo}/resolve/master/{filename}",
            "huggingface": "https://huggingface.co/{repo}/resolve/main/{filename}",
        },
    ),
]

SOURCE_LABELS = {
    "modelscope": "ModelScope",
    "huggingface": "HuggingFace",
}

SYSTEM_MODEL_DIR = Path("/opt/lfm3/models")


@dataclass
class ProbeResult:
    source: str
    url: str
    ok: bool
    status: int = 0
    latency: float = 0.0
    content_length: Optional[int] = None
    accepts_ranges: bool = False
    error: str = ""


def log(msg: str = "") -> None:
    print(msg, flush=True)


def human_bytes(n: int) -> str:
    value = float(n)
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < 1024.0 or unit == "TiB":
            return f"{value:.1f} {unit}" if unit != "B" else f"{int(value)} B"
        value /= 1024.0
    return f"{n} B"


def has_gguf_magic(path: Path) -> bool:
    try:
        with path.open("rb") as fh:
            return fh.read(4) == GGUF_MAGIC
    except OSError:
        return False


def default_target_dir() -> Path:
    env_dir = os.environ.get("LFM3_MODEL_DIR")
    if env_dir:
        return Path(env_dir).expanduser()
    xdg_data = os.environ.get("XDG_DATA_HOME")
    base = Path(xdg_data).expanduser() if xdg_data else Path.home() / ".local" / "share"
    return base / "lfm3" / "models"


def find_existing(
    model: Model,
    search_dirs: list[Path],
    expected_size: Optional[int] = None,
) -> tuple[Optional[Path], str]:
    """Return (path, status) for the first usable/complete copy of model."""
    exp = expected_size or model.expected_size
    partial: Optional[Path] = None
    for directory in search_dirs:
        candidate = directory / model.filename
        if not candidate.is_file():
            continue
        try:
            size = candidate.stat().st_size
        except OSError:
            continue
        if size <= 0:
            continue
        if size == exp:
            return candidate, f"complete ({size:,} bytes, matches expected size)"
        if size >= model.min_complete_bytes and has_gguf_magic(candidate):
            # Upstream file may have been re-uploaded at a slightly different
            # size; a large GGUF with the right magic and filename is usable.
            note = f"complete-ish ({size:,} bytes, GGUF magic; expected {exp:,})"
            return candidate, note
        if partial is None and has_gguf_magic(candidate):
            partial = candidate
    if partial is not None:
        return None, f"incomplete file found at {partial} ({partial.stat().st_size:,} bytes) - will resume/replace"
    return None, "not found"


def curl_cmd_base() -> list[str]:
    return ["curl", "-A", USER_AGENT]


def probe_url(source: str, url: str, timeout: float) -> ProbeResult:
    """HEAD-only probe: reachability, latency, content-length, range support."""
    cmd = curl_cmd_base() + [
        "-sS",
        "-I",
        "-L",
        "--max-time",
        f"{timeout:g}",
        "--connect-timeout",
        f"{min(5.0, timeout):g}",
        "-w",
        "\n__PROBE_META__ %{http_code} %{time_total}\n",
        url,
    ]
    try:
        proc = subprocess.run(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout + 5,
        )
    except FileNotFoundError:
        return ProbeResult(source, url, False, error="curl not found (install curl)")
    except subprocess.TimeoutExpired:
        return ProbeResult(source, url, False, error=f"timeout after {timeout:g}s")

    stdout = proc.stdout or ""
    status = 0
    latency = 0.0
    content_length: Optional[int] = None
    accepts_ranges = False

    for line in stdout.splitlines():
        if line.startswith("__PROBE_META__"):
            parts = line.split()
            if len(parts) >= 3:
                try:
                    status = int(parts[1])
                    latency = float(parts[2])
                except ValueError:
                    pass
        else:
            low = line.strip().lower()
            if low.startswith("content-length:"):
                try:
                    content_length = int(low.split(":", 1)[1].strip())
                except ValueError:
                    pass
            elif low.startswith("accept-ranges:"):
                accepts_ranges = "bytes" in low

    ok = proc.returncode == 0 and 200 <= status < 300
    err = ""
    if not ok:
        err = (proc.stderr or "").strip().splitlines()[-1] if (proc.stderr or "").strip() else f"curl exit {proc.returncode}"
    elif content_length is not None and content_length <= 0:
        content_length = None
    return ProbeResult(
        source=source,
        url=url,
        ok=ok,
        status=status,
        latency=latency,
        content_length=content_length,
        accepts_ranges=accepts_ranges,
        error=err,
    )


def probe_sources(
    missing: list[Model],
    sources: list[str],
    timeout: float,
) -> tuple[dict[str, list[ProbeResult]], list[str]]:
    """Probe all sources/models concurrently, return results and ranked sources."""
    jobs: list[tuple[str, Model, str]] = []
    for source in sources:
        for model in missing:
            jobs.append((source, model, model.url(source)))

    results: dict[str, list[ProbeResult]] = {s: [] for s in sources}
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(jobs))) as pool:
        future_map = {
            pool.submit(probe_url, source, url, timeout): (source, model, url)
            for source, model, url in jobs
        }
        for future in concurrent.futures.as_completed(future_map):
            source, _model, _url = future_map[future]
            try:
                results[source].append(future.result())
            except Exception as exc:  # pragma: no cover - defensive
                results[source].append(
                    ProbeResult(source, _url, False, error=f"{type(exc).__name__}: {exc}")
                )

    scores: list[tuple[float, str]] = []
    for source in sources:
        res = results[source]
        all_ok = bool(res) and all(r.ok for r in res)
        avg = sum(r.latency for r in res) / len(res) if res else 0.0
        for r in res:
            if r.ok:
                extra = []
                if r.content_length:
                    extra.append(f"size={r.content_length:,}")
                if r.accepts_ranges:
                    extra.append("ranges=yes")
                detail = ", ".join(extra)
                log(f"  {SOURCE_LABELS[source]:<11} OK   {r.latency:.2f}s {detail:<26} {r.url}")
            else:
                reason = r.error or f"HTTP {r.status}"
                log(f"  {SOURCE_LABELS[source]:<11} FAIL {reason} {r.url}")
        if all_ok:
            scores.append((avg, source))
        elif res:
            successes = sum(1 for r in res if r.ok)
            log(f"  {SOURCE_LABELS[source]:<11} unavailable for all models ({successes}/{len(res)} probes ok)")
        else:
            log(f"  {SOURCE_LABELS[source]:<11} unavailable (no probe results)")
    scores.sort(key=lambda item: item[0])
    ranked = [source for _avg, source in scores]
    return results, ranked


def download_with_curl(url: str, dest: Path, show_progress: bool) -> tuple[bool, str]:
    """Resumable curl download into dest. Returns (ok, error)."""
    for attempt in range(2):
        cmd = curl_cmd_base() + [
            "-f",
            "-L",
            "--retry",
            "3",
            "--retry-delay",
            "2",
            "--connect-timeout",
            "15",
            "-C",
            "-",
        ]
        if show_progress:
            cmd += ["--progress-bar"]
        else:
            cmd += ["--no-progress-meter"]
        cmd += ["-o", str(dest), url]
        try:
            rc = subprocess.run(cmd).returncode
        except FileNotFoundError:
            return False, "curl not found (install curl)"
        if rc == 0:
            return True, ""
        if rc == 33 and attempt == 0:
            # Server could not honour the resume range; restart this file once.
            log(f"  resume not accepted by {url.split('/')[2]} (curl exit 33); restarting download")
            try:
                dest.unlink()
            except FileNotFoundError:
                pass
            continue
        return False, f"curl exit {rc}"
    return False, "curl failed"


def validate_file(path: Path, model: Model, expected_size: Optional[int]) -> tuple[bool, str]:
    if not path.is_file():
        return False, "file missing after download"
    size = path.stat().st_size
    if size <= 0:
        return False, "file is empty"
    if expected_size and size != expected_size:
        return False, f"size mismatch: got {size:,} bytes, expected {expected_size:,} bytes"
    if not expected_size and size < model.min_complete_bytes:
        return False, f"file too small: {size:,} bytes (expected at least {model.min_complete_bytes:,})"
    if not has_gguf_magic(path):
        return False, "file does not start with GGUF magic"
    return True, f"{size:,} bytes ({human_bytes(size)})"


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="Download/verify the LFM3 GGUF models (main + DFlash2 drafter) without re-downloading existing copies.",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument(
        "--model-dir",
        type=Path,
        default=None,
        help="target directory for missing models (default: $LFM3_MODEL_DIR or $XDG_DATA_HOME/lfm3/models)",
    )
    parser.add_argument(
        "--search-dir",
        type=Path,
        action="append",
        default=[],
        metavar="DIR",
        help="extra directory to search for already-installed models (repeatable)",
    )
    parser.add_argument(
        "--source",
        choices=["auto", "modelscope", "huggingface"],
        default="auto",
        help="download source preference; auto picks the faster reachable mirror via HEAD probes",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=8.0,
        help="per-request timeout (seconds) for HEAD probes",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="probe and print the plan/URLs/curl commands without creating dirs or downloading",
    )
    parser.add_argument(
        "--no-system-search",
        action="store_true",
        help=f"do not auto-detect {SYSTEM_MODEL_DIR}",
    )
    parser.add_argument(
        "--quiet",
        action="store_true",
        help="hide curl progress output",
    )
    args = parser.parse_args(argv)

    target_dir = (args.model_dir.expanduser() if args.model_dir else default_target_dir()).resolve()

    search_dirs: list[Path] = [target_dir]
    for extra in args.search_dir:
        search_dirs.append(extra.expanduser().resolve())
    if not args.no_system_search:
        search_dirs.append(SYSTEM_MODEL_DIR)
    # De-duplicate while preserving order.
    seen: set[Path] = set()
    search_dirs = [d for d in search_dirs if not (d in seen or seen.add(d))]

    log("LFM3 model provisioning")
    log(f"  target dir : {target_dir}")
    log(f"  search dirs: {', '.join(str(d) for d in search_dirs)}")
    log("")

    found: dict[str, Path] = {}
    missing: list[Model] = []

    log("Step 1/3: checking local models")
    for model in MODELS:
        path, status = find_existing(model, search_dirs)
        if path is not None:
            found[model.filename] = path
            log(f"  [installed] {model.role}: {model.filename}")
            log(f"              path: {path}")
            log(f"              status: {status} - skipping download")
        else:
            missing.append(model)
            log(f"  [missing]   {model.role}: {model.filename}")
            log(f"              status: {status}")
    log("")

    if not missing:
        log("All required models are already installed; nothing to download.")
        log("")
        log("Service paths:")
        for model in MODELS:
            log(f"  {model.role}: {found[model.filename]}")
        return 0

    if not shutil_which_curl():
        log("ERROR: curl is required for probing/downloading but was not found in PATH.")
        return 1

    # Step 2: probe available sources.
    all_sources = ["modelscope", "huggingface"]
    probe_sources_list = [args.source] if args.source != "auto" else all_sources
    log("Step 2/3: probing model sources (HEAD only, short timeout)")
    for model in missing:
        log(f"  URLs for {model.role} ({model.filename}, repo {model.repo}):")
        for source in all_sources:
            log(f"    {SOURCE_LABELS[source]:<11} {model.url(source)}")
    results, ranked = probe_sources(missing, probe_sources_list, args.timeout)

    if args.source != "auto":
        # Preferred source is still probed; the other is only used as fallback.
        preferred = args.source
        if preferred not in ranked:
            log(f"  preferred source {SOURCE_LABELS[preferred]} is unreachable; will try fallback source")
    elif ranked:
        preferred = ranked[0]
    else:
        log("  neither ModelScope nor HuggingFace answered HEAD probes")
        if args.dry_run:
            log("  (dry-run) would attempt sources in order: ModelScope, HuggingFace")
            preferred = "modelscope"
        else:
            log("  will still attempt downloads, falling back between sources on failure")
            preferred = "modelscope"

    fallback_order = [preferred] + [s for s in all_sources if s != preferred]
    if args.source != "auto":
        # For a forced source, don't reorder based on the auto ranking.
        fallback_order = [preferred] + [s for s in all_sources if s != preferred]
    log(f"  selected order: {' -> '.join(SOURCE_LABELS[s] for s in fallback_order)}")
    log("")

    # Step 3: download missing models.
    log("Step 3/3: " + ("dry-run plan" if args.dry_run else "downloading missing models"))
    failures: list[str] = []

    for model in missing:
        log("")
        log(f"[{model.role}] {model.filename}")
        final_path = target_dir / model.filename
        part_path = target_dir / f"{model.filename}.part"
        expected_from_probe = None
        if args.dry_run:
            for source in fallback_order:
                model_results = [r for r in results.get(source, []) if r.url == model.url(source)]
                if model_results and model_results[0].ok:
                    expected_from_probe = model_results[0].content_length
                    break
            expected = expected_from_probe or model.expected_size
            source = fallback_order[0]
            url = model.url(source)
            rel_dest = part_path
            resume = f" (will resume if {part_path.name} exists)" if (part_path.exists() and part_path.stat().st_size > 0) else ""
            log(f"  would use source: {SOURCE_LABELS[source]}")
            log(f"  url: {url}")
            log(f"  dest: {final_path}")
            log(f"  expected size: {expected:,} bytes ({human_bytes(expected)})")
            log(
                "  curl: curl -A "
                + USER_AGENT
                + " -fL --retry 3 --retry-delay 2 --connect-timeout 15 -C - -o "
                + f"'{rel_dest}'{resume} '{url}'"
            )
            log(f"  fallback source: {SOURCE_LABELS[fallback_order[1]] if len(fallback_order) > 1 else 'none'}")
            continue

        # Prepare the target directory and reuse any partial download.
        try:
            target_dir.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            failures.append(f"{model.filename}: cannot create {target_dir}: {exc}")
            log(f"  ERROR: cannot create {target_dir}: {exc}")
            continue

        if final_path.exists() and not is_complete(final_path, model, model.expected_size):
            # A partial/corrupt final file in the target dir: move it aside so
            # curl can resume it via .part and rename atomically on success.
            try:
                if part_path.exists() and part_path.stat().st_size >= final_path.stat().st_size:
                    log(f"  incomplete final file {final_path} left in place; resuming {part_path.name}")
                else:
                    final_path.replace(part_path)
                    log(f"  moving incomplete {final_path.name} to {part_path.name} to resume it")
            except OSError as exc:
                log(f"  WARNING: could not move incomplete {final_path}: {exc}")

        if part_path.exists() and part_path.stat().st_size > 0:
            log(f"  resuming partial download: {part_path} ({part_path.stat().st_size:,} bytes already present)")

        ok = False
        last_errors: list[str] = []
        for idx, source in enumerate(fallback_order):
            url = model.url(source)
            log(f"  source: {SOURCE_LABELS[source]}")
            log(f"  url: {url}")
            log(f"  dest: {final_path}")
            if idx > 0:
                log(f"  fallback: retrying with {SOURCE_LABELS[source]} (resuming {part_path.name} if present)")
            rc_ok, rc_err = download_with_curl(url, part_path, show_progress=not args.quiet and sys.stderr.isatty())
            if not rc_ok:
                last_errors.append(f"{SOURCE_LABELS[source]}: {rc_err}")
                log(f"  download failed from {SOURCE_LABELS[source]}: {rc_err}")
                continue

            expected = expected_from_probe
            if expected is None:
                # Prefer the size discovered by the HEAD probe for this source.
                for r in results.get(source, []):
                    if r.url == url and r.content_length:
                        expected = r.content_length
                        break
            if expected is None:
                expected = model.expected_size
            valid, detail = validate_file(part_path, model, expected)
            if not valid:
                last_errors.append(f"{SOURCE_LABELS[source]}: verification failed ({detail})")
                log(f"  verification failed: {detail}")
                # If the file is larger than expected the resume state is bad;
                # drop it so a fresh retry/fallback starts cleanly.
                try:
                    if part_path.exists() and expected and part_path.stat().st_size > expected:
                        part_path.unlink()
                        log("  removed oversized partial file before fallback")
                except OSError:
                    pass
                continue

            try:
                os.replace(part_path, final_path)
            except OSError as exc:
                last_errors.append(f"{model.filename}: cannot move into place: {exc}")
                log(f"  ERROR: cannot move {part_path} to {final_path}: {exc}")
                break
            found[model.filename] = final_path
            log(f"  verified and installed: {final_path} ({detail})")
            ok = True
            break

        if not ok:
            detail = "; ".join(last_errors) if last_errors else "no source succeeded"
            failures.append(f"{model.filename}: {detail}")
            log(f"  FAILED: {detail}")
            if part_path.exists():
                log(f"  partial file kept for resume on next run: {part_path}")

    log("")
    if args.dry_run:
        log("Dry run complete; no files were created or downloaded.")
        return 0

    log("Summary:")
    for model in MODELS:
        path = found.get(model.filename)
        if path is not None:
            size = path.stat().st_size
            log(f"  OK      {model.role}: {path} ({size:,} bytes, {human_bytes(size)})")
        else:
            log(f"  MISSING {model.role}: {model.filename} (target: {target_dir / model.filename})")

    if failures:
        log("")
        log("Errors:")
        for failure in failures:
            log(f"  - {failure}")
        return 1

    log("")
    log("All required models are available.")
    log("Service paths:")
    for model in MODELS:
        log(f"  {model.role}: {found[model.filename]}")
    return 0


def is_complete(path: Path, model: Model, expected_size: Optional[int]) -> bool:
    try:
        if not path.is_file():
            return False
        size = path.stat().st_size
    except OSError:
        return False
    if size <= 0:
        return False
    exp = expected_size or model.expected_size
    if exp and size == exp:
        return True
    return size >= model.min_complete_bytes and has_gguf_magic(path)


def shutil_which_curl() -> bool:
    return shutil.which("curl") is not None


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        log("\nInterrupted; partial .part file kept for resume.")
        sys.exit(130)
