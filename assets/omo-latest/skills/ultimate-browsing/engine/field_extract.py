"""Deterministic, network-free extraction of explicitly requested raw-HTML fields."""
from __future__ import annotations

import json
from html.parser import HTMLParser
from typing import Any


class _FieldHTMLParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.meta: dict[str, str] = {}
        self.meta_lines: dict[str, int] = {}
        self.jsonld_blocks: list[tuple[str, int]] = []
        self._in_jsonld = False
        self._jsonld_line = 0
        self._jsonld_chunks: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag_low = tag.lower()
        if tag_low == "meta":
            attr_map: dict[str, str] = {}
            for k, v in attrs:
                if k and v is not None:
                    attr_map.setdefault(k.lower(), v)
            content_val = attr_map.get("content")
            if content_val is not None:
                line_no = self.getpos()[0]
                for attr_name in ("property", "name"):
                    key = attr_map.get(attr_name)
                    if key:
                        key_low = key.strip().lower()
                        if key_low and key_low not in self.meta:
                            self.meta[key_low] = content_val
                            self.meta_lines[key_low] = line_no
        elif tag_low == "script":
            attr_map = {}
            for k, v in attrs:
                if k and v is not None:
                    attr_map.setdefault(k.lower(), v)
            script_type = (attr_map.get("type") or "").split(";", 1)[0].strip().lower()
            if script_type == "application/ld+json":
                self._in_jsonld = True
                self._jsonld_line = self.getpos()[0]
                self._jsonld_chunks = []

    def handle_data(self, data: str) -> None:
        if self._in_jsonld:
            self._jsonld_chunks.append(data)

    def handle_endtag(self, tag: str) -> None:
        if tag.lower() == "script" and self._in_jsonld:
            self.jsonld_blocks.append(("".join(self._jsonld_chunks), self._jsonld_line))
            self._in_jsonld = False
            self._jsonld_chunks = []


def _path(value: Any, path: str) -> Any:
    for part in path.split("."):
        if isinstance(value, dict):
            value = value.get(part)
        elif isinstance(value, list) and part.isdigit() and int(part) < len(value):
            value = value[int(part)]
        else:
            return None
    return value


def extract_fields(content: str, fields: dict[str, str]) -> dict[str, Any]:
    """Extract explicit fields from raw HTML with missing names and 1-based line evidence.

    Supported selectors are ``og:*``, ``meta:<name>``, and ``jsonld.<path>``.
    No CSS selectors, JavaScript evaluation, or network calls are performed.
    """
    parser = _FieldHTMLParser()
    parser.feed(content)
    parser.close()

    jsonlds: list[tuple[Any, int]] = []
    for raw, line_no in parser.jsonld_blocks:
        try:
            parsed = json.loads(raw.strip())
            items = parsed if isinstance(parsed, list) else [parsed]
            for item in items:
                jsonlds.append((item, line_no))
        except (ValueError, TypeError):
            continue

    values: dict[str, Any] = {}
    evidence: dict[str, list[int]] = {}
    missing: list[str] = []
    lines = content.splitlines()
    for name, selector in fields.items():
        low = selector.lower()
        value: Any = None
        fallback_line: int | None = None
        if low.startswith("og:"):
            value = parser.meta.get(low)
            fallback_line = parser.meta_lines.get(low)
        elif low.startswith("meta:"):
            key = low[5:]
            value = parser.meta.get(key)
            fallback_line = parser.meta_lines.get(key)
        elif low.startswith("jsonld."):
            path = selector[7:]
            for item, line_no in jsonlds:
                value = _path(item, path)
                if value is not None:
                    fallback_line = line_no
                    break
        if value is None or value == "":
            missing.append(name)
        else:
            values[name] = value
            needle = str(value).strip()
            matched_lines = [
                i + 1 for i, line in enumerate(lines) if needle and needle in line
            ][:3]
            if not matched_lines and fallback_line is not None:
                matched_lines = [fallback_line]
            evidence[name] = matched_lines
    return {"fields": values, "missing": missing, "evidence": evidence}
