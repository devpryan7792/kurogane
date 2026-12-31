"""
Kurogane OS Cartridge Builder.
Compiles declarative appliance recipes into immutable EROFS cartridge images.
"""

import glob
import json
import os
import re
import shutil
import subprocess
import tempfile
from typing import Any, Dict, List, Optional

from . import schema, yaml

_ENV_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_ARCH_GROUP_GIDS = (
    ("wheel", "998"),
    ("audio", "995"),
    ("video", "983"),
    ("input", "992"),
    ("seat", "969"),
    ("kurogane", "1000"),
)
_RUNTIME_USER = "kurogane"
_RUNTIME_UID = "1000"
_RUNTIME_GID = "1000"


def _tar_decompress_flags(archive_path: str) -> List[str]:
    """Select tar decompression flag from archive filename suffix."""
    lower = archive_path.lower()
    if lower.endswith(".zst"):
        return ["--zstd"]
    if lower.endswith(".xz"):
        return ["--xz"]
    if lower.endswith(".gz") or lower.endswith(".tgz"):
        return ["--gzip"]
    if lower.endswith(".bz2") or lower.endswith(".tbz2"):
        return ["--bzip2"]
    if lower.endswith(".tar"):
        return []
    raise ValueError(f"Unsupported archive compression format: {archive_path}")


def _validate_archive_members(archive_path: str, dest_dir: str) -> List[str]:
    """
    Validate all tar archive entries against path traversal, absolute paths,
    special files, and link escapes using Python's tarfile parser (avoiding
    fragile text splitting on `tar -tvf` output). Returns relative paths of
    any SUID/SGID entries so callers strip 0o6000 bits after extraction
    (official Arch packages such as `krb5` ship `usr/bin/ksu` with a setuid bit).
    """
    import tarfile

    dest_real = os.path.realpath(dest_dir)
    symlink_paths: set[str] = set()
    suid_paths: List[str] = []

    try:
        tf = tarfile.open(archive_path, mode="r:*")
    except (tarfile.TarError, OSError) as exc:
        raise RuntimeError(f"Failed inspecting archive '{archive_path}': {exc}") from exc

    with tf:
        for member in tf.getmembers():
            member_path = member.name
            if not member_path:
                continue

            # Normalize leading "./"
            rel_path = member_path
            while rel_path.startswith("./"):
                rel_path = rel_path[2:]

            if rel_path.startswith("/") or "\x00" in rel_path:
                raise ValueError(
                    f"Unsafe absolute or NUL path in archive '{archive_path}': {member_path!r}"
                )

            path_parts = [p for p in rel_path.split("/") if p and p != "."]
            if any(p == ".." for p in path_parts):
                raise ValueError(
                    f"Path traversal ('..') rejected in archive '{archive_path}': {member_path!r}"
                )

            # Reject special files (devices, FIFOs).
            if member.isdev() or member.isfifo():
                raise ValueError(
                    f"Special file (device/FIFO) rejected in archive '{archive_path}': {member_path!r}"
                )
            if member.mode & 0o6000 and path_parts:
                suid_paths.append("/".join(path_parts))

            # Ensure we do not write through an earlier symlink directory inside the archive
            for depth in range(1, len(path_parts)):
                prefix = "/".join(path_parts[:depth])
                if prefix in symlink_paths:
                    raise ValueError(
                        f"Archive '{archive_path}' contains entry '{member_path}' beneath symlink '{prefix}'"
                    )

            if path_parts:
                normalized_rel = "/".join(path_parts)
                joined = os.path.normpath(os.path.join(dest_real, normalized_rel))
                if joined != dest_real and not joined.startswith(dest_real + os.sep):
                    raise ValueError(f"Archive entry escapes staging directory: {member_path!r}")

                if member.islnk():
                    lt = member.linkname
                    while lt.startswith("./"):
                        lt = lt[2:]
                    if "\x00" in lt or lt.startswith("/") or ".." in lt.split("/"):
                        raise ValueError(
                            f"Unsafe hardlink target rejected in archive '{archive_path}': "
                            f"{member_path!r} -> {member.linkname!r}"
                        )
                elif member.issym():
                    symlink_paths.add(normalized_rel)
                    lt = member.linkname
                    if "\x00" in lt:
                        raise ValueError(
                            f"NUL byte in symlink target rejected in '{archive_path}': {member_path!r}"
                        )
                    if not lt.startswith("/"):
                        parent_rel = os.path.dirname(normalized_rel)
                        resolved_target = os.path.normpath(os.path.join(dest_real, parent_rel, lt))
                        if resolved_target != dest_real and not resolved_target.startswith(dest_real + os.sep):
                            raise ValueError(
                                f"Symlink target escapes staging directory in '{archive_path}': "
                                f"{member_path!r} -> {lt!r}"
                            )
    return suid_paths


def _extract_tar_archive_safely(archive_path: str, dest_dir: str) -> None:
    """Validate and safely extract a compressed tar archive into dest_dir, stripping SUID/SGID bits."""
    suid_paths = _validate_archive_members(archive_path, dest_dir)
    flags = _tar_decompress_flags(archive_path)
    tar_cmd = [
        "tar",
        *flags,
        "--no-same-owner",
        "-xf",
        archive_path,
        "-C",
        dest_dir,
        "--exclude=.PKGINFO",
        "--exclude=.BUILDINFO",
        "--exclude=.MTREE",
        "--exclude=.INSTALL",
    ]
    res = subprocess.run(tar_cmd, capture_output=True, text=True)
    if res.returncode != 0:
        detail = (res.stderr or res.stdout or f"exit code {res.returncode}").strip()
        raise RuntimeError(f"Extracting archive '{archive_path}' failed: {detail}")
    if suid_paths:
        import stat
        for rel in suid_paths:
            target = os.path.join(dest_dir, rel)
            try:
                st = os.lstat(target)
                if stat.S_ISREG(st.st_mode) and (st.st_mode & 0o6000):
                    os.chmod(target, stat.S_IMODE(st.st_mode) & ~0o6000)
            except OSError:
                pass


