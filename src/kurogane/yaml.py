"""
YAML and JSON loader for Kurogane OS.
Uses PyYAML's safe_load when available and keeps a strict, parity-tested
pure-Python fallback for zero-dependency execution.
"""

import json
import re
from typing import Any, Dict, List, Tuple, Union

_MAX_INPUT_BYTES = 16 * 1024 * 1024
_MAX_DEPTH = 64

_DOUBLE_ESCAPES = {
    "\\": "\\",
    '"': '"',
    "n": "\n",
    "r": "\r",
    "t": "\t",
    "b": "\b",
    "f": "\f",
    "a": "\a",
    "v": "\v",
    "e": "\x1b",
    "0": "\0",
    "/": "/",
    " ": " ",
}


def loads(text: str) -> Union[Dict[str, Any], List[Any], Any]:
    """Parse a YAML (or JSON) string safely into Python primitives."""
    if not isinstance(text, str):
        raise ValueError(f"YAML input must be a string, got {type(text).__name__}")
    if len(text.encode("utf-8", errors="replace")) > _MAX_INPUT_BYTES:
        raise ValueError(f"YAML input exceeds maximum allowed size ({_MAX_INPUT_BYTES} bytes)")

    # First, fast-path exact JSON objects/arrays
    stripped = text.strip()
    if (stripped.startswith("{") and stripped.endswith("}")) or (
        stripped.startswith("[") and stripped.endswith("]")
    ):
        try:
            return json.loads(text)
        except Exception:
            pass

    # Prefer PyYAML safe_load when installed
    try:
        import yaml as _system_yaml  # type: ignore[import-untyped]
    except ImportError:
        _system_yaml = None

    if _system_yaml is not None:
        try:
            return _system_yaml.safe_load(text)
        except _system_yaml.YAMLError as exc:
            raise ValueError(f"Invalid YAML syntax: {exc}") from exc

    return _fallback_loads(text)


def load(filepath: str) -> Union[Dict[str, Any], List[Any], Any]:
    """Read a YAML/JSON file from disk and parse it."""
    with open(filepath, "r", encoding="utf-8") as f:
        return loads(f.read())


def _fallback_loads(text: str) -> Any:
    """Strict pure-Python YAML subset parser with PyYAML parity on Kurogane docs."""
    # Normalize CRLF/CR line endings
    normalized = text.replace("\r\n", "\n").replace("\r", "\n")
    raw_lines = normalized.split("\n")
    # Drop final empty element produced by trailing newline
    if raw_lines and raw_lines[-1] == "":
        raw_lines.pop()

    # Validate leading indentation has no tabs (outside block scalars handled during parse)
    entries: List[Tuple[str, str]] = []  # (raw_line, comment_stripped_line)
    for lineno, raw in enumerate(raw_lines, 1):
        comment_idx = _find_comment(raw)
        stripped_line = raw[:comment_idx].rstrip(" \t") if comment_idx != -1 else raw.rstrip(" \t")
        entries.append((raw, stripped_line))

    # Skip leading empty/comment lines
    idx = 0
    while idx < len(entries) and not entries[idx][1].strip():
        idx += 1
    if idx >= len(entries):
        return None

    first_raw, first_line = entries[idx]
    _reject_leading_tabs(first_line, idx + 1)
    first_stripped = first_line.lstrip(" ")

    # Reject document markers / directives / anchors at root unsupported by fallback
    if first_stripped.startswith("---") or first_stripped.startswith("..."):
        if first_stripped == "---":
            idx += 1
            while idx < len(entries) and not entries[idx][1].strip():
                idx += 1
            if idx >= len(entries):
                return None
            first_raw, first_line = entries[idx]
            _reject_leading_tabs(first_line, idx + 1)
            first_stripped = first_line.lstrip(" ")
        else:
            return None

    # Single root flow value or scalar
    if (first_stripped.startswith("[") or first_stripped.startswith("{")) and _get_indent(first_line) == 0:
        flow_val, rest = _parse_flow_from_lines(entries, idx, 0)
        while rest < len(entries) and not entries[rest][1].strip():
            rest += 1
        if rest < len(entries):
            raise ValueError(f"Unexpected trailing content on line {rest + 1}: {entries[rest][1]!r}")
        return flow_val

    if (
        not _is_list_item(first_stripped)
        and _split_mapping_entry(first_stripped) is None
        and _get_indent(first_line) == 0
    ):
        val = _parse_scalar(first_stripped, 0)
        rest = idx + 1
        while rest < len(entries) and not entries[rest][1].strip():
            rest += 1
        if rest < len(entries):
            raise ValueError(f"Unexpected content after root scalar on line {rest + 1}: {entries[rest][1]!r}")
        return val

    parsed, next_idx = _parse_block(entries, idx, _get_indent(first_line), 0)
    while next_idx < len(entries) and not entries[next_idx][1].strip():
        next_idx += 1
    if next_idx < len(entries):
        raise ValueError(f"Unexpected trailing content on line {next_idx + 1}: {entries[next_idx][1]!r}")
    return parsed


