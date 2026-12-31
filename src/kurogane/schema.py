"""
Schema Validator for Kurogane appliance manifests.
Matches spec/kurogane.schema.json strictly without mutating caller dicts.
"""

import copy
import json
import os
import re
from typing import Any, Dict, Optional

ALLOWED_COMPOSITORS = ("cage", "labwc", "sway", "dwl", "proxy", "none")
ALLOWED_PROXY_BACKENDS = ("cage", "labwc", "sway", "dwl")
ALLOWED_ENGINES = ("alpine", "arch")
ALLOWED_DISPLAY_MODES = ("desktop", "kiosk")
ALLOWED_STORAGE_MODES = ("ephemeral", "persistent", "host-access")
ALLOWED_ACCEL_MODES = ("auto", "virtio-gpu", "intel", "amd", "software")

_APP_NAME_RE = re.compile(r"\A[a-z0-9_-]+\Z")
_ENV_KEY_RE = re.compile(r"\A[A-Za-z_][A-Za-z0-9_]*\Z")
_QUOTA_RE = re.compile(r"\A[1-9][0-9]*[KMGkmg]?\Z")
_MEMORY_RE = re.compile(r"\A[1-9][0-9]*[MGmg]?\Z")
_MOUNT_POINT_RE = re.compile(r"\A/[^\x00\r\n]*\Z")


def get_schema_path() -> str:
    """Locate spec/kurogane.schema.json."""
    candidates = [
        os.path.join(os.path.dirname(__file__), "..", "..", "spec", "kurogane.schema.json"),
        os.path.join(os.getcwd(), "spec", "kurogane.schema.json"),
        "/usr/share/kurogane/spec/kurogane.schema.json",
    ]
    for p in candidates:
        if os.path.isfile(p):
            return os.path.abspath(p)
    return "spec/kurogane.schema.json"


def load_schema() -> Dict[str, Any]:
    """Load the JSON schema definition from disk."""
    path = get_schema_path()
    if not os.path.isfile(path):
        raise FileNotFoundError(f"Schema definition not found at {path}")
    with open(path, "r", encoding="utf-8") as f:
        return json.load(f)


class ValidationError(Exception):
    """Raised when a manifest fails validation against the Kurogane schema."""


def validate_with_jsonschema(manifest: Any) -> None:
    """Validate raw manifest directly against spec/kurogane.schema.json via jsonschema."""
    try:
        import jsonschema  # type: ignore[import-untyped]
    except ImportError as exc:
        raise ValidationError(
            "strict_jsonschema=True requires the 'jsonschema' package to be installed"
        ) from exc
    schema_def = load_schema()
    try:
        jsonschema.validate(instance=manifest, schema=schema_def)
    except jsonschema.ValidationError as exc:
        raise ValidationError(exc.message) from exc


def validate_compositor_choice(compositor: str, entrypoint: str) -> None:
    """Validate compositor compatibility with an entrypoint."""
    if compositor not in ALLOWED_COMPOSITORS:
        raise ValidationError(
            f"Invalid display.compositor '{compositor}'. Allowed: {list(ALLOWED_COMPOSITORS)}"
        )
    if compositor == "cage" and "session" in entrypoint.lower():
        raise ValidationError(
            f"Invalid display configuration: compositor 'cage' only supports single-application kiosks. "
            f"For multi-window session '{entrypoint}', specify 'labwc', 'dwl', 'sway', or 'proxy'."
        )