def _write_env_file(env_path: str, env_vars: Dict[str, str]) -> None:
    """Write validated KEY=VALUE pairs safely to /etc/kurogane/env without newline injection."""
    lines: List[str] = []
    for key, val in env_vars.items():
        if not isinstance(key, str) or not _ENV_KEY_RE.match(key):
            raise ValueError(f"Invalid environment variable name: {key!r}")
        if not isinstance(val, str) or any(c in val for c in ("\x00", "\r", "\n")):
            raise ValueError(f"Environment variable '{key}' contains disallowed NUL or newline characters")
        lines.append(f"{key}={val}\n")
    with open(env_path, "w", encoding="utf-8") as f:
        f.writelines(lines)


def _ensure_kurogane_user_and_groups(etc_dir: str, user_shell: str) -> None:
    """Write unified kurogane (UID/GID 1000) passwd, shadow, and Arch-consistent group entries."""
    os.makedirs(etc_dir, exist_ok=True)
    passwd_file = os.path.join(etc_dir, "passwd")
    group_file = os.path.join(etc_dir, "group")
    shadow_file = os.path.join(etc_dir, "shadow")

    user_entry = f"{_RUNTIME_USER}:x:{_RUNTIME_UID}:{_RUNTIME_GID}:Kurogane User:/data:{user_shell}"
    if os.path.isfile(passwd_file):
        with open(passwd_file, "r", encoding="utf-8", errors="ignore") as f:
            lines = f.read().splitlines()
        new_lines: List[str] = []
        found = False
        for line in lines:
            if line.startswith(f"{_RUNTIME_USER}:"):
                parts = line.split(":")
                if len(parts) >= 7:
                    parts[2] = _RUNTIME_UID
                    parts[3] = _RUNTIME_GID
                    parts[5] = "/data"
                    parts[6] = user_shell
                    line = ":".join(parts)
                found = True
            new_lines.append(line)
        if not found:
            new_lines.append(user_entry)
        with open(passwd_file, "w", encoding="utf-8") as f:
            f.write("\n".join(new_lines) + "\n")
    else:
        with open(passwd_file, "w", encoding="utf-8") as f:
            f.write(f"root:x:0:0::/root:{user_shell}\n{user_entry}\n")

    req_groups = dict(_ARCH_GROUP_GIDS)
    existing_groups: set[str] = set()
    group_lines: List[str] = []
    if os.path.isfile(group_file):
        with open(group_file, "r", encoding="utf-8", errors="ignore") as f:
            for raw in f:
                line = raw.rstrip("\n")
                parts = line.split(":")
                if parts and parts[0]:
                    grp_name = parts[0]
                    existing_groups.add(grp_name)
                    if grp_name in req_groups and len(parts) >= 4:
                        members = [m for m in parts[3].split(",") if m]
                        if grp_name != _RUNTIME_USER and _RUNTIME_USER not in members:
                            members.append(_RUNTIME_USER)
                        parts[3] = ",".join(members)
                        line = ":".join(parts)
                group_lines.append(line + "\n")
    else:
        group_lines.append("root:x:0:\n")

    for grp, gid in _ARCH_GROUP_GIDS:
        if grp not in existing_groups:
            members = _RUNTIME_USER if grp != _RUNTIME_USER else ""
            group_lines.append(f"{grp}:x:{gid}:{members}\n")

    with open(group_file, "w", encoding="utf-8") as f:
        f.writelines(group_lines)

    if os.path.isfile(shadow_file):
        with open(shadow_file, "r", encoding="utf-8", errors="ignore") as f:
            content = f.read()
        if not any(line.startswith(f"{_RUNTIME_USER}:") for line in content.splitlines()):
            with open(shadow_file, "a", encoding="utf-8") as f:
                if content and not content.endswith("\n"):
                    f.write("\n")
                f.write(f"{_RUNTIME_USER}:*:19000:0:99999:7:::\n")


