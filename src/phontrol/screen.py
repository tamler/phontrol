from __future__ import annotations

import json
import re
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field

from phontrol.ocr import OcrBox

MAX_LABEL_LEN = 160
PRUNE_LIMIT = 4096
PRUNE_AGE = 200
BOUNDS_RE = re.compile(r"^\[(-?\d+),(-?\d+)\]\[(-?\d+),(-?\d+)\]$")


@dataclass(frozen=True)
class Rect:
    x: int
    y: int
    w: int
    h: int

    @property
    def cx(self) -> int:
        return self.x + self.w // 2

    @property
    def cy(self) -> int:
        return self.y + self.h // 2

    @property
    def empty(self) -> bool:
        return self.w <= 0 or self.h <= 0

    def intersects(self, other: Rect) -> bool:
        if self.empty or other.empty:
            return False
        return (
            self.x < other.x + other.w
            and self.x + self.w > other.x
            and self.y < other.y + other.h
            and self.y + self.h > other.y
        )

    def to_dict(self) -> dict[str, int]:
        return {"x": self.x, "y": self.y, "w": self.w, "h": self.h, "cx": self.cx, "cy": self.cy}

    @classmethod
    def from_dict(cls, data: dict[str, int]) -> Rect:
        return cls(
            x=int(data.get("x", 0)),
            y=int(data.get("y", 0)),
            w=int(data.get("w", 0)),
            h=int(data.get("h", 0)),
        )


@dataclass
class Element:
    role: str
    label: str
    bounds: Rect
    states: list[str] = field(default_factory=list)
    source: str = "tree"  # "tree" or "ocr"
    path: str = ""
    resource_id: str = ""
    hint: str = ""
    password: bool = False
    ref: str = ""
    dup_index: int = 0

    def identity_key(self, app_pkg: str, rotation: int) -> str:
        return "\x00".join(
            [
                app_pkg,
                str(rotation),
                self.role,
                self.label,
                self.resource_id,
                self.path,
                str(self.dup_index),
            ]
        )

    def render_line(self) -> str:
        escaped = format_label(self.label)
        pos = f" @{self.bounds.cx},{self.bounds.cy}" if not self.bounds.empty else ""
        if self.source == "ocr":
            return f"ocr {escaped}{pos}"
        state_str = f" {' '.join(self.states)}" if self.states else ""
        ref_part = f"[{self.ref}] " if self.ref else ""
        return f"{ref_part}{self.role} {escaped}{pos}{state_str}"

    def to_dict(self) -> dict[str, object]:
        return {
            "ref": self.ref,
            "role": self.role,
            "label": self.label,
            "bounds": self.bounds.to_dict(),
            "states": list(self.states),
            "source": self.source,
            "resource_id": self.resource_id,
            "password": self.password,
        }


@dataclass
class ScreenSnapshot:
    width: int
    height: int
    app_pkg: str
    focus_window: str
    rotation: int
    awake: bool
    locked: bool
    elements: list[Element] = field(default_factory=list)
    ocr_elements: list[Element] = field(default_factory=list)
    capture_uncertain: bool = False

    @property
    def orientation(self) -> str:
        if self.width > self.height:
            return "landscape"
        return "portrait"

    def header(self, gen: int, mode: str) -> str:
        wake_s = "awake" if self.awake else "asleep"
        lock_s = "locked" if self.locked else "unlocked"
        uncertain_s = " · capture_uncertain" if self.capture_uncertain else ""
        return (
            f"screen {self.width}x{self.height} · app: {self.app_pkg or 'unknown'} · "
            f"{self.orientation} · {wake_s} · {lock_s} · gen={gen}{uncertain_s} ({mode})"
        )


def format_label(text: str) -> str:
    """Escape device text into a single-line, length-bounded JSON string literal."""
    collapsed = re.sub(r"[\r\n\t]+", " ", text)
    cleaned = "".join(ch for ch in collapsed if ch >= " " or ch == " ").strip()
    if len(cleaned) > MAX_LABEL_LEN:
        cleaned = cleaned[: MAX_LABEL_LEN - 1] + "…"
    return json.dumps(cleaned, ensure_ascii=False)


def sanitize_xml(raw: str) -> str:
    """Strip characters disallowed in XML 1.0 so ElementTree never crashes on app strings."""
    start = raw.find("<hierarchy")
    if start < 0:
        return ""
    end = raw.rfind("</hierarchy>")
    if end >= 0:
        snippet = raw[start : end + len("</hierarchy>")]
    else:
        self_close = raw.find("/>", start)
        if self_close < 0:
            return ""
        snippet = raw[start : self_close + 2]
    out: list[str] = []
    for ch in snippet:
        cp = ord(ch)
        if cp in (0x9, 0xA, 0xD) or 0x20 <= cp <= 0xD7FF or 0xE000 <= cp <= 0xFFFD or 0x10000 <= cp <= 0x10FFFF:
            out.append(ch)
    return "".join(out)