def validate_manifest(manifest: Any, strict_jsonschema: bool = False) -> Dict[str, Any]:
    """
    Validate a parsed manifest dictionary against the Kurogane schema specification.
    Does NOT mutate the caller's dictionary; returns a validated copy with defaults populated.
    Raises ValidationError with clear key context on failure.
    """
    if not isinstance(manifest, dict):
        raise ValidationError(f"Manifest root must be a mapping/dictionary, got {type(manifest).__name__}")

    if strict_jsonschema:
        validate_with_jsonschema(manifest)

    result = copy.deepcopy(manifest)

    required_sections = ("appliance", "runtime", "display", "storage", "hardware")
    for sec in required_sections:
        if sec not in result:
            raise ValidationError(f"Missing required top-level section: '{sec}'")

    allowed_sections = set(required_sections)
    for k in result.keys():
        if k not in allowed_sections:
            raise ValidationError(
                f"Unknown top-level property: '{k}'. Allowed sections: {sorted(allowed_sections)}"
            )

    # 1. Validate 'appliance'
    app = result["appliance"]
    if not isinstance(app, dict):
        raise ValidationError(f"'appliance' must be a dictionary, got {type(app).__name__}")
    allowed_app_keys = {"name", "version", "description", "author"}
    for k in app.keys():
        if k not in allowed_app_keys:
            raise ValidationError(f"Unknown property in 'appliance': '{k}'. Allowed: {sorted(allowed_app_keys)}")
    if "name" not in app or not isinstance(app["name"], str) or not app["name"].strip():
        raise ValidationError("appliance.name is required and must be a non-empty string")
    if not _APP_NAME_RE.match(app["name"]):
        raise ValidationError(
            f"appliance.name '{app['name']}' must contain only lowercase letters, digits, '-', or '_'"
        )
    if "version" not in app or not isinstance(app["version"], str) or not app["version"].strip():
        raise ValidationError("appliance.version is required and must be a non-empty string (e.g. '1.0.0')")
    for opt_str in ("description", "author"):
        if opt_str in app and not isinstance(app[opt_str], str):
            raise ValidationError(f"appliance.{opt_str} must be a string, got {type(app[opt_str]).__name__}")

    # 2. Validate 'runtime'
    rt = result["runtime"]
    if not isinstance(rt, dict):
        raise ValidationError(f"'runtime' must be a dictionary, got {type(rt).__name__}")
    allowed_rt_keys = {"engine", "base_image", "packages", "environment"}
    for k in rt.keys():
        if k not in allowed_rt_keys:
            raise ValidationError(f"Unknown property in 'runtime': '{k}'. Allowed: {sorted(allowed_rt_keys)}")
    if "engine" not in rt:
        raise ValidationError("runtime.engine is required ('arch' or 'alpine')")
    if not isinstance(rt["engine"], str) or rt["engine"] not in ALLOWED_ENGINES:
        raise ValidationError(f"Invalid runtime.engine '{rt['engine']}'. Allowed values: {list(ALLOWED_ENGINES)}")
    if "base_image" in rt:
        if not isinstance(rt["base_image"], str) or not rt["base_image"].strip():
            raise ValidationError("runtime.base_image must be a non-empty string path or filename")
    if "packages" in rt:
        if not isinstance(rt["packages"], list):
            raise ValidationError("runtime.packages must be a list of package names")
        for pkg in rt["packages"]:
            if not isinstance(pkg, str) or not pkg.strip():
                raise ValidationError(f"Each package in runtime.packages must be a non-empty string, got {pkg!r}")
    else:
        rt["packages"] = []
    if "environment" in rt:
        if not isinstance(rt["environment"], dict):
            raise ValidationError("runtime.environment must be a dictionary of string key-values")
        for ek, ev in rt["environment"].items():
            if not isinstance(ek, str) or not _ENV_KEY_RE.match(ek):
                raise ValidationError(
                    f"Invalid runtime.environment key {ek!r}; keys must match ^[A-Za-z_][A-Za-z0-9_]*$"
                )
            if not isinstance(ev, str):
                raise ValidationError(
                    f"runtime.environment[{ek!r}] must be a string, got {type(ev).__name__}"
                )
            if any(c in ev for c in ("\x00", "\r", "\n")):
                raise ValidationError(
                    f"runtime.environment[{ek!r}] must not contain NUL or newline characters"
                )
    else:
        rt["environment"] = {}

    # 3. Validate 'display'
    disp = result["display"]
    if not isinstance(disp, dict):
        raise ValidationError(f"'display' must be a dictionary, got {type(disp).__name__}")
    allowed_disp_keys = {"compositor", "proxy_backend", "mode", "entrypoint", "args"}
    for k in disp.keys():
        if k not in allowed_disp_keys:
            raise ValidationError(f"Unknown property in 'display': '{k}'. Allowed: {sorted(allowed_disp_keys)}")
    if (
        "entrypoint" not in disp
        or not isinstance(disp["entrypoint"], str)
        or not disp["entrypoint"].strip()
        or any(c in disp["entrypoint"] for c in ("\x00", "\r", "\n"))
    ):
        raise ValidationError("display.entrypoint is required and must be a non-empty single-line string")
    disp.setdefault("compositor", "cage")
    if not isinstance(disp["compositor"], str):
        raise ValidationError("display.compositor must be a string")
    validate_compositor_choice(disp["compositor"], disp["entrypoint"])
    if "proxy_backend" in disp:
        if not isinstance(disp["proxy_backend"], str) or disp["proxy_backend"] not in ALLOWED_PROXY_BACKENDS:
            raise ValidationError(
                f"Invalid display.proxy_backend '{disp['proxy_backend']}'. Allowed: {list(ALLOWED_PROXY_BACKENDS)}"
            )
    elif disp["compositor"] == "proxy":
        disp["proxy_backend"] = "cage"
    disp.setdefault("mode", "desktop")
    if not isinstance(disp["mode"], str) or disp["mode"] not in ALLOWED_DISPLAY_MODES:
        raise ValidationError(f"Invalid display.mode '{disp['mode']}'. Allowed: {list(ALLOWED_DISPLAY_MODES)}")
    if "args" in disp:
        if not isinstance(disp["args"], list):
            raise ValidationError("display.args must be a list of string arguments")
        for arg in disp["args"]:
            if not isinstance(arg, str) or "\x00" in arg:
                raise ValidationError(f"Each argument in display.args must be a NUL-free string, got {arg!r}")
    else:
        disp["args"] = []

    # 4. Validate 'storage'
    st = result["storage"]
    if not isinstance(st, dict):
        raise ValidationError(f"'storage' must be a dictionary, got {type(st).__name__}")
    allowed_st_keys = {"mode", "quota", "mount_point"}
    for k in st.keys():
        if k not in allowed_st_keys:
            raise ValidationError(f"Unknown property in 'storage': '{k}'. Allowed: {sorted(allowed_st_keys)}")
    if "mode" not in st:
        raise ValidationError("storage.mode is required ('ephemeral', 'persistent', 'host-access')")
    if not isinstance(st["mode"], str) or st["mode"] not in ALLOWED_STORAGE_MODES:
        raise ValidationError(f"Invalid storage.mode '{st['mode']}'. Allowed: {list(ALLOWED_STORAGE_MODES)}")
    st.setdefault("mount_point", "/data")
    if not isinstance(st["mount_point"], str) or not _MOUNT_POINT_RE.match(st["mount_point"]):
        raise ValidationError(
            f"storage.mount_point must be an absolute path string without control characters, got {st['mount_point']!r}"
        )
    if "quota" in st:
        if not isinstance(st["quota"], str) or not _QUOTA_RE.match(st["quota"]):
            raise ValidationError(
                f"Invalid storage.quota format: {st['quota']!r}. Must be a positive size string like '512M' or '2G'"
            )

    # 5. Validate 'hardware'
    hw = result["hardware"]
    if not isinstance(hw, dict):
        raise ValidationError(f"'hardware' must be a dictionary, got {type(hw).__name__}")
    allowed_hw_keys = {"network", "audio", "acceleration", "memory", "cores"}
    for k in hw.keys():
        if k not in allowed_hw_keys:
            raise ValidationError(f"Unknown property in 'hardware': '{k}'. Allowed: {sorted(allowed_hw_keys)}")
    hw.setdefault("network", False)
    if not isinstance(hw["network"], bool):
        raise ValidationError("hardware.network must be a boolean (true/false)")
    hw.setdefault("audio", False)
    if not isinstance(hw["audio"], bool):
        raise ValidationError("hardware.audio must be a boolean (true/false)")
    hw.setdefault("acceleration", "auto")
    if not isinstance(hw["acceleration"], str) or hw["acceleration"] not in ALLOWED_ACCEL_MODES:
        raise ValidationError(
            f"Invalid hardware.acceleration '{hw['acceleration']}'. Allowed: {list(ALLOWED_ACCEL_MODES)}"
        )
    hw.setdefault("memory", "1024M")
    if not isinstance(hw["memory"], str) or not _MEMORY_RE.match(hw["memory"]):
        raise ValidationError(
            f"Invalid hardware.memory {hw['memory']!r}. Must be a positive size string like '1024M' or '2G'"
        )
    hw.setdefault("cores", 2)
    if isinstance(hw["cores"], bool) or not isinstance(hw["cores"], int) or hw["cores"] < 1:
        raise ValidationError("hardware.cores must be an integer >= 1")

    return result


def validate_compositor_override(manifest: Dict[str, Any], compositor_override: Optional[str]) -> str:
    """Resolve and validate an optional CLI compositor override against a validated manifest."""
    effective = compositor_override or manifest["display"].get("compositor", "cage")
    validate_compositor_choice(effective, manifest["display"]["entrypoint"])
    return effective