def _resolve_package_archives(
    packages: List[str],
    pacman_conf: str,
    db_dir: str,
    cache_dir: str,
) -> List[str]:
    """
    Resolve every declared package in `packages` to exact archive files in `cache_dir`.
    Never globs unrelated cached archives; fails loudly if any package cannot be resolved.
    """
    if not packages:
        return []
    if not os.path.isfile(pacman_conf):
        raise FileNotFoundError(
            f"Pacman configuration missing at {pacman_conf}; cannot resolve packages: {packages}"
        )
    if not shutil.which("pacman"):
        raise RuntimeError("Host 'pacman' command not found; cannot resolve Arch appliance packages.")

    sync_db_dir = os.path.join(db_dir, "sync")
    if not os.path.isdir(sync_db_dir) or not os.listdir(sync_db_dir):
        if not shutil.which("fakeroot"):
            raise RuntimeError("Host 'fakeroot' is required to sync pacman databases without root.")
        print("[kurogane build] Synchronizing pacman repository databases...")
        os.makedirs(db_dir, exist_ok=True)
        res = subprocess.run(
            ["fakeroot", "pacman", "--config", pacman_conf, "--dbpath", db_dir, "-Sy"],
            capture_output=True,
            text=True,
        )
        if res.returncode != 0:
            raise RuntimeError(f"pacman -Sy failed: {(res.stderr or res.stdout).strip()}")

    target_pkgs: List[str] = []
    missing_pkgs: List[str] = []

    for pkg in packages:
        res = subprocess.run(
            ["pacman", "--config", pacman_conf, "--dbpath", db_dir, "-Sp", "--print-format", "%f", pkg],
            capture_output=True,
            text=True,
        )
        if res.returncode != 0 and shutil.which("fakeroot"):
            print(f"[kurogane build] Fetching '{pkg}' via fakeroot pacman...")
            dl = subprocess.run(
                ["fakeroot", "pacman", "--config", pacman_conf, "--dbpath", db_dir, "--cachedir", cache_dir, "-Sw", "--noconfirm", pkg],
                capture_output=True,
                text=True,
            )
            if dl.returncode != 0:
                missing_pkgs.append(pkg)
                continue
            res = subprocess.run(
                ["pacman", "--config", pacman_conf, "--dbpath", db_dir, "-Sp", "--print-format", "%f", pkg],
                capture_output=True,
                text=True,
            )

        if res.returncode != 0:
            missing_pkgs.append(pkg)
            continue

        filenames = [line.strip() for line in res.stdout.splitlines() if line.strip()]
        if not filenames:
            missing_pkgs.append(pkg)
            continue

        absent = [fn for fn in filenames if not os.path.isfile(os.path.join(cache_dir, fn))]
        if absent:
            if not shutil.which("fakeroot"):
                missing_pkgs.append(f"{pkg} (missing cached archives: {', '.join(absent)})")
                continue
            print(f"[kurogane build] Fetching {len(absent)} missing package archive(s) for '{pkg}'...")
            dl = subprocess.run(
                ["fakeroot", "pacman", "--config", pacman_conf, "--dbpath", db_dir, "--cachedir", cache_dir, "-Sw", "--noconfirm", pkg],
                capture_output=True,
                text=True,
            )
            if dl.returncode != 0:
                missing_pkgs.append(pkg)
                continue

        for fn in filenames:
            pkg_path = os.path.join(cache_dir, fn)
            if not os.path.isfile(pkg_path):
                missing_pkgs.append(fn)
            elif pkg_path not in target_pkgs:
                target_pkgs.append(pkg_path)

    if missing_pkgs:
        raise RuntimeError(f"Failed to resolve/download required package(s): {', '.join(missing_pkgs)}")
    return target_pkgs


def _assert_engine_supported(engine: str) -> None:
    if engine == "alpine":
        raise NotImplementedError(
            "runtime.engine 'alpine' is not yet supported by this builder: "
            "local builds target x86_64-unknown-linux-gnu (glibc) only, and apk/musl "
            "rootfs ingestion is not implemented. Use runtime.engine 'arch' or build on a musl toolchain."
        )
    if engine != "arch":
        raise ValueError(f"Unsupported runtime.engine: {engine!r}")


def find_base_image(engine: str, build_dir: str, requested_base: Optional[str] = None) -> str:
    """Locate a valid base EROFS cartridge to derive new appliances from."""
    _assert_engine_supported(engine)

    if requested_base:
        p = os.path.join(build_dir, requested_base) if not os.path.isabs(requested_base) else requested_base
        if os.path.isfile(p) and os.path.getsize(p) > 0:
            return p

    candidates = [
        os.path.join(build_dir, f"cartridge_base_{engine}.img"),
        os.path.join(build_dir, f"cartridge_mousepad_{engine}.img"),
        os.path.join(build_dir, f"cartridge_dillo_{engine}.img"),
        os.path.join(build_dir, "cartridge.img"),
    ]
    for c in candidates:
        if os.path.isfile(c) and os.path.getsize(c) > 0:
            return c

    repo_root = os.path.dirname(os.path.abspath(build_dir))
    rootfs_candidates = [
        "/var/lib/kurogane/rootfs",
        os.path.join(repo_root, "rootfs"),
    ]
    for r in rootfs_candidates:
        real_r = os.path.realpath(r)
        if os.path.isdir(real_r) and os.path.isfile(os.path.join(real_r, "boot", "vmlinuz-linux")):
            base_target = os.path.join(build_dir, f"cartridge_base_{engine}.img")
            tmp_target = f"{base_target}.tmp.{os.getpid()}"
            print(f"[kurogane build] Pre-built base cartridge missing, but base rootfs detected at {real_r}.")
            print(f"[kurogane build] Auto-compiling initial base cartridge: {base_target}...")
            os.makedirs(build_dir, exist_ok=True)
            try:
                res = subprocess.run(
                    ["mkfs.erofs", "--all-root", "-zlz4hc,12", tmp_target, real_r],
                    capture_output=True,
                    text=True,
                )
                if res.returncode != 0:
                    detail = (res.stderr or res.stdout or f"exit code {res.returncode}").strip()
                    raise RuntimeError(f"mkfs.erofs failed compiling base rootfs '{real_r}': {detail}")
                os.replace(tmp_target, base_target)
            finally:
                if os.path.exists(tmp_target):
                    try:
                        os.unlink(tmp_target)
                    except OSError:
                        pass
            return base_target

    raise FileNotFoundError(
        f"No base cartridge found for engine '{engine}' in {build_dir}. "
        f"To bootstrap Kurogane OS on a fresh clone, run 'sudo ./scripts/bootstrap_base_rootfs.sh' "
        f"(or place a pre-built base cartridge into build/)."
    )


def _find_cached_dep_archive(cache_dir: str, pkg_prefix: str) -> Optional[str]:
    pattern = os.path.join(cache_dir, f"{pkg_prefix}-[0-9]*.pkg.tar.*")
    matches = sorted(glob.glob(pattern))
    return matches[-1] if matches else None