def parse_bounds(raw: str) -> Rect:
    match = BOUNDS_RE.match(raw.strip())
    if not match:
        return Rect(0, 0, 0, 0)
    x1, y1, x2, y2 = (int(match.group(i)) for i in range(1, 5))
    return Rect(x=x1, y=y1, w=max(0, x2 - x1), h=max(0, y2 - y1))


def map_role(class_name: str, clickable: bool, scrollable: bool, checkable: bool) -> str:
    short = class_name.rsplit(".", 1)[-1].lower()
    if "edittext" in short or "autocompletetextview" in short:
        return "input"
    if "checkbox" in short:
        return "checkbox"
    if "switch" in short or "togglebutton" in short or "radiobutton" in short:
        return "switch"
    if "button" in short:
        return "button"
    if "recyclerview" in short or "listview" in short or "scrollview" in short or "viewpager" in short:
        return "list"
    if "tab" in short:
        return "tab"
    if "imageview" in short:
        return "button" if clickable else "image"
    if "textview" in short:
        return "button" if clickable else "text"
    if checkable:
        return "checkbox"
    if scrollable:
        return "list"
    if clickable:
        return "button"
    return "other"


def _is_meaningful(
    role: str,
    label: str,
    clickable: bool,
    scrollable: bool,
    checkable: bool,
    focused: bool,
    editable: bool,
    bounds: Rect,
) -> bool:
    if bounds.empty:
        return False
    if label:
        return True
    if editable or focused or checkable:
        return True
    if clickable and role in ("button", "input", "tab", "switch", "checkbox"):
        return True
    return bool(scrollable and role == "list")


def _short_id(resource_id: str) -> str:
    if "/" in resource_id:
        return resource_id.split("/", 1)[1]
    return resource_id


def parse_hierarchy_xml(xml_text: str) -> tuple[int, str, list[Element], list[Rect]]:
    """Parse Android UI hierarchy XML into compact Elements and password-field bounds."""
    cleaned = sanitize_xml(xml_text)
    if not cleaned:
        return 0, "", [], []
    root = ET.fromstring(cleaned)
    rotation = int(root.attrib.get("rotation", "0") or "0")
    elements: list[Element] = []
    password_rects: list[Rect] = []
    top_package = ""

    def walk(node: ET.Element, ancestors: list[str]) -> None:
        nonlocal top_package
        attrib = node.attrib
        pkg = attrib.get("package", "")
        if pkg and not top_package:
            top_package = pkg
        cls_name = attrib.get("class", "")
        res_id = attrib.get("resource-id", "")
        text = attrib.get("text", "").strip()
        desc = attrib.get("content-desc", "").strip()
        hint = attrib.get("hint", "").strip()
        bounds = parse_bounds(attrib.get("bounds", ""))

        clickable = attrib.get("clickable") == "true"
        scrollable = attrib.get("scrollable") == "true"
        checkable = attrib.get("checkable") == "true"
        checked = attrib.get("checked") == "true"
        focused = attrib.get("focused") == "true"
        selected = attrib.get("selected") == "true"
        enabled = attrib.get("enabled", "true") == "true"
        password = attrib.get("password") == "true"

        role = map_role(cls_name, clickable, scrollable, checkable)
        editable = role == "input"

        if password and not bounds.empty:
            password_rects.append(bounds)

        label = "••••" if password else text or desc or hint

        states: list[str] = []
        if focused:
            states.append("focused")
        if selected:
            states.append("selected")
        if checked:
            states.append("checked")
        if not enabled:
            states.append("disabled")
        if scrollable:
            states.append("scrollable")
        if editable:
            states.append("editable")
        if password:
            states.append("password")

        if _is_meaningful(role, label, clickable, scrollable, checkable, focused, editable, bounds):
            elements.append(
                Element(
                    role=role,
                    label=label,
                    bounds=bounds,
                    states=states,
                    source="tree",
                    path="/".join(ancestors[-6:]),
                    resource_id=res_id,
                    hint="" if password else hint,
                    password=password,
                )
            )

        sig_part = _short_id(res_id) or cls_name.rsplit(".", 1)[-1] or "node"
        next_ancestors = [*ancestors, sig_part]
        for child in node:
            if child.tag == "node":
                walk(child, next_ancestors)

    for child in root:
        if child.tag == "node":
            walk(child, [])
    return rotation, top_package, elements, password_rects


def ocr_boxes_to_elements(boxes: list[OcrBox], password_rects: list[Rect]) -> list[Element]:
    """Convert Vision OCR boxes to OCR Elements, redacting any overlapping password fields."""
    out: list[Element] = []
    for box in boxes:
        rect = Rect(x=box.x, y=box.y, w=box.w, h=box.h)
        if any(rect.intersects(prect) for prect in password_rects):
            label = "••••"
            is_pw = True
        else:
            label = box.text
            is_pw = False
        out.append(
            Element(
                role="ocr",
                label=label,
                bounds=rect,
                source="ocr",
                password=is_pw,
            )
        )
    return out


