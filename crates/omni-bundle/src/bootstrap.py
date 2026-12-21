"""Self-contained runtime bootstrapper embedded in `omni bundle` executables."""

from __future__ import annotations

import code
import json
import os
import pathlib
import runpy
import shutil
import stat
import sys
import tempfile
import zipfile


def _archive_path() -> pathlib.Path:
    # `__file__` inside a zipapp points to `<archive.pyz>/__main__.py`.
    return pathlib.Path(__file__).resolve().parent


def _load_metadata(zf: zipfile.ZipFile) -> dict:
    with zf.open("_omni_bundle_meta.json") as fh:
        return json.loads(fh.read().decode("utf-8"))


def _cache_root() -> pathlib.Path:
    override = os.environ.get("OMNI_BUNDLE_ROOT")
    if override:
        return pathlib.Path(override).expanduser()
    xdg = os.environ.get("XDG_CACHE_HOME")
    if xdg:
        return pathlib.Path(xdg).expanduser() / "omni" / "bundles"
    return pathlib.Path.home() / ".cache" / "omni" / "bundles"


def _safe_bundle_segment(raw: str) -> str:
    if not raw or raw in (".", "..") or "/" in raw or "\\" in raw or "\x00" in raw:
        raise ValueError(f"Unsafe bundle metadata name: {raw!r}")
    return raw


def _safe_extract_dest(staging_site: pathlib.Path, rel: str) -> pathlib.Path:
    if not rel or "\\" in rel or "\x00" in rel or rel.startswith("/"):
        raise ValueError(f"Unsafe archive member path: {rel!r}")
    rel_path = pathlib.PurePosixPath(rel)
    if rel_path.is_absolute() or any(part in ("", ".", "..") for part in rel_path.parts):
        raise ValueError(f"Archive member escapes bundle root: {rel!r}")
    if ":" in rel_path.parts[0]:
        raise ValueError(f"Drive-qualified archive member path rejected: {rel!r}")
    dest = staging_site.joinpath(*rel_path.parts)
    resolved_root = staging_site.resolve()
    resolved_dest = dest.resolve()
    if resolved_dest != resolved_root and resolved_root not in resolved_dest.parents:
        raise ValueError(f"Archive member escapes staging directory: {rel!r}")
    return dest


def _is_trusted_owned_dir(path: pathlib.Path) -> bool:
    try:
        st = os.lstat(path)
    except OSError:
        return False
    if not stat.S_ISDIR(st.st_mode):
        return False
    if hasattr(os, "getuid") and st.st_uid != os.getuid():
        return False
    if hasattr(os, "getuid") and (st.st_mode & 0o022) != 0:
        return False
    return True


def _extract_site_packages(archive: pathlib.Path, meta: dict) -> pathlib.Path:
    bundle_name = _safe_bundle_segment(str(meta.get("name", "bundle")))
    digest = _safe_bundle_segment(str(meta.get("content_sha256", "unknown"))[:16])
    cache_root = _cache_root()
    cache_root.mkdir(parents=True, exist_ok=True, mode=0o700)
    if hasattr(os, "getuid"):
        st_root = os.lstat(cache_root)
        if not stat.S_ISDIR(st_root.st_mode) or st_root.st_uid != os.getuid() or (st_root.st_mode & 0o022) != 0:
            raise PermissionError(
                f"Refusing to use untrusted or shared-writable bundle cache directory `{cache_root}`"
            )

    target = cache_root / f"{bundle_name}-{digest}"
    sentinel = target / ".omni_complete"
    site_dir = target / "site-packages"

    if (
        _is_trusted_owned_dir(target)
        and _is_trusted_owned_dir(site_dir)
        and not sentinel.is_symlink()
        and sentinel.is_file()
    ):
        return site_dir

    staging = pathlib.Path(
        tempfile.mkdtemp(prefix=f".{bundle_name}-{digest}.", dir=str(cache_root))
    )
    staging_site = staging / "site-packages"
    staging_site.mkdir(mode=0o700, parents=True, exist_ok=True)

    try:
        with zipfile.ZipFile(archive, "r") as zf:
            prefix = "site-packages/"
            for info in zf.infolist():
                if not info.filename.startswith(prefix) or info.is_dir():
                    continue
                rel = info.filename[len(prefix):]
                dest = _safe_extract_dest(staging_site, rel)
                dest.parent.mkdir(parents=True, exist_ok=True)
                with zf.open(info, "r") as src, open(dest, "wb") as dst:
                    shutil.copyfileobj(src, dst)
                unix_mode = info.external_attr >> 16
                if unix_mode & 0o111:
                    os.chmod(dest, unix_mode & 0o777)

        (staging / ".omni_complete").write_text(digest + "\n", encoding="utf-8")
        try:
            os.replace(staging, target)
        except OSError:
            shutil.rmtree(staging, ignore_errors=True)
            if not sentinel.is_file():
                raise
    except Exception:
        shutil.rmtree(staging, ignore_errors=True)
        raise

    return site_dir


def _invoke_entry_point(entry_point: str) -> int:
    module_name, sep, attr_path = entry_point.partition(":")
    if not sep or not module_name or not attr_path:
        raise ValueError(f"Invalid entry point {entry_point!r}; expected 'module:callable'")
    module = __import__(module_name, fromlist=["__name__"])
    target = module
    for part in attr_path.split("."):
        target = getattr(target, part)
    result = target()
    if isinstance(result, int):
        return result
    return 0


def _main() -> int:
    archive = _archive_path()
    with zipfile.ZipFile(archive, "r") as zf:
        meta = _load_metadata(zf)

    mode = meta.get("mode", "shiv")
    if mode == "zipapp":
        site_path = str(archive / "site-packages")
    else:
        site_path = str(_extract_site_packages(archive, meta))

    if site_path not in sys.path:
        sys.path.insert(0, site_path)

    entry_point = meta.get("entry_point")
    if entry_point is not None:
        return _invoke_entry_point(str(entry_point))

    script_rel = meta.get("script")
    if script_rel is not None:
        script_rel = _safe_bundle_segment(str(script_rel))
        if mode == "zipapp":
            with zipfile.ZipFile(archive, "r") as zf:
                source = zf.read(f"site-packages/{script_rel}")
            code_obj = compile(source, f"{archive}/site-packages/{script_rel}", "exec")
            globals_dict = {"__name__": "__main__", "__file__": f"{archive}/site-packages/{script_rel}"}
            exec(code_obj, globals_dict)
            return 0
        runpy.run_path(str(pathlib.Path(site_path) / script_rel), run_name="__main__")
        return 0

    if len(sys.argv) > 1:
        script_arg = sys.argv.pop(1)
        runpy.run_path(script_arg, run_name="__main__")
        return 0

    code.interact(banner=f"omni bundle ({meta.get('name', 'python')})")
    return 0


if __name__ == "__main__":
    raise SystemExit(_main())