def build_appliance(
    recipe_path: str,
    output_path: Optional[str] = None,
    compositor_override: Optional[str] = None,
) -> str:
    """Compile an appliance recipe into an immutable EROFS cartridge image rootlessly."""
    recipe_path = os.path.abspath(recipe_path)
    if not os.path.isfile(recipe_path):
        raise FileNotFoundError(f"Recipe not found: {recipe_path}")

    print(f"[kurogane build] Loading recipe: {os.path.basename(recipe_path)}")
    data = yaml.load(recipe_path)
    manifest = schema.validate_manifest(data)

    app_name = manifest["appliance"]["name"]
    engine = manifest["runtime"]["engine"]
    _assert_engine_supported(engine)

    compositor = schema.validate_compositor_override(manifest, compositor_override)
    proxy_backend = manifest["display"].get("proxy_backend", "cage")
    display_entry = manifest["display"]["entrypoint"]
    args = manifest["display"].get("args", [])
    packages = manifest["runtime"].get("packages", [])

    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
    build_dir = os.path.join(repo_root, "build")
    cache_dir = os.path.join(build_dir, "cache")
    stages_dir = os.path.join(repo_root, "stages")

    if not output_path:
        output_path = os.path.join(build_dir, f"cartridge_{app_name}_{engine}.img")
    else:
        output_path = os.path.abspath(output_path)

    os.makedirs(os.path.dirname(output_path), exist_ok=True)
    os.makedirs(cache_dir, exist_ok=True)

    print("=" * 60)
    print(f"[kurogane build] Compiling: {app_name} v{manifest['appliance']['version']}")
    print(f"[kurogane build] Runtime: {engine} | Target: {os.path.basename(output_path)}")
    print(f"[kurogane build] Entrypoint: {display_entry} {' '.join(args)}")
    print("=" * 60)

    # Step 1: Locate base image and extract rootlessly
    base_requested = manifest["runtime"].get("base_image")
    base_img = find_base_image(engine, build_dir, base_requested)
    print(f"[1/5] Extracting base image ({os.path.basename(base_img)}) via fsck.erofs...")
    staging_dir = tempfile.mkdtemp(prefix=f".staging_{app_name}_", dir=build_dir)

    try:
        extract_cmd = ["fsck.erofs"]
        if os.geteuid() != 0:
            extract_cmd.append("--no-preserve")
        extract_cmd.extend([f"--extract={staging_dir}", base_img])
        res = subprocess.run(extract_cmd, capture_output=True, text=True)
        if res.returncode != 0:
            raise RuntimeError(f"Base extraction failed: {res.stderr.strip()}")

        subprocess.run(["chmod", "-R", "u+w", staging_dir], check=True)

        # Step 2: Ingest ALL declared runtime.packages (never skip because entrypoint already exists)
        print(f"[2/5] Ingesting declared packages: {packages}...")
        pacman_conf = os.path.join(build_dir, "pacman.conf")
        db_dir = os.path.join(build_dir, "pacman_db")
        if packages:
            target_pkgs = _resolve_package_archives(packages, pacman_conf, db_dir, cache_dir)
            print(f"[kurogane build] Unpacking {len(target_pkgs)} package archive(s) into appliance rootfs...")
            for pkg in target_pkgs:
                _extract_tar_archive_safely(pkg, staging_dir)

        # Configure target Wayland compositor
        if compositor == "cage":
            print("[kurogane build] Compositor: 'cage' (Dedicated Single-App Kiosk)")
        elif compositor == "proxy":
            print(f"[kurogane build] Compositor: 'proxy' (backend: '{proxy_backend}')")
        elif compositor == "dwl":
            print("[kurogane build] Compositor: 'dwl' (Ultra-Lean C-Based Dynamic Tiling)")
            dwl_candidates = [
                os.path.join(build_dir, "dwl"),
                os.path.expanduser("~/.local/bin/dwl"),
                shutil.which("dwl") or "",
            ]
            dwl_found = False
            for cand in dwl_candidates:
                if cand and os.path.isfile(cand):
                    dest = os.path.join(staging_dir, "usr", "bin", "dwl")
                    os.makedirs(os.path.dirname(dest), exist_ok=True)
                    shutil.copy2(cand, dest)
                    os.chmod(dest, 0o755)
                    dwl_found = True
                    print(f"[kurogane build] Installed dwl compositor from {cand}")
                    break
            if not dwl_found:
                raise FileNotFoundError("dwl compositor binary not found in build/dwl or ~/.local/bin/dwl")
            for dep_pkg in ("wlroots0.20", "libliftoff", "libdisplay-info"):
                match = _find_cached_dep_archive(cache_dir, dep_pkg)
                if match:
                    _extract_tar_archive_safely(match, staging_dir)
        elif compositor == "labwc":
            print("[kurogane build] Compositor: 'labwc' (Stacking/Floating Window Manager)")
            for dep_pkg in ("labwc", "wlroots0.20", "cairo", "pango", "libinput", "libsfdo", "libxml2", "librsvg", "libpng"):
                match = _find_cached_dep_archive(cache_dir, dep_pkg)
                if match:
                    _extract_tar_archive_safely(match, staging_dir)
            labwc_cfg_dir = os.path.join(staging_dir, "etc", "xdg", "labwc")
            os.makedirs(labwc_cfg_dir, exist_ok=True)
            autostart_lines = ["#!/bin/sh"]
            if display_entry not in ("/usr/bin/labwc", "/usr/bin/workstation-session"):
                import shlex
                quoted_entry = " ".join(shlex.quote(tok) for tok in [display_entry, *args])
                autostart_lines.append(f"{quoted_entry} &")
            else:
                if os.path.exists(os.path.join(staging_dir, "usr", "bin", "foot")) or "foot" in packages:
                    autostart_lines.append("foot &")
                if any(b in packages for b in ("chromium", "firefox", "dillo")):
                    autostart_lines.append("/usr/bin/kurogane-browser &")
            with open(os.path.join(labwc_cfg_dir, "autostart"), "w", encoding="utf-8") as f:
                f.write("\n".join(autostart_lines) + "\n")
            os.chmod(os.path.join(labwc_cfg_dir, "autostart"), 0o755)
            menu_src = os.path.join(stages_dir, "labwc-menu.xml")
            if os.path.isfile(menu_src):
                shutil.copy2(menu_src, os.path.join(labwc_cfg_dir, "menu.xml"))
                os.chmod(os.path.join(labwc_cfg_dir, "menu.xml"), 0o644)
            rc_src = os.path.join(stages_dir, "labwc-rc.xml")
            if os.path.isfile(rc_src):
                shutil.copy2(rc_src, os.path.join(labwc_cfg_dir, "rc.xml"))
                os.chmod(os.path.join(labwc_cfg_dir, "rc.xml"), 0o644)
            user_labwc_dir = os.path.join(staging_dir, "home", _RUNTIME_USER, ".config", "labwc")
            os.makedirs(user_labwc_dir, exist_ok=True)
            for f_name in ("autostart", "menu.xml", "rc.xml"):
                src_f = os.path.join(labwc_cfg_dir, f_name)
                if os.path.isfile(src_f):
                    shutil.copy2(src_f, os.path.join(user_labwc_dir, f_name))
            print("[kurogane build] Installed Kurogane Stacking Desktop configuration (/etc/xdg/labwc)")
            if display_entry in ("/usr/bin/labwc", "/usr/bin/workstation-session") or not os.path.exists(
                os.path.join(staging_dir, display_entry.lstrip("/"))
            ):
                display_entry = "/usr/bin/labwc"
        elif compositor == "sway":
            print("[kurogane build] Compositor: 'sway' (i3-Compatible Tiling Window Manager)")
            for dep_pkg in ("sway", "wlroots0.20", "cairo", "pango", "libinput", "xcb-util-wm"):
                match = _find_cached_dep_archive(cache_dir, dep_pkg)
                if match:
                    _extract_tar_archive_safely(match, staging_dir)
            sway_cfg_src = os.path.join(stages_dir, "sway-config")
            sway_cfg_dir = os.path.join(staging_dir, "etc", "kurogane")
            os.makedirs(sway_cfg_dir, exist_ok=True)
            sway_cfg_dest = os.path.join(sway_cfg_dir, "sway.conf")
            if os.path.isfile(sway_cfg_src):
                shutil.copy2(sway_cfg_src, sway_cfg_dest)
                os.chmod(sway_cfg_dest, 0o644)
                print("[kurogane build] Installed Kurogane i3/sway configuration to /etc/kurogane/sway.conf")
            if display_entry in ("/usr/bin/sway", "/usr/bin/workstation-session") or not os.path.exists(
                os.path.join(staging_dir, display_entry.lstrip("/"))
            ):
                display_entry = "/usr/bin/sway"

        # Step 3: Inject Rust kurogane-init
        print("[3/5] Compiling and Installing Rust kurogane-init as /init...")
        init_crate = os.path.join(repo_root, "crates", "kurogane-init")
        subprocess.run(["cargo", "build", "--release"], cwd=init_crate, check=True)

        compiled_bin = os.path.join(init_crate, "target", "release", "kurogane-init")
        shutil.copy2(compiled_bin, os.path.join(staging_dir, "init"))
        os.chmod(os.path.join(staging_dir, "init"), 0o755)

        session_script = os.path.join(stages_dir, "workstation-session")
        if os.path.isfile(session_script):
            dest_session = os.path.join(staging_dir, "usr", "bin", "workstation-session")
            os.makedirs(os.path.dirname(dest_session), exist_ok=True)
            shutil.copy2(session_script, dest_session)
            os.chmod(dest_session, 0o755)

        for mountpoint in ("data", "run", "tmp", "dev", "proc", "sys", "mnt"):
            os.makedirs(os.path.join(staging_dir, mountpoint), exist_ok=True)

        # Step 4: Configure appliance entrypoint and unified /etc/kurogane/ layout
        print("[4/5] Baking configuration & system symlinks...")
        cfg_dir = os.path.join(staging_dir, "etc", "kurogane")
        os.makedirs(cfg_dir, exist_ok=True)
        with open(os.path.join(cfg_dir, "entrypoint"), "w", encoding="utf-8") as f:
            f.write(display_entry + "\n")
        with open(os.path.join(cfg_dir, "compositor"), "w", encoding="utf-8") as f:
            f.write(compositor + "\n")
        if compositor == "proxy":
            with open(os.path.join(cfg_dir, "proxy_backend"), "w", encoding="utf-8") as f:
                f.write(proxy_backend + "\n")
        with open(os.path.join(cfg_dir, "args"), "w", encoding="utf-8") as f:
            f.write("\n".join(args) + ("\n" if args else ""))
        mem_spec = manifest.get("hardware", {}).get("memory")
        if isinstance(mem_spec, str) and mem_spec.strip():
            with open(os.path.join(cfg_dir, "memory"), "w", encoding="utf-8") as f:
                f.write(mem_spec.strip() + "\n")
        disp_mode = manifest.get("display", {}).get("mode", "desktop")
        with open(os.path.join(cfg_dir, "mode"), "w", encoding="utf-8") as f:
            f.write(disp_mode + "\n")
        quota = manifest.get("storage", {}).get("quota", "256M")
        with open(os.path.join(cfg_dir, "quota"), "w", encoding="utf-8") as f:
            f.write(quota + "\n")
        storage_mode = manifest.get("storage", {}).get("mode", "persistent")
        with open(os.path.join(cfg_dir, "storage_mode"), "w", encoding="utf-8") as f:
            f.write(storage_mode + "\n")
        accel_mode = manifest.get("hardware", {}).get("acceleration", "auto")
        with open(os.path.join(cfg_dir, "acceleration"), "w", encoding="utf-8") as f:
            f.write(accel_mode + "\n")
        env_vars = manifest["runtime"].get("environment", {})
        if env_vars:
            _write_env_file(os.path.join(cfg_dir, "env"), env_vars)

        for conf_name in ("resolv.conf", "asound.conf"):
            link_path = os.path.join(staging_dir, "etc", conf_name)
            try:
                if os.path.islink(link_path) or os.path.exists(link_path):
                    os.unlink(link_path)
                os.symlink(f"/run/{conf_name}", link_path)
            except OSError:
                pass

        dhcpcd_conf = os.path.join(staging_dir, "etc", "dhcpcd.conf")
        try:
            with open(dhcpcd_conf, "a", encoding="utf-8") as f:
                f.write("\nnohook resolv.conf\n")
        except OSError:
            pass

        etc_dir = os.path.join(staging_dir, "etc")
        user_shell = "/bin/bash"
        if not os.path.exists(os.path.join(staging_dir, "bin", "bash")) and not os.path.exists(
            os.path.join(staging_dir, "usr", "bin", "bash")
        ):
            user_shell = "/bin/sh"
        _ensure_kurogane_user_and_groups(etc_dir, user_shell)

        usr_bin = os.path.join(staging_dir, "usr", "bin")
        os.makedirs(usr_bin, exist_ok=True)
        fastfetch_path = os.path.join(usr_bin, "fastfetch")
        fastfetch_content = """#!/bin/sh
CYAN='\\033[0;36m'
BOLD='\\033[1m'
NC='\\033[0m'

UPTIME=$(cut -d' ' -f1 /proc/uptime 2>/dev/null || echo "?")
MEM_TOTAL=$(free -h 2>/dev/null | awk '/^Mem:/ {print $2}')
MEM_USED=$(free -h 2>/dev/null | awk '/^Mem:/ {print $3}')
MEM_AVAIL=$(free -h 2>/dev/null | awk '/^Mem:/ {print $NF}')
COMP=$(cat /etc/kurogane/compositor 2>/dev/null || echo "Wayland")

cat << 'EOF'
 _  ___   _ ____   ___   ____    _    _   _ _____
| |/ / | | |  _ \\ / _ \\ / ___|  / \\  | \\ | | ____|
| ' /| | | | |_) | | | | |  _  / _ \\ |  \\| |  _|
| . \\| |_| |  _ <| |_| | |_| |/ ___ \\| |\\  | |___
|_|\\_\\\\___/|_| \\_\\\\___/ \\____/_/   \\_\\_| \\_|_____|
EOF
printf "${CYAN}${BOLD}OS:${NC}         Kurogane OS (Immutable EROFS Appliance)\\n"
printf "${CYAN}${BOLD}Kernel:${NC}     %s (%s)\\n" "$(uname -r)" "$(uname -m)"
printf "${CYAN}${BOLD}Compositor:${NC} %s\\n" "${COMP}"
printf "${CYAN}${BOLD}Uptime:${NC}     %ss\\n" "${UPTIME}"
printf "${CYAN}${BOLD}Memory:${NC}     %s / %s (Available: %s)\\n" "${MEM_USED}" "${MEM_TOTAL}" "${MEM_AVAIL}"
printf "${CYAN}${BOLD}Storage:${NC}    Read-Only EROFS + /data\\n"
printf "${CYAN}${BOLD}Shell:${NC}      %s\\n\\n" "${SHELL:-/bin/sh}"
"""
        with open(fastfetch_path, "w", encoding="utf-8") as f:
            f.write(fastfetch_content)
        os.chmod(fastfetch_path, 0o755)
        kurogane_fetch = os.path.join(usr_bin, "kurogane-fetch")
        if not os.path.exists(kurogane_fetch):
            try:
                os.symlink("fastfetch", kurogane_fetch)
            except OSError:
                pass

        browser_wrapper_path = os.path.join(usr_bin, "kurogane-browser")
        browser_wrapper = """#!/bin/sh
if [ -x /usr/bin/chromium ]; then
    DATA_DIR="/data/chromium"
    [ ! -d /data ] && DATA_DIR="/tmp/chromium"
    mkdir -p "$DATA_DIR" 2>/dev/null || true
    HAS_ARGS=$#
    set -- \
        --ozone-platform=wayland \
        --enable-features=UseOzonePlatform \
        --disable-quic \
        --disable-accelerated-video-decode \
        --alsa-output-device=default \
        --alsa-input-device=default \
        --no-first-run \
        --no-default-browser-check \
        --user-data-dir="$DATA_DIR" \
        "$@"
    if grep -q "kurogane.virgl=1" /proc/cmdline 2>/dev/null || { [ -e /dev/dri/renderD128 ] && [ ! -e /sys/module/virtio_gpu ]; }; then
        set -- --enable-gpu-rasterization --ignore-gpu-blocklist "$@"
    else
        set -- --disable-gpu --disable-gpu-watchdog "$@"
    fi
    if [ "$HAS_ARGS" -eq 0 ]; then
        exec /usr/bin/chromium "$@" "https://duckduckgo.com"
    fi
    exec /usr/bin/chromium "$@"
elif [ -x /usr/bin/firefox ]; then
    exec /usr/bin/firefox "${@:-https://duckduckgo.com}"
elif [ -x /usr/bin/dillo ]; then
    exec /usr/bin/dillo "${@:-https://duckduckgo.com}"
fi
"""
        with open(browser_wrapper_path, "w", encoding="utf-8") as f:
            f.write(browser_wrapper)
        os.chmod(browser_wrapper_path, 0o755)

        media_wrapper_path = os.path.join(usr_bin, "kurogane-media")
        media_wrapper = """#!/bin/sh
if [ -x /usr/bin/mpv ]; then
    exec /usr/bin/mpv --player-operation-mode=pseudo-gui --idle=yes "$@"
elif [ -x /usr/bin/vlc ]; then
    exec /usr/bin/vlc "$@"
fi
"""
        with open(media_wrapper_path, "w", encoding="utf-8") as f:
            f.write(media_wrapper)
        os.chmod(media_wrapper_path, 0o755)

        status_path = os.path.join(usr_bin, "kurogane-status")
        status_content = """#!/bin/sh
while true; do
    if [ -r /proc/meminfo ]; then
        total_kb=$(awk '/MemTotal:/ {print $2}' /proc/meminfo 2>/dev/null || echo 0)
        avail_kb=$(awk '/MemAvailable:/ {print $2}' /proc/meminfo 2>/dev/null || echo 0)
        if [ "$total_kb" -gt 0 ]; then
            used_mb=$(( (total_kb - avail_kb) / 1024 ))
            total_mb=$(( total_kb / 1024 ))
            RAM_STR="${used_mb}M/${total_mb}M"
        else
            RAM_STR="0M/0M"
        fi
    else
        RAM_STR="0M/0M"
    fi
    TIME=$(date '+%H:%M' 2>/dev/null || echo "--:--")
    echo "Alt+d: Menu | Alt+Enter: Term | Alt+w: Web | Alt+m: Media | RAM: ${RAM_STR} | ${TIME}"
    sleep 5
done
"""
        with open(status_path, "w", encoding="utf-8") as f:
            f.write(status_content)
        os.chmod(status_path, 0o755)

        # Appliance Package Guard (no passwordless setuid sudo wrapper is ever built or installed)
        pacman_bin = os.path.join(usr_bin, "pacman")
        pacman_real = os.path.join(usr_bin, "pacman.real")
        if os.path.isfile(pacman_bin) and not os.path.isfile(pacman_real):
            os.rename(pacman_bin, pacman_real)
            pacman_wrapper = """#!/bin/bash
REAL_PACMAN="/usr/bin/pacman.real"

if [[ "$1" =~ ^-[QVh] || "$1" == "--version" || "$1" == "--help" ]]; then
    if [[ -x "$REAL_PACMAN" ]]; then
        exec "$REAL_PACMAN" "$@"
    fi
fi

cat << 'NOTICE'
======================================================================
                 KUROGANE OS — IMMUTABLE APPLIANCE
======================================================================
 This cartridge is an immutable read-only appliance.
 Direct runtime package installation is disabled by design.

 To add packages permanently:
 1. Add desired packages to your recipe YAML under runtime.packages.
 2. Rebuild the cartridge: ./kurogane build recipes/<recipe>.yaml
======================================================================
NOTICE
exit 1
"""
            with open(pacman_bin, "w", encoding="utf-8") as f:
                f.write(pacman_wrapper)
            os.chmod(pacman_bin, 0o755)
            usr_local_bin = os.path.join(staging_dir, "usr", "local", "bin")
            os.makedirs(usr_local_bin, exist_ok=True)
            with open(os.path.join(usr_local_bin, "pacman"), "w", encoding="utf-8") as f:
                f.write(pacman_wrapper)
            os.chmod(os.path.join(usr_local_bin, "pacman"), 0o755)
            print("[kurogane build] Injected Kurogane Appliance Package Guard for pacman")

        # Install Kurogane session utilities (staged with both kurogane-* names)
        util_map = {
            "cartilage-menu": "kurogane-menu",
            "cartilage-stress": "kurogane-stress",
            "cartilage-session-term": "kurogane-session-term",
            "cartilage-anti-void": "kurogane-anti-void",
        }
        for src_name, dst_name in util_map.items():
            src_util = os.path.join(stages_dir, src_name)
            if os.path.isfile(src_util):
                shutil.copy2(src_util, os.path.join(usr_bin, dst_name))
                os.chmod(os.path.join(usr_bin, dst_name), 0o755)

        foot_dir = os.path.join(staging_dir, "etc", "xdg", "foot")
        os.makedirs(foot_dir, exist_ok=True)
        with open(os.path.join(foot_dir, "foot.ini"), "w", encoding="utf-8") as f:
            f.write(
                "[main]\nfont=monospace:size=11\npad=12x12\nshell=/bin/bash\n\n"
                "[cursor]\nstyle=block\nblink=yes\n\n"
                "[colors-dark]\nalpha=0.95\nbackground=1a1b26\nforeground=c0caf5\n"
            )

        home_dir = os.path.join(staging_dir, "home", _RUNTIME_USER)
        os.makedirs(home_dir, exist_ok=True)
        bashrc_path = os.path.join(home_dir, ".bashrc")
        bashrc_content = """# Kurogane OS user environment
export PS1='\\[\\033[01;34m\\]kurogane@os\\[\\033[00m\\]:\\[\\033[01;36m\\]\\w\\[\\033[00m\\]\\$ '
export TERM=foot
alias ll='ls -la --color=auto'
alias ls='ls --color=auto'
alias fastfetch='/usr/bin/fastfetch'
alias browser='/usr/bin/kurogane-browser'
alias menu='/usr/bin/kurogane-menu'
alias stress='/usr/bin/kurogane-stress'

if [[ $- == *i* ]]; then
    /usr/bin/fastfetch
fi
"""
        with open(bashrc_path, "w", encoding="utf-8") as f:
            f.write(bashrc_content)
        skel_dir = os.path.join(staging_dir, "etc", "skel")
        os.makedirs(skel_dir, exist_ok=True)
        try:
            shutil.copy2(bashrc_path, os.path.join(skel_dir, ".bashrc"))
        except OSError:
            pass

        for doc_dir in (
            os.path.join(staging_dir, "usr", "share", "doc"),
            os.path.join(staging_dir, "usr", "share", "man"),
        ):
            shutil.rmtree(doc_dir, ignore_errors=True)

        subprocess.run(["chmod", "-R", "u+rwX", staging_dir], check=True)

        # Step 5: Compile EROFS
        print(f"[5/5] Compiling immutable EROFS image: {os.path.basename(output_path)}...")
        temp_out = output_path + ".tmp"
        if os.path.exists(temp_out):
            os.remove(temp_out)
        mkfs_res = subprocess.run(
            ["mkfs.erofs", "--all-root", "-zlz4hc,12", temp_out, staging_dir],
            capture_output=True,
            text=True,
        )
        if mkfs_res.returncode != 0:
            detail = (mkfs_res.stderr or mkfs_res.stdout or f"exit code {mkfs_res.returncode}").strip()
            raise RuntimeError(f"mkfs.erofs failed: {detail}")
        os.replace(temp_out, output_path)

        # Step 6: Real dm-verity Merkle tree via veritysetup
        verity_meta = compute_verity_merkle_tree(output_path)
        print(
            f"[kurogane build] [VERITY] dm-verity root hash: {verity_meta['root_hash']} "
            f"(hash_offset={verity_meta['hash_offset']})"
        )

        size_mb = os.path.getsize(output_path) // (1024 * 1024)
        print(f"[SUCCESS] Cartridge compiled successfully: {output_path} ({size_mb} MiB)")
        return output_path
    finally:
        subprocess.run(["chmod", "-R", "u+w", staging_dir], stderr=subprocess.DEVNULL)
        shutil.rmtree(staging_dir, ignore_errors=True)