def assign_refs(
    elements: list[Element],
    app_pkg: str,
    rotation: int,
    epoch: int,
    gen: int,
    next_ref: int,
    ref_map: dict[str, dict[str, int]],
) -> int:
    """Assign stable epoch-scoped refs (<epoch>.<n>) to tree elements in place."""
    dup_counts: dict[str, int] = {}
    for elem in elements:
        if elem.source != "tree":
            elem.ref = ""
            continue
        base = "\x00".join([app_pkg, str(rotation), elem.role, elem.label, elem.resource_id, elem.path])
        idx = dup_counts.get(base, 0)
        dup_counts[base] = idx + 1
        elem.dup_index = idx
        key = elem.identity_key(app_pkg, rotation)
        entry = ref_map.get(key)
        if entry is None:
            ref_num = next_ref
            next_ref += 1
            ref_map[key] = {"ref": ref_num, "seen": gen}
        else:
            ref_num = int(entry["ref"])
            entry["seen"] = gen
        elem.ref = f"{epoch}.{ref_num}"

    if len(ref_map) > PRUNE_LIMIT:
        stale_keys = [k for k, v in ref_map.items() if gen - int(v.get("seen", 0)) > PRUNE_AGE]
        for k in stale_keys:
            del ref_map[k]
    return next_ref


def compute_view_lines(
    snapshot: ScreenSnapshot,
    max_elements: int | None,
    max_ocr: int | None,
) -> tuple[list[Element], list[Element], bool, bool]:
    """Slice tree and OCR elements to configured context budgets."""
    if max_elements is not None and len(snapshot.elements) > max_elements:
        shown_tree = snapshot.elements[:max_elements]
        tree_truncated = True
    else:
        shown_tree = list(snapshot.elements)
        tree_truncated = False

    if max_ocr is not None and len(snapshot.ocr_elements) > max_ocr:
        shown_ocr = snapshot.ocr_elements[:max_ocr]
        ocr_truncated = True
    else:
        shown_ocr = list(snapshot.ocr_elements)
        ocr_truncated = False

    return shown_tree, shown_ocr, tree_truncated, ocr_truncated


def render_full_text(
    snapshot: ScreenSnapshot,
    gen: int,
    shown_tree: list[Element],
    shown_ocr: list[Element],
    tree_truncated: bool,
    ocr_truncated: bool,
) -> str:
    lines = [snapshot.header(gen=gen, mode="full")]
    for elem in shown_tree:
        lines.append(elem.render_line())
    for elem in shown_ocr:
        lines.append(elem.render_line())
    if tree_truncated:
        lines.append(f"# truncated: showing {len(shown_tree)} of {len(snapshot.elements)} elements")
    if ocr_truncated:
        lines.append(f"# truncated_ocr: showing {len(shown_ocr)} of {len(snapshot.ocr_elements)} ocr lines")
    return "\n".join(lines)


def compute_diff_lines(
    prev_baseline: dict[str, object] | None,
    snapshot: ScreenSnapshot,
    epoch: int,
    gen: int,
    shown_tree: list[Element],
    shown_ocr: list[Element],
    ocr_enabled: bool,
    max_elements: int | None,
    truncated: bool,
) -> tuple[str, list[str]]:
    """Compute diff mode ('full', 'no_change', or 'diff') and rendered diff lines."""
    if prev_baseline is None:
        return "full", []
    if (
        prev_baseline.get("epoch") != epoch
        or prev_baseline.get("app_pkg") != snapshot.app_pkg
        or prev_baseline.get("rotation") != snapshot.rotation
        or prev_baseline.get("width") != snapshot.width
        or prev_baseline.get("height") != snapshot.height
        or prev_baseline.get("locked") != snapshot.locked
        or prev_baseline.get("ocr_enabled") != ocr_enabled
        or prev_baseline.get("max_elements") != max_elements
        or bool(prev_baseline.get("truncated", False))
        or truncated
    ):
        return "full", []

    prev_tree_map = dict(prev_baseline.get("tree_lines", {}))  # type: ignore[arg-type]
    prev_ocr_set = set(prev_baseline.get("ocr_lines", []))  # type: ignore[arg-type]

    curr_tree_map = {elem.ref: elem.render_line() for elem in shown_tree if elem.ref}
    curr_ocr_list = [elem.render_line() for elem in shown_ocr]
    curr_ocr_set = set(curr_ocr_list)

    diff_lines: list[str] = []
    for ref, line in curr_tree_map.items():
        if ref not in prev_tree_map:
            diff_lines.append(f"+ {line}")
        elif prev_tree_map[ref] != line:
            diff_lines.append(f"~ {line}")
    for ref, line in prev_tree_map.items():
        if ref not in curr_tree_map:
            diff_lines.append(f"- {line}")

    for line in curr_ocr_list:
        if line not in prev_ocr_set:
            diff_lines.append(f"+ {line}")
    for line in sorted(prev_ocr_set - curr_ocr_set):
        diff_lines.append(f"- {line}")

    if not diff_lines:
        return "no_change", []
    if len(diff_lines) > len(shown_tree) + len(shown_ocr):
        return "full", []
    return "diff", diff_lines