def _reject_leading_tabs(line: str, lineno: int) -> None:
    for ch in line:
        if ch == " ":
            continue
        if ch == "\t":
            raise ValueError(f"Tab indentation is not allowed in YAML (line {lineno})")
        break


def _check_depth(depth: int) -> None:
    if depth > _MAX_DEPTH:
        raise ValueError(f"Maximum YAML nesting depth ({_MAX_DEPTH}) exceeded")


def _find_comment(line: str) -> int:
    """
    Find YAML comment start `#` outside quotes.
    In YAML, `#` begins a comment only at index 0 or immediately after whitespace.
    """
    in_single = False
    in_double = False
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if in_double:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                if i + 1 < n and line[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == "#" and (i == 0 or line[i - 1] in (" ", "\t")):
                return i
        i += 1
    return -1


def _is_list_item(stripped: str) -> bool:
    return stripped == "-" or stripped.startswith("- ") or stripped.startswith("-\t")


def _split_mapping_entry(text: str) -> Union[Tuple[str, str], None]:
    """
    Split a mapping line `key: value` where `:` is outside quotes and followed
    by whitespace or end-of-line (so URLs like `https://example.com` are NOT mappings).
    """
    in_single = False
    in_double = False
    i = 0
    n = len(text)
    if text.startswith("[") or text.startswith("{"):
        return None
    while i < n:
        ch = text[i]
        if in_double:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                if i + 1 < n and text[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == ":" and (i + 1 == n or text[i + 1] in (" ", "\t")):
                key_raw = text[:i].rstrip(" ")
                val_raw = text[i + 1 :].lstrip(" \t")
                if not key_raw:
                    raise ValueError(f"Empty mapping key in {text!r}")
                return key_raw, val_raw
        i += 1
    return None


def _parse_key(key_raw: str) -> Any:
    if (key_raw.startswith('"') and _closing_double_quote(key_raw, 0) == len(key_raw) - 1) or (
        key_raw.startswith("'") and _closing_single_quote(key_raw, 0) == len(key_raw) - 1
    ):
        return _parse_quoted(key_raw)
    if key_raw.startswith("&") or key_raw.startswith("*") or key_raw.startswith("!"):
        raise ValueError(f"Unsupported YAML node syntax in key {key_raw!r}; install PyYAML")
    return _parse_scalar(key_raw, 0, in_key=True)


def _closing_double_quote(text: str, start: int) -> int:
    i = start + 1
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "\\":
            i += 2
            continue
        if ch == '"':
            return i
        i += 1
    raise ValueError(f"Unterminated double-quoted string: {text!r}")


def _closing_single_quote(text: str, start: int) -> int:
    i = start + 1
    n = len(text)
    while i < n:
        if text[i] == "'":
            if i + 1 < n and text[i + 1] == "'":
                i += 2
                continue
            return i
        i += 1
    raise ValueError(f"Unterminated single-quoted string: {text!r}")


def _unescape_double(inner: str) -> str:
    out: List[str] = []
    i = 0
    n = len(inner)
    while i < n:
        ch = inner[i]
        if ch == "\\" and i + 1 < n:
            nxt = inner[i + 1]
            if nxt in _DOUBLE_ESCAPES:
                out.append(_DOUBLE_ESCAPES[nxt])
                i += 2
                continue
            if nxt == "x" and i + 3 < n:
                hex_part = inner[i + 2 : i + 4]
                out.append(chr(int(hex_part, 16)))
                i += 4
                continue
            if nxt == "u" and i + 5 < n:
                hex_part = inner[i + 2 : i + 6]
                out.append(chr(int(hex_part, 16)))
                i += 6
                continue
            if nxt == "U" and i + 9 < n:
                hex_part = inner[i + 2 : i + 10]
                out.append(chr(int(hex_part, 16)))
                i += 10
                continue
            raise ValueError(f"Unknown escape sequence \\{nxt} in double-quoted string")
        out.append(ch)
        i += 1
    return "".join(out)


def _parse_quoted(val: str) -> str:
    if val.startswith('"'):
        end = _closing_double_quote(val, 0)
        if val[end + 1 :].strip():
            raise ValueError(f"Unexpected trailing characters after quoted string: {val!r}")
        return _unescape_double(val[1:end])
    end = _closing_single_quote(val, 0)
    if val[end + 1 :].strip():
        raise ValueError(f"Unexpected trailing characters after quoted string: {val!r}")
    return val[1:end].replace("''", "'")


def _parse_flow_from_lines(entries: List[Tuple[str, str]], idx: int, depth: int) -> Tuple[Any, int]:
    chunks = [entries[idx][1].lstrip(" ")]
    cur = idx
    while True:
        joined = " ".join(chunks)
        try:
            val, pos = _parse_flow(joined, 0, depth)
            if joined[pos:].strip():
                raise ValueError(f"Unexpected trailing content after flow value: {joined[pos:]!r}")
            return val, cur + 1
        except _IncompleteFlow:
            cur += 1
            if cur >= len(entries):
                raise ValueError(f"Unterminated flow collection starting on line {idx + 1}")
            _reject_leading_tabs(entries[cur][1], cur + 1)
            chunks.append(entries[cur][1].strip())


class _IncompleteFlow(Exception):
    pass


def _parse_flow(text: str, pos: int, depth: int) -> Tuple[Any, int]:
    _check_depth(depth)
    n = len(text)
    while pos < n and text[pos] in " \t":
        pos += 1
    if pos >= n:
        raise _IncompleteFlow()

    ch = text[pos]
    if ch == "[":
        pos += 1
        items: List[Any] = []
        while True:
            while pos < n and text[pos] in " \t":
                pos += 1
            if pos >= n:
                raise _IncompleteFlow()
            if text[pos] == "]":
                return items, pos + 1
            val, pos = _parse_flow_item(text, pos, depth + 1, stop_chars=",]")
            items.append(val)
            while pos < n and text[pos] in " \t":
                pos += 1
            if pos >= n:
                raise _IncompleteFlow()
            if text[pos] == ",":
                pos += 1
                continue
            if text[pos] == "]":
                return items, pos + 1
            raise ValueError(f"Expected ',' or ']' in flow list, got {text[pos:]!r}")

    if ch == "{":
        pos += 1
        mapping: Dict[Any, Any] = {}
        while True:
            while pos < n and text[pos] in " \t":
                pos += 1
            if pos >= n:
                raise _IncompleteFlow()
            if text[pos] == "}":
                return mapping, pos + 1
            key, pos = _parse_flow_item(text, pos, depth + 1, stop_chars=":,}")
            while pos < n and text[pos] in " \t":
                pos += 1
            if pos >= n:
                raise _IncompleteFlow()
            if text[pos] != ":":
                raise ValueError(f"Expected ':' in flow mapping, got {text[pos:]!r}")
            pos += 1
            while pos < n and text[pos] in " \t":
                pos += 1
            if pos >= n:
                raise _IncompleteFlow()
            if text[pos] in ",}":
                val = None
            else:
                val, pos = _parse_flow_item(text, pos, depth + 1, stop_chars=",}")
            mapping[key] = val
            while pos < n and text[pos] in " \t":
                pos += 1
            if pos >= n:
                raise _IncompleteFlow()
            if text[pos] == ",":
                pos += 1
                continue
            if text[pos] == "}":
                return mapping, pos + 1
            raise ValueError(f"Expected ',' or '}}' in flow mapping, got {text[pos:]!r}")

    return _parse_flow_item(text, pos, depth, stop_chars="")


def _parse_flow_item(text: str, pos: int, depth: int, stop_chars: str) -> Tuple[Any, int]:
    _check_depth(depth)
    n = len(text)
    while pos < n and text[pos] in " \t":
        pos += 1
    if pos >= n:
        raise _IncompleteFlow()
    ch = text[pos]
    if ch in ("[", "{"):
        return _parse_flow(text, pos, depth)
    if ch == '"':
        end = _closing_double_quote(text, pos)
        return _unescape_double(text[pos + 1 : end]), end + 1
    if ch == "'":
        end = _closing_single_quote(text, pos)
        return text[pos + 1 : end].replace("''", "'"), end + 1
    start = pos
    while pos < n:
        c = text[pos]
        if c in stop_chars:
            if c == ":" and pos + 1 < n and text[pos + 1] not in " \t,}]":
                pos += 1
                continue
            break
        pos += 1
    raw = text[start:pos].strip()
    if not raw:
        raise ValueError(f"Unexpected empty item in flow collection at {text[start:]!r}")
    return _parse_scalar(raw, depth), pos


def _parse_scalar(val: str, depth: int, in_key: bool = False) -> Any:
    _check_depth(depth)
    val = val.strip()
    if not val:
        return None
    if val[0] in ("&", "*", "!"):
        raise ValueError(f"Unsupported YAML node syntax {val!r}; install PyYAML")
    if val.startswith('"') or val.startswith("'"):
        return _parse_quoted(val)
    if val.startswith("[") or val.startswith("{"):
        parsed, end = _parse_flow(val, 0, depth + 1)
        if val[end:].strip():
            raise ValueError(f"Unexpected trailing characters after flow collection: {val[end:]!r}")
        return parsed
    if not in_key and (": " in val or val.endswith(":")):
        raise ValueError(f"Unexpected ':' in unquoted scalar: {val!r}")
    lower = val.lower()
    if lower in ("true", "yes", "on"):
        return True
    if lower in ("false", "no", "off"):
        return False
    if lower in ("null", "none", "~"):
        return None
    if re.match(r"^-?0[0-7]+$", val):
        return int(val, 8)
    if re.match(r"^-?(0|[1-9][0-9]*)$", val):
        return int(val)
    if re.match(r"^-?0x[0-9a-fA-F]+$", val):
        return int(val, 16)
    if re.match(r"^-?\d+\.\d+([eE][+-]?\d+)?$", val):
        return float(val)
    return val


def _get_indent(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _parse_block_scalar(
    entries: List[Tuple[str, str]],
    idx: int,
    parent_indent: int,
    header: str,
) -> Tuple[str, int]:
    """Parse YAML literal (`|`, `|-`, `|+`) or folded (`>`, `>-`, `>+`) block scalars."""
    style = header[0]
    modifier = header[1:]
    chomp = "clip"
    if modifier == "-":
        chomp = "strip"
    elif modifier == "+":
        chomp = "keep"
    elif modifier != "":
        raise ValueError(f"Unsupported block scalar indicator {header!r}")

    idx += 1
    block_lines: List[str] = []
    base_indent = None
    trailing_blanks = 0

    while idx < len(entries):
        raw = entries[idx][0]
        if not raw.strip():
            block_lines.append("")
            trailing_blanks += 1
            idx += 1
            continue
        _reject_leading_tabs(raw, idx + 1)
        bindent = _get_indent(raw)
        if base_indent is None:
            if bindent <= parent_indent:
                break
            base_indent = bindent
        elif bindent < base_indent:
            break
        trailing_blanks = 0
        block_lines.append(raw[base_indent:])
        idx += 1

    # Trim trailing empty lines before applying chomping
    content_lines = block_lines[: len(block_lines) - trailing_blanks] if trailing_blanks else block_lines

    if style == "|":
        text = "\n".join(content_lines)
    else:
        # Fold single newlines between non-empty lines into spaces
        parts: List[str] = []
        for i, line in enumerate(content_lines):
            if i == 0:
                parts.append(line)
            elif line == "" or content_lines[i - 1] == "":
                parts.append("\n" + line)
            else:
                parts.append(" " + line)
        text = "".join(parts)

    if chomp == "clip":
        return (text + "\n") if content_lines and idx < len(entries) else text, idx
    if chomp == "keep":
        return text + ("\n" * (trailing_blanks + (1 if content_lines else 0))), idx
    return text, idx


def _parse_block(
    entries: List[Tuple[str, str]],
    idx: int,
    min_indent: int,
    depth: int,
) -> Tuple[Any, int]:
    """Parse a YAML block mapping or sequence starting at `idx`."""
    _check_depth(depth)
    while idx < len(entries) and not entries[idx][1].strip():
        idx += 1
    if idx >= len(entries):
        return None, idx

    _, first_line = entries[idx]
    _reject_leading_tabs(first_line, idx + 1)
    first_indent = _get_indent(first_line)
    if first_indent < min_indent:
        return None, idx

    first_stripped = first_line[first_indent:]
    if _is_list_item(first_stripped):
        return _parse_sequence(entries, idx, first_indent, depth)
    return _parse_mapping(entries, idx, first_indent, depth)


def _parse_sequence(
    entries: List[Tuple[str, str]],
    idx: int,
    seq_indent: int,
    depth: int,
) -> Tuple[List[Any], int]:
    _check_depth(depth)
    items: List[Any] = []
    while idx < len(entries):
        raw, line = entries[idx]
        if not line.strip():
            idx += 1
            continue
        _reject_leading_tabs(line, idx + 1)
        indent = _get_indent(line)
        if indent < seq_indent:
            break
        if indent > seq_indent:
            raise ValueError(f"Unexpected indentation on line {idx + 1}: {line!r}")
        stripped = line[indent:]
        if not _is_list_item(stripped):
            break

        content = stripped[1:].lstrip(" \t")
        if not content:
            idx += 1
            child, idx = _parse_block(entries, idx, indent + 1, depth + 1)
            items.append(child)
        elif content[0] in ("|", ">") and len(content) <= 2 and all(c in "-+" for c in content[1:]):
            val, idx = _parse_block_scalar(entries, idx, indent, content)
            items.append(val)
        elif content.startswith("[") or content.startswith("{"):
            val, idx = _parse_flow_from_lines(entries, idx, depth + 1)
            items.append(val)
        else:
            pair = _split_mapping_entry(content)
            if pair is not None:
                key_raw, val_raw = pair
                key = _parse_key(key_raw)
                item_map: Dict[Any, Any] = {}
                key_indent = indent + (len(stripped) - len(stripped[1:].lstrip(" \t")))
                if val_raw and val_raw[0] in ("|", ">") and len(val_raw) <= 2 and all(c in "-+" for c in val_raw[1:]):
                    item_map[key], idx = _parse_block_scalar(entries, idx, key_indent, val_raw)
                elif val_raw:
                    item_map[key] = _parse_scalar(val_raw, depth + 1)
                    idx += 1
                else:
                    idx += 1
                    child, idx = _parse_block(entries, idx, key_indent + 1, depth + 1)
                    item_map[key] = child
                # Parse sibling keys belonging to this inline sequence mapping item
                while idx < len(entries):
                    _, next_line = entries[idx]
                    if not next_line.strip():
                        idx += 1
                        continue
                    _reject_leading_tabs(next_line, idx + 1)
                    next_indent = _get_indent(next_line)
                    if next_indent < key_indent:
                        break
                    if next_indent > key_indent:
                        raise ValueError(f"Unexpected indentation on line {idx + 1}: {next_line!r}")
                    next_stripped = next_line[next_indent:]
                    if _is_list_item(next_stripped):
                        break
                    npair = _split_mapping_entry(next_stripped)
                    if npair is None:
                        raise ValueError(f"Expected mapping entry on line {idx + 1}: {next_line!r}")
                    nk_raw, nv_raw = npair
                    nk = _parse_key(nk_raw)
                    if nv_raw and nv_raw[0] in ("|", ">") and len(nv_raw) <= 2 and all(c in "-+" for c in nv_raw[1:]):
                        item_map[nk], idx = _parse_block_scalar(entries, idx, next_indent, nv_raw)
                    elif nv_raw:
                        item_map[nk] = _parse_scalar(nv_raw, depth + 1)
                        idx += 1
                    else:
                        idx += 1
                        nchild, idx = _parse_block(entries, idx, next_indent + 1, depth + 1)
                        item_map[nk] = nchild
                items.append(item_map)
            else:
                items.append(_parse_scalar(content, depth + 1))
                idx += 1
    return items, idx


def _parse_mapping(
    entries: List[Tuple[str, str]],
    idx: int,
    map_indent: int,
    depth: int,
) -> Tuple[Dict[Any, Any], int]:
    _check_depth(depth)
    mapping: Dict[Any, Any] = {}
    while idx < len(entries):
        _, line = entries[idx]
        if not line.strip():
            idx += 1
            continue
        _reject_leading_tabs(line, idx + 1)
        indent = _get_indent(line)
        if indent < map_indent:
            break
        if indent > map_indent:
            raise ValueError(f"Unexpected indentation on line {idx + 1}: {line!r}")
        stripped = line[indent:]
        if _is_list_item(stripped):
            break
        pair = _split_mapping_entry(stripped)
        if pair is None:
            raise ValueError(f"Invalid YAML mapping entry on line {idx + 1}: {line!r}")
        key_raw, val_raw = pair
        key = _parse_key(key_raw)

        if val_raw and val_raw[0] in ("|", ">") and len(val_raw) <= 2 and all(c in "-+" for c in val_raw[1:]):
            mapping[key], idx = _parse_block_scalar(entries, idx, indent, val_raw)
        elif val_raw and (val_raw.startswith("[") or val_raw.startswith("{")):
            # Allow single-line or multi-line flow collection as mapping value
            chunks = [val_raw]
            cur = idx
            while True:
                joined = " ".join(chunks)
                try:
                    val, pos = _parse_flow(joined, 0, depth + 1)
                    if joined[pos:].strip():
                        raise ValueError(f"Unexpected trailing content on line {cur + 1}: {joined[pos:]!r}")
                    mapping[key] = val
                    idx = cur + 1
                    break
                except _IncompleteFlow:
                    cur += 1
                    if cur >= len(entries):
                        raise ValueError(f"Unterminated flow collection on line {idx + 1}")
                    _reject_leading_tabs(entries[cur][1], cur + 1)
                    chunks.append(entries[cur][1].strip())
        elif val_raw != "":
            mapping[key] = _parse_scalar(val_raw, depth + 1)
            idx += 1
        else:
            idx += 1
            # Peek next non-empty line: a sequence at the same indent belongs to this key in YAML
            peek = idx
            while peek < len(entries) and not entries[peek][1].strip():
                peek += 1
            if peek < len(entries):
                _reject_leading_tabs(entries[peek][1], peek + 1)
                pindent = _get_indent(entries[peek][1])
                pstripped = entries[peek][1][pindent:]
                if pindent == indent and _is_list_item(pstripped):
                    child_val, idx = _parse_sequence(entries, peek, indent, depth + 1)
                    mapping[key] = child_val
                    continue
            child_val, idx = _parse_block(entries, idx, indent + 1, depth + 1)
            mapping[key] = child_val
    return mapping, idx