def compute_verity_merkle_tree(image_path: str, block_size: int = 4096, salt_hex: str = "") -> Dict[str, Any]:
    """
    Generate a real dm-verity superblock and SHA-256 Merkle hash tree appended to
    `image_path` at `hash_offset` using `veritysetup format`, and write `.verity.json`.
    Raises RuntimeError if `veritysetup` is unavailable or fails, and ValueError on 0-byte images.
    """
    if not os.path.isfile(image_path):
        raise FileNotFoundError(f"Image not found: {image_path}")
    file_size = os.path.getsize(image_path)
    if file_size <= 0:
        raise ValueError(f"Cannot compute dm-verity metadata for empty image: {image_path}")
    if block_size < 512 or (block_size & (block_size - 1)) != 0:
        raise ValueError(f"dm-verity block_size must be a power of 2 >= 512, got {block_size}")

    veritysetup_bin = shutil.which("veritysetup")
    if not veritysetup_bin:
        raise RuntimeError(
            "veritysetup binary not found; cannot generate a real dm-verity hash tree. "
            "Install cryptsetup/veritysetup to enable dm-verity image signing."
        )

    data_blocks = (file_size + block_size - 1) // block_size
    hash_offset = data_blocks * block_size

    # Pad image to exact block boundary so data blocks and hash tree align cleanly
    if file_size < hash_offset:
        with open(image_path, "ab") as f:
            f.truncate(hash_offset)

    cmd = [
        veritysetup_bin,
        "format",
        "--data-block-size",
        str(block_size),
        "--hash-block-size",
        str(block_size),
        "--data-blocks",
        str(data_blocks),
        "--hash-offset",
        str(hash_offset),
    ]
    if salt_hex:
        bytes.fromhex(salt_hex)  # validate hex early
        cmd.extend(["--salt", salt_hex])
    cmd.extend([image_path, image_path])

    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        detail = (res.stderr or res.stdout or f"exit code {res.returncode}").strip()
        raise RuntimeError(f"veritysetup format failed: {detail}")

    parsed: Dict[str, str] = {}
    for line in res.stdout.splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            parsed[k.strip().lower()] = v.strip()

    root_hash = parsed.get("root hash", "")
    if not re.match(r"^[0-9a-fA-F]{64}$", root_hash):
        raise RuntimeError(f"veritysetup format did not emit a valid 64-hex root hash: {res.stdout!r}")

    meta: Dict[str, Any] = {
        "format": "dm-verity",
        "root_hash": root_hash,
        "hash_offset": hash_offset,
        "data_blocks": int(parsed.get("data blocks", str(data_blocks))),
        "data_block_size": int(parsed.get("data block size", str(block_size)).split()[0]),
        "hash_block_size": int(parsed.get("hash block size", str(block_size)).split()[0]),
        "salt": parsed.get("salt", salt_hex),
    }
    manifest_path = image_path + ".verity.json"
    with open(manifest_path, "w", encoding="utf-8") as f:
        json.dump(meta, f, indent=2)
    return meta
